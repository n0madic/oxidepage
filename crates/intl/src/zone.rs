//! Time zones: their names, their offsets and what they are called.

use std::cell::RefCell;
use std::sync::LazyLock;

use icu_datetime::fieldsets::enums::ZoneFieldSet;
use icu_datetime::pattern::{DateTimePattern, FixedCalendarDateTimeNames};
use icu_locale::Locale;
use icu_time::zone::{IanaParser, UtcOffset, ZoneNameTimestamp};
use jiff::Timestamp;
use jiff::tz::{TimeZone, TimeZoneDatabase};
use writeable::TryWriteable;

/// Our own copy, so that a time is the same on every machine.
static ZONES: LazyLock<TimeZoneDatabase> = LazyLock::new(TimeZoneDatabase::bundled);

/// The calendar repeats itself after 400 years, and with it the rules of the
/// zones.
const CYCLE_MS: i64 = 146_097 * 86_400_000;

/// The name of a time zone as it is written properly, or `None` if there is no
/// such zone. An offset like `+01:00` is one too.
#[must_use]
pub fn canonical_name(name: &str) -> Option<String> {
    if let Some(minutes) = parse_offset(name) {
        let sign = if minutes < 0 { '-' } else { '+' };
        let minutes = minutes.abs();
        return Some(format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
    }
    if !name.is_ascii() {
        return None;
    }
    let zone = ZONES.get(name).ok()?;
    // The database has `Factory` for machines that were never told their zone.
    zone.iana_name()
        .filter(|name| *name != "Factory")
        .map(str::to_owned)
}

/// Whether a zone is that of the world, whichever of its names it goes by.
fn is_universal(name: &str) -> bool {
    matches!(
        name.strip_prefix("Etc/").unwrap_or(name),
        "UTC" | "GMT" | "UCT" | "Zulu" | "Universal" | "Greenwich" | "GMT0" | "GMT+0" | "GMT-0"
    )
}

/// `±hh`, `±hhmm` or `±hh:mm`, in minutes.
fn parse_offset(text: &str) -> Option<i32> {
    let (sign, rest) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    let two = |text: &str, below: i32| -> Option<i32> {
        (text.len() == 2 && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())?
            .filter(|number| *number < below)
    };
    let (hours, minutes) = match rest.len() {
        2 => (rest, "00"),
        4 => rest.split_at_checked(2)?,
        5 => rest.split_once(':')?,
        _ => return None,
    };
    Some(sign * (two(hours, 24)? * 60 + two(minutes, 60)?))
}

/// The zone that this machine is in.
#[must_use]
pub fn system_name() -> String {
    TimeZone::try_system()
        .ok()
        .and_then(|zone| canonical_name(zone.iana_name()?))
        .filter(|name| !is_universal(name))
        .unwrap_or_else(|| "UTC".into())
}

/// The zone of a format.
pub(crate) struct Zone {
    name: String,
    offsets: Offsets,
    /// To what it is called, made when that is first asked for.
    names: RefCell<Option<Names>>,
}

type Names = FixedCalendarDateTimeNames<(), ZoneFieldSet>;

enum Offsets {
    /// Whoever asks says it with each time.
    Given,
    /// So many seconds, always.
    Fixed(i32),
    Changing(TimeZone),
}

impl Zone {
    /// `name` is a canonical one. An `@` in front says that the caller knows
    /// the offsets, as it does for the zone of the system.
    pub(crate) fn new(name: &str) -> Option<Self> {
        let (name, offsets) = if let Some(name) = name.strip_prefix('@') {
            (name, Offsets::Given)
        } else if is_universal(name) {
            (name, Offsets::Fixed(0))
        } else if let Some(minutes) = parse_offset(name) {
            (name, Offsets::Fixed(minutes * 60))
        } else {
            (name, Offsets::Changing(ZONES.get(name).ok()?))
        };
        Some(Self {
            name: name.to_owned(),
            offsets,
            names: RefCell::default(),
        })
    }

    /// How many seconds it is ahead of UTC at a time.
    pub(crate) fn offset_at(&self, epoch_ms: i64, given: i32) -> i32 {
        let zone = match &self.offsets {
            Offsets::Given => return given,
            Offsets::Fixed(seconds) => return *seconds,
            Offsets::Changing(zone) => zone,
        };
        let limits = Timestamp::MIN.as_millisecond()..=Timestamp::MAX.as_millisecond();
        let mut at = epoch_ms;
        if at > *limits.end() {
            at -= ((at - limits.end()) / CYCLE_MS + 1) * CYCLE_MS;
        }
        // Before them, no zone had changed its offset yet.
        let at = Timestamp::from_millisecond(at.max(*limits.start())).unwrap_or(Timestamp::MIN);
        zone.to_offset(at).seconds()
    }

    /// What it is called then, with `z` for the time that is in use and `v`
    /// for that of the zone in general, or `None` where all there is to say is
    /// its offset.
    pub(crate) fn called(
        &self,
        letter: char,
        is_long: bool,
        locale: &Locale,
        epoch_ms: i64,
        offset: i32,
    ) -> Option<String> {
        let id = match self.name.as_str() {
            // Which has no time in general.
            name if is_universal(name) && letter == 'v' => return None,
            name if is_universal(name) => IanaParser::new().parse("Etc/UTC"),
            name if parse_offset(name).is_some() => return None,
            name => IanaParser::new().parse(name),
        };
        let info = id
            .with_offset(UtcOffset::try_from_seconds(offset).ok())
            .with_zone_name_timestamp(ZoneNameTimestamp::from_epoch_seconds(
                epoch_ms.div_euclid(1000),
            ));
        let mut names = self.names.borrow_mut();
        let names = match &mut *names {
            Some(names) => names,
            empty => empty.insert(Names::try_new(locale.into()).ok()?),
        };
        let mut text = |field: &str| -> Option<String> {
            let pattern = DateTimePattern::try_from_pattern_str(field).ok()?;
            let formatter = names.include_for_pattern(&pattern).ok()?;
            let formatted = formatter.format(&info);
            let text = formatted.try_write_to_string().ok()?.into_owned();
            Some(text)
        };
        let (field, fallback) = match (letter, is_long) {
            ('z', false) => ("z", "O"),
            ('z', true) => ("zzzz", "OOOO"),
            (_, false) => ("v", "O"),
            (_, true) => ("vvvv", "OOOO"),
        };
        // The library writes the offset where it knows no name. We do that
        // ourselves, with the signs that the locale has for it.
        text(field).filter(|name| Some(name) != text(fallback).as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_written_properly() {
        let name = |name| canonical_name(name);
        assert_eq!(name("europe/BERLIN").as_deref(), Some("Europe/Berlin"));
        assert_eq!(name("asia/calcutta").as_deref(), Some("Asia/Calcutta"));
        assert_eq!(name("etc/gmt").as_deref(), Some("Etc/GMT"));
        assert_eq!(name("Factory"), None);
        assert_eq!(name("utc").as_deref(), Some("UTC"));
        assert_eq!(name("+0530").as_deref(), Some("+05:30"));
        assert_eq!(name("-03").as_deref(), Some("-03:00"));
        assert_eq!(name("-00:00").as_deref(), Some("+00:00"));
        for wrong in [
            "",
            "+24:00",
            "+1",
            "+01:60",
            "+01:00:00",
            "+é1",
            "Mars",
            "CST",
        ] {
            assert_eq!(name(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn offsets_go_on_beyond_the_table() {
        let zone = Zone::new("Europe/Berlin").unwrap();
        // The first of January and of July 12026.
        assert_eq!(zone.offset_at(317_336_745_600_000, 0), 3600);
        assert_eq!(
            zone.offset_at(317_336_745_600_000 + 181 * 86_400_000, 0),
            7200
        );
        assert_eq!(zone.offset_at(8_640_000_000_000_000, 0), 7200);
        assert_eq!(zone.offset_at(-8_640_000_000_000_000, 0), 3208);
        assert_eq!(Zone::new("@Europe/Berlin").unwrap().offset_at(0, 42), 42);
    }
}
