//! Where characters, words and sentences end (ECMA-402, section 19).

use icu_locale::LanguageIdentifier;
use icu_properties::CodePointMapData;
use icu_properties::props::WordBreak;
use icu_segmenter::options::{SentenceBreakOptions, WordBreakInvariantOptions, WordBreakOptions};
use icu_segmenter::{
    GraphemeClusterSegmenter, GraphemeClusterSegmenterBorrowed, SentenceSegmenter, WordSegmenter,
};

pub struct Segmenter(Kind);

enum Kind {
    Grapheme(GraphemeClusterSegmenterBorrowed<'static>),
    Word(Box<WordSegmenter>),
    Sentence(Box<SentenceSegmenter>),
}

/// The end of a piece, in units of UTF-16.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct End {
    pub at: usize,
    /// Whether the piece is a word and not what stands between words.
    pub is_word: bool,
}

impl Segmenter {
    /// Reads `locale|granularity`.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let (locale, granularity) = key.split_once('|')?;
        let language = LanguageIdentifier::try_from_str(locale).ok()?;
        Some(Self(match granularity {
            "grapheme" => Kind::Grapheme(GraphemeClusterSegmenter::new()),
            "word" => {
                let mut options = WordBreakOptions::default();
                options.content_locale = Some(&language);
                options.invariant_options = WordBreakInvariantOptions::default();
                Kind::Word(Box::new(if cfg!(feature = "words") {
                    WordSegmenter::try_new_dictionary(options).ok()?
                } else {
                    WordSegmenter::try_new_for_non_complex_scripts(options).ok()?
                }))
            }
            "sentence" => {
                let mut options = SentenceBreakOptions::default();
                options.content_locale = Some(&language);
                Kind::Sentence(Box::new(SentenceSegmenter::try_new(options).ok()?))
            }
            _ => return None,
        }))
    }

    /// The ends of all pieces of a text, which begins with one of them.
    #[must_use]
    pub fn ends(&self, text: &str) -> Vec<End> {
        let text: Vec<u16> = text.encode_utf16().collect();
        let end = |at| End { at, is_word: false };
        match &self.0 {
            Kind::Grapheme(segmenter) => segmenter.segment_utf16(&text).skip(1).map(end).collect(),
            Kind::Sentence(segmenter) => {
                let segmenter = segmenter.as_borrowed();
                segmenter.segment_utf16(&text).skip(1).map(end).collect()
            }
            Kind::Word(segmenter) => {
                let mut ends = Vec::new();
                let mut start = 0;
                for at in segmenter.as_borrowed().segment_utf16(&text).skip(1) {
                    push_words(&text[start..at], start, &mut ends);
                    start = at;
                }
                ends
            }
        }
    }
}

