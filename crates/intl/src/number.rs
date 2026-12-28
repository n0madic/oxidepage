//! Numbers, percentages and amounts of money (ECMA-402, section 16).
//!
//! The rules for what stands around the digits are those of ICU, which browsers
//! use: a pattern of CLDR, whose placeholders the symbols of the locale replace.

use icu_locale::Locale;
use icu_provider::prelude::*;

use crate::data::{self, Entries, SUPPLEMENT};
use crate::decimal::{Decimal, Mode, Number};
use crate::parts::{Parts, Source};
use crate::plural::{self, Category, Rules};

/// Which digits to keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Digits {
    min_whole: usize,
    min_fraction: i32,
    max_fraction: i32,
    min_significant: i32,
    max_significant: i32,
    by: Rounding,
    increment: u32,
    mode: Mode,
    /// Whether an integer is written without its zeros after the point.
    strip: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rounding {
    Fraction,
    Significant,
    MorePrecise,
    LessPrecise,
}

/// The words of an options key, one after the other.
pub(crate) struct Words<'a>(pub(crate) std::str::Split<'a, char>);

impl<'a> Words<'a> {
    pub(crate) fn new(key: &'a str) -> Self {
        Self(key.split('|'))
    }

    pub(crate) fn next(&mut self) -> Option<&'a str> {
        self.0.next()
    }

    /// Nothing is for what the way of rounding has no use for.
    fn number<T: std::str::FromStr + Default>(&mut self) -> Option<T> {
        match self.0.next()? {
            "" => Some(T::default()),
            text => text.parse().ok(),
        }
    }
}

impl Digits {
    /// `minimumIntegerDigits|minimumFractionDigits|maximumFractionDigits|
    /// minimumSignificantDigits|maximumSignificantDigits|type|roundingIncrement|
    /// roundingMode|trailingZeroDisplay`
    pub(crate) fn parse(words: &mut Words<'_>) -> Option<Self> {
        Some(Self {
            min_whole: words.number()?,
            min_fraction: words.number()?,
            max_fraction: words.number()?,
            min_significant: words.number()?,
            max_significant: words.number()?,
            by: match words.next()? {
                "fractionDigits" => Rounding::Fraction,
                "significantDigits" => Rounding::Significant,
                "morePrecision" => Rounding::MorePrecise,
                "lessPrecision" => Rounding::LessPrecise,
                _ => return None,
            },
            increment: words.number()?,
            mode: Mode::parse(words.next()?)?,
            strip: words.next()? == "stripIfInteger",
        })
    }

