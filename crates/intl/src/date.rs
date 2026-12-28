//! Dates and times (ECMA-402, section 11).

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use icu_calendar::types::{LeapStatus, MonthInfo, RataDie, YearInfo};
use icu_calendar::{AnyCalendar, AnyCalendarKind, Date, Iso, Ref};
use icu_datetime::provider::names;
use icu_locale::Locale;
use icu_pattern::SinglePlaceholderPattern;
use icu_provider::prelude::*;

use crate::data::{self, Entries, SUPPLEMENT};
use crate::interval::{Difference, Intervals, Plan, Step};
use crate::locale;
use crate::number::{Words, data_locale, digits_of_system};
use crate::parts::{Part, Parts, Source};
use crate::pattern::{self, Generator, Item, Pattern};
use crate::zone::Zone;

const DAY_MS: i64 = 86_400_000;
/// The first of January 1970, counted from the first of January of the year 1.
const EPOCH_DAY: i64 = 719_163;

/// A field of a pattern: its letter, and how many of it.
type Field = (char, usize);

/// How to format dates and times, ready for use.
pub struct DateFormat {
    /// The locale that its patterns are from.
    base: &'static str,
    /// Whose names to use, with its numbering system.
    locale: Locale,
    data: DataLocale,
    calendar: AnyCalendar,
    /// It is the Japanese calendar in Japanese.
    is_japanese: bool,
    generator: Generator,
    pattern: Pattern,
    /// The numerals of its days and years, where they are not digits.
    numerals: Option<&'static str>,
    /// The letter of its hours, whether it has them or not.
    hour: char,
    digits: [char; 10],
    /// What stands before a year that is less than nothing.
    minus: &'static str,
    /// The first day of the week, Sunday as 0.
    first_day: usize,
    zone: Zone,
    /// What there is to say of parts of the day and of offsets.
    clock: Entries,
    names: RefCell<HashMap<Field, Option<Rc<Names>>>>,
    intervals: OnceCell<Intervals>,
}

enum Names {
    Years(DataPayload<names::YearNamesV1>),
    Months(DataPayload<names::MonthNamesV1>),
    Weekdays(DataPayload<names::WeekdayNamesV1>),
    DayPeriods(DataPayload<names::DayPeriodNamesV1>),
}

/// A time as the calendar and the clocks of a zone show it.
struct Moment {
    epoch_ms: i64,
    offset: i32,
    year: YearInfo,
    /// The year of our own calendar in which this one began.
    related_year: i32,
    month: MonthInfo,
    day: u8,
    /// Sunday is 0.
    weekday: usize,
    hour: u8,
    minute: u8,
    second: u8,
    milli: u16,
}

impl Moment {
    /// The largest field in which another one is different.
    fn difference(&self, other: &Self) -> Option<Difference> {
        let era = |moment: &Self| match moment.year {
            YearInfo::Era(year) => Some(year.era),
            _ => None,
        };
        let year = |moment: &Self| match moment.year {
            YearInfo::Era(year) => year.year,
            _ => moment.related_year,
        };
        let fields = [
            (era(self) != era(other), Difference::Era),
            (year(self) != year(other), Difference::Year),
            (self.month.ordinal != other.month.ordinal, Difference::Month),
            (self.day != other.day, Difference::Day),
            (self.hour / 12 != other.hour / 12, Difference::HalfDay),
            (self.hour != other.hour, Difference::Hour),
            (self.minute != other.minute, Difference::Minute),
            (self.second != other.second, Difference::Second),
            (self.milli != other.milli, Difference::Milli),
        ];
        let mut fields = fields.into_iter();
        fields.find_map(|(differs, field)| differs.then_some(field))
    }
}

/// A piece of the result.
struct Piece {
    /// `None` for what is between the fields.
    letter: Option<char>,
    kind: &'static str,
    text: String,
}

fn push_literal(pieces: &mut Vec<Piece>, text: &str) {
    match pieces.last_mut() {
        Some(last) if last.letter.is_none() => last.text.push_str(text),
        _ if text.is_empty() => {}
        _ => pieces.push(Piece {
            letter: None,
            kind: "literal",
            text: text.to_owned(),
        }),
    }
}

/// Says of every piece which end it is of. All that is written twice belongs
/// to the ends, with what is in between.
fn with_sources(pieces: Vec<Piece>) -> Parts {
    let mut spans: Option<[(usize, usize); 2]> = None;
    for (at, piece) in pieces.iter().enumerate() {
        let mut later = pieces.iter().skip(at + 1);
        let again = piece
            .letter
            .and_then(|_| later.position(|other| other.letter == piece.letter));
        if let Some(again) = again.map(|distance| at + 1 + distance) {
            let [first, second] = spans.get_or_insert([(at, at), (again, again)]);
            *first = (first.0.min(at), first.1.max(at));
            *second = (second.0.min(again), second.1.max(again));
        }
    }
    let source = |at: usize| {
        let [first, second] = spans?;
        [(first, Source::Start), (second, Source::End)]
            .into_iter()
            .find_map(|((from, to), source)| (from..=to).contains(&at).then_some(source))
    };
    let parts = pieces.iter().enumerate().map(|(at, piece)| Part {
        kind: piece.kind,
        text: with_plain_spaces(&piece.text),
        source: source(at).unwrap_or_default(),
    });
    Parts(parts.collect())
}