/// Adds the end of a piece that the rules of UAX 29 leave whole, and whether it
/// is a word: the library has a say of its own there, which goes by the last
/// character, or by one that came before the piece.
///
/// Browsers take syllables of Hangul for a script that has a dictionary, which
/// parts them from letters and digits next to them: `iPhone은` is two words.
///
/// Without the dictionaries (the feature `words`) the library leaves a text whole
/// that is in one of their scripts, however long. The rules by themselves end a
/// word at each character there, and so do we.
fn push_words(piece: &[u16], start: usize, ends: &mut Vec<End>) {
    let classes = CodePointMapData::<WordBreak>::new();
    let mut at = start;
    let mut is_word = false;
    let mut joiners = 0;
    let mut was_hangul = None;
    let mut was_unknown = false;
    let mut characters = GraphemeClusterSegmenter::new()
        .segment_utf16(piece)
        .peekable();
    for c in char::decode_utf16(piece.iter().copied()) {
        let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        let class = classes.get(c);
        // Of a script that has a dictionary. Marks have a class of their own.
        let is_unknown = class == WordBreak::Other && c.is_alphabetic();
        if !matches!(
            class,
            WordBreak::Extend | WordBreak::Format | WordBreak::ZWJ
        ) {
            let is_hangul = ('\u{ac00}'..='\u{d7a3}').contains(&c);
            let is_apart =
                !cfg!(feature = "words") && at > start && (is_unknown || was_unknown) && {
                    while characters.next_if(|end| start + end < at).is_some() {}
                    characters.peek().is_some_and(|end| start + end == at)
                };
            if is_apart || was_hangul.is_some_and(|was| was != is_hangul) {
                ends.push(End { at, is_word });
                (is_word, joiners) = (false, 0);
            }
            was_hangul = Some(is_hangul);
            was_unknown = is_unknown;
        }
        joiners += usize::from(class == WordBreak::ExtendNumLet);
        is_word |= joiners > 1
            || is_unknown
            || matches!(
                class,
                WordBreak::ALetter
                    | WordBreak::HebrewLetter
                    | WordBreak::Katakana
                    | WordBreak::Numeric
            );
        at += c.len_utf16();
    }
    ends.push(End { at, is_word });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(key: &str, text: &str) -> Vec<String> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut start = 0;
        let ends = Segmenter::new(key).unwrap().ends(text);
        ends.iter()
            .map(|end| {
                let piece = String::from_utf16(&units[start..end.at]).unwrap();
                start = end.at;
                if end.is_word {
                    format!("[{piece}]")
                } else {
                    piece
                }
            })
            .collect()
    }

    /// `intl.js` takes a long text apart piece by piece: from the last boundary
    /// it knows, and without the last ones it finds, which what comes behind the
    /// piece may still move.
    #[test]
    fn a_piece_at_a_time_gives_what_the_whole_does() {
        const UNSURE: usize = 4;
        // Smaller than there, for more seams.
        const PIECE: usize = 64;
        const TEXTS: [&str; 7] = [
            "我是中国人你好世界今天天气很好我们去公园玩吧中华人民共和国",
            "ភាសាខ្មែរជាភាសាផ្លូវការរបស់ប្រទេសកម្ពុជា ស្ត្រី",
            "Mr. Smith's dog, e.g. Rex, ran 3.5 miles... \"Really?\" he asked. ",
            "吾輩は猫である。名前はまだ無い。どこで生れたかとんと見当がつかぬ。",
            "ประเทศไทยมีประชากรจำนวนมากและภาษาไทยไม่มีการเว้นวรรคระหว่างคำ",
            "မြန်မာဘာသာစကားသည်မြန်မာနိုင်ငံ၏ရုံးသုံးဘာသာစကားဖြစ်သည်",
            "👨‍👩‍👧‍👦🇺🇦🇩🇪🇫🇷e\u{301}a\u{308}\u{323}각\u{1100}\u{1161}\u{11a8}\r\n",
        ];
        let mut seed = 7_usize;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345) & 0x7fff_ffff;
            (seed >> 8) % below
        };
        for text in TEXTS {
            let letters: Vec<char> = text.chars().collect();
            let mut long = String::new();
            while long.len() < 9000 {
                let from = random(letters.len());
                let to = (from + 1 + random(60)).min(letters.len());
                long.extend(&letters[from..to]);
            }
            let units: Vec<u16> = long.encode_utf16().collect();
            for granularity in ["grapheme", "word", "sentence"] {
                let segmenter = Segmenter::new(&format!("en|{granularity}")).unwrap();
                let whole = segmenter.ends(&long);
                let mut found: Vec<End> = Vec::new();
                let (mut from, mut size) = (0, PIECE);
                while from < units.len() {
                    let to = (from + size).min(units.len());
                    let mut ends = segmenter.ends(&String::from_utf16_lossy(&units[from..to]));
                    if to < units.len() {
                        ends.truncate(ends.len().saturating_sub(UNSURE));
                    }
                    size = if ends.is_empty() { size * 2 } else { PIECE };
                    found.extend(ends.iter().map(|end| End {
                        at: from + end.at,
                        ..*end
                    }));
                    from = found.last().map_or(0, |end| end.at);
                }
                assert_eq!(found, whole, "{granularity} of {text}");
            }
        }
    }

    #[test]
    fn texts_come_apart() {
        assert_eq!(
            pieces("en|grapheme", "e\u{301}👨‍👩‍👧!"),
            ["e\u{301}", "👨‍👩‍👧", "!"]
        );
        assert_eq!(
            pieces("en|word", "I can't, 3.5!"),
            ["[I]", " ", "[can't]", ",", " ", "[3.5]", "!"]
        );
        assert_eq!(pieces("hi|word", "नमस्ते।"), ["[नमस्ते]", "।"]);
        assert_eq!(
            pieces("en|sentence", "Is it? It is 3.5 so. Yes"),
            ["Is it? ", "It is 3.5 so. ", "Yes"]
        );
        assert!(pieces("en|word", "").is_empty());
    }

    #[cfg(feature = "words")]
    #[test]
    fn a_dictionary_knows_the_words() {
        assert_eq!(pieces("ja|word", "吾輩は猫"), ["[吾輩]", "[は]", "[猫]"]);
        assert_eq!(pieces("th|word", "ภาษาไทย"), ["[ภาษา]", "[ไทย]"]);
    }

    /// A character of theirs, marks and all, and nothing changes for others.
    #[cfg(not(feature = "words"))]
    #[test]
    fn without_a_dictionary_a_character_is_a_word() {
        assert_eq!(
            pieces("ja|word", "吾輩は、タワーabc猫"),
            ["[吾]", "[輩]", "[は]", "、", "[タワー]", "[abc]", "[猫]"]
        );
        assert_eq!(pieces("th|word", "ที่นี่ 5"), ["[ที่]", "[นี่]", " ", "[5]"]);
        assert_eq!(
            pieces("ko|word", "좋네요 can't"),
            ["[좋네요]", " ", "[can't]"]
        );
    }

    /// What browsers say, less the names of the rules.
    #[test]
    fn a_word_is_known_by_its_characters() {
        assert_eq!(
            pieces("ko|word", "iPhone은 3개"),
            ["[iPhone]", "[은]", " ", "[3]", "[개]"]
        );
        assert_eq!(pieces("en|word", "a🇺🇦 👦"), ["[a]", "🇺🇦", " ", "👦"]);
        assert_eq!(
            pieces("en|word", "_ __ a_1"),
            ["_", " ", "[__]", " ", "[a_1]"]
        );
        assert_eq!(
            pieces("en|word", "\u{301} ½ ٣٫٥"),
            ["\u{301}", " ", "½", " ", "[٣٫٥]"]
        );
    }
}
