//! How long ago or until something is (ECMA-402, section 18).

use icu_experimental::relativetime::provider as data;
use icu_pattern::SinglePlaceholderPattern;
use icu_plurals::provider::PluralElementsPackedULE;
use icu_provider::DynamicDataMarker;
use icu_provider::prelude::*;

use writeable::Writeable;

use crate::number::{NumberFormat, data_locale};
use crate::parts::Parts;
use crate::plural::{Category, PluralRules, Rules};

/// The units, in the singular as the parts of a result name them.
const UNITS: [&str; 8] = [
    "second", "minute", "hour", "day", "week", "month", "quarter", "year",
];

pub struct RelativeTimeFormat {
    /// The names of days and the like are used as well: `yesterday`.
    has_names: bool,
    numbers: NumberFormat,
    plurals: PluralRules,
    units: Vec<Unit>,
}

/// How a language speaks of a unit of time.
struct Unit {
    /// With how many of it from now each is.
    names: Vec<(i8, String)>,
    past: Vec<(Category, String)>,
    future: Vec<(Category, String)>,
}

/// Where the number goes.
const NUMBER: char = '\u{1}';

impl RelativeTimeFormat {
    /// Reads `locale|the one with the data for numbers|numberingSystem|style|
    /// numeric`.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let mut words = key.split('|');
        let (locale, data) = (words.next()?, words.next()?);
        let system = words.next()?;
        let style = words.next()?;
        let has_names = words.next()? == "auto";
        let numbers = format!(
            "{data}|{system}|decimal||||standard||auto|auto|1|0|3|||fractionDigits|1|halfExpand|auto"
        );
        let rules = Rules::new(locale, false);
        let units = UNITS
            .iter()
            .map(|unit| Unit::load(locale, unit, style, &rules))
            .collect::<Option<_>>()?;
        Some(Self {
            has_names,
            numbers: NumberFormat::new(&numbers)?,
            plurals: PluralRules::new(&format!("cardinal|{numbers}"))?,
            units,
        })
    }

    /// So many of a unit from now, or ago if it is less than nothing. The unit
    /// is one of [`unit`]. `None` for what is no finite number.
    #[must_use]
    pub fn format(&self, number: &str, unit: &str) -> Option<Parts> {
        let unit = &self.units[UNITS.iter().position(|name| *name == unit)?];
        let mut parts = Parts::default();
        if self.has_names
            && let Ok(count) = number.parse::<i8>()
            && let Some((_, name)) = unit.names.iter().find(|(of, _)| *of == count)
        {
            parts.push("literal", name);
            return Some(parts);
        }
        let (count, texts) = match number.strip_prefix('-') {
            Some(count) => (count, &unit.past),
            None => (number, &unit.future),
        };
        let category = self.plurals.category(count)?;
        let text = texts
            .iter()
            .find(|(of, _)| *of == category)
            .or_else(|| texts.first())
            .map(|(_, text)| text.as_str())?;
        let (before, after) = text.split_once(NUMBER).unwrap_or((text, ""));
        parts.push("literal", before);
        if text.contains(NUMBER) {
            parts.append(self.numbers.format(count)?);
        }
        parts.push("literal", after);
        Some(parts)
    }
}

/// The unit that a name is of, which may be in the plural.
#[must_use]
pub fn unit(name: &str) -> Option<&'static str> {
    let singular = name.strip_suffix('s').unwrap_or(name);
    UNITS.into_iter().find(|unit| *unit == singular)
}

impl Unit {
    fn load(locale: &str, unit: &str, style: &str, rules: &Rules) -> Option<Self> {
        macro_rules! load {
            ($($unit:literal: $long:ident $short:ident $narrow:ident,)*) => {
                match (unit, style) {
                    $(
                        ($unit, "long") => Self::of::<data::$long>(locale, rules),
                        ($unit, "short") => Self::of::<data::$short>(locale, rules),
                        ($unit, "narrow") => Self::of::<data::$narrow>(locale, rules),
                    )*
                    _ => None,
                }
            };
        }
        load! {
            "second": DatetimeRelativeSecondLongV1 DatetimeRelativeSecondShortV1 DatetimeRelativeSecondNarrowV1,
            "minute": DatetimeRelativeMinuteLongV1 DatetimeRelativeMinuteShortV1 DatetimeRelativeMinuteNarrowV1,
            "hour": DatetimeRelativeHourLongV1 DatetimeRelativeHourShortV1 DatetimeRelativeHourNarrowV1,
            "day": DatetimeRelativeDayLongV1 DatetimeRelativeDayShortV1 DatetimeRelativeDayNarrowV1,
            "week": DatetimeRelativeWeekLongV1 DatetimeRelativeWeekShortV1 DatetimeRelativeWeekNarrowV1,
            "month": DatetimeRelativeMonthLongV1 DatetimeRelativeMonthShortV1 DatetimeRelativeMonthNarrowV1,
            "quarter": DatetimeRelativeQuarterLongV1 DatetimeRelativeQuarterShortV1 DatetimeRelativeQuarterNarrowV1,
            "year": DatetimeRelativeYearLongV1 DatetimeRelativeYearShortV1 DatetimeRelativeYearNarrowV1,
        }
    }

    fn of<M>(locale: &str, rules: &Rules) -> Option<Self>
    where
        M: DataMarker + DynamicDataMarker<DataStruct = data::RelativeTimePatternData<'static>>,
        icu_experimental::provider::Baked: DataProvider<M>,
    {
        let id = data_locale(locale);
        let response: DataResponse<M> = icu_experimental::provider::Baked
            .load(DataRequest {
                id: DataIdentifierBorrowed::for_locale(&id),
                ..Default::default()
            })
            .ok()?;
        let of = response.payload.get();
        let names = (-3_i8..=3)
            .filter_map(|count| Some((count, of.get_relative(count)?.to_owned())))
            .collect();
        let texts = |packed: &PluralElementsPackedULE<SinglePlaceholderPattern>| {
            rules
                .texts(packed)
                .into_iter()
                .map(|(category, pattern)| {
                    let text = pattern.interpolate([NUMBER]);
                    (category, text.write_to_string().into_owned())
                })
                .collect()
        };
        Some(Self {
            names,
            past: texts(&of.past.elements),
            future: texts(&of.future.elements),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(key: &str, number: &str, unit: &str) -> String {
        let format = RelativeTimeFormat::new(key).unwrap();
        format.format(number, unit).unwrap().to_string()
    }

    #[test]
    fn times_are_called_as_in_the_language() {
        let always = "en|en|latn|long|always";
        assert_eq!(say(always, "-1", "day"), "1 day ago");
        assert_eq!(say(always, "1234.5", "second"), "in 1,234.5 seconds");
        assert_eq!(say(always, "-0", "day"), "0 days ago");
        let auto = "en|en|latn|long|auto";
        assert_eq!(say(auto, "-1", "day"), "yesterday");
        assert_eq!(say(auto, "-0", "day"), "today");
        assert_eq!(say(auto, "1.5", "day"), "in 1.5 days");
        assert_eq!(say("ru|ru|latn|long|always", "-3", "hour"), "3 часа назад");
        assert_eq!(say("ar|ar|arab|long|auto", "3", "week"), "خلال ٣ أسابيع");
    }

    #[test]
    fn units_may_be_in_the_plural() {
        assert_eq!(unit("weeks"), Some("week"));
        assert_eq!(unit("year"), Some("year"));
        assert_eq!(unit("weekss"), None);
        assert_eq!(unit("decade"), None);
    }
}
