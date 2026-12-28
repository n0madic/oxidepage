//! Ranges of dates (ECMA-402, 11.5.10).
//!
//! A locale has patterns for the two ends of a range together, by the fields
//! they have and the largest one that differs: `Jan 3 – 5, 2024`. Which of them
//! is taken for fields that have none of their own, and when the ends are
//! written in full, is done as ICU's `DateIntervalFormat` does it, for the
//! reason given in [`crate::pattern`].

use std::collections::BTreeMap;

use crate::data;
use crate::pattern::{self, Generator, Item, Pattern};

/// The fields that may be the largest one to differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Difference {
    Era,
    Year,
    Month,
    Day,
    HalfDay,
    Hour,
    Minute,
    Second,
    Milli,
}

/// Those that patterns can be for.
const LISTED: usize = 7;

impl Difference {
    fn letter(self) -> char {
        match self {
            Self::Era => 'G',
            Self::Year => 'y',
            Self::Month => 'M',
            Self::Day => 'd',
            Self::HalfDay => 'a',
            Self::Hour => 'h',
            Self::Minute => 'm',
            Self::Second => 's',
            Self::Milli => 'S',
        }
    }

    fn level(self) -> i32 {
        level_of(self.letter())
    }
}

/// How small the unit is that a letter stands for.
fn level_of(letter: char) -> i32 {
    match letter {
        'G' | 'g' | 'l' | 'V' | 'v' | 'X' | 'x' | 'Z' | 'z' => 0,
        'y' | 'Y' | 'u' | 'U' | 'r' => 10,
        'M' | 'L' | 'Q' | 'q' | 'w' => 20,
        'W' | 'D' | 'd' | 'E' | 'e' | 'c' | 'F' => 30,
        'a' | 'A' => 40,
        'h' | 'H' | 'k' | 'K' => 50,
        'm' => 60,
        's' => 70,
        'S' => 80,
        _ => -1,
    }
}

/// Whether a field is smaller than anything that the letters show.
fn is_beyond(mut letters: impl Iterator<Item = char>, field: Difference) -> bool {
    letters.all(|letter| field.level() > level_of(letter))
}

fn letters(pattern: &Pattern) -> impl Iterator<Item = char> {
    pattern.iter().filter_map(|item| match item {
        Item::Field(letter, _) => Some(*letter),
        Item::Text(_) => None,
    })
}

/// The patterns of the two ends for one difference.
struct Listed {
    first: Pattern,
    second: Pattern,
    latest_first: bool,
}

enum Choice {
    Listed(Listed),
    /// Each end is written in full, with this pattern.
    Full(Pattern),
}

/// How to write ranges for one pattern of a single date.
pub(crate) struct Intervals {
    /// For each end where no other pattern is for it.
    full: Pattern,
    /// The date, the time, and what joins them.
    separate: Option<(Pattern, Pattern, String)>,
    /// What joins the ends.
    fallback: String,
    choices: [Option<Choice>; LISTED],
}

/// What to write, in order.
pub(crate) enum Step {
    Text(String),
    /// An end of the range, the later one if so.
    End(Pattern, bool),
}

pub(crate) enum Plan {
    /// Nothing that is shown differs.
    Single,
    Range(Vec<Step>),
}

/// Patterns by skeleton and by the field that differs.
type Known = BTreeMap<&'static str, [Option<&'static str>; LISTED]>;

struct Chooser<'a> {
    known: Known,
    generator: &'a Generator,
    hour: char,
    latest_first: bool,
}

/// How well a skeleton fits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    Exact,
    /// The same fields, some of another width.
    Widths,
    /// The same but for letters that no list has.
    Letters,
    /// Other fields.
    Not,
}

