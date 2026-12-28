//! Language tags, and which locale answers a request (ECMA-402, section 9).

use icu_locale::extensions::{transform, unicode};
use icu_locale::{
    LanguageIdentifier, Locale, LocaleCanonicalizer, LocaleDirectionality, LocaleExpander,
};

use crate::data::SUPPLEMENT;

/// The calendars there are, by their names in BCP 47.
pub const CALENDARS: &[&str] = &[
    "buddhist",
    "chinese",
    "coptic",
    "dangi",
    "ethioaa",
    "ethiopic",
    "gregory",
    "hebrew",
    "indian",
    "islamic-civil",
    "islamic-tbla",
    "islamic-umalqura",
    "iso8601",
    "japanese",
    "persian",
    "roc",
];

/// The tag in its canonical form, or `None` if it is not a tag at all.
#[must_use]
pub fn canonicalize(tag: &str) -> Option<String> {
    parse(tag).map(|locale| locale.to_string())
}

/// Far longer than any that means something, and short enough to compare every
/// part of it with every other.
const MAX_TAG: usize = 1000;
const MAX_VARIANTS: usize = MAX_TAG / 5;

/// Reads a tag and puts it into its canonical form.
pub(crate) fn parse(tag: &str) -> Option<Locale> {
    if !is_well_formed(tag) {
        return None;
    }
    let mut locale = Locale::try_from_str(tag).ok()?;
    // Made of references to data in the binary, so this costs nothing.
    let canonicalizer = LocaleCanonicalizer::new_extended();
    canonicalizer.canonicalize(&mut locale);
    // The library does the language of `-t-` by half.
    if let Some(lang) = locale.extensions.transform.lang.take() {
        let mut of_its_own = Locale::from(lang);
        canonicalizer.canonicalize(&mut of_its_own);
        locale.extensions.transform.lang = Some(of_its_own.id);
    }
    canonicalize_keywords(&mut locale);
    Some(locale)
}

/// What the grammar of UTS 35 asks for and the library lets pass.
fn is_well_formed(tag: &str) -> bool {
    if tag.len() > MAX_TAG {
        return false;
    }
    let mut singletons = Vec::new();
    let mut subtags = tag.split('-').peekable();
    // A tag of private use alone is none of a locale.
    if subtags.peek().is_none_or(|first| first.len() < 2) {
        return false;
    }
    let mut variants: Vec<String> = Vec::new();
    for subtag in subtags {
        if subtag.is_empty() || !subtag.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return false;
        }
        if subtag.len() == 1 {
            let singleton = subtag.to_ascii_lowercase();
            // What follows is private.
            if singleton == "x" {
                break;
            }
            if singletons.contains(&singleton) {
                return false;
            }
            singletons.push(singleton);
            variants.clear();
        } else if singletons.last().is_none_or(|last| last == "t")
            && (subtag.len() > 4 || subtag.len() == 4 && subtag.as_bytes()[0].is_ascii_digit())
        {
            let variant = subtag.to_ascii_lowercase();
            // Fields of `-t-` have a digit second and are not variants, but
            // their values may repeat.
            if variants.contains(&variant) {
                return false;
            }
            variants.push(variant);
        } else if subtag.len() == 2 && subtag.as_bytes()[1].is_ascii_digit() {
            variants.clear();
        }
    }
    true
}

fn canonicalize_keywords(locale: &mut Locale) {
    let supplement = &*SUPPLEMENT;
    let keywords = &mut locale.extensions.unicode.keywords;
    let changes: Vec<_> = keywords
        .iter()
        .filter_map(|(key, value)| {
            let aliases = supplement.keywords.get(&("u", key.as_str()))?;
            let value = aliases.get(value.to_string().as_str())?;
            Some((*key, unicode::Value::try_from_str(value).ok()?))
        })
        .collect();
    for (key, value) in changes {
        keywords.set(key, value);
    }
    // Only one that is there can be asked for, so go by the aliases.
    let fields = &mut locale.extensions.transform.fields;
    for ((extension, name), aliases) in &supplement.keywords {
        let Some(key) = (*extension == "t")
            .then(|| transform::Key::try_from_str(name).ok())
            .flatten()
        else {
            continue;
        };
        let canonical = fields
            .get(&key)
            .and_then(|value| aliases.get(value.to_string().as_str()))
            .and_then(|value| transform::Value::try_from_str(value).ok());
        if let Some(value) = canonical {
            fields.set(key, value);
        }
    }
}