/// What a caller asks for, the words of an options key.
struct Request<'a> {
    hour_cycle: &'a str,
    /// In the order of [`FIELDS`].
    fields: [&'a str; 11],
    date_style: &'a str,
    time_style: &'a str,
}

/// The value of an option, and the letter of a pattern with how many of it.
type Written = (&'static str, char, usize);

/// The fields there are, and how each is written in a skeleton.
const FIELDS: [(&str, &[Written]); 11] = [
    (
        "weekday",
        &[("narrow", 'E', 5), ("long", 'E', 4), ("short", 'E', 3)],
    ),
    (
        "era",
        &[("narrow", 'G', 5), ("long", 'G', 4), ("short", 'G', 3)],
    ),
    ("year", &[("2-digit", 'y', 2), ("numeric", 'y', 1)]),
    (
        "month",
        &[
            ("narrow", 'M', 5),
            ("long", 'M', 4),
            ("short", 'M', 3),
            ("2-digit", 'M', 2),
            ("numeric", 'M', 1),
        ],
    ),
    ("day", &[("2-digit", 'd', 2), ("numeric", 'd', 1)]),
    (
        "dayPeriod",
        &[("narrow", 'B', 5), ("long", 'B', 4), ("short", 'B', 1)],
    ),
    ("hour", &[("2-digit", 'h', 2), ("numeric", 'h', 1)]),
    ("minute", &[("2-digit", 'm', 2), ("numeric", 'm', 1)]),
    ("second", &[("2-digit", 's', 2), ("numeric", 's', 1)]),
    (
        "fractionalSecondDigits",
        &[("1", 'S', 1), ("2", 'S', 2), ("3", 'S', 3)],
    ),
    (
        "timeZoneName",
        &[
            ("long", 'z', 4),
            ("short", 'z', 1),
            ("longOffset", 'O', 4),
            ("shortOffset", 'O', 1),
            ("longGeneric", 'v', 4),
            ("shortGeneric", 'v', 1),
        ],
    ),
];

impl DateFormat {
    /// The key is `locale|calendar|numberingSystem|timeZone|hourCycle|`, the
    /// fields in the order of [`FIELDS`], `|dateStyle|timeStyle`.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let mut words = Words::new(key);
        let name = words.next()?;
        let calendar = words.next()?;
        let system = words.next()?;
        let zone = Zone::new(words.next()?)?;
        let mut request = Request {
            hour_cycle: words.next()?,
            fields: [""; 11],
            date_style: "",
            time_style: "",
        };
        for field in &mut request.fields {
            *field = words.next()?;
        }
        request.date_style = words.next()?;
        request.time_style = words.next()?;

        let base = SUPPLEMENT.data_locale(name);
        let symbols = data::numbers(base, system);
        let symbol = |name, usual| symbols.get(name).copied().unwrap_or(usual);
        let preferred = locale::hour_cycles(name).first().copied();
        let generator = Generator::new(
            data::dates(base, calendar),
            hour_letter(preferred.unwrap_or("h23"))?,
            symbol("decimal", "."),
        );
        let hour = hour_letter(request.hour_cycle).unwrap_or('H');
        let (pattern, mut numerals) = request.pattern(&generator, hour)?;
        let is_japanese = calendar == "japanese" && name.split('-').next() == Some("ja");
        if is_japanese && numerals.is_none() && has_text(&pattern, "年") {
            // Its first year has a name.
            numerals = Some("y=jpanyear");
        }
        Some(Self {
            base,
            locale: Locale::try_from_str(&format!("{base}-u-nu-{system}")).ok()?,
            data: data_locale(base),
            calendar: AnyCalendar::new(kind_of(calendar)?),
            is_japanese,
            generator,
            pattern,
            numerals,
            hour,
            digits: digits_of_system(system)?,
            minus: symbol("minus", "-"),
            first_day: usize::from(locale::week(name).0 % 7),
            zone,
            clock: data::clock(base),
            names: RefCell::default(),
            intervals: OnceCell::new(),
        })
    }

    /// Writes a time. `offset` is that of the zone in seconds, if the zone is
    /// the one of the system.
    #[must_use]
    pub fn format(&self, epoch_ms: i64, offset: i32) -> Parts {
        let mut pieces = Vec::new();
        let moment = self.moment(epoch_ms, offset);
        self.write(&self.pattern, self.numerals, &moment, &mut pieces);
        let mut parts = Parts::default();
        for piece in pieces {
            parts.push(piece.kind, &with_plain_spaces(&piece.text));
        }
        parts
    }

    /// Writes the time between two times, each with the offset of its zone as
    /// [`DateFormat::format`] has it.
    #[must_use]
    pub fn format_range(&self, from: (i64, i32), to: (i64, i32)) -> Parts {
        let intervals = self
            .intervals
            .get_or_init(|| Intervals::new(&self.generator, &self.pattern, self.hour, self.base));
        let ends = [self.moment(from.0, from.1), self.moment(to.0, to.1)];
        let Plan::Range(steps) = intervals.plan(ends[0].difference(&ends[1])) else {
            return self.format(from.0, from.1);
        };
        let mut pieces: Vec<Piece> = Vec::new();
        for step in steps {
            match step {
                Step::Text(text) => push_literal(&mut pieces, &text),
                Step::End(pattern, is_later) => {
                    let moment = &ends[usize::from(is_later)];
                    self.write(&pattern, self.numerals_of(&pattern), moment, &mut pieces);
                }
            }
        }
        with_sources(pieces)
    }

    /// The fields that the result has, and how each is written.
    #[must_use]
    pub fn fields(&self) -> Vec<(&'static str, &'static str)> {
        let mut fields = Vec::new();
        for (name, widths) in FIELDS {
            let written = self.pattern.iter().find_map(|item| {
                let Item::Field(letter, count) = *item else {
                    return None;
                };
                let (letter, count) = match letter {
                    'c' | 'e' => ('E', count.max(3)),
                    'E' | 'G' if count < 3 => (letter, 3),
                    'L' => ('M', count),
                    'r' | 'U' | 'u' => ('y', 1),
                    'B' if count < 4 => ('B', 1),
                    'H' | 'k' | 'K' => ('h', count),
                    _ => (letter, count),
                };
                widths
                    .iter()
                    .find(|(_, other, width)| (letter, count) == (*other, *width))
                    .map(|(word, ..)| *word)
            });
            fields.extend(written.map(|word| (name, word)));
        }
        fields
    }

    /// Whether it has hours, which is when their cycle matters.
    #[must_use]
    pub fn has_hours(&self) -> bool {
        self.pattern
            .iter()
            .any(|item| matches!(item, Item::Field('h' | 'H' | 'k' | 'K', _)))
    }

    fn moment(&self, epoch_ms: i64, given_offset: i32) -> Moment {
        let offset = self.zone.offset_at(epoch_ms, given_offset);
        let local = epoch_ms + i64::from(offset) * 1000;
        let days = local.div_euclid(DAY_MS);
        let in_day = local.rem_euclid(DAY_MS);
        let date = Date::from_rata_die(RataDie::new(days + EPOCH_DAY), Ref(&self.calendar));
        let year = date.year();
        // All below their bounds, which are small.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Moment {
            epoch_ms,
            offset,
            year,
            related_year: year.cyclic().map_or_else(
                || date.to_calendar(Iso).year().extended_year(),
                |year| year.related_iso,
            ),
            month: date.month(),
            day: date.day_of_month().0,
            // The first of January 1970 was a Thursday.
            weekday: (days + 4).rem_euclid(7) as usize,
            hour: (in_day / 3_600_000) as u8,
            minute: (in_day / 60_000 % 60) as u8,
            second: (in_day / 1000 % 60) as u8,
            milli: (in_day % 1000) as u16,
        }
    }

    /// Writes a pattern, with the letter of every field beside it.
    fn write(
        &self,
        pattern: &Pattern,
        numerals: Option<&str>,
        moment: &Moment,
        pieces: &mut Vec<Piece>,
    ) {
        for item in pattern {
            match item {
                Item::Text(text) => push_literal(pieces, text),
                Item::Field(letter, count) => {
                    let (kind, text) = self.field(pattern, numerals, *letter, *count, moment);
                    if !text.is_empty() {
                        pieces.push(Piece {
                            letter: Some(*letter),
                            kind,
                            text,
                        });
                    }
                }
            }
        }
    }

    fn field(
        &self,
        pattern: &Pattern,
        numerals: Option<&str>,
        letter: char,
        count: usize,
        moment: &Moment,
    ) -> (&'static str, String) {
        let number = |value: i64| self.numeral(numerals, letter, value, count);
        let plain = |value: i64| self.digits(value, count);
        match letter {
            'G' => ("era", self.era(count, moment)),
            'y' | 'Y' => {
                let year = i64::from(match moment.year {
                    YearInfo::Era(year) => year.year,
                    YearInfo::Cyclic(year) => i32::from(year.year),
                    _ => moment.year.extended_year(),
                });
                ("year", number(year))
            }
            'u' => ("year", number(moment.year.extended_year().into())),
            // Two digits of it would be taken for the year of the calendar.
            'r' => ("relatedYear", self.digits(moment.related_year.into(), 1)),
            'U' => ("yearName", self.cyclic_year(count, moment)),
            'M' | 'L' => ("month", self.month(numerals, letter, count, moment)),
            'd' => ("day", number(moment.day.into())),
            'c' | 'e' if count < 3 => {
                let day = (moment.weekday + 7 - self.first_day) % 7 + 1;
                ("weekday", plain(i64::try_from(day).unwrap_or(1)))
            }
            'E' | 'c' | 'e' => ("weekday", self.weekday(letter, count, moment)),
            'a' | 'B' => ("dayPeriod", self.day_period(pattern, letter, count, moment)),
            'H' => ("hour", plain(moment.hour.into())),
            'k' => ("hour", plain((i64::from(moment.hour) + 23) % 24 + 1)),
            'K' => ("hour", plain((moment.hour % 12).into())),
            'h' => ("hour", plain((i64::from(moment.hour) + 11) % 12 + 1)),
            'm' => ("minute", plain(moment.minute.into())),
            's' => ("second", plain(moment.second.into())),
            'S' => {
                let digits = format!("{:03}", moment.milli);
                let text = digits.chars().chain(std::iter::repeat('0')).take(count);
                ("fractionalSecond", self.with_own_digits(text))
            }
            'z' | 'O' | 'v' => ("timeZoneName", self.zone_name(letter, count, moment)),
            _ => ("literal", String::new()),
        }
    }

    fn with_own_digits(&self, text: impl Iterator<Item = char>) -> String {
        text.map(|c| {
            c.to_digit(10)
                .map_or(c, |digit| self.digits[digit as usize])
        })
        .collect()
    }

    /// A number with so many digits at least. With two, no more than these.
    fn digits(&self, value: i64, count: usize) -> String {
        let value = if count == 2 { value % 100 } else { value };
        let text = format!("{:0count$}", value.unsigned_abs());
        let digits = self.with_own_digits(text.chars());
        if value < 0 {
            return format!("{}{digits}", self.minus);
        }
        digits
    }

    fn numeral(&self, numerals: Option<&str>, letter: char, value: i64, count: usize) -> String {
        let system = numerals.and_then(|numerals| match numerals.split_once('=') {
            Some((only, system)) => (only.chars().eq([letter])).then_some(system),
            None => Some(numerals),
        });
        let own = match system {
            Some("hebr") => hebrew_numeral(if letter == 'y' && (5001..6000).contains(&value) {
                value - 5000
            } else {
                value
            }),
            Some("jpanyear") if value == 1 => Some("元".into()),
            Some("hanidays") => chinese_day(value),
            Some("hanidec") => digits_of_system("hanidec").map(|digits| {
                let text = value.to_string();
                text.chars()
                    .map(|c| c.to_digit(10).map_or(c, |digit| digits[digit as usize]))
                    .collect()
            }),
            _ => None,
        };
        own.unwrap_or_else(|| self.digits(value, count))
    }

    fn era(&self, count: usize, moment: &Moment) -> String {
        let YearInfo::Era(year) = moment.year else {
            return String::new();
        };
        let names = self.names('G', count);
        let name = match names.as_deref() {
            Some(Names::Years(payload)) => match payload.get() {
                names::YearNames::FixedEras(names) => year
                    .era_index
                    .and_then(|index| names.get(index.into()))
                    .map(str::to_owned),
                _ => None,
            },
            _ => None,
        };
        name.unwrap_or_else(|| year.era.to_string())
    }

    fn cyclic_year(&self, count: usize, moment: &Moment) -> String {
        let YearInfo::Cyclic(year) = moment.year else {
            return self.digits(moment.year.extended_year().into(), 1);
        };
        let names = self.names('U', count);
        let name = match names.as_deref() {
            Some(Names::Years(payload)) => match payload.get() {
                names::YearNames::Cyclic(names) => names
                    .get(usize::from(year.year).wrapping_sub(1))
                    .map(str::to_owned),
                _ => None,
            },
            _ => None,
        };
        name.unwrap_or_else(|| self.digits(year.year.into(), 1))
    }

    fn month(&self, numerals: Option<&str>, letter: char, count: usize, moment: &Moment) -> String {
        let month = moment.month;
        // The one between the fifth and the sixth of the Hebrew calendar has a
        // number of its own, and those after it have the next ones.
        let number = match self.calendar.kind() {
            // Narrowly they are numbered as if every year had that month.
            AnyCalendarKind::Hebrew if count == 5 => {
                let is_after = month.number() > 5 || month.leap_status() == LeapStatus::Leap;
                month.number() + u8::from(is_after)
            }
            AnyCalendarKind::Hebrew => month.ordinal,
            _ => month.number(),
        };
        let digits = if count > 2 { 1 } else { count };
        let number = || self.numeral(numerals, letter, number.into(), digits);
        let names = self.names(letter, count);
        let Some(Names::Months(payload)) = names.as_deref() else {
            return number();
        };
        let at = usize::from(month.number()).wrapping_sub(1);
        let is_name = |name: &&str| {
            // Narrowly there may be only numbers, and not the ones above.
            self.calendar.kind() != AnyCalendarKind::Hebrew || name.parse::<u8>().is_err()
        };
        let name = match payload.get() {
            names::MonthNames::Linear(names) => names.get(at).filter(is_name).map(str::to_owned),
            names::MonthNames::LeapNumeric(leap) if month.leap_status() == LeapStatus::Leap => {
                Some(leap.interpolate_to_string([number()]))
            }
            names::MonthNames::LeapPattern(names) => {
                let name = names.get(at).filter(|_| at + 2 < names.len());
                name.filter(is_name).map(|name| {
                    let from_end = match month.leap_status() {
                        LeapStatus::Leap => 2,
                        LeapStatus::Base => 1,
                        _ => return name.to_owned(),
                    };
                    names
                        .get(names.len() - from_end)
                        .and_then(|text| SinglePlaceholderPattern::from_ref_store(text).ok())
                        .map_or_else(
                            || name.to_owned(),
                            |pattern| pattern.interpolate_to_string([name]),
                        )
                })
            }
            _ => None,
        };
        name.unwrap_or_else(number)
    }

    fn weekday(&self, letter: char, count: usize, moment: &Moment) -> String {
        match self.names(letter, count).as_deref() {
            Some(Names::Weekdays(payload)) => payload
                .get()
                .names
                .get(moment.weekday)
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        }
    }

    /// The half of the day for `a`, and a part of it for `B`, if the language
    /// has such parts.
    fn day_period(&self, pattern: &Pattern, letter: char, count: usize, moment: &Moment) -> String {
        if letter == 'B'
            && let Some(part) = self.day_part(pattern, count, moment)
        {
            return part.to_owned();
        }
        match self.names('a', count).as_deref() {
            Some(Names::DayPeriods(payload)) => payload
                .get()
                .names
                .get(usize::from(moment.hour >= 12))
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        }
    }

    fn day_part(&self, pattern: &Pattern, count: usize, moment: &Moment) -> Option<&'static str> {
        let width = match count {
            4 => "5",
            5 => "4",
            _ => "3",
        };
        let has = |letter| {
            let mut items = pattern.iter();
            items.any(|item| matches!(item, Item::Field(other, _) if *other == letter))
        };
        // As far as the text tells, it is on the hour.
        let is_sharp = (moment.minute == 0 || !has('m')) && (moment.second == 0 || !has('s'));
        let noon = self.clock.get(format!("n{width}").as_str());
        if moment.hour == 12 && is_sharp && noon.is_some() {
            return noon.copied();
        }
        self.clock
            .get(width)?
            .split('|')
            .filter_map(|part| part.split_once(':'))
            .take_while(|(from, _)| from.parse().is_ok_and(|from: u8| from <= moment.hour))
            .last()
            .map(|(_, name)| name)
            .filter(|name| !name.is_empty())
    }

    fn zone_name(&self, letter: char, count: usize, moment: &Moment) -> String {
        let is_long = count == 4;
        let name = match letter {
            'O' => None,
            _ => self.zone.called(
                letter,
                is_long,
                &self.locale,
                moment.epoch_ms,
                moment.offset,
            ),
        };
        name.unwrap_or_else(|| self.offset(is_long, moment.offset))
    }

    /// An offset as one from the time of Greenwich, `GMT+1` or `GMT+01:00`.
    fn offset(&self, is_long: bool, offset: i32) -> String {
        let of = |key, usual| self.clock.get(key).copied().unwrap_or(usual);
        let (plus, minus) = of("hours", "")
            .split_once(';')
            .unwrap_or(("+HH:mm", "-HH:mm"));
        let seconds = offset.unsigned_abs();
        let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
        let hour_width = if is_long { 2 } else { 1 };
        let mut text = String::new();
        let mut before = String::new();
        for item in pattern::parse(if offset < 0 { minus } else { plus }) {
            match item {
                Item::Text(separator) => before = separator,
                Item::Field('m', _) => {
                    if is_long || minutes + seconds != 0 {
                        text.push_str(&format!("{before}{minutes:02}"));
                    }
                    if seconds != 0 {
                        text.push_str(&format!("{before}{seconds:02}"));
                    }
                    before.clear();
                }
                Item::Field(..) => {
                    text.push_str(&format!("{before}{hours:0hour_width$}"));
                    before.clear();
                }
            }
        }
        text.push_str(&before);
        of("gmt", "GMT{0}").replace("{0}", &self.with_own_digits(text.chars()))
    }

    /// The names that a field of a pattern takes its text from.
    fn names(&self, letter: char, count: usize) -> Option<Rc<Names>> {
        self.names
            .borrow_mut()
            .entry((letter, count))
            .or_insert_with(|| self.load_names(letter, count).map(Rc::new))
            .clone()
    }

    fn load_names(&self, letter: char, count: usize) -> Option<Names> {
        let width = match count {
            4 => "5",
            5 => "4",
            6 => "6",
            1 | 2 if matches!(letter, 'M' | 'L') => "1",
            _ => "3",
        };
        let standalone = match width {
            "5" => "5s",
            "4" => "4s",
            "6" => "6s",
            "1" => "1",
            _ => "3s",
        };
        let kind = self.calendar.kind();
        match letter {
            'G' | 'U' => self.years(kind, width).map(Names::Years),
            'M' => self.months(kind, width).map(Names::Months),
            'L' => self
                .months(kind, standalone)
                .or_else(|| self.months(kind, width))
                .map(Names::Months),
            'E' | 'e' => self.load(width).map(Names::Weekdays),
            'c' => self
                .load(standalone)
                .or_else(|| self.load(width))
                .map(Names::Weekdays),
            _ => self.load(width).map(Names::DayPeriods),
        }
    }

    fn load<M>(&self, attributes: &str) -> Option<DataPayload<M>>
    where
        M: DataMarker,
        icu_datetime::provider::Baked: DataProvider<M>,
    {
        let response = icu_datetime::provider::Baked.load(DataRequest {
            id: DataIdentifierBorrowed::for_marker_attributes_and_locale(
                DataMarkerAttributes::try_from_str(attributes).ok()?,
                &self.data,
            ),
            ..Default::default()
        });
        Some(response.ok()?.payload)
    }

    fn years(
        &self,
        kind: AnyCalendarKind,
        attributes: &str,
    ) -> Option<DataPayload<names::YearNamesV1>> {
        macro_rules! load {
            ($marker:ident) => {
                self.load::<names::$marker>(attributes)?.cast()
            };
        }
        Some(match kind {
            AnyCalendarKind::Buddhist => load!(DatetimeNamesYearBuddhistV1),
            AnyCalendarKind::Chinese => load!(DatetimeNamesYearChineseV1),
            AnyCalendarKind::Coptic => load!(DatetimeNamesYearCopticV1),
            AnyCalendarKind::Dangi => load!(DatetimeNamesYearDangiV1),
            AnyCalendarKind::Ethiopian | AnyCalendarKind::EthiopianAmeteAlem => {
                load!(DatetimeNamesYearEthiopianV1)
            }
            AnyCalendarKind::Hebrew => load!(DatetimeNamesYearHebrewV1),
            AnyCalendarKind::Indian => load!(DatetimeNamesYearIndianV1),
            AnyCalendarKind::Japanese => load!(DatetimeNamesYearJapaneseV1),
            AnyCalendarKind::Persian => load!(DatetimeNamesYearPersianV1),
            AnyCalendarKind::Roc => load!(DatetimeNamesYearRocV1),
            AnyCalendarKind::Gregorian => load!(DatetimeNamesYearGregorianV1),
            _ => load!(DatetimeNamesYearHijriV1),
        })
    }

    fn months(
        &self,
        kind: AnyCalendarKind,
        attributes: &str,
    ) -> Option<DataPayload<names::MonthNamesV1>> {
        macro_rules! load {
            ($marker:ident) => {
                self.load::<names::$marker>(attributes)?.cast()
            };
        }
        Some(match kind {
            AnyCalendarKind::Buddhist => load!(DatetimeNamesMonthBuddhistV1),
            AnyCalendarKind::Chinese => load!(DatetimeNamesMonthChineseV1),
            AnyCalendarKind::Coptic => load!(DatetimeNamesMonthCopticV1),
            AnyCalendarKind::Dangi => load!(DatetimeNamesMonthDangiV1),
            AnyCalendarKind::Ethiopian | AnyCalendarKind::EthiopianAmeteAlem => {
                load!(DatetimeNamesMonthEthiopianV1)
            }
            AnyCalendarKind::Hebrew => load!(DatetimeNamesMonthHebrewV1),
            AnyCalendarKind::Indian => load!(DatetimeNamesMonthIndianV1),
            AnyCalendarKind::Japanese => load!(DatetimeNamesMonthJapaneseV1),
            AnyCalendarKind::Persian => load!(DatetimeNamesMonthPersianV1),
            AnyCalendarKind::Roc => load!(DatetimeNamesMonthRocV1),
            AnyCalendarKind::Gregorian => load!(DatetimeNamesMonthGregorianV1),
            _ => load!(DatetimeNamesMonthHijriV1),
        })
    }

    /// The numerals that a pattern made for this format has.
    fn numerals_of(&self, pattern: &Pattern) -> Option<&'static str> {
        (self.is_japanese && has_text(pattern, "年")).then_some("y=jpanyear")
    }
}

