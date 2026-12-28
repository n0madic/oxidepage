//! The tables that `cargo xtask intl-data` makes from CLDR.
//!
//! Text, read once for the whole process, the first time anything asks. A row
//! has only what differs from the row it is based on, so what a locale says is
//! put together from the chain.

use std::collections::HashMap;
use std::sync::LazyLock;

/// The patterns of dates, by calendar.
pub(crate) static DATES: LazyLock<Table> =
    LazyLock::new(|| Table::parse(include_str!("../data/dates.txt")));
/// The parts of the day and the offsets of time zones.
static CLOCK: LazyLock<Table> = LazyLock::new(|| Table::parse(include_str!("../data/clock.txt")));
/// The symbols and patterns of numbers, by numbering system.
pub(crate) static NUMBERS: LazyLock<Table> =
    LazyLock::new(|| Table::parse(include_str!("../data/numbers.txt")));
/// What is not of one locale.
pub(crate) static SUPPLEMENT: LazyLock<Supplement> =
    LazyLock::new(|| Supplement::parse(include_str!("../data/supplemental.txt")));

/// What a locale says of one subject, by key.
pub(crate) type Entries = HashMap<&'static str, &'static str>;

pub(crate) struct Table {
    texts: Vec<&'static str>,
    keys: Vec<&'static str>,
    rows: Vec<Row>,
    index: HashMap<(&'static str, &'static str), usize>,
}

struct Row {
    base: Option<usize>,
    /// `key:text` by number, and without a text where there is none any more.
    entries: &'static str,
}

/// The lines of every `[section]`.
fn sections(text: &'static str) -> HashMap<&'static str, Vec<&'static str>> {
    let mut sections: HashMap<_, Vec<_>> = HashMap::new();
    let mut name = "";
    for line in text.lines() {
        // A pattern may begin with a bracket, but has none at both ends of a
        // name in small letters.
        let heading = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
            .filter(|name| name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'));
        if let Some(heading) = heading {
            name = heading;
        } else if !name.is_empty() {
            sections.entry(name).or_default().push(line);
        }
    }
    sections
}

impl Table {
    fn parse(text: &'static str) -> Self {
        let mut sections = sections(text);
        let mut take = |name| sections.remove(name).unwrap_or_default();
        let mut table = Self {
            texts: take("texts"),
            keys: take("keys"),
            rows: Vec::new(),
            index: HashMap::new(),
        };
        for line in take("rows") {
            let mut parts = line.splitn(4, ' ');
            let mut part = || parts.next().unwrap_or_default();
            let (locale, kind, base, entries) = (part(), part(), part(), part());
            table.index.insert((locale, kind), table.rows.len());
            table.rows.push(Row {
                base: base.parse().ok(),
                entries,
            });
        }
        table
    }

    pub(crate) fn row(&self, locale: &str, kind: &str) -> Option<usize> {
        // The key borrows for as long as the table lives, which a caller's text
        // does not; the lookup itself does not keep it.
        fn shorten<'a>(
            index: &'a HashMap<(&'static str, &'static str), usize>,
        ) -> &'a HashMap<(&'a str, &'a str), usize> {
            index
        }
        shorten(&self.index).get(&(locale, kind)).copied()
    }

    pub(crate) fn entries(&self, row: usize) -> Entries {
        let mut chain = Vec::new();
        let mut at = Some(row);
        while let Some(row) = at.and_then(|at| self.rows.get(at)) {
            chain.push(row);
            at = row.base;
        }
        let mut entries = Entries::new();
        for row in chain.into_iter().rev() {
            for entry in row.entries.split(' ') {
                let Some((key, text)) = entry.split_once(':') else {
                    continue;
                };
                let Some(key) = key.parse().ok().and_then(|key: usize| self.keys.get(key)) else {
                    continue;
                };
                match text
                    .parse()
                    .ok()
                    .and_then(|text: usize| self.texts.get(text))
                {
                    Some(text) => entries.insert(key, text),
                    None => entries.remove(key),
                };
            }
        }
        entries
    }
}

