//! Chooses the pattern of a date for the fields that it is to have.
//!
//! A locale has patterns for some sets of fields. For any other the nearest one
//! is taken and changed, or two are joined. UTS 35 says how in outline; what it
//! leaves open is done as ICU's `DateTimePatternGenerator` does it, because
//! that is what pages know from browsers: the table of fields, the distances
//! and the order of the steps are its own.

use crate::data::Entries;

/// A pattern in pieces: a letter so many times, or text as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Item {
    Field(char, usize),
    Text(String),
}

pub(crate) type Pattern = Vec<Item>;

/// Reads a pattern. Letters are fields, but not between apostrophes.
pub(crate) fn parse(pattern: &str) -> Pattern {
    let mut items: Pattern = Vec::new();
    let mut is_quoted = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                push_text(&mut items, "'");
            } else {
                is_quoted = !is_quoted;
            }
        } else if c.is_ascii_alphabetic() && !is_quoted {
            let mut count = 1;
            while chars.next_if_eq(&c).is_some() {
                count += 1;
            }
            items.push(Item::Field(c, count));
        } else {
            push_text(&mut items, c.encode_utf8(&mut [0; 4]));
        }
    }
    items
}

pub(crate) fn push_text(items: &mut Pattern, text: &str) {
    if let Some(Item::Text(last)) = items.last_mut() {
        last.push_str(text);
    } else if !text.is_empty() {
        items.push(Item::Text(text.to_owned()));
    }
}

pub(crate) fn append(items: &mut Pattern, more: &Pattern) {
    for item in more {
        match item {
            Item::Text(text) => push_text(items, text),
            Item::Field(..) => items.push(item.clone()),
        }
    }
}

/// Puts patterns in place of `{0}`, `{1}` and so on.
pub(crate) fn fill(joiner: &str, values: &[&Pattern]) -> Pattern {
    let mut items = Pattern::new();
    let mut rest = joiner;
    while let Some(at) = rest.find('{') {
        let number = rest[at + 1..]
            .split_once('}')
            .and_then(|(number, after)| Some((number.parse::<usize>().ok()?, after)));
        append(&mut items, &parse(&rest[..at]));
        match number {
            Some((number, after)) => {
                if let Some(value) = values.get(number) {
                    append(&mut items, value);
                }
                rest = after;
            }
            None => {
                push_text(&mut items, "{");
                rest = &rest[at + 1..];
            }
        }
    }
    append(&mut items, &parse(rest));
    items
}

/// The kinds of fields, in the order in which a skeleton has them.
const ERA: usize = 0;
const YEAR: usize = 1;
const QUARTER: usize = 2;
const MONTH: usize = 3;
const WEEK_OF_YEAR: usize = 4;
const WEEK_OF_MONTH: usize = 5;
const WEEKDAY: usize = 6;
const DAY_OF_YEAR: usize = 7;
const WEEKDAY_IN_MONTH: usize = 8;
const DAY: usize = 9;
const DAY_PERIOD: usize = 10;
const HOUR: usize = 11;
const MINUTE: usize = 12;
const SECOND: usize = 13;
const FRACTION: usize = 14;
const ZONE: usize = 15;
const FIELDS: usize = 16;

/// What CLDR calls them where it says how to append one.
const APPENDED: [&str; FIELDS] = [
    "Era",
    "Year",
    "Quarter",
    "Month",
    "Week",
    "",
    "Day-Of-Week",
    "",
    "",
    "Day",
    "",
    "Hour",
    "Minute",
    "Second",
    "",
    "Timezone",
];

const DATE_FIELDS: u32 = (1 << DAY_PERIOD) - 1;
const TIME_FIELDS: u32 = (1 << FIELDS) - 1 - DATE_FIELDS;

const NARROW: i32 = -0x101;
const SHORTER: i32 = -0x102;
const SHORT: i32 = -0x103;
const LONG: i32 = -0x104;
const NUMERIC: i32 = 0x100;
/// How far the letters of one kind are apart.
const DELTA: i32 = 0x10;

const MISSING: i32 = 0x1000;
const EXTRA: i32 = 0x10000;

/// A letter from some count on: its field and how it is written.
struct Row {
    letter: char,
    field: usize,
    kind: i32,
    from: usize,
}

const fn row(letter: char, field: usize, kind: i32, from: usize) -> Row {
    Row {
        letter,
        field,
        kind,
        from,
    }
}