impl Request<'_> {
    /// The pattern for what was asked for, and the numerals that go with it.
    fn pattern(
        &self,
        generator: &Generator,
        hour: char,
    ) -> Option<(Pattern, Option<&'static str>)> {
        if self.date_style.is_empty() && self.time_style.is_empty() {
            let mut skeleton = Pattern::new();
            for ((_, widths), word) in FIELDS.iter().zip(self.fields) {
                if word.is_empty() {
                    continue;
                }
                let (_, letter, count) = widths.iter().find(|(name, ..)| *name == word)?;
                let letter = if *letter == 'h' { hour } else { *letter };
                skeleton.push(Item::Field(letter, *count));
            }
            let pattern = generator.best(&skeleton);
            return Some((pattern::with_hours(pattern, hour), None));
        }
        let style = |kind: char, word: &str| -> Option<Pattern> {
            let letter = match word {
                "full" => 'f',
                "long" => 'l',
                "medium" => 'm',
                "short" => 's',
                _ => return None,
            };
            Some(generator.style(&format!("{kind}{letter}")))
        };
        let numerals = |kind: char, word: &str| {
            let letter = word.chars().next()?;
            let text = generator.entry(&format!("{kind}{letter}"))?;
            text.split_once('\u{1}').map(|(numerals, _)| numerals)
        };
        if self.time_style.is_empty() {
            let numerals = numerals('D', self.date_style);
            return Some((style('D', self.date_style)?, numerals));
        }
        let time = style('T', self.time_style)?;
        let (pattern, numerals) = if self.date_style.is_empty() {
            (time, None)
        } else {
            let date = style('D', self.date_style)?;
            let letter = self.date_style.chars().next()?;
            let joiner = generator
                .entry(&format!("A{letter}"))
                .or_else(|| generator.entry(&format!("G{letter}")))
                .unwrap_or("{1} {0}");
            (
                pattern::fill(joiner, &[&time, &date]),
                numerals('D', self.date_style),
            )
        };
        let own = pattern.iter().find_map(|item| match item {
            Item::Field(letter @ ('h' | 'H' | 'k' | 'K'), _) => Some(*letter),
            _ => None,
        });
        if own.is_none_or(|own| own == hour) {
            return Some((pattern, numerals));
        }
        // Another cycle may have another order, and does with the half of the
        // day or without it.
        let skeleton: Pattern = pattern::skeleton_of(&pattern)
            .into_iter()
            .filter(|item| !matches!(item, Item::Field('a' | 'B', _)))
            .collect();
        let skeleton = pattern::with_hours(skeleton, hour);
        let pattern = generator.best(&skeleton);
        Some((pattern::with_hours(pattern, hour), None))
    }
}