pub(crate) struct Supplement {
    /// Every locale there is data for, in order.
    pub(crate) locales: Vec<&'static str>,
    /// The locale that the data of another is under.
    pub(crate) aliases: HashMap<&'static str, &'static str>,
    /// Where a locale inherits from, if not from its name less a subtag.
    pub(crate) parents: HashMap<&'static str, &'static str>,
    /// By region or by locale: the preferred hours, then all in use.
    pub(crate) hours: HashMap<&'static str, (&'static str, &'static str)>,
    /// The calendars of a region, the preferred one first.
    pub(crate) calendars: HashMap<&'static str, &'static str>,
    /// The region of a time zone whose short name does not begin with it.
    pub(crate) zones: HashMap<&'static str, &'static str>,
    /// By extension and key, then by value.
    pub(crate) keywords: HashMap<(&'static str, &'static str), HashMap<&'static str, &'static str>>,
    /// Numbering systems that are ten digits, in order.
    pub(crate) digits: Vec<(&'static str, &'static str)>,
    /// How many digits a currency has after the point, if not two.
    pub(crate) fractions: HashMap<&'static str, u8>,
    /// By locale, the currencies whose symbol there is their code, and with an
    /// `n` those whose narrow symbol is.
    pub(crate) codes: HashMap<&'static str, &'static str>,
    /// The codes of those currencies that have a name in English.
    pub(crate) currencies: Vec<&'static str>,
    /// By `locale/currency`: a pattern, the point and what is between groups,
    /// for a currency that is written unlike the others there.
    pub(crate) money: HashMap<&'static str, [&'static str; 3]>,
    /// By language, and then by the categories of the two ends.
    pub(crate) plural_ranges: HashMap<&'static str, &'static str>,
}

impl Supplement {
    fn parse(text: &'static str) -> Self {
        let mut sections = sections(text);
        let mut take = |name| sections.remove(name).unwrap_or_default();
        let pairs = |lines: Vec<&'static str>| lines.into_iter().filter_map(|l| l.split_once(' '));

        let mut locales = Vec::new();
        let mut aliases = HashMap::new();
        let mut parents = HashMap::new();
        for line in take("locales") {
            if let Some((name, data)) = line.split_once('=') {
                aliases.insert(name, data);
                locales.push(name);
            } else if let Some((name, parent)) = line.split_once('>') {
                parents.insert(name, parent);
                locales.push(name);
            } else {
                locales.push(line);
            }
        }
        let mut keywords: HashMap<_, HashMap<_, _>> = HashMap::new();
        for line in take("keywords") {
            let mut parts = line.split(' ');
            let mut part = || parts.next().unwrap_or_default();
            let (extension, key, from, to) = (part(), part(), part(), part());
            keywords
                .entry((extension, key))
                .or_default()
                .insert(from, to);
        }
        Self {
            locales,
            aliases,
            parents,
            hours: pairs(take("hours"))
                .filter_map(|(region, hours)| Some((region, hours.split_once(' ')?)))
                .collect(),
            calendars: pairs(take("calendars")).collect(),
            zones: pairs(take("zones")).collect(),
            keywords,
            digits: pairs(take("digits")).collect(),
            fractions: pairs(take("fractions"))
                .filter_map(|(currency, digits)| Some((currency, digits.parse().ok()?)))
                .collect(),
            codes: pairs(take("codes")).collect(),
            currencies: take("currencies")
                .into_iter()
                .flat_map(|line| line.split(' '))
                .collect(),
            money: pairs(take("money"))
                .filter_map(|(name, how)| {
                    Some((name, how.split('\t').collect::<Vec<_>>().try_into().ok()?))
                })
                .collect(),
            plural_ranges: pairs(take("plural-ranges")).collect(),
        }
    }