impl Intervals {
    /// `hour` is the letter that the pattern has for its hours, if any.
    pub(crate) fn new(
        generator: &Generator,
        pattern: &Pattern,
        hour: char,
        locale: &'static str,
    ) -> Self {
        let fallback = generator.entry("/").unwrap_or("{0} – {1}");
        let chooser = Chooser {
            known: known(generator),
            generator,
            hour,
            latest_first: fallback.find("{0}") > fallback.find("{1}"),
        };
        let skeleton = text_of(&pattern::skeleton_of(pattern));
        let mut intervals = Self {
            full: chooser.best(&skeleton),
            separate: None,
            fallback: fallback.to_owned(),
            choices: std::array::from_fn(|_| None),
        };
        let split = Split::of(&chooser.with_own_hours(&skeleton));
        // ICU has these from the calendar of the locale's own dates always.
        let joiner = data::dates(locale, "gregory")
            .get("Gm")
            .copied()
            .unwrap_or("{1}, {0}");
        let found = intervals.choose(&chooser, &split);
        if let Some((date, time)) = found.patterns {
            intervals.separate = Some((date, time, joiner.to_owned()));
        }
        if split.time.is_empty() || !found.is_listed && !split.date.is_empty() {
            return intervals;
        }
        if split.date.is_empty() {
            // The time alone does not tell the days apart.
            let with_date = chooser.best(&format!("yMd{}", split.time));
            for field in [Difference::Day, Difference::Month, Difference::Year] {
                intervals.set(field, Choice::Full(with_date.clone()));
            }
            let with_era = chooser.best(&format!("GyMd{}", split.time));
            intervals.set(Difference::Era, Choice::Full(with_era));
            return intervals;
        }
        // With both, each end is in full if the days differ, and then with
        // whatever is needed to see that.
        let mut longer = skeleton;
        for field in [
            Difference::Day,
            Difference::Month,
            Difference::Year,
            Difference::Era,
        ] {
            if !split.date.contains(field.letter()) {
                longer.insert(0, field.letter());
                intervals.set(field, Choice::Full(chooser.best(&longer)));
            }
        }
        // Otherwise there is one date and a range of times.
        let date = chooser.best(&split.date);
        for field in [Difference::HalfDay, Difference::Hour, Difference::Minute] {
            let choice = &mut intervals.choices[field as usize];
            if let Some(Choice::Listed(listed)) = choice {
                let mut time = listed.first.clone();
                pattern::append(&mut time, &listed.second);
                *listed = split_in_two(pattern::fill(joiner, &[&time, &date]), listed.latest_first);
            }
        }
        intervals
    }

    fn set(&mut self, field: Difference, choice: Choice) {
        self.choices[field as usize] = Some(choice);
    }

    /// Takes the listed patterns for the fields that there are.
    fn choose(&mut self, chooser: &Chooser<'_>, split: &Split) -> Found {
        let skeleton = if split.normal_time.is_empty() {
            &split.normal_date
        } else {
            &split.normal_time
        };
        let (Some(best), fit) = chooser.nearest(skeleton) else {
            return Found::default();
        };
        let patterns =
            (!split.normal_date.is_empty() && !split.normal_time.is_empty()).then(|| {
                (
                    chooser.best(&split.normal_date),
                    chooser.best(&split.normal_time),
                )
            });
        if fit == Fit::Not {
            return Found {
                is_listed: false,
                patterns,
            };
        }
        if split.normal_time.is_empty() {
            let mut asked = (skeleton.clone(), best.to_owned());
            // With the fields that a pattern had to have as well, once there
            // is one for the month.
            let mut longer = None;
            let mut goes_on = false;
            for field in [
                Difference::Day,
                Difference::Month,
                Difference::Year,
                Difference::Era,
            ] {
                let listed = chooser.for_date(field, &asked, fit, &mut longer);
                goes_on |= field == Difference::Month && listed.is_some() && longer.is_some();
                if goes_on && let Some(longer) = &longer {
                    asked.clone_from(longer);
                }
                if let Some(listed) = listed {
                    self.set(field, Choice::Listed(listed));
                }
            }
        } else {
            for field in [Difference::Minute, Difference::Hour, Difference::HalfDay] {
                if let Some(listed) = chooser.for_time(field, skeleton, best, fit) {
                    self.set(field, Choice::Listed(listed));
                }
            }
        }
        Found {
            is_listed: true,
            patterns,
        }
    }