/// The rows of a letter are together, with their counts going up.
const ROWS: &[Row] = &[
    row('G', ERA, SHORT, 1),
    row('G', ERA, LONG, 4),
    row('G', ERA, NARROW, 5),
    row('y', YEAR, NUMERIC, 1),
    row('Y', YEAR, NUMERIC + DELTA, 1),
    row('u', YEAR, NUMERIC + 2 * DELTA, 1),
    row('r', YEAR, NUMERIC + 3 * DELTA, 1),
    row('U', YEAR, SHORT, 1),
    row('U', YEAR, LONG, 4),
    row('U', YEAR, NARROW, 5),
    row('Q', QUARTER, NUMERIC, 1),
    row('Q', QUARTER, SHORT, 3),
    row('Q', QUARTER, LONG, 4),
    row('Q', QUARTER, NARROW, 5),
    row('q', QUARTER, NUMERIC + DELTA, 1),
    row('q', QUARTER, SHORT - DELTA, 3),
    row('q', QUARTER, LONG - DELTA, 4),
    row('q', QUARTER, NARROW - DELTA, 5),
    row('M', MONTH, NUMERIC, 1),
    row('M', MONTH, SHORT, 3),
    row('M', MONTH, LONG, 4),
    row('M', MONTH, NARROW, 5),
    row('L', MONTH, NUMERIC + DELTA, 1),
    row('L', MONTH, SHORT - DELTA, 3),
    row('L', MONTH, LONG - DELTA, 4),
    row('L', MONTH, NARROW - DELTA, 5),
    row('l', MONTH, NUMERIC + DELTA, 1),
    row('w', WEEK_OF_YEAR, NUMERIC, 1),
    row('W', WEEK_OF_MONTH, NUMERIC, 1),
    row('E', WEEKDAY, SHORT, 1),
    row('E', WEEKDAY, LONG, 4),
    row('E', WEEKDAY, NARROW, 5),
    row('E', WEEKDAY, SHORTER, 6),
    row('c', WEEKDAY, NUMERIC + 2 * DELTA, 1),
    row('c', WEEKDAY, SHORT - 2 * DELTA, 3),
    row('c', WEEKDAY, LONG - 2 * DELTA, 4),
    row('c', WEEKDAY, NARROW - 2 * DELTA, 5),
    row('c', WEEKDAY, SHORTER - 2 * DELTA, 6),
    row('e', WEEKDAY, NUMERIC + DELTA, 1),
    row('e', WEEKDAY, SHORT - DELTA, 3),
    row('e', WEEKDAY, LONG - DELTA, 4),
    row('e', WEEKDAY, NARROW - DELTA, 5),
    row('e', WEEKDAY, SHORTER - DELTA, 6),
    row('d', DAY, NUMERIC, 1),
    row('d', DAY, SHORT, 3),
    row('g', DAY, NUMERIC + DELTA, 1),
    row('D', DAY_OF_YEAR, NUMERIC, 1),
    row('F', WEEKDAY_IN_MONTH, NUMERIC, 1),
    row('a', DAY_PERIOD, SHORT, 1),
    row('a', DAY_PERIOD, LONG, 4),
    row('a', DAY_PERIOD, NARROW, 5),
    row('b', DAY_PERIOD, SHORT - DELTA, 1),
    row('b', DAY_PERIOD, LONG - DELTA, 4),
    row('b', DAY_PERIOD, NARROW - DELTA, 5),
    row('B', DAY_PERIOD, SHORT - 3 * DELTA, 1),
    row('B', DAY_PERIOD, LONG - 3 * DELTA, 4),
    row('B', DAY_PERIOD, NARROW - 3 * DELTA, 5),
    row('H', HOUR, NUMERIC + 10 * DELTA, 1),
    row('k', HOUR, NUMERIC + 11 * DELTA, 1),
    row('h', HOUR, NUMERIC, 1),
    row('K', HOUR, NUMERIC + DELTA, 1),
    row('m', MINUTE, NUMERIC, 1),
    row('s', SECOND, NUMERIC, 1),
    row('A', SECOND, NUMERIC + DELTA, 1),
    row('S', FRACTION, NUMERIC, 1),
    row('v', ZONE, SHORT - 2 * DELTA, 1),
    row('v', ZONE, LONG - 2 * DELTA, 4),
    row('z', ZONE, SHORT, 1),
    row('z', ZONE, LONG, 4),
    row('Z', ZONE, NARROW - DELTA, 1),
    row('Z', ZONE, LONG - DELTA, 4),
    row('Z', ZONE, SHORT - DELTA, 5),
    row('O', ZONE, SHORT - DELTA, 1),
    row('O', ZONE, LONG - DELTA, 4),
    row('V', ZONE, SHORT - DELTA, 1),
    row('V', ZONE, LONG - DELTA, 2),
    row('V', ZONE, LONG - 1 - DELTA, 3),
    row('V', ZONE, LONG - 2 - DELTA, 4),
    row('X', ZONE, NARROW - DELTA, 1),
    row('X', ZONE, SHORT - DELTA, 2),
    row('X', ZONE, LONG - DELTA, 4),
    row('x', ZONE, NARROW - DELTA, 1),
    row('x', ZONE, SHORT - DELTA, 2),
    row('x', ZONE, LONG - DELTA, 4),
];