/// The value of a keyword of `-u-` as a tag would have it, or `None` if a tag
/// cannot say it.
#[must_use]
pub fn canonicalize_keyword(key: &str, value: &str) -> Option<String> {
    let value = value.to_ascii_lowercase();
    let is_value = value.split('-').all(|subtag| {
        (3..=8).contains(&subtag.len()) && subtag.bytes().all(|b| b.is_ascii_alphanumeric())
    });
    if !is_value {
        return None;
    }
    let alias = SUPPLEMENT
        .keywords
        .get(&("u", key))
        .and_then(|aliases| aliases.get(value.as_str()));
    Some(alias.map_or(value, |alias| (*alias).to_owned()))
}

/// The language, script, region and variants of a tag that is canonical.
pub(crate) fn without_extensions(tag: &str) -> &str {
    let mut end = 0;
    for subtag in tag.split('-') {
        if subtag.len() == 1 {
            break;
        }
        end += subtag.len() + usize::from(end > 0);
    }
    tag.get(..end).unwrap_or(tag)
}

/// The locale we have data for that is asked for with a tag, if any: the tag
/// itself or the longest beginning of it.
fn best_available(tag: &str) -> Option<&'static str> {
    let locales = &SUPPLEMENT.locales;
    let mut candidate = without_extensions(tag);
    loop {
        if let Ok(at) = locales.binary_search(&candidate) {
            return locales.get(at).copied();
        }
        candidate = candidate.rsplit_once('-')?.0;
    }
}

/// Whether we have data for a canonical tag.
#[must_use]
pub fn is_supported(tag: &str) -> bool {
    best_available(tag).is_some()
}

/// The locales we have data for.
#[must_use]
pub fn supported() -> &'static [&'static str] {
    &SUPPLEMENT.locales
}

/// The answer to a request for a locale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The one found, with those keywords of the request that had an effect.
    pub locale: String,
    /// The one whose data to use.
    pub data: &'static str,
    /// The value of each key asked for, in that order.
    pub values: Vec<String>,
}

/// Finds the locale for a list of canonical tags, the best one first.
///
/// `keys` are those of `-u-` that matter to the service, each with what the
/// options of the caller say of it.
#[must_use]
pub fn resolve(requested: &[&str], default: &str, keys: &[(&str, Option<&str>)]) -> Resolved {
    let found = requested
        .iter()
        .find_map(|tag| Some((*tag, best_available(tag)?)));
    let (tag, name) = found.unwrap_or_else(|| {
        let name = best_available(default).unwrap_or("en-US");
        (name, name)
    });
    let keywords = Locale::try_from_str(tag)
        .map(|locale| locale.extensions.unicode.keywords)
        .unwrap_or_default();

    let mut values = Vec::with_capacity(keys.len());
    let mut used = Vec::new();
    for (key, option) in keys {
        let known = values_of(name, key);
        let has = |value: &str| known.iter().any(|known| known == value);
        let mut value = known.first().cloned().unwrap_or_default();
        let mut keyword = None;
        let said = unicode::Key::try_from_str(key)
            .ok()
            .and_then(|key| keywords.get(&key));
        if let Some(said) = said {
            let said = said.to_string();
            if said.is_empty() {
                if has("true") {
                    "true".clone_into(&mut value);
                    keyword = Some((*key).to_owned());
                }
            } else if has(&said) {
                keyword = Some(format!("{key}-{said}"));
                value = said;
            }
        }
        if let Some(option) = option {
            let option = canonicalize_keyword(key, option).unwrap_or_else(|| (*option).to_owned());
            if option != value && has(&option) {
                value = option;
                keyword = None;
            }
        }
        used.extend(keyword);
        values.push(value);
    }
    let mut locale = name.to_owned();
    if !used.is_empty() {
        used.sort();
        locale.push_str("-u-");
        locale.push_str(&used.join("-"));
    }
    Resolved {
        locale,
        data: SUPPLEMENT.data_locale(name),
        values,
    }
}