    /// What to write for ends that first differ in this field.
    pub(crate) fn plan(&self, field: Option<Difference>) -> Plan {
        let Some(field) = field else {
            return Plan::Single;
        };
        let full = match self.choices.get(field as usize).and_then(Option::as_ref) {
            Some(Choice::Listed(listed)) => {
                return Plan::Range(vec![
                    Step::End(listed.first.clone(), listed.latest_first),
                    Step::End(listed.second.clone(), !listed.latest_first),
                ]);
            }
            Some(Choice::Full(pattern)) => pattern,
            None if is_beyond(letters(&self.full), field) => return Plan::Single,
            None => &self.full,
        };
        let is_same_day = field as usize > Difference::Day as usize;
        let mut steps = Vec::new();
        match &self.separate {
            Some((date, time, joiner)) if is_same_day => {
                for piece in placeholders(joiner) {
                    match piece {
                        Err(text) => steps.push(Step::Text(text)),
                        Ok(0) => self.ends(time, &mut steps),
                        Ok(_) => steps.push(Step::End(date.clone(), false)),
                    }
                }
            }
            _ => self.ends(full, &mut steps),
        }
        Plan::Range(steps)
    }

    fn ends(&self, pattern: &Pattern, steps: &mut Vec<Step>) {
        steps.extend(placeholders(&self.fallback).map(|piece| match piece {
            Err(text) => Step::Text(text),
            Ok(number) => Step::End(pattern.clone(), number == 1),
        }));
    }
}

#[derive(Default)]
struct Found {
    is_listed: bool,
    patterns: Option<(Pattern, Pattern)>,
}

fn known(generator: &Generator) -> Known {
    let mut known = Known::new();
    for (key, text) in generator.entries() {
        let Some((skeleton, field)) = key.split_once('/').filter(|(s, _)| !s.is_empty()) else {
            continue;
        };
        let field = match field {
            "G" => Difference::Era,
            "y" => Difference::Year,
            "M" => Difference::Month,
            "d" => Difference::Day,
            "a" | "B" => Difference::HalfDay,
            "h" | "H" => Difference::Hour,
            "m" => Difference::Minute,
            _ => continue,
        };
        known.entry(skeleton).or_default()[field as usize] = Some(pattern::without_numbers(text));
    }
    known
}