fn row_of(letter: char, count: usize) -> Option<&'static Row> {
    let mut rows = ROWS.iter().filter(|row| row.letter == letter);
    let first = rows.next()?;
    Some(
        rows.take_while(|row| row.from <= count)
            .last()
            .unwrap_or(first),
    )
}

/// For every field the letter and how often, none of it for one that is not
/// there.
type Letters = [(char, usize); FIELDS];

/// The fields that something has.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Skeleton {
    kinds: [i32; FIELDS],
    /// As they were written.
    original: Letters,
    /// With the least count that means the same.
    base: Letters,
    /// Nobody asked for the `a` that goes with the hours up to 12.
    added_day_period: bool,
    /// The width of the hours is to be that of the skeleton.
    sets_hours: bool,
    /// The letter of the hours that is preferred.
    hour: char,
}

impl Skeleton {
    fn of(items: &[Item]) -> Self {
        let mut skeleton = Self {
            kinds: [0; FIELDS],
            original: [('\0', 0); FIELDS],
            base: [('\0', 0); FIELDS],
            added_day_period: false,
            sets_hours: true,
            hour: 'H',
        };
        for item in items {
            if let Item::Field(letter, count) = *item {
                skeleton.set(letter, count);
            }
        }
        // Minutes and fractions of a second make no sense without the seconds.
        if skeleton.has(MINUTE) && skeleton.has(FRACTION) && !skeleton.has(SECOND) {
            skeleton.set('s', 1);
        }
        if skeleton.has(HOUR) {
            if matches!(skeleton.original[HOUR].0, 'h' | 'K') {
                if !skeleton.has(DAY_PERIOD) {
                    skeleton.set('a', 1);
                    skeleton.added_day_period = true;
                }
            } else {
                skeleton.kinds[DAY_PERIOD] = 0;
                skeleton.original[DAY_PERIOD] = ('\0', 0);
                skeleton.base[DAY_PERIOD] = ('\0', 0);
            }
        }
        skeleton
    }

    fn set(&mut self, letter: char, count: usize) {
        let Some(row) = row_of(letter, count) else {
            return;
        };
        self.original[row.field] = (letter, count);
        self.base[row.field] = (letter, row.from);
        let more = i32::try_from(count).unwrap_or(i32::MAX - 0x1000);
        self.kinds[row.field] = row.kind + if row.kind > 0 { more } else { 0 };
    }

    fn has(&self, field: usize) -> bool {
        self.original[field].1 != 0
    }

    fn fields(&self) -> u32 {
        (0..FIELDS)
            .filter(|field| self.kinds[*field] != 0)
            .fold(0, |fields, field| fields | 1 << field)
    }

    /// How far another one is from the wanted fields of this one, and which of
    /// them it does not have and which it has in excess.
    fn distance(&self, other: &Self, wanted: u32) -> Distance {
        let mut distance = Distance::default();
        for field in 0..FIELDS {
            let own = if wanted & 1 << field == 0 {
                0
            } else {
                self.kinds[field]
            };
            let others = other.kinds[field];
            if own == others {
                continue;
            }
            if own == 0 {
                distance.total += EXTRA;
                distance.extra |= 1 << field;
            } else if others == 0 {
                distance.total += MISSING;
                distance.missing |= 1 << field;
            } else {
                distance.total = distance.total.saturating_add((own - others).abs());
            }
        }
        distance
    }

