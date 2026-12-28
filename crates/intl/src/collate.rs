//! Comparing texts (ECMA-402, section 11).

use std::cmp::Ordering;

use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, Strength};
use icu_collator::{CollatorBorrowed, CollatorPreferences};
use icu_locale::Locale;

/// What there is in every language.
const EVERYWHERE: [&str; 2] = ["emoji", "eor"];
/// What a language has besides. Those for searching are not for a caller to
/// choose, and the library leaves them out.
const OF_LANGUAGES: [(&str, &[&str]); 13] = [
    ("ar", &["compat"]),
    ("bn", &["trad"]),
    ("de", &["phonebk"]),
    ("es", &["trad"]),
    ("fi", &["trad"]),
    ("ja", &["unihan"]),
    ("kn", &["trad"]),
    ("ko", &["unihan"]),
    ("si", &["dict"]),
    ("sv", &["trad"]),
    ("vi", &["trad"]),
    ("yue", &["pinyin", "stroke", "unihan", "zhuyin"]),
    ("zh", &["pinyin", "stroke", "unihan", "zhuyin"]),
];

/// The languages whose letters count in a search as they do in a dictionary. To
/// the others a letter is there what it is in no language in particular: a
/// search for `c` finds the Czech `č`.
const SEARCHED_AS_SORTED: [&str; 21] = [
    "az", "bs", "da", "de", "es", "fi", "fo", "gl", "hr", "is", "kl", "nb", "nn", "no", "se", "sh",
    "sk", "smn", "sr", "sv", "tr",
];

/// The collations that a locale can be asked for, besides its usual one.
pub(crate) fn collations(locale: &str) -> Vec<&'static str> {
    let language = locale.split('-').next().unwrap_or_default();
    let own = OF_LANGUAGES.iter().find(|(name, _)| *name == language);
    let own = own.map_or(&[][..], |(_, own)| own);
    let mut names: Vec<_> = EVERYWHERE.iter().chain(own).copied().collect();
    names.sort_unstable();
    names
}

/// Those in use where a tag is of.
pub(crate) fn customary(tag: &str) -> Vec<String> {
    collations(tag).into_iter().map(str::to_owned).collect()
}

/// All there are.
pub(crate) fn all() -> Vec<String> {
    let own = OF_LANGUAGES.iter().flat_map(|(_, own)| *own);
    let mut names: Vec<_> = EVERYWHERE.iter().chain(own).copied().collect();
    names.sort_unstable();
    names.dedup();
    names.into_iter().map(str::to_owned).collect()
}

/// Whether capitals go first where nothing is said of it.
pub(crate) fn default_case_first(locale: &str) -> &'static str {
    match locale.split('-').next() {
        Some("da" | "mt") => "upper",
        _ => "false",
    }
}

/// The order that a language puts texts in.
pub struct Collator(CollatorBorrowed<'static>);

impl Collator {
    /// Reads `locale|collation|numeric|caseFirst|sensitivity|ignorePunctuation`.
    /// Nothing for one of the last is as the language has it. `search` is for
    /// whoever looks for a text and does not sort: the library has no data for
    /// that, and what comes nearest to it is taken.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let mut words = key.split('|');
        let mut word = || words.next();
        let locale = word()?;
        let language = locale.split('-').next()?;
        let (locale, collation) = match (word()?, language) {
            ("search", "de") => ("de", "phonebk"),
            ("search", _) if SEARCHED_AS_SORTED.contains(&language) => (locale, ""),
            ("search", _) => ("und", ""),
            (collation, _) => (locale, collation),
        };
        let mut tag = format!("{locale}-u");
        for name in ["co", "kn", "kf"] {
            let value = if name == "co" { collation } else { word()? };
            if !value.is_empty() {
                tag = format!("{tag}-{name}-{value}");
            }
        }
        let locale = Locale::try_from_str(tag.strip_suffix("-u").unwrap_or(&tag)).ok()?;
        let mut options = CollatorOptions::default();
        (options.strength, options.case_level) = match word()? {
            "base" => (Some(Strength::Primary), None),
            "accent" => (Some(Strength::Secondary), None),
            "case" => (Some(Strength::Primary), Some(CaseLevel::On)),
            "variant" => (Some(Strength::Tertiary), None),
            _ => (None, None),
        };
        options.alternate_handling = match word()? {
            "true" => Some(AlternateHandling::Shifted),
            "false" => Some(AlternateHandling::NonIgnorable),
            _ => None,
        };
        let preferences = CollatorPreferences::from(&locale);
        CollatorBorrowed::try_new(preferences, options)
            .ok()
            .map(Self)
    }

    /// The order of two texts.
    #[must_use]
    pub fn compare(&self, first: &str, second: &str) -> Ordering {
        self.0.compare(first, second)
    }
}