impl Chooser<'_> {
    fn best(&self, skeleton: &str) -> Pattern {
        self.generator
            .best_with_hours_of(&pattern::parse(skeleton), self.hour)
    }

    /// Which skeleton in the list is the nearest.
    fn nearest(&self, skeleton: &str) -> (Option<&'static str>, Fit) {
        const OTHER_FIELD: usize = 0x1000;
        const NUMBER_AND_NAME: usize = 0x100;
        // No list has these letters.
        let looked_for: String = skeleton
            .chars()
            .filter(|letter| !matches!(letter, 'a' | 'b'))
            .map(|letter| match letter {
                'z' => 'v',
                'k' => 'H',
                'K' => 'h',
                letter => letter,
            })
            .collect();
        let has_other_letters = looked_for != skeleton;
        let mut best = (None, Fit::Exact);
        let mut best_distance = usize::MAX;
        for other in self.known.keys() {
            let mut distance = 0;
            let mut fit = Fit::Widths;
            for letter in ('A'..='Z').chain('a'..='z') {
                let (own, others) = (width(&looked_for, letter), width(other, letter));
                if own == others {
                    continue;
                }
                distance += if own == 0 || others == 0 {
                    fit = Fit::Not;
                    OTHER_FIELD
                } else if letter == 'M' && (own <= 2) != (others <= 2) {
                    NUMBER_AND_NAME
                } else {
                    own.abs_diff(others)
                };
            }
            if distance < best_distance {
                best_distance = distance;
                best = (Some(*other), if distance == 0 { Fit::Exact } else { fit });
            }
        }
        if has_other_letters && best.1 != Fit::Not {
            best.1 = Fit::Letters;
        }
        best
    }

    fn listed(&self, skeleton: &str, field: Difference) -> Option<&'static str> {
        *self.known.get(skeleton)?.get(field as usize)?
    }

    /// The pattern of a date for a difference. If it is that of a skeleton
    /// with this field as well, `longer` is what that is.
    fn for_date(
        &self,
        field: Difference,
        asked: &(String, String),
        mut fit: Fit,
        longer: &mut Option<(String, String)>,
    ) -> Option<Listed> {
        let (skeleton, best) = asked;
        if let Some(text) = self.listed(best, field) {
            return Some(self.adjust(text, skeleton, best, fit));
        }
        if is_beyond(best.chars(), field) {
            return None;
        }
        // The years of `January 3` are only in a pattern that has the year.
        let (_, other) = longer.insert((
            format!("{}{skeleton}", field.letter()),
            format!("{}{best}", field.letter()),
        ));
        let mut text = self.listed(other, field);
        let mut found = best.as_str();
        if text.is_none()
            && fit == Fit::Exact
            && let (Some(nearest), nearest_fit) = self.nearest(other)
        {
            fit = nearest_fit;
            if fit != Fit::Not {
                text = self.listed(nearest, field);
                found = nearest;
            }
        }
        text.map(|text| self.adjust(text, skeleton, found, fit))
    }

    fn for_time(&self, field: Difference, skeleton: &str, best: &str, fit: Fit) -> Option<Listed> {
        let text = self.listed(best, field).or_else(|| {
            // Where hours are counted to 24, the list has only them.
            (field == Difference::HalfDay && !is_beyond(best.chars(), field))
                .then(|| self.listed(best, Difference::Hour))
                .flatten()
        })?;
        Some(self.adjust(text, skeleton, best, fit))
    }

    /// Gives a listed pattern the letters and widths that were asked for.
    fn adjust(&self, text: &str, asked: &str, best: &str, fit: Fit) -> Listed {
        let (text, latest_first) = if let Some(text) = text.strip_prefix("latestFirst:") {
            (text, true)
        } else if let Some(text) = text.strip_prefix("earliestFirst:") {
            (text, false)
        } else {
            (text, self.latest_first)
        };
        let mut pattern = pattern::parse(text);
        if fit != Fit::Exact {
            for item in &mut pattern {
                let Item::Field(letter, count) = item else {
                    continue;
                };
                if fit == Fit::Letters {
                    *letter = match *letter {
                        'v' if asked.contains('z') => 'z',
                        'h' if asked.contains('K') => 'K',
                        'H' if asked.contains('k') => 'k',
                        'a' if asked.contains('b') => 'b',
                        letter => letter,
                    };
                }
                let in_skeleton = if *letter == 'L' { 'M' } else { *letter };
                let listed = match (in_skeleton, width(best, in_skeleton)) {
                    ('a' | 'b', 0) => 1,
                    (_, width) => width,
                };
                let wanted = width(asked, in_skeleton);
                if listed == *count && wanted > listed {
                    *count = wanted;
                }
            }
        }
        split_in_two(pattern, latest_first)
    }

    /// Puts the half of the day behind the hours, if they need it.
    fn with_own_hours(&self, skeleton: &str) -> String {
        let is_hour = |letter: char| matches!(letter, 'h' | 'H' | 'k' | 'K');
        let is_period = |letter: char| matches!(letter, 'a' | 'b' | 'B');
        let Some(at) = skeleton.find(is_hour) else {
            return skeleton.to_owned();
        };
        let asked = &skeleton[at..=at];
        let own = self.best(asked);
        let has = |letter| letters(&own).any(|other| other == letter);
        let hour = ['h', 'K', 'k'].into_iter().find(|letter| has(*letter));
        let hour = hour.unwrap_or('H');
        let period = ['b', 'B'].into_iter().find(|letter| has(*letter));
        let period = period.or_else(|| skeleton.chars().find(|letter| is_period(*letter)));
        let count = |is: fn(char) -> bool| skeleton.chars().filter(|letter| is(*letter)).count();
        let widest = count(is_hour).max(count(is_period));
        let mut result = String::new();
        for (index, letter) in skeleton.char_indices() {
            if index == at {
                result.push(hour);
                if matches!(hour, 'h' | 'K') {
                    let count = match widest {
                        5.. => 5,
                        3 | 4 => 3,
                        _ => 1,
                    };
                    result.extend(std::iter::repeat_n(period.unwrap_or('a'), count));
                }
            } else if !is_hour(letter) && !is_period(letter) {
                result.push(letter);
            }
        }
        result
    }
}