/// What a key can be in a locale, the default first. An empty text stands for
/// "nothing said".
fn values_of(locale: &str, key: &str) -> Vec<String> {
    let with_default = |default: String, all: &mut dyn Iterator<Item = &str>| {
        let mut values = vec![default];
        for value in all {
            if value != values[0] {
                values.push(value.to_owned());
            }
        }
        values
    };
    match key {
        "ca" => with_default(
            default_calendar(locale).to_owned(),
            &mut CALENDARS.iter().copied(),
        ),
        "nu" => with_default(
            default_numbering_system(locale).to_owned(),
            &mut SUPPLEMENT.digits.iter().map(|(name, _)| *name),
        ),
        "hc" => with_default(String::new(), &mut ["h11", "h12", "h23", "h24"].into_iter()),
        "co" => with_default(
            String::new(),
            &mut crate::collate::collations(locale).into_iter(),
        ),
        "kn" => with_default("false".into(), &mut ["true"].into_iter()),
        "kf" => with_default(
            crate::collate::default_case_first(locale).into(),
            &mut ["false", "lower", "upper"].into_iter(),
        ),
        _ => Vec::new(),
    }
}

/// The numbering systems there are.
pub fn numbering_systems() -> impl Iterator<Item = &'static str> {
    SUPPLEMENT.digits.iter().map(|(name, _)| *name)
}

/// The digits that a locale writes with unless told otherwise.
pub(crate) fn default_numbering_system(locale: &str) -> &'static str {
    let data = SUPPLEMENT.data_locale(locale);
    let system = crate::data::numbers(data, "latn")
        .get("system")
        .copied()
        .unwrap_or("latn");
    // Only those that are ten digits are of use here.
    if SUPPLEMENT.digits.iter().any(|(name, _)| *name == system) {
        system
    } else {
        "latn"
    }
}

/// That and, if it is another, the one of the language's own script.
fn own_numbering_systems(locale: &str) -> Vec<String> {
    let default = default_numbering_system(locale);
    let own = crate::data::numbers(SUPPLEMENT.data_locale(locale), "latn")
        .get("native")
        .copied()
        .filter(|own| *own != default);
    std::iter::once(default)
        .chain(own)
        .map(str::to_owned)
        .collect()
}

/// The region of a tag: what `-u-rg-` says, its own, that of the subdivision
/// `-u-sd-`, or the likely one.
pub(crate) fn region(tag: &str) -> Option<String> {
    let mut locale = Locale::try_from_str(tag).ok()?;
    if let Some(region) = locale
        .extensions
        .unicode
        .keywords
        .get(&unicode::key!("rg"))
        .map(ToString::to_string)
        .filter(|value| value.len() == 6 && value.ends_with("zzzz"))
    {
        return Some(region[..2].to_ascii_uppercase());
    }
    if locale.id.region.is_none() {
        // A subdivision names its country first: `gbeng`, `us-ca` as `usca`.
        let subdivision = locale
            .extensions
            .unicode
            .keywords
            .get(&unicode::key!("sd"))
            .map(ToString::to_string)
            .filter(|value| value.is_char_boundary(2) && value.len() > 2);
        if let Some(subdivision) = subdivision {
            return Some(subdivision[..2].to_ascii_uppercase());
        }
        LocaleExpander::new_extended().maximize(&mut locale.id);
    }
    Some(locale.id.region?.to_string())
}

pub(crate) fn default_calendar(tag: &str) -> &'static str {
    calendars(tag).first().copied().unwrap_or("gregory")
}

/// The calendars in use where a tag is of, the preferred one first.
#[must_use]
pub fn calendars(tag: &str) -> Vec<&'static str> {
    let calendars = &SUPPLEMENT.calendars;
    region(tag)
        .and_then(|region| calendars.get(region.as_str()))
        .or_else(|| calendars.get("001"))
        .map_or("gregorian", |list| *list)
        .split(' ')
        .filter_map(|name| match name {
            "gregorian" => Some("gregory"),
            "ethiopic-amete-alem" => Some("ethioaa"),
            _ => CALENDARS.iter().copied().find(|known| *known == name),
        })
        .collect()
}

