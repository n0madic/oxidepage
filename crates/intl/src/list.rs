//! Lists of things in a sentence (ECMA-402, section 14).

use std::fmt;

use icu_list::options::{ListFormatterOptions, ListLength};
use icu_list::{ListFormatter, ListFormatterPreferences, parts};
use icu_locale::Locale;
use writeable::{Part, PartsWrite, Writeable};

pub struct ListFormat(ListFormatter);

impl ListFormat {
    /// Reads `locale|type|style`.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let mut words = key.split('|');
        let locale = Locale::try_from_str(words.next()?).ok()?;
        let preferences = ListFormatterPreferences::from(&locale);
        let kind = words.next()?;
        let options = ListFormatterOptions::default().with_length(match words.next()? {
            "long" => ListLength::Wide,
            "short" => ListLength::Short,
            "narrow" => ListLength::Narrow,
            _ => return None,
        });
        match kind {
            "conjunction" => ListFormatter::try_new_and(preferences, options),
            "disjunction" => ListFormatter::try_new_or(preferences, options),
            "unit" => ListFormatter::try_new_unit(preferences, options),
            _ => return None,
        }
        .ok()
        .map(Self)
    }

    /// What stands before the first text, between each two of them and after the
    /// last.
    #[must_use]
    pub fn around(&self, texts: &[String]) -> Vec<String> {
        let mut sink = Sink {
            literals: vec![String::new()],
            is_literal: true,
        };
        // Writing into memory does not fail.
        let _ = self.0.format(texts.iter()).write_to_parts(&mut sink);
        sink.literals.resize(texts.len() + 1, String::new());
        sink.literals
    }
}

/// Keeps what is no element of the list.
struct Sink {
    literals: Vec<String>,
    is_literal: bool,
}

impl fmt::Write for Sink {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if let Some(literal) = self.literals.last_mut()
            && self.is_literal
        {
            literal.push_str(text);
        }
        Ok(())
    }
}

impl PartsWrite for Sink {
    type SubPartsWrite = Self;

    fn with_part(
        &mut self,
        part: Part,
        mut write: impl FnMut(&mut Self::SubPartsWrite) -> fmt::Result,
    ) -> fmt::Result {
        self.is_literal = part != parts::ELEMENT;
        let written = write(self);
        if !self.is_literal {
            self.literals.push(String::new());
            self.is_literal = true;
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(key: &str, texts: &[&str]) -> String {
        let texts: Vec<_> = texts.iter().map(|text| (*text).to_owned()).collect();
        let literals = ListFormat::new(key).unwrap().around(&texts);
        assert_eq!(literals.len(), texts.len() + 1);
        let texts = texts.iter().map(String::as_str).chain([""]);
        literals
            .iter()
            .zip(texts)
            .fold(String::new(), |list, (literal, text)| list + literal + text)
    }

    #[test]
    fn lists_read_as_in_the_language() {
        let three = ["A", "B", "C"];
        assert_eq!(list("en|conjunction|long", &three), "A, B, and C");
        assert_eq!(list("en-GB|conjunction|long", &three), "A, B and C");
        assert_eq!(list("de|disjunction|long", &three), "A, B oder C");
        assert_eq!(list("en|unit|narrow", &three), "A B C");
        assert_eq!(
            list("es|conjunction|long", &["agua", "hielo"]),
            "agua y hielo"
        );
        assert_eq!(
            list("es|conjunction|long", &["agua", "Irene"]),
            "agua e Irene"
        );
        assert_eq!(list("en|conjunction|long", &[]), "");
        assert_eq!(list("en|conjunction|long", &["A", ""]), "A and ");
    }
}
