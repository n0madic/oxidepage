//! Text in parts, as `formatToParts` hands it out.

/// A piece of the result and what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub kind: &'static str,
    pub text: String,
    pub source: Source,
}

/// Which end of a range a piece belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Source {
    #[default]
    Shared,
    Start,
    End,
}

impl Source {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Start => "startRange",
            Self::End => "endRange",
        }
    }
}

/// Collects pieces, neighbours of one kind of literal text as one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Parts(pub Vec<Part>);

impl Parts {
    pub(crate) fn push(&mut self, kind: &'static str, text: &str) {
        if text.is_empty() {
            return;
        }
        if kind == "literal"
            && let Some(last) = self.0.last_mut()
            && last.kind == "literal"
            && last.source == Source::Shared
        {
            last.text.push_str(text);
            return;
        }
        self.0.push(Part {
            kind,
            text: text.to_owned(),
            source: Source::Shared,
        });
    }

    /// Adds a symbol. Spaces and marks of direction at its ends are none of it.
    pub(crate) fn push_trimmed(&mut self, kind: &'static str, text: &str) {
        let is_around = |c: char| {
            matches!(
                c,
                '\t' | '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2066}'..='\u{2069}'
            ) || c != '\n' && c.is_whitespace()
        };
        let trimmed = text.trim_matches(is_around);
        if trimmed.is_empty() {
            self.push("literal", text);
            return;
        }
        let start = text.len() - text.trim_start_matches(is_around).len();
        self.push("literal", &text[..start]);
        self.push(kind, trimmed);
        self.push("literal", &text[start + trimmed.len()..]);
    }

    pub(crate) fn append(&mut self, other: Self) {
        for part in other.0 {
            if part.source == Source::Shared {
                self.push(part.kind, &part.text);
            } else {
                self.0.push(part);
            }
        }
    }

    pub(crate) fn with_source(mut self, source: Source) -> Self {
        for part in &mut self.0 {
            part.source = source;
        }
        self
    }

    pub(crate) fn char_count(&self) -> usize {
        self.0.iter().map(|part| part.text.chars().count()).sum()
    }

    pub(crate) fn first_char(&self) -> Option<char> {
        self.0.first()?.text.chars().next()
    }

    pub(crate) fn last_char(&self) -> Option<char> {
        self.0.last()?.text.chars().next_back()
    }
}

impl std::fmt::Display for Parts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|part| f.write_str(&part.text))
    }
}