    /// Rounds, and says how many digits there have to be after the point.
    pub(crate) fn round(&self, number: &mut Decimal) -> usize {
        let significant = number.magnitude() - self.max_significant + 1;
        let fraction = -self.max_fraction;
        let by_significant = match self.by {
            Rounding::Fraction => false,
            Rounding::Significant => true,
            Rounding::MorePrecise => significant <= fraction,
            Rounding::LessPrecise => significant > fraction,
        };
        let digits = if by_significant {
            number.round(significant, 1, self.mode);
            self.min_significant - 1 - number.magnitude()
        } else {
            number.round(fraction, self.increment, self.mode);
            self.min_fraction
        };
        if self.strip && number.is_integer() {
            return 0;
        }
        usize::try_from(digits).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Decimal,
    Percent,
    Currency,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notation {
    Standard,
    Scientific,
    Engineering,
    CompactShort,
    CompactLong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignDisplay {
    Auto,
    Never,
    Always,
    ExceptZero,
    Negative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sign {
    None,
    Minus,
    Plus,
}

/// How to format numbers, ready for use.
pub struct NumberFormat {
    entries: Entries,
    digits: [char; 10],
    rules: Rules,
    style: Style,
    notation: Notation,
    keep: Digits,
    /// The digits in a group at the end, in the others, and how many there have
    /// to be before the first; `None` for no groups.
    grouping: Option<(usize, usize, usize)>,
    /// The greatest power of ten that compact notation has a pattern for.
    largest_compact: i32,
    sign: SignDisplay,
    pattern: Pattern,
    /// What stands for the currency, and what to say after the number instead.
    currency: String,
    currency_names: Option<Vec<(Category, Box<str>)>>,
}

/// A pattern of CLDR taken apart. What stands around the digits is still as it
/// was, quotes and placeholders included.
#[derive(Debug, Clone, Default)]
struct Pattern {
    positive: (String, String),
    negative: Option<(String, String)>,
    grouping: Option<(usize, usize)>,
    has_digits: bool,
}

impl Pattern {
    fn parse(text: &str) -> Self {
        let mut halves = split_unquoted(text, ';');
        let positive = halves.next().unwrap_or_default();
        let (start, end) = digits_of(positive);
        let digits = &positive[start..end];
        let whole = digits.split('.').next().unwrap_or_default();
        let groups: Vec<usize> = whole.split(',').map(str::len).collect();
        let around = |half: &str| {
            let (start, end) = digits_of(half);
            (half[..start].to_owned(), half[end..].to_owned())
        };
        Self {
            positive: around(positive),
            negative: halves.next().map(around),
            has_digits: end > start,
            grouping: match groups[..] {
                [] | [_] => None,
                [_, primary] => Some((primary, primary)),
                [.., secondary, primary] => Some((primary, secondary)),
            },
        }
    }
}

/// The two sides of a separator that is not in quotes.
fn split_unquoted(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let at = text.char_indices().find_map(|(at, c)| {
        quoted ^= c == '\'';
        (c == separator && !quoted).then_some(at)
    });
    let (first, second) = match at {
        Some(at) => (&text[..at], Some(&text[at + separator.len_utf8()..])),
        None => (text, None),
    };
    std::iter::once(first).chain(second)
}

/// Where the digits of a pattern begin and end.
fn digits_of(pattern: &str) -> (usize, usize) {
    let mut quoted = false;
    let mut range = None;
    for (at, c) in pattern.char_indices() {
        quoted ^= c == '\'';
        if !quoted && matches!(c, '#' | '0' | ',' | '.') {
            let start = range.map_or(at, |(start, _)| start);
            range = Some((start, at + 1));
        } else if range.is_some() {
            break;
        }
    }
    range.unwrap_or((pattern.len(), pattern.len()))
}

/// A number with everything around it still apart, which is what a range needs.
#[derive(PartialEq, Eq, Clone)]
struct Pieces {
    prefix: Parts,
    number: Parts,
    suffix: Parts,
    /// That of the whole amount, for the name of a currency.
    category: Category,
}

impl NumberFormat {
    /// Reads `locale|numberingSystem|style|currency|currencyDisplay|
    /// currencySign|notation|compactDisplay|useGrouping|signDisplay` and then
    /// the digits. The locale is the one that [`crate::locale::resolve`] says
    /// has the data.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let mut words = Words::new(key);
        let locale = words.next()?;
        let system = words.next()?;
        let style = match words.next()? {
            "decimal" => Style::Decimal,
            "percent" => Style::Percent,
            "currency" => Style::Currency,
            _ => return None,
        };
        let (currency, display) = (words.next()?, words.next()?);
        let accounting = words.next()? == "accounting";
        let notation = match (words.next()?, words.next()?) {
            ("standard", _) => Notation::Standard,
            ("scientific", _) => Notation::Scientific,
            ("engineering", _) => Notation::Engineering,
            ("compact", "long") => Notation::CompactLong,
            ("compact", _) => Notation::CompactShort,
            _ => return None,
        };
        let grouping = words.next()?;
        let sign = match words.next()? {
            "auto" => SignDisplay::Auto,
            "never" => SignDisplay::Never,
            "always" => SignDisplay::Always,
            "exceptZero" => SignDisplay::ExceptZero,
            "negative" => SignDisplay::Negative,
            _ => return None,
        };
        let keep = Digits::parse(&mut words)?;

        let mut entries = data::numbers(locale, system);
        let money = SUPPLEMENT
            .money
            .get(format!("{locale}/{currency}").as_str())
            .filter(|_| style == Style::Currency && display != "name");
        if let Some([pattern, decimal, group]) = money {
            for key in ["standard", "accounting"] {
                entries.insert(key, pattern);
            }
            for (key, symbol) in [("currency-decimal", decimal), ("currency-group", group)] {
                entries.insert(key, symbol);
            }
        }
        let rules = Rules::new(locale, false);
        let text = |key: &str| entries.get(key).copied().unwrap_or_default();
        let mut symbol = String::new();
        let mut currency_names = None;
        let pattern = match style {
            Style::Percent => text("percent-pattern"),
            Style::Currency if display == "name" => {
                currency_names = Some(currency_names_of(locale, currency, &entries, &rules));
                text("decimal-pattern")
            }
            Style::Currency => {
                let found = (display != "code")
                    .then(|| currency_symbol(locale, currency, display == "narrowSymbol"))
                    .flatten();
                symbol = found.unwrap_or_else(|| currency.to_owned());
                text(if accounting { "accounting" } else { "standard" })
            }
            Style::Decimal => text("decimal-pattern"),
        };
        let pattern = Pattern::parse(pattern);

        let min_group = text("min-group").parse().unwrap_or(1);
        let sizes = pattern
            .grouping
            .or_else(|| Pattern::parse(text("decimal-pattern")).grouping);
        let grouping = match (grouping, sizes) {
            ("false", _) => None,
            ("always", sizes) => sizes.or(Some((3, 3))).map(|(p, s)| (p, s, 1)),
            ("min2", Some((primary, secondary))) => Some((primary, secondary, min_group.max(2))),
            (_, Some((primary, secondary))) => Some((primary, secondary, min_group)),
            (_, None) => None,
        };
        let largest_compact = (15..24)
            .take_while(|power| entries.contains_key(format!("s{power}-other").as_str()))
            .last()
            .unwrap_or(14);
        Some(Self {
            largest_compact,
            digits: digits_of_system(system)?,
            rules,
            entries,
            style,
            notation,
            keep,
            grouping,
            sign,
            pattern,
            currency: symbol,
            currency_names,
        })
    }

    fn text(&self, key: &str) -> &'static str {
        self.entries.get(key).copied().unwrap_or_default()
    }

    /// Formats a number written as a script writes it; `None` if it is none or
    /// longer than we deal with.
    #[must_use]
    pub fn format(&self, number: &str) -> Option<Parts> {
        let pieces = self.pieces(&Number::parse(number)?, false);
        let category = pieces.category;
        Some(self.named(join(pieces), category))
    }

    /// Adds the name of the currency where it is to be a word.
    fn named(&self, amount: Parts, category: Category) -> Parts {
        match &self.currency_names {
            Some(names) => with_name(amount, plural::pick(names, category).unwrap_or("\u{1}")),
            None => amount,
        }
    }

    /// Formats a range. `None` as for one number, and if either end is no
    /// number at all.
    #[must_use]
    pub fn format_range(&self, start: &str, end: &str) -> Option<Parts> {
        let (start, end) = (Number::parse(start)?, Number::parse(end)?);
        if start == Number::Nan || end == Number::Nan {
            return None;
        }
        let mut first = self.pieces(&start, false);
        let mut second = self.pieces(&end, false);
        if first == second {
            let category = first.category;
            return Some(self.named(join(self.pieces(&start, true)), category));
        }
        let category = self.rules.range(first.category, second.category);
        // What both have around them is said once, unless it is one character.
        let around = |pieces: &Pieces| pieces.prefix.char_count() + pieces.suffix.char_count();
        let same = first.prefix == second.prefix && first.suffix == second.suffix;
        let once = same && around(&first) > 1;
        let repeated = !once && around(&first) + around(&second) > 0
            || matches!(self.notation, Notation::Scientific | Notation::Engineering);

        let mut parts = Parts::default();
        let mut after = Parts::default();
        if once {
            parts = std::mem::take(&mut first.prefix);
            after = std::mem::take(&mut second.suffix);
            first.suffix = Parts::default();
            second.prefix = Parts::default();
        }
        let mut between = self
            .text("/")
            .strip_prefix("{0}")
            .and_then(|rest| rest.strip_suffix("{1}"))
            .unwrap_or("–")
            .to_owned();
        if repeated {
            if !between.starts_with(char::is_whitespace) {
                between.insert(0, ' ');
            }
            if !between.ends_with(char::is_whitespace) {
                between.push(' ');
            }
        }
        parts.append(join(first).with_source(Source::Start));
        parts.push("literal", &between);
        parts.append(join(second).with_source(Source::End));
        parts.append(after);
        Some(self.named(parts, category))
    }

    fn pieces(&self, number: &Number, approximately: bool) -> Pieces {
        let mut number = number.clone();
        let mut exponent = 0;
        let mut min_fraction = 0;
        if let Number::Finite(decimal) = &mut number {
            if self.style == Style::Percent {
                decimal.scale(2);
            }
            (exponent, min_fraction) = self.round(decimal);
        }
        let sign = self.sign_of(&number);
        // A compact pattern goes by the digits one sees, the name of a currency
        // by the amount they stand for.
        let (seen, category) = match &number {
            Number::Finite(decimal) => {
                let mut amount = decimal.clone();
                amount.scale(exponent);
                let left = usize::try_from(exponent).unwrap_or(0);
                (
                    self.category(decimal, min_fraction, exponent),
                    self.category(&amount, min_fraction.saturating_sub(left), exponent),
                )
            }
            _ => (Category::Other, Category::Other),
        };

        // Compact notation has patterns of its own, which know nothing of signs
        // or percentages.
        let compact = match &number {
            Number::Finite(decimal) => self.compact_pattern(decimal, exponent, seen),
            _ => None,
        };
        let (pattern, is_compact) = match &compact {
            Some(pattern) => (pattern, true),
            None => (&self.pattern, false),
        };

        let mut digits = Parts::default();
        match &number {
            // The word says it all.
            _ if !pattern.has_digits => {}
            Number::Nan => digits.push("nan", self.text("nan")),
            Number::Infinite { .. } => digits.push("infinity", self.text("infinity")),
            Number::Finite(decimal) => {
                self.write_digits(decimal, min_fraction, &mut digits);
                if matches!(self.notation, Notation::Scientific | Notation::Engineering) {
                    digits.push_trimmed("exponentSeparator", self.text("exponent"));
                    if exponent < 0 {
                        digits.push_trimmed("exponentMinusSign", self.text("minus"));
                    }
                    let exponent = exponent.unsigned_abs().to_string();
                    let exponent: String = exponent.bytes().map(|b| self.digit(b - b'0')).collect();
                    digits.push("exponentInteger", &exponent);
                }
            }
        }

        let (mut prefix, mut suffix) = self.around(pattern, sign, approximately, is_compact);
        if self.style == Style::Percent
            && matches!(
                self.notation,
                Notation::CompactShort | Notation::CompactLong
            )
        {
            if is_compact {
                let (mut before, after) = self.around(&self.pattern, Sign::None, false, false);
                before.append(prefix);
                prefix = before;
                suffix.append(after);
            }
            // A unit like any other here, to browsers as well.
            for part in prefix.0.iter_mut().chain(&mut suffix.0) {
                if part.kind == "percentSign" {
                    part.kind = "unit";
                }
            }
        }
        space_currency(&mut prefix, &digits, &mut suffix);
        Pieces {
            prefix,
            number: digits,
            suffix,
            category,
        }
    }

    /// Scales and rounds as the notation wants it. Answers with the power of
    /// ten taken out and the count of digits needed after the point.
    pub(crate) fn round(&self, number: &mut Decimal) -> (i32, usize) {
        let exponent = self.exponent(number.magnitude());
        let mut scaled = number.clone();
        scaled.scale(-exponent);
        let min_fraction = self.keep.round(&mut scaled);
        // Rounding up to the next power of ten may call for another exponent.
        let magnitude = scaled.magnitude() + exponent;
        if !scaled.is_zero() && magnitude != number.magnitude() {
            let next = self.exponent(magnitude);
            if next != exponent {
                number.scale(-next);
                let min_fraction = self.keep.round(number);
                return (next, min_fraction);
            }
        }
        *number = scaled;
        (exponent, min_fraction)
    }

    fn exponent(&self, magnitude: i32) -> i32 {
        match self.notation {
            Notation::Standard => 0,
            Notation::Scientific => magnitude,
            Notation::Engineering => magnitude.div_euclid(3) * 3,
            Notation::CompactShort | Notation::CompactLong => {
                let power = magnitude.min(self.largest_compact);
                let Some(pattern) = self.compact_text(power, "other") else {
                    return 0;
                };
                let (start, end) = digits_of(pattern);
                let zeros = i32::try_from(end - start).unwrap_or(1);
                // Nothing but a zero says to write the number out.
                if zeros == i32::try_from(pattern.len()).unwrap_or(0) {
                    0
                } else {
                    power - zeros + 1
                }
            }
        }
    }

    fn compact_text(&self, power: i32, category: &str) -> Option<&'static str> {
        if power < 3 {
            return None;
        }
        let letter = match self.notation {
            Notation::CompactShort | Notation::CompactLong
                if self.style == Style::Currency && self.currency_names.is_none() =>
            {
                'c'
            }
            Notation::CompactShort => 's',
            Notation::CompactLong => 'l',
            _ => return None,
        };
        let find = |category: &str| {
            let key = format!("{letter}{power}-{category}");
            self.entries.get(key.as_str()).copied()
        };
        find(category).or_else(|| find("other"))
    }

    fn compact_pattern(
        &self,
        number: &Decimal,
        exponent: i32,
        category: Category,
    ) -> Option<Pattern> {
        if exponent == 0 {
            return None;
        }
        let power = (number.magnitude() + exponent).min(self.largest_compact);
        // French has a word for exactly one thousand.
        let one = number.is_one().then_some(1).and_then(|_| {
            let text = self.compact_text(power, "1")?;
            (Some(text) != self.compact_text(power, "other")).then_some(text)
        });
        let text = one.or_else(|| self.compact_text(power, category.name()))?;
        let mut pattern = Pattern::parse(text);
        // It has nothing on groups.
        pattern.grouping = None;
        Some(pattern)
    }

    fn category(&self, number: &Decimal, min_fraction: usize, exponent: i32) -> Category {
        let needed = self.currency_names.is_some()
            || matches!(
                self.notation,
                Notation::CompactShort | Notation::CompactLong
            );
        if !needed {
            return Category::Other;
        }
        self.rules.category(number, min_fraction, exponent)
    }

    fn sign_of(&self, number: &Number) -> Sign {
        let negative = number.is_negative();
        let zero = match number {
            Number::Finite(decimal) => decimal.is_zero(),
            Number::Nan => true,
            Number::Infinite { .. } => false,
        };
        let minus = if negative { Sign::Minus } else { Sign::None };
        match self.sign {
            SignDisplay::Never => Sign::None,
            SignDisplay::Auto => minus,
            SignDisplay::Always if !negative => Sign::Plus,
            SignDisplay::Always => Sign::Minus,
            SignDisplay::ExceptZero | SignDisplay::Negative if zero => Sign::None,
            SignDisplay::ExceptZero if !negative => Sign::Plus,
            SignDisplay::ExceptZero | SignDisplay::Negative => minus,
        }
    }

    fn digit(&self, digit: u8) -> char {
        self.digits.get(usize::from(digit)).copied().unwrap_or('0')
    }

    fn write_digits(&self, number: &Decimal, min_fraction: usize, to: &mut Parts) {
        let money = self.style == Style::Currency;
        let symbol = |usual: &str, of_money: &str| {
            self.entries
                .get(of_money)
                .filter(|_| money)
                .copied()
                .unwrap_or_else(|| self.text(usual))
        };
        let (whole, fraction) = number.write(self.keep.min_whole, min_fraction);
        let text = |digits: &[u8]| -> String { digits.iter().map(|d| self.digit(*d)).collect() };
        // The sizes of the groups from the back.
        let mut sizes = Vec::new();
        let mut left = whole.len();
        if let Some((primary, secondary, least)) = self.grouping
            && primary > 0
            && secondary > 0
            && left >= primary + least
        {
            sizes.push(primary);
            left -= primary;
            while left > secondary {
                sizes.push(secondary);
                left -= secondary;
            }
        }
        if left > 0 {
            sizes.push(left);
        }
        let mut at = 0;
        for size in sizes.into_iter().rev() {
            if at > 0 {
                to.push("group", symbol("group", "currency-group"));
            }
            to.push("integer", &text(&whole[at..at + size]));
            at += size;
        }
        if !fraction.is_empty() {
            to.push("decimal", symbol("decimal", "currency-decimal"));
            to.push("fraction", &text(&fraction));
        }
    }

    /// What stands before and after the digits.
    fn around(
        &self,
        pattern: &Pattern,
        sign: Sign,
        approximately: bool,
        compact: bool,
    ) -> (Parts, Parts) {
        let has = |side: &(String, String), sign: char| {
            [&side.0, &side.1]
                .into_iter()
                .any(|text| unquoted(text).any(|(c, quoted)| c == sign && !quoted))
        };
        let plus = sign == Sign::Plus && !has(&pattern.positive, '+');
        let negative = pattern.negative.as_ref().filter(|negative| {
            sign == Sign::Minus || has(negative, '-') && (plus || approximately)
        });
        let prepend = negative.is_none() && (sign == Sign::Minus || plus || approximately);
        let (prefix, suffix) = negative.unwrap_or(&pattern.positive);

        let mut signs = Vec::new();
        if approximately {
            signs.push(("approximatelySign", self.text("about")));
        }
        if plus {
            signs.push(("plusSign", self.text("plus")));
        } else if sign == Sign::Minus {
            signs.push(("minusSign", self.text("minus")));
        }
        let side = |text: &str, prepend: bool| {
            let mut parts = Parts::default();
            if prepend {
                for (kind, text) in &signs {
                    parts.push_trimmed(kind, text);
                }
            }
            let mut literal = String::new();
            let kind = if compact { "compact" } else { "literal" };
            for (c, quoted) in unquoted(text) {
                let symbols: &[(&'static str, &str)] = match c {
                    _ if quoted => &[],
                    '-' => &signs,
                    '+' => &[("plusSign", self.text("plus"))],
                    '%' => &[("percentSign", self.text("percent"))],
                    '¤' => &[("currency", &self.currency)],
                    _ => &[],
                };
                if symbols.is_empty() && (quoted || !matches!(c, '-' | '+' | '%' | '¤')) {
                    literal.push(c);
                    continue;
                }
                parts.push_trimmed(kind, &std::mem::take(&mut literal));
                for (kind, text) in symbols {
                    parts.push_trimmed(kind, text);
                }
            }
            parts.push_trimmed(kind, &literal);
            parts
        };
        (side(prefix, prepend), side(suffix, false))
    }
}

/// The characters of a pattern without the quotes, and which were in some.
fn unquoted(text: &str) -> impl Iterator<Item = (char, bool)> {
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    std::iter::from_fn(move || {
        loop {
            match chars.next()? {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    return Some(('\'', true));
                }
                '\'' => quoted = !quoted,
                c => return Some((c, quoted)),
            }
        }
    })
}

/// Letters of a currency and digits do not touch.
fn space_currency(prefix: &mut Parts, digits: &Parts, suffix: &mut Parts) {
    let touches = |symbol: Option<char>, digit: Option<char>| {
        symbol.is_some_and(|c| !is_symbol_or_space(c)) && digit.is_some_and(char::is_numeric)
    };
    if prefix.0.last().is_some_and(|part| part.kind == "currency")
        && touches(prefix.last_char(), digits.first_char())
    {
        prefix.push("literal", "\u{a0}");
    }
    if suffix.0.first().is_some_and(|part| part.kind == "currency")
        && touches(suffix.first_char(), digits.last_char())
    {
        let mut spaced = Parts::default();
        spaced.push("literal", "\u{a0}");
        spaced.append(std::mem::take(suffix));
        *suffix = spaced;
    }
}

fn is_symbol_or_space(c: char) -> bool {
    use icu_properties::CodePointMapData;
    use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    GeneralCategoryGroup::Symbol
        .union(GeneralCategoryGroup::Separator)
        .contains(category)
}

fn join(pieces: Pieces) -> Parts {
    let mut parts = pieces.prefix;
    parts.append(pieces.number);
    parts.append(pieces.suffix);
    parts
}

/// Puts an amount into the text that names its currency. The name itself is
/// between two marks.
fn with_name(amount: Parts, name: &str) -> Parts {
    let mut parts = Parts::default();
    let mut amount = Some(amount);
    let mut rest = name;
    while let Some(at) = rest.find(['\u{1}', '\u{2}']) {
        parts.push("literal", &rest[..at]);
        let marker = &rest[at..=at];
        rest = &rest[at + 1..];
        if marker == "\u{1}" {
            parts.append(amount.take().unwrap_or_default());
        } else if let Some(end) = rest.find('\u{2}') {
            parts.push("currency", &rest[..end]);
            rest = &rest[end + 1..];
        }
    }
    parts.push("literal", rest);
    parts
}

pub(crate) fn digits_of_system(system: &str) -> Option<[char; 10]> {
    let (_, digits) = SUPPLEMENT.digits.iter().find(|(name, _)| *name == system)?;
    digits.chars().collect::<Vec<_>>().try_into().ok()
}

/// The locale as a request to the data of the library.
pub(crate) fn data_locale(locale: &str) -> DataLocale {
    Locale::try_from_str(locale)
        .map(|locale| DataLocale::from(&locale))
        .unwrap_or_default()
}

fn currency_symbol(locale: &str, currency: &str, narrow: bool) -> Option<String> {
    use icu_experimental::dimension::provider::currency::symbols::CurrencySymbolsV1;
    let name = if narrow {
        format!("{currency}n")
    } else {
        currency.to_owned()
    };
    // The library does not have these, and would answer with another locale's.
    let codes = SUPPLEMENT.codes.get(locale).copied().unwrap_or_default();
    if codes.split(' ').any(|code| code == name) {
        return None;
    }
    let locale = data_locale(locale);
    let response: DataResponse<CurrencySymbolsV1> = icu_experimental::provider::Baked
        .load(DataRequest {
            id: DataIdentifierBorrowed::for_marker_attributes_and_locale(
                DataMarkerAttributes::try_from_str(&name).ok()?,
                &locale,
            ),
            ..Default::default()
        })
        .ok()?;
    let symbol = response.payload.get().as_str();
    (!symbol.is_empty()).then(|| symbol.to_owned())
}

/// By category, the text that an amount goes into.
fn currency_names_of(
    locale: &str,
    currency: &str,
    entries: &Entries,
    rules: &Rules,
) -> Vec<(Category, Box<str>)> {
    use icu_experimental::dimension::provider::currency::extended::CurrencyExtendedDataV1;
    let id = data_locale(locale);
    let load = |attributes| -> Option<DataResponse<CurrencyExtendedDataV1>> {
        icu_experimental::provider::Baked
            .load(DataRequest {
                id: DataIdentifierBorrowed::for_marker_attributes_and_locale(attributes, &id),
                ..Default::default()
            })
            .ok()
    };
    let response = if cfg!(feature = "currency-names") {
        DataMarkerAttributes::try_from_str(currency)
            .ok()
            .and_then(load)
    } else {
        None
    };
    let names = match &response {
        Some(response) => rules.texts(&response.payload.get().elements),
        None => vec![(Category::Other, currency.into())],
    };
    rules
        .categories()
        .map(|category| {
            let pattern = entries
                .get(format!("name-{}", category.name()).as_str())
                .or_else(|| entries.get("name-other"))
                .copied()
                .unwrap_or("{0} {1}");
            let name = plural::pick(&names, category).unwrap_or(currency);
            let text = pattern
                .replace("{0}", "\u{1}")
                .replace("{1}", &format!("\u{2}{name}\u{2}"));
            (category, text.into_boxed_str())
        })
        .collect()
}

/// How many digits a currency has after the point.
#[must_use]
pub fn currency_digits(currency: &str) -> u8 {
    SUPPLEMENT
        .fractions
        .get(currency)
        .or_else(|| SUPPLEMENT.fractions.get("DEFAULT"))
        .copied()
        .unwrap_or(2)
}

/// A number that a script has as text, as the methods here take one: exact, and
/// `NaN` for what is no number. `None` if it is longer than we deal with.
#[must_use]
pub fn numeral(text: &str) -> Option<String> {
    Some(match Number::from_literal(text)? {
        Number::Nan => "NaN".into(),
        Number::Infinite { negative: true } => "-Infinity".into(),
        Number::Infinite { negative: false } => "Infinity".into(),
        Number::Finite(decimal) => decimal.to_plain(0),
    })
}

/// The code of a currency as ISO 4217 writes it, `None` for what is none.
#[must_use]
pub fn currency_code(text: &str) -> Option<String> {
    (text.len() == 3 && text.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| text.to_ascii_uppercase())
}