fn has_text(pattern: &Pattern, text: &str) -> bool {
    pattern
        .iter()
        .any(|item| matches!(item, Item::Text(other) if other.contains(text)))
}

/// Pages compare what they get with texts typed on a keyboard, so browsers do
/// without the narrow space that CLDR has before `PM`.
fn with_plain_spaces(text: &str) -> String {
    text.replace('\u{202f}', " ")
}

pub(crate) fn hour_letter(cycle: &str) -> Option<char> {
    Some(match cycle {
        "h11" => 'K',
        "h12" => 'h',
        "h23" => 'H',
        "h24" => 'k',
        _ => return None,
    })
}

fn kind_of(calendar: &str) -> Option<AnyCalendarKind> {
    Some(match calendar {
        "buddhist" => AnyCalendarKind::Buddhist,
        "chinese" => AnyCalendarKind::Chinese,
        "coptic" => AnyCalendarKind::Coptic,
        "dangi" => AnyCalendarKind::Dangi,
        "ethioaa" => AnyCalendarKind::EthiopianAmeteAlem,
        "ethiopic" => AnyCalendarKind::Ethiopian,
        "gregory" | "iso8601" => AnyCalendarKind::Gregorian,
        "hebrew" => AnyCalendarKind::Hebrew,
        "indian" => AnyCalendarKind::Indian,
        "islamic-civil" => AnyCalendarKind::HijriTabularTypeIIFriday,
        "islamic-tbla" => AnyCalendarKind::HijriTabularTypeIIThursday,
        "islamic-umalqura" => AnyCalendarKind::HijriUmmAlQura,
        "japanese" => AnyCalendarKind::Japanese,
        "persian" => AnyCalendarKind::Persian,
        "roc" => AnyCalendarKind::Roc,
        _ => return None,
    })
}