    /// The locale whose data a supported one uses.
    pub(crate) fn data_locale(&self, locale: &str) -> &'static str {
        if let Some(data) = self.aliases.get(locale) {
            return data;
        }
        self.locales
            .binary_search(&locale)
            .ok()
            .and_then(|at| self.locales.get(at))
            .copied()
            .unwrap_or("und")
    }

    /// The next locale to ask after one that says nothing.
    pub(crate) fn parent<'a>(&self, locale: &'a str) -> Option<&'a str>
    where
        'static: 'a,
    {
        if locale == "und" {
            return None;
        }
        Some(
            self.parents
                .get(locale)
                .copied()
                .unwrap_or_else(|| locale.rsplit_once('-').map_or("und", |(parent, _)| parent)),
        )
    }
}

/// The row of a locale or of the nearest one it inherits from.
fn inherited_row(table: &Table, locale: &str, kind: &str) -> Option<usize> {
    let mut at = Some(locale);
    while let Some(locale) = at {
        if let Some(row) = table.row(locale, kind) {
            return Some(row);
        }
        at = SUPPLEMENT.parent(locale);
    }
    None
}

/// The dates of ISO 8601 have one order in every language. CLDR publishes them
/// for the root locale alone, and not as a package.
const ISO_DATES: &[(&str, &str)] = &[
    ("Df", "y MMMM d, EEEE"),
    ("Dl", "y MMMM d"),
    ("Dm", "y MMM d"),
    ("Ds", "y-MM-dd"),
    ("E", "ccc"),
    ("Ed", "d E"),
    ("Gy", "G y"),
    ("GyMMM", "G y MMM"),
    ("GyMMMEd", "G y MMM d, E"),
    ("GyMMMd", "G y MMM d"),
    ("GyMd", "GGGGG y-MM-dd"),
    ("M", "L"),
    ("MEd", "MM-dd, E"),
    ("MMM", "LLL"),
    ("MMMEd", "MMM d, E"),
    ("MMMMd", "MMMM d"),
    ("MMMd", "MMM d"),
    ("Md", "MM-dd"),
    ("d", "d"),
    ("y", "y"),
    ("yM", "y-MM"),
    ("yMEd", "y-MM-dd, E"),
    ("yMMM", "y MMM"),
    ("yMMMEd", "y MMM d, E"),
    ("yMMMM", "y MMMM"),
    ("yMMMd", "y MMM d"),
    ("yMd", "y-MM-dd"),
];

/// The patterns that a locale has for a calendar, by its name in BCP 47.
pub(crate) fn dates(locale: &str, calendar: &str) -> Entries {
    if calendar == "iso8601" {
        let mut entries = dates(locale, "gregory");
        let of_date = |key: &str| {
            let skeleton = key.split('/').next().unwrap_or_default();
            let mut letters = skeleton.chars();
            !skeleton.starts_with(['+', 'A']) && letters.all(|c| "GyYMLQEcdwW".contains(c))
        };
        entries.retain(|key, _| *key == "/" || !of_date(key));
        entries.extend(ISO_DATES.iter().copied());
        return entries;
    }
    let kinds: &[&str] = match calendar {
        "gregory" => &["gregorian"],
        "buddhist" => &["buddhist", "generic"],
        "chinese" => &["chinese"],
        "dangi" => &["dangi", "chinese"],
        "coptic" => &["coptic", "generic"],
        "ethiopic" | "ethioaa" => &["ethiopic", "generic"],
        "hebrew" => &["hebrew", "generic"],
        "indian" => &["indian", "generic"],
        "japanese" => &["japanese", "generic"],
        "persian" => &["persian", "generic"],
        "roc" => &["roc", "generic"],
        _ => &["islamic", "generic"],
    };
    let table = &*DATES;
    // Its own calendar is based on another one of the same locale, so a locale
    // without a row of its own has nothing that the other does not.
    kinds
        .iter()
        .enumerate()
        .find_map(|(at, kind)| {
            if at + 1 < kinds.len() {
                table.row(locale, kind)
            } else {
                inherited_row(table, locale, kind)
            }
        })
        .map(|row| table.entries(row))
        .unwrap_or_default()
}