/// The hours that people count in where a tag is of: `h23`, `h12`, `h11` or
/// `h24`, the preferred ones first.
#[must_use]
pub fn hour_cycles(tag: &str) -> Vec<&'static str> {
    let hours = &SUPPLEMENT.hours;
    let region = region(tag).unwrap_or_else(|| "001".into());
    let language = tag.split('-').next().unwrap_or_default();
    let (preferred, allowed) = hours
        .get(format!("{language}-{region}").as_str())
        .or_else(|| hours.get(region.as_str()))
        .or_else(|| hours.get("001"))
        .copied()
        .unwrap_or(("H", "H"));
    let mut cycles = Vec::new();
    for letters in std::iter::once(preferred).chain(allowed.split(' ')) {
        let cycle = match letters.chars().next() {
            Some('h') => "h12",
            Some('H') => "h23",
            Some('K') => "h11",
            Some('k') => "h24",
            _ => continue,
        };
        if !cycles.contains(&cycle) {
            cycles.push(cycle);
        }
    }
    cycles
}

/// The hours to count in where a tag is of: those that are usual there, or the
/// most usual ones of the kind that is asked for, `true` being the short days of
/// twelve hours.
#[must_use]
pub fn hour_cycle(tag: &str, is_short: Option<bool>) -> &'static str {
    let is_one = |cycle: &&str| is_short.is_none_or(|is_short| is_short == is_half_day(cycle));
    let usual = hour_cycles(tag).into_iter().find(is_one);
    usual.unwrap_or(if is_short == Some(true) { "h12" } else { "h23" })
}

fn is_half_day(cycle: &str) -> bool {
    matches!(cycle, "h11" | "h12")
}

/// Adds the likely subtags to a canonical tag.
#[must_use]
pub fn maximize(tag: &str) -> String {
    change_id(tag, |id| {
        maximize_id(id);
    })
}

fn maximize_id(id: &mut LanguageIdentifier) {
    let expander = LocaleExpander::new_extended();
    expander.maximize(id);
    // Without anything to go by it is English to CLDR, and to the library it
    // stays unknown.
    if id.language.is_unknown() {
        id.language = icu_locale::subtags::language!("en");
        expander.maximize(id);
    }
}

/// Takes away from a canonical tag what is likely anyway.
#[must_use]
pub fn minimize(tag: &str) -> String {
    change_id(tag, |id| {
        maximize_id(id);
        LocaleExpander::new_extended().minimize(id);
    })
}

/// Whether an option that names a part of a locale is one that could be.
#[must_use]
pub fn is_subtag(part: &str, value: &str) -> bool {
    match part {
        "language" => {
            // Four letters are reserved, and no language has them.
            value.len() != 4 && icu_locale::subtags::Language::try_from_str(value).is_ok()
        }
        "script" => icu_locale::subtags::Script::try_from_str(value).is_ok(),
        "region" => icu_locale::subtags::Region::try_from_str(value).is_ok(),
        "variants" => read_variants(value).is_some(),
        _ => false,
    }
}

fn read_variants(text: &str) -> Option<Vec<icu_locale::subtags::Variant>> {
    let mut variants = Vec::new();
    for subtag in text.split('-') {
        let variant = icu_locale::subtags::Variant::try_from_str(subtag).ok()?;
        if variants.contains(&variant) || variants.len() > MAX_VARIANTS {
            return None;
        }
        variants.push(variant);
    }
    Some(variants)
}

/// A canonical tag with some of its parts replaced, canonical again. The parts
/// have passed [`is_subtag`].
#[must_use]
pub fn with_subtags(tag: &str, parts: [Option<&str>; 4]) -> Option<String> {
    let mut locale = Locale::try_from_str(tag).ok()?;
    let [language, script, region, variants] = parts;
    if let Some(language) = language {
        locale.id.language = icu_locale::subtags::Language::try_from_str(language).ok()?;
    }
    if let Some(script) = script {
        locale.id.script = Some(icu_locale::subtags::Script::try_from_str(script).ok()?);
    }
    if let Some(region) = region {
        locale.id.region = Some(icu_locale::subtags::Region::try_from_str(region).ok()?);
    }
    if let Some(variants) = variants {
        let mut variants = read_variants(variants)?;
        variants.sort_unstable();
        locale.id.variants = icu_locale::subtags::Variants::from_vec_unchecked(variants);
    }
    canonicalize(&locale.to_string())
}