/// Whether a language takes no notice of spaces and punctuation when nothing is
/// said of it.
#[must_use]
pub fn ignores_punctuation(locale: &str) -> bool {
    Collator::new(&format!("{locale}|||||")).is_some_and(|collator| {
        collator.0.resolved_options().alternate_handling == AlternateHandling::Shifted
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(key: &str, texts: &[&str]) -> String {
        let collator = Collator::new(key).unwrap();
        let mut texts = texts.to_vec();
        texts.sort_by(|a, b| collator.compare(a, b));
        texts.join(" ")
    }

    #[test]
    fn languages_have_their_own_order() {
        let words = ["Zürich", "Ärger", "Apfel", "apfel", "Ofen", "Öl", "zoo"];
        assert_eq!(
            sorted("de|||||", &words),
            "apfel Apfel Ärger Ofen Öl zoo Zürich"
        );
        assert_eq!(
            sorted("sv|||||", &words),
            "apfel Apfel Ofen zoo Zürich Ärger Öl"
        );
        assert_eq!(sorted("de|phonebk||||", &["Ad", "Äd", "Af"]), "Ad Äd Af");
        assert_eq!(sorted("da|||||", &["a", "A"]), "A a");
        assert_eq!(sorted("da|||false||", &["A", "a"]), "a A");
        assert_eq!(sorted("en||true|||", &["a10", "a9", "a1"]), "a1 a9 a10");
    }

    #[test]
    fn a_search_finds_what_a_dictionary_keeps_apart() {
        let same = |key: &str, a: &str, b: &str| {
            let collator = Collator::new(&format!("{key}|||base|")).unwrap();
            collator.compare(a, b) == Ordering::Equal
        };
        assert!(!same("cs|", "c", "č") && same("cs|search", "c", "č"));
        assert!(!same("de|", "ae", "ä") && same("de-AT|search", "ae", "ä"));
        assert!(!same("sv|search", "a", "ä"));
    }

    #[test]
    fn what_is_the_same_depends_on_what_is_asked() {
        let same = |sensitivity: &str, a: &str, b: &str| {
            let collator = Collator::new(&format!("en||||{sensitivity}|")).unwrap();
            collator.compare(a, b) == Ordering::Equal
        };
        let all = ["base", "accent", "case", "variant"];
        assert_eq!(all.map(|s| same(s, "a", "A")), [true, true, false, false]);
        assert_eq!(all.map(|s| same(s, "a", "á")), [true, false, true, false]);
        let ignoring = Collator::new("en|||||true").unwrap();
        assert_eq!(ignoring.compare("co-op", "coop"), Ordering::Equal);
        assert!(!ignores_punctuation("en"));
        assert!(ignores_punctuation("th"));
    }

    #[test]
    fn every_collation_that_is_offered_is_there() {
        for name in all() {
            assert!(
                OF_LANGUAGES
                    .iter()
                    .any(|(_, own)| own.contains(&&*name) || EVERYWHERE.contains(&&*name))
            );
        }
        // They differ from the usual order, or they were not found.
        assert_eq!(sorted("es|trad||||", &["cz", "ch"]), "cz ch");
        assert_eq!(sorted("es|||||", &["cz", "ch"]), "ch cz");
        assert_eq!(sorted("zh|||||", &["一", "丁", "阿"]), "阿 丁 一");
        assert_eq!(sorted("zh|stroke||||", &["阿", "丁", "一"]), "一 丁 阿");
    }
}