/// A number up to 9999 in letters, as Hebrew has it for days and years.
fn hebrew_numeral(value: i64) -> Option<String> {
    const HUNDREDS: [&str; 10] = ["", "ק", "ר", "ש", "ת", "תק", "תר", "תש", "תת", "תתק"];
    const TENS: [&str; 10] = ["", "י", "כ", "ל", "מ", "נ", "ס", "ע", "פ", "צ"];
    const ONES: [&str; 10] = ["", "א", "ב", "ג", "ד", "ה", "ו", "ז", "ח", "ט"];
    let value = usize::try_from(value)
        .ok()
        .filter(|value| *value < 10_000)?;
    let mut text = String::new();
    if value >= 1000 {
        text.push_str(ONES[value / 1000]);
        text.push('׳');
    }
    let mut letters = String::from(HUNDREDS[value / 100 % 10]);
    match value % 100 {
        // The letters for ten and five, or ten and six, would be a name of God.
        15 => letters.push_str("טו"),
        16 => letters.push_str("טז"),
        rest => {
            letters.push_str(TENS[rest / 10]);
            letters.push_str(ONES[rest % 10]);
        }
    }
    match letters.char_indices().next_back() {
        None => {}
        Some((0, _)) => {
            text.push_str(&letters);
            if value < 1000 {
                text.push('׳');
            }
        }
        Some((last, _)) => {
            text.push_str(&letters[..last]);
            text.push('״');
            text.push_str(&letters[last..]);
        }
    }
    Some(text)
}