/// A canonical tag with those keywords of `-u-` said that have a value here.
#[must_use]
pub fn with_keywords(tag: &str, keywords: &[(&str, Option<&str>)]) -> String {
    let Ok(mut locale) = Locale::try_from_str(tag) else {
        return tag.to_owned();
    };
    for (key, value) in keywords {
        let Some(value) = value else { continue };
        if let Ok(key) = unicode::Key::try_from_str(key)
            && let Ok(value) = unicode::Value::try_from_str(value)
        {
            locale.extensions.unicode.keywords.set(key, value);
        }
    }
    let tag = locale.to_string();
    canonicalize(&tag).unwrap_or(tag)
}

/// What a canonical tag says of one thing, by the name that `Intl.Locale` has
/// for it. A keyword without a value is an empty text.
#[must_use]
pub fn part(tag: &str, name: &str) -> Option<String> {
    let locale = Locale::try_from_str(tag).ok()?;
    let id = &locale.id;
    let key = match name {
        "baseName" => return Some(id.to_string()),
        "language" => return Some(id.language.to_string()),
        "script" => return id.script.map(|script| script.to_string()),
        "region" => return id.region.map(|region| region.to_string()),
        "variants" => {
            return (!id.variants.is_empty()).then(|| id.variants.to_string());
        }
        "calendar" => "ca",
        "caseFirst" => "kf",
        "collation" => "co",
        "firstDayOfWeek" => "fw",
        "hourCycle" => "hc",
        "numberingSystem" => "nu",
        "numeric" => "kn",
        _ => return None,
    };
    let key = unicode::Key::try_from_str(key).ok()?;
    let keywords = &locale.extensions.unicode.keywords;
    keywords.get(&key).map(ToString::to_string)
}

fn change_id(tag: &str, change: impl FnOnce(&mut LanguageIdentifier)) -> String {
    let Ok(mut locale) = Locale::try_from_str(tag) else {
        return tag.to_owned();
    };
    change(&mut locale.id);
    locale.to_string()
}

/// Whether the script of a tag goes from right to left, if that is known.
#[must_use]
pub fn is_right_to_left(tag: &str) -> Option<bool> {
    let mut id = Locale::try_from_str(tag).ok()?.id;
    if id.script.is_none() {
        maximize_id(&mut id);
    }
    // Scripts without a direction of their own.
    if let Some("Zyyy" | "Zinh" | "Zzzz" | "Brai") = id.script.as_ref().map(|s| s.as_str()) {
        return None;
    }
    let direction = LocaleDirectionality::new_extended().get(&id)?;
    Some(matches!(direction, icu_locale::Direction::RightToLeft))
}

/// The first day of the week and the days of the weekend, 1 for Monday.
#[must_use]
pub fn week(tag: &str) -> (u8, Vec<u8>) {
    use icu_calendar::types::Weekday;
    use icu_calendar::week::WeekInformation;
    let number = |day: Weekday| match day {
        Weekday::Monday => 1,
        Weekday::Tuesday => 2,
        Weekday::Wednesday => 3,
        Weekday::Thursday => 4,
        Weekday::Friday => 5,
        Weekday::Saturday => 6,
        Weekday::Sunday => 7,
    };
    let week = Locale::try_from_str(tag)
        .ok()
        .and_then(|locale| WeekInformation::try_new((&locale).into()).ok());
    week.map_or((1, vec![6, 7]), |week| {
        let mut weekend: Vec<u8> = week.weekend().map(number).collect();
        weekend.sort_unstable();
        (number(week.first_weekday), weekend)
    })
}

/// [`week`] in one list: the first day, and then the weekend.
#[must_use]
pub fn first_day_and_weekend(tag: &str) -> Vec<u8> {
    let (first, weekend) = week(tag);
    std::iter::once(first).chain(weekend).collect()
}

/// What `Intl.Locale` says is in use where a locale is spoken, by the name it
/// has for it. A keyword of the tag settles it. `None` if nobody can tell.
#[must_use]
pub fn customary(tag: &str, what: &str) -> Option<Vec<String>> {
    let owned = |values: Vec<&'static str>| values.into_iter().map(str::to_owned).collect();
    let (keyword, values): (&str, Vec<String>) = match what {
        "calendars" => ("calendar", owned(calendars(tag))),
        "collations" => ("collation", crate::collate::customary(tag)),
        "hourCycles" => (
            "hourCycle",
            owned(hour_cycles(tag).into_iter().take(1).collect()),
        ),
        "numberingSystems" => (
            "numberingSystem",
            own_numbering_systems(best_available(tag).unwrap_or("en")),
        ),
        "timeZones" => {
            let region = Locale::try_from_str(tag).ok()?.id.region?;
            return Some(time_zones(|of| of == region.as_str()));
        }
        _ => return None,
    };
    match part(tag, keyword) {
        Some(said) => Some(vec![said]),
        None => Some(values),
    }
}