/// The date and the time of a skeleton, as they are and as lists have them.
#[derive(Default)]
struct Split {
    date: String,
    time: String,
    normal_date: String,
    normal_time: String,
}

impl Split {
    fn of(skeleton: &str) -> Self {
        let mut split = Self::default();
        for letter in skeleton.chars() {
            match letter {
                'E' | 'd' | 'M' | 'y' => split.date.push(letter),
                'G' | 'Y' | 'u' | 'Q' | 'q' | 'L' | 'l' | 'W' | 'w' | 'D' | 'F' | 'g' | 'e'
                | 'c' | 'U' | 'r' => {
                    split.date.push(letter);
                    split.normal_date.push(letter);
                }
                'h' | 'H' | 'k' | 'K' | 'm' | 'z' | 'v' => split.time.push(letter),
                'a' | 'V' | 'Z' | 's' | 'S' | 'A' | 'b' | 'B' => {
                    split.time.push(letter);
                    split.normal_time.push(letter);
                }
                _ => {}
            }
        }
        let count = |letter| width(skeleton, letter);
        let mut add = |letter, count| {
            split.normal_date.extend(std::iter::repeat_n(letter, count));
        };
        add('y', count('y'));
        add(
            'M',
            if count('M') < 3 {
                count('M').min(1)
            } else {
                count('M').min(5)
            },
        );
        add(
            'E',
            if count('E') <= 3 {
                count('E').min(1)
            } else {
                count('E').min(5)
            },
        );
        add('d', count('d').min(1));
        let hour = split
            .time
            .chars()
            .find(|c| matches!(c, 'h' | 'H' | 'k' | 'K'));
        split.normal_time.extend(hour);
        for letter in ['m', 'z', 'v'] {
            if count(letter) != 0 {
                split.normal_time.push(letter);
            }
        }
        split
    }
}

fn width(skeleton: &str, letter: char) -> usize {
    skeleton.chars().filter(|other| *other == letter).count()
}

fn text_of(skeleton: &Pattern) -> String {
    let mut text = String::new();
    for item in skeleton {
        if let Item::Field(letter, count) = item {
            text.extend(std::iter::repeat_n(*letter, *count));
        }
    }
    text
}

/// The second end begins at the first letter that was there already.
fn split_in_two(mut pattern: Pattern, latest_first: bool) -> Listed {
    let mut seen = Vec::new();
    let at = pattern.iter().position(|item| match item {
        Item::Field(letter, _) => {
            let is_repeated = seen.contains(letter);
            seen.push(*letter);
            is_repeated
        }
        Item::Text(_) => false,
    });
    let second = pattern.split_off(at.unwrap_or(pattern.len()));
    Listed {
        first: pattern,
        second,
        latest_first,
    }
}

/// The numbers of the placeholders `{0}` and `{1}`, and the texts around them.
/// Letters in those are no fields.
fn placeholders(text: &str) -> impl Iterator<Item = Result<usize, String>> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('{') {
        let Some((number, after)) = after.split_once('}') else {
            break;
        };
        if !before.is_empty() {
            pieces.push(Err(before.replace("''", "'")));
        }
        pieces.push(Ok(usize::from(number == "1")));
        rest = after;
    }
    if !rest.is_empty() {
        pieces.push(Err(rest.replace("''", "'")));
    }
    pieces.into_iter()
}