/// A day of a Chinese month in its traditional way.
fn chinese_day(day: i64) -> Option<String> {
    const DIGITS: [&str; 10] = ["", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    let day = usize::try_from(day).ok()?;
    let ones = DIGITS[day % 10];
    Some(match day {
        10 => "初十".to_owned(),
        20 => "二十".to_owned(),
        30 => "三十".to_owned(),
        1..10 => format!("初{ones}"),
        11..20 => format!("十{ones}"),
        21..30 => format!("廿{ones}"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2024-03-10T15:05:07.089Z.
    const TIME: i64 = 1_710_083_107_089;

    fn format(key: &str, epoch_ms: i64) -> String {
        DateFormat::new(key)
            .unwrap()
            .format(epoch_ms, 0)
            .to_string()
    }

    #[test]
    fn fields_are_written_as_asked_for() {
        let date = |locale: &str| {
            format(
                &format!("{locale}|gregory|latn|UTC|h23|||numeric|numeric|numeric||||||||"),
                TIME,
            )
        };
        assert_eq!(date("en-US"), "3/10/2024");
        assert_eq!(date("de"), "10.3.2024");
        assert_eq!(date("en-GB"), "10/03/2024");
        assert_eq!(date("ja"), "2024/3/10");
        let full = "gregory|latn|America/New_York|h12|long||numeric|long|numeric||numeric|2-digit|||short||";
        assert_eq!(
            format(&format!("en-US|{full}"), TIME),
            "Sunday, March 10, 2024 at 11:05 AM EDT"
        );
    }

    #[test]
    fn styles_have_the_patterns_of_the_locale() {
        let style = |locale: &str, calendar: &str, hours: &str, date: &str, time: &str| {
            format(
                &format!("{locale}|{calendar}|latn|UTC|{hours}||||||||||||{date}|{time}"),
                TIME,
            )
        };
        assert_eq!(
            style("en-US", "gregory", "h12", "medium", "medium"),
            "Mar 10, 2024, 3:05:07 PM"
        );
        assert_eq!(style("en-US", "gregory", "h23", "", "short"), "15:05");
        assert_eq!(style("de", "gregory", "h12", "", "short"), "03:05 PM");
        assert_eq!(
            style("zh", "chinese", "h23", "long", ""),
            "2024甲辰年二月初一"
        );
        assert_eq!(style("he", "hebrew", "h23", "long", ""), "ל׳ באדר א׳ תשפ״ד");
        assert_eq!(style("th", "buddhist", "h23", "long", ""), "10 มีนาคม 2567");
    }

    #[test]
    fn letters_are_numerals_too() {
        let hebrew = |value| hebrew_numeral(value).unwrap();
        assert_eq!(hebrew(15), "ט״ו");
        assert_eq!(hebrew(20), "כ׳");
        assert_eq!(hebrew(784), "תשפ״ד");
        assert_eq!(hebrew(4761), "ד׳תשס״א");
        assert_eq!(chinese_day(29).as_deref(), Some("廿九"));
    }

    #[test]
    fn far_away_times_are_dates_too() {
        let date = |epoch_ms| {
            format(
                "en-US|gregory|latn|UTC|h12||short|numeric|numeric|numeric||||||||",
                epoch_ms,
            )
        };
        assert_eq!(date(8_640_000_000_000_000), "9/13/275760 AD");
        assert_eq!(date(-8_640_000_000_000_000), "4/20/271822 BC");
        // Without an era a year may be less than nothing, which is written as
        // any number of the locale is.
        let buddhist = |locale: &str, digits: &str| {
            let key = format!("{locale}|buddhist|{digits}|UTC|h12|||numeric||||||||||");
            format(&key, -8_640_000_000_000_000)
        };
        assert!(buddhist("en-US", "latn").contains("-271278"));
        assert!(buddhist("sv", "latn").contains("\u{2212}271278"));
        assert!(buddhist("fa", "arabext").contains("\u{200e}\u{2212}۲۷۱۲۷۸"));
    }

    #[test]
    fn ranges_say_once_what_is_the_same() {
        const HOUR: i64 = 3_600_000;
        let range = |key: &str, hours: i64| {
            let ends = ((TIME, 0), (TIME + hours * HOUR, 0));
            let parts = DateFormat::new(key).unwrap().format_range(ends.0, ends.1);
            parts.to_string()
        };
        let day = "gregory|latn|UTC|h12|||numeric|short|numeric||||||||";
        assert_eq!(range(&format!("en-US|{day}"), 1), "Mar 10, 2024");
        assert_eq!(
            range(&format!("en-US|{day}"), 48),
            "Mar 10\u{2009}–\u{2009}12, 2024"
        );
        assert_eq!(
            range(&format!("en-US|{day}"), 24 * 300),
            "Mar 10, 2024\u{2009}–\u{2009}Jan 4, 2025"
        );
        assert_eq!(range(&format!("de|{day}"), 48), "10.–12. März 2024");
        let time = "en-US|gregory|latn|UTC|h12|||||||numeric|numeric|||||";
        assert_eq!(range(time, 1), "3:05\u{2009}–\u{2009}4:05 PM");
        // The ends stay in the order that they were given in.
        assert_eq!(range(time, -6), "3:05 PM\u{2009}–\u{2009}9:05 AM");
    }

    #[test]
    fn zones_are_named_or_counted() {
        let zone = |locale: &str, zone: &str, name: &str| {
            format(
                &format!("{locale}|gregory|latn|{zone}|h23|||||||numeric||||{name}||"),
                TIME,
            )
        };
        assert_eq!(zone("en-US", "America/New_York", "short"), "11 EDT");
        assert_eq!(
            zone("en-US", "America/New_York", "long"),
            "11 Eastern Daylight Time"
        );
        assert_eq!(zone("en-US", "Asia/Kolkata", "shortOffset"), "20 GMT+5:30");
        assert_eq!(zone("fr", "Asia/Kolkata", "longOffset"), "20 UTC+05:30");
        assert_eq!(zone("en-US", "+03:15", "short"), "18 GMT+3:15");
    }
}
