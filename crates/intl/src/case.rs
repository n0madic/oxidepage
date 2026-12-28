//! Capital and small letters of the languages that have rules of their own.

use icu_casemap::CaseMapper;
use icu_locale::LanguageIdentifier;

/// Whether a language writes capitals or small letters of its own. Browsers
/// leave out Armenian, whose ligature `և` comes apart in two ways.
#[must_use]
pub fn has_own_rules(tag: &str) -> bool {
    matches!(tag.split('-').next(), Some("az" | "el" | "lt" | "tr"))
}

/// The text in capitals or small letters, as the language of a tag has them.
#[must_use]
pub fn change(tag: &str, text: &str, to_capitals: bool) -> Option<String> {
    let language = LanguageIdentifier::try_from_str(tag).ok()?;
    let mapper = CaseMapper::new();
    let changed = if to_capitals {
        mapper.uppercase_to_string(text, &language)
    } else {
        mapper.lowercase_to_string(text, &language)
    };
    Some(changed.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_go_by_the_language() {
        assert_eq!(change("tr", "i", true).as_deref(), Some("İ"));
        assert_eq!(change("tr", "I", false).as_deref(), Some("ı"));
        assert_eq!(change("el", "άδεια", true).as_deref(), Some("ΑΔΕΙΑ"));
        assert_eq!(change("en", "i", true).as_deref(), Some("I"));
        assert!(has_own_rules("az-Latn") && !has_own_rules("en"));
    }
}