/// The names of time zones, sorted, by the country or the like that each is of
/// (`ZZ` for none).
fn time_zones(is_wanted: impl Fn(&str) -> bool) -> Vec<String> {
    let mut names: Vec<_> = icu_time::zone::iana::IanaParserExtended::new()
        .iter()
        .filter(|zone| zone.canonical.contains('/') && zone.canonical != "Etc/GMT")
        .filter(|zone| {
            let id = zone.time_zone.as_str();
            let region = SUPPLEMENT.zones.get(id).map_or_else(
                || id.get(..2).unwrap_or("zz").to_ascii_uppercase(),
                |region| (*region).to_owned(),
            );
            is_wanted(&region)
        })
        .map(|zone| match zone.canonical {
            "Etc/UTC" => "UTC".to_owned(),
            name => name.to_owned(),
        })
        .collect();
    names.sort_unstable();
    names
}

/// What there is of a kind, as `Intl.supportedValuesOf` names the kinds.
#[must_use]
pub fn supported_values(kind: &str) -> Vec<String> {
    let mut values: Vec<String> = match kind {
        "calendar" => CALENDARS.iter().map(|name| (*name).to_owned()).collect(),
        "collation" => crate::collate::all(),
        "currency" => SUPPLEMENT
            .currencies
            .iter()
            .map(|code| (*code).to_owned())
            .collect(),
        "numberingSystem" => numbering_systems().map(str::to_owned).collect(),
        "timeZone" => time_zones(|_| true),
        _ => Vec::new(),
    };
    values.sort_unstable();
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_become_canonical() {
        for (tag, canonical) in [
            ("EN-us", Some("en-US")),
            ("iw", Some("he")),
            ("de-DE-u-ks-primary", Some("de-DE-u-ks-level1")),
            ("und-u-ca-islamicc", Some("und-u-ca-islamic-civil")),
            ("und-u-kn-yes", Some("und-u-kn")),
            ("en-t-iw", Some("en-t-he")),
            (
                "de-u-attr-nu-latn-x-u-foo",
                Some("de-u-attr-nu-latn-x-u-foo"),
            ),
            ("", None),
            ("i-klingon", None),
            ("x-private", None),
            ("en_US", None),
            ("en-u", None),
            ("de-1996-1996", None),
            ("en-u-ca-gregory-u-nu-latn", None),
        ] {
            assert_eq!(canonicalize(tag).as_deref(), canonical, "{tag}");
        }
    }

    #[test]
    fn a_request_is_answered_by_the_nearest_locale() {
        let resolved = resolve(
            &["xx", "de-XX-u-nu-thai-ca-foo"],
            "en-US",
            &[("nu", None), ("ca", None)],
        );
        assert_eq!(resolved.locale, "de-u-nu-thai");
        assert_eq!(resolved.values, ["thai", "gregory"]);
        // An option that says otherwise takes the keyword out of the name.
        let resolved = resolve(&["de-u-nu-thai"], "en-US", &[("nu", Some("latn"))]);
        assert_eq!(
            (resolved.locale.as_str(), &*resolved.values[0]),
            ("de", "latn")
        );
        assert_eq!(resolve(&[], "uk-UA", &[]).locale, "uk-UA");
        assert_eq!(resolve(&["tlh"], "xx", &[]).locale, "en-US");
        assert_eq!(resolve(&["zh-TW"], "en", &[]).data, "zh-Hant");
    }

    #[test]
    fn regions_have_habits() {
        assert_eq!(default_calendar("th"), "buddhist");
        assert_eq!(default_calendar("fa-IR"), "persian");
        assert_eq!(default_calendar("en"), "gregory");
        assert_eq!(hour_cycles("en-US")[0], "h12");
        assert_eq!(hour_cycles("de")[0], "h23");
        assert_eq!(week("en-US"), (7, vec![6, 7]));
        assert_eq!(is_right_to_left("ar"), Some(true));
        assert_eq!(is_right_to_left("uk"), Some(false));
    }
}