/// What a locale says of the parts of the day and of offsets.
pub(crate) fn clock(locale: &str) -> Entries {
    let table = &*CLOCK;
    inherited_row(table, locale, "clock")
        .map(|row| table.entries(row))
        .unwrap_or_default()
}

/// The symbols and patterns that a locale has for a numbering system.
pub(crate) fn numbers(locale: &str, system: &str) -> Entries {
    let table = &*NUMBERS;
    let own = (system != "latn")
        .then(|| inherited_row(table, locale, system))
        .flatten();
    let row = own.or_else(|| inherited_row(table, locale, "latn"));
    let mut entries = row.map(|row| table.entries(row)).unwrap_or_default();
    if own.is_none() {
        let shared: &[_] = match system {
            "arab" => &ARABIC,
            "arabext" => &EASTERN_ARABIC,
            _ => &[],
        };
        entries.extend(shared.iter().copied());
    }
    entries
}

/// What goes with Arabic digits in every language that says nothing of its own.
/// It is in the root of CLDR, which the published tables leave out.
const ARABIC: [(&str, &str); 9] = [
    ("decimal", "\u{66b}"),
    ("group", "\u{66c}"),
    ("percent", "\u{66a}\u{61c}"),
    ("plus", "\u{61c}+"),
    ("minus", "\u{61c}-"),
    ("exponent", "\u{627}\u{633}"),
    ("percent-pattern", "#,##0%"),
    ("standard", "#,##0.00\u{a0}¤"),
    ("accounting", "#,##0.00\u{a0}¤"),
];
const EASTERN_ARABIC: [(&str, &str); 6] = [
    ("decimal", "\u{66b}"),
    ("group", "\u{66c}"),
    ("percent", "\u{66a}"),
    ("plus", "\u{200e}+\u{200e}"),
    ("minus", "\u{200e}-\u{200e}"),
    ("exponent", "×\u{6f1}\u{6f0}^"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tables_are_whole() {
        for table in [&*DATES, &*CLOCK, &*NUMBERS] {
            assert!(table.rows.len() > 100);
            for (at, row) in table.rows.iter().enumerate() {
                assert!(row.base.is_none_or(|base| base < at), "row {at}");
                for entry in row.entries.split(' ').filter(|entry| !entry.is_empty()) {
                    let (key, text) = entry.split_once(':').expect("key and text");
                    assert!(key.parse::<usize>().unwrap() < table.keys.len());
                    assert!(text.is_empty() || text.parse::<usize>().unwrap() < table.texts.len());
                }
            }
        }
        let supplement = &*SUPPLEMENT;
        assert!(supplement.locales.is_sorted());
        for (name, data) in &supplement.aliases {
            assert!(supplement.locales.contains(data), "{name}");
        }
    }

    #[test]
    fn a_locale_has_what_it_inherits() {
        let german = dates("de", "gregory");
        assert_eq!(german.get("yMMMd"), Some(&"d. MMM y"));
        let austrian = dates("de-AT", "gregory");
        assert_eq!(austrian.get("yMMMd"), Some(&"d. MMM y"));
        assert_eq!(numbers("de-CH", "latn").get("group"), Some(&"'"));
        assert_eq!(numbers("de", "latn").get("decimal"), Some(&","));
        assert_eq!(numbers("de", "deva").get("decimal"), Some(&","));
        assert_eq!(numbers("de", "arab").get("decimal"), Some(&"\u{66b}"));
        assert_eq!(
            numbers("en-IN", "latn").get("decimal-pattern"),
            Some(&"#,##,##0.###")
        );
        assert_eq!(numbers("ar-EG", "arab").get("decimal"), Some(&"٫"));
        // No symbols of its own for those digits, so its usual ones.
        assert_eq!(numbers("de", "thai").get("decimal"), Some(&","));
    }
}