    /// A pattern that says `’yy` is no good for four digits of the year.
    fn accepts_year_of(&self, other: &Self) -> bool {
        self.kinds[YEAR] <= 0
            || other.kinds[YEAR] <= 0
            || other.original[YEAR].1 != 2
            || self.original[YEAR].1 == 2
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Distance {
    total: i32,
    missing: u32,
    extra: u32,
}

struct Known {
    skeleton: Skeleton,
    pattern: Pattern,
    /// It is from the list of the locale, not worked out from a whole pattern.
    is_listed: bool,
}

/// The patterns of a locale for a calendar.
pub(crate) struct Generator {
    known: Vec<Known>,
    entries: Entries,
    /// The letter of the hours that the locale prefers.
    hour: char,
    /// What is between the seconds and their fraction.
    decimal: String,
}

impl Generator {
    pub(crate) fn new(entries: Entries, hour: char, decimal: &str) -> Self {
        let mut generator = Self {
            known: Vec::new(),
            entries,
            hour,
            decimal: decimal.to_owned(),
        };
        // Something for every field.
        for letter in "GyQMwWEDFdaHmsSv".chars() {
            generator.add(vec![Item::Field(letter, 1)], None);
        }
        for name in ["Tf", "Tl", "Tm", "Ts", "Df", "Dl", "Dm", "Ds"] {
            let pattern = generator.style(name);
            generator.add(pattern, None);
        }
        let mut listed: Vec<(&str, &str)> = generator
            .entries
            .iter()
            .filter(|(key, _)| {
                !key.contains(['/', '+'])
                    && !(key.len() == 2 && matches!(key.as_bytes()[1], b'f' | b'l'))
                    && !matches!(**key, "Tm" | "Ts" | "Dm" | "Ds" | "Gm" | "Gs" | "Am" | "As")
            })
            .map(|(key, text)| (*key, *text))
            .collect();
        listed.sort_unstable();
        for (skeleton, text) in listed {
            generator.add(parse(without_numbers(text)), Some(&parse(skeleton)));
        }
        // The order of the letters that skeletons begin with; `sort_by_key`
        // leaves what is equal in the order of arrival. Of two that are as
        // near, the first one is taken.
        generator.known.sort_by_key(|known| {
            let mut letters = known.skeleton.base.iter();
            letters.find(|(_, count)| *count != 0).map(|(c, _)| *c)
        });
        generator
    }

    /// The pattern under a name, `Df` or `Ts`.
    pub(crate) fn style(&self, name: &str) -> Pattern {
        self.entries
            .get(name)
            .map(|text| parse(without_numbers(text)))
            .unwrap_or_default()
    }

    pub(crate) fn entry(&self, name: &str) -> Option<&'static str> {
        self.entries.get(name).copied()
    }

    pub(crate) fn entries(&self) -> &Entries {
        &self.entries
    }

    fn add(&mut self, pattern: Pattern, skeleton: Option<&Pattern>) {
        let is_listed = skeleton.is_some();
        let skeleton = Skeleton::of(skeleton.unwrap_or(&pattern));
        if skeleton.fields() == 0 {
            return;
        }
        if !is_listed
            && self
                .known
                .iter()
                .any(|known| known.skeleton.base == skeleton.base)
        {
            return;
        }
        let same = |known: &&mut Known| known.skeleton.original == skeleton.original;
        if let Some(known) = self.known.iter_mut().find(same)
            && (!is_listed || known.is_listed)
        {
            return;
        }
        // One that means the same gives way.
        let equal = |known: &&mut Known| {
            known.skeleton.base == skeleton.base && known.skeleton.kinds == skeleton.kinds
        };
        if let Some(known) = self.known.iter_mut().find(equal) {
            known.pattern = pattern;
            known.is_listed = is_listed;
            return;
        }
        self.known.push(Known {
            skeleton,
            pattern,
            is_listed,
        });
    }

    fn nearest(&self, skeleton: &Skeleton, wanted: u32) -> Option<(&Known, Distance)> {
        let mut best: Option<(&Known, Distance)> = None;
        for known in &self.known {
            if !skeleton.accepts_year_of(&known.skeleton) {
                continue;
            }
            let distance = skeleton.distance(&known.skeleton, wanted);
            let is_better = best.is_none_or(|(_, best)| {
                distance.total < best.total
                    || distance.total == best.total && best.missing < distance.missing
            });
            if is_better {
                best = Some((known, distance));
                if distance.total == 0 {
                    break;
                }
            }
        }
        best
    }

    /// The pattern for the fields of a skeleton.
    pub(crate) fn best(&self, skeleton: &[Item]) -> Pattern {
        let mut skeleton = Skeleton::of(skeleton);
        skeleton.hour = self.hour;
        self.find(&skeleton)
    }

    /// The same where the hours that are preferred are these ones and as wide
    /// as the pattern has them.
    pub(crate) fn best_with_hours_of(&self, skeleton: &[Item], hour: char) -> Pattern {
        let mut skeleton = Skeleton::of(skeleton);
        skeleton.hour = hour;
        skeleton.sets_hours = false;
        self.find(&skeleton)
    }

    fn find(&self, skeleton: &Skeleton) -> Pattern {
        let Some((known, distance)) = self.nearest(skeleton, u32::MAX) else {
            return Pattern::new();
        };
        if distance.missing == 0 && distance.extra == 0 {
            return self.adjust(&known.pattern, known, skeleton, false);
        }
        let fields = skeleton.fields();
        let date = self.best_for(skeleton, fields & DATE_FIELDS);
        let time = self.best_for(skeleton, fields & TIME_FIELDS);
        if date.is_empty() {
            return time;
        }
        if time.is_empty() {
            return date;
        }
        let style = match skeleton.base[MONTH].1 {
            4 if skeleton.has(WEEKDAY) => "Af",
            4 => "Al",
            3 => "Am",
            _ => "As",
        };
        fill(self.entry(style).unwrap_or("{1} {0}"), &[&time, &date])
    }

    /// The nearest pattern for these fields, and appended to it what it lacks.
    fn best_for(&self, skeleton: &Skeleton, fields: u32) -> Pattern {
        if fields == 0 {
            return Pattern::new();
        }
        let Some((mut known, mut distance)) = self.nearest(skeleton, fields) else {
            return Pattern::new();
        };
        let mut result = self.adjust(&known.pattern, known, skeleton, false);
        let mut last_missing = 0;
        while distance.missing != 0 && distance.missing != last_missing {
            const WITH_FRACTION: u32 = 1 << SECOND | 1 << FRACTION;
            if distance.missing & WITH_FRACTION == 1 << FRACTION
                && fields & WITH_FRACTION == WITH_FRACTION
            {
                result = self.adjust(&result, known, skeleton, true);
                distance.missing &= !(1 << FRACTION);
                continue;
            }
            last_missing = distance.missing;
            let Some(next) = self.nearest(skeleton, last_missing) else {
                break;
            };
            (known, distance) = next;
            let more = self.adjust(&known.pattern, known, skeleton, false);
            let found = last_missing & !distance.missing;
            let field = found.checked_ilog2().unwrap_or(0) as usize;
            let joiner = APPENDED
                .get(field)
                .and_then(|name| self.entry(&format!("+{name}")))
                .unwrap_or("{0} \u{251c}{2}: {1}\u{2524}");
            // The name of the field, which the root locale would have there, is
            // in no pattern for a field that `Intl` can ask for.
            result = fill(joiner, &[&result, &more, &Pattern::new()]);
        }
        result
    }

    /// Gives the fields of a pattern the widths that were asked for.
    fn adjust(
        &self,
        pattern: &Pattern,
        known: &Known,
        wanted: &Skeleton,
        with_fraction: bool,
    ) -> Pattern {
        let mut result = Pattern::new();
        for item in pattern {
            let (letter, count) = match item {
                Item::Text(text) => {
                    push_text(&mut result, text);
                    continue;
                }
                Item::Field(letter, count) => (*letter, *count),
            };
            let Some(row) = row_of(letter, count) else {
                result.push(item.clone());
                continue;
            };
            let field = row.field;
            if with_fraction && field == SECOND {
                result.push(item.clone());
                push_text(&mut result, &self.decimal);
                let (letter, count) = wanted.original[FRACTION];
                result.push(Item::Field(letter, count));
                continue;
            }
            if wanted.kinds[field] == 0 {
                result.push(item.clone());
                continue;
            }
            let (wanted_letter, mut wanted_count) = wanted.original[field];
            if wanted_letter == 'E' && wanted_count < 3 {
                wanted_count = 3;
            }
            let mut new_count = wanted_count;
            if matches!(field, MINUTE | SECOND) || field == HOUR && !wanted.sets_hours {
                new_count = count;
            } else if known.is_listed && !matches!(wanted_letter, 'c' | 'e') {
                let listed_count = known.skeleton.original[field].1;
                let is_numeric = row.kind > 0;
                if listed_count == wanted_count || is_numeric != (wanted.kinds[field] > 0) {
                    new_count = count;
                }
            }
            let keeps_letter =
                matches!(field, HOUR | MONTH | WEEKDAY) || field == YEAR && wanted_letter != 'Y';
            let mut new_letter = if keeps_letter { letter } else { wanted_letter };
            if new_letter == 'E' && new_count < 3 {
                new_letter = 'e';
            }
            if field == HOUR {
                new_letter = match (wanted_letter, wanted.hour) {
                    (wanted, preferred) if wanted == preferred => preferred,
                    ('h', 'K') => 'K',
                    ('H', 'k') => 'k',
                    ('k', 'H') => 'H',
                    ('K', 'h') => 'h',
                    _ => new_letter,
                };
            }
            result.push(Item::Field(new_letter, new_count));
        }
        result
    }
}

/// The text of a pattern without what it says of numbering systems.
pub(crate) fn without_numbers(text: &str) -> &str {
    text.split_once('\u{1}')
        .map_or(text, |(_, pattern)| pattern)
}

/// The fields of a pattern as a skeleton, in their order there.
pub(crate) fn skeleton_of(pattern: &[Item]) -> Pattern {
    let skeleton = Skeleton::of(pattern);
    skeleton
        .original
        .iter()
        .enumerate()
        .filter(|(field, (_, count))| {
            *count != 0 && !(skeleton.added_day_period && *field == DAY_PERIOD)
        })
        .map(|(_, (letter, count))| Item::Field(*letter, *count))
        .collect()
}

/// Puts the hours of a pattern on another cycle.
pub(crate) fn with_hours(pattern: Pattern, hour: char) -> Pattern {
    let mut result = Pattern::new();
    for item in pattern {
        match item {
            Item::Field('h' | 'H' | 'K' | 'k', count) => {
                // As browsers do for a pattern that has the two together.
                if matches!(result.last(), Some(Item::Field('d', _))) {
                    push_text(&mut result, " ");
                }
                result.push(Item::Field(hour, count));
            }
            item => result.push(item),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data;

    fn best(locale: &str, hour: char, skeleton: &str) -> Pattern {
        Generator::new(data::dates(locale, "gregory"), hour, ".").best(&parse(skeleton))
    }

    #[test]
    fn a_pattern_comes_apart() {
        assert_eq!(
            parse("d 'de' MMMM, h 'o''clock' ''yy"),
            [
                Item::Field('d', 1),
                Item::Text(" de ".into()),
                Item::Field('M', 4),
                Item::Text(", ".into()),
                Item::Field('h', 1),
                Item::Text(" o'clock '".into()),
                Item::Field('y', 2),
            ]
        );
    }

    #[test]
    fn a_listed_pattern_is_taken_as_it_is() {
        assert_eq!(best("de", 'H', "yMMMd"), parse("d. MMM y"));
        assert_eq!(best("en", 'h', "yMd"), parse("M/d/y"));
    }

    #[test]
    fn widths_are_as_asked_for() {
        assert_eq!(best("en", 'h', "yMMdd"), parse("MM/dd/y"));
        assert_eq!(best("en", 'h', "yMMMMd"), parse("MMMM d, y"));
        assert_eq!(best("de", 'H', "yMMdd"), parse("dd.MM.y"));
    }

    #[test]
    fn what_no_pattern_has_is_joined() {
        assert_eq!(
            best("en", 'h', "yMMMMdhm"),
            parse("MMMM d, y 'at' h:mm\u{202f}a")
        );
        assert_eq!(best("en", 'h', "hmsSSS"), parse("h:mm:ss.SSS\u{202f}a"));
    }

    #[test]
    fn hours_move_to_another_cycle() {
        assert_eq!(with_hours(parse("d'h'HH"), 'h'), parse("d'h'hh"));
        assert_eq!(with_hours(parse("dHH"), 'k'), parse("d kk"));
    }
}
