//! Which form of a word a number takes (ECMA-402, section 17).

use icu_plurals::provider::PluralElementsPackedULE;
use icu_plurals::{PluralCategory, PluralOperands, PluralRuleType, RawPluralOperands};

use crate::data::SUPPLEMENT;
use crate::decimal::{Decimal, Number};
use crate::number::NumberFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Category {
    Zero,
    One,
    Two,
    Few,
    Many,
    Other,
}

impl Category {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Zero => "zero",
            Self::One => "one",
            Self::Two => "two",
            Self::Few => "few",
            Self::Many => "many",
            Self::Other => "other",
        }
    }

    fn of(category: PluralCategory) -> Self {
        match category {
            PluralCategory::Zero => Self::Zero,
            PluralCategory::One => Self::One,
            PluralCategory::Two => Self::Two,
            PluralCategory::Few => Self::Few,
            PluralCategory::Many => Self::Many,
            PluralCategory::Other => Self::Other,
        }
    }
}

/// The rules of a language.
pub(crate) struct Rules {
    /// Without any, everything is "other".
    rules: Option<icu_plurals::PluralRules>,
    language: String,
}

impl Rules {
    pub(crate) fn new(locale: &str, ordinal: bool) -> Self {
        let kind = if ordinal {
            PluralRuleType::Ordinal
        } else {
            PluralRuleType::Cardinal
        };
        // Rules are those of a language, whatever else a locale says. European
        // Portuguese is the one exception CLDR makes.
        let language = locale.split('-').next().unwrap_or_default();
        let of = match (language, ordinal) {
            _ if locale == "pt-PT" => locale,
            // The library leaves out the rules of these two, which are the
            // same as those of others.
            ("ff", false) => "hy",
            ("bal", false) => "bg",
            ("bal", true) => "vi",
            _ => language,
        };
        let rules = icu_locale::Locale::try_from_str(of)
            .ok()
            .and_then(|id| icu_plurals::PluralRules::try_new((&id).into(), kind.into()).ok());
        Self {
            rules,
            language: language.to_owned(),
        }
    }

    /// The category of a number written with so many digits after the point,
    /// that many powers of ten having been taken out of it.
    pub(crate) fn category(
        &self,
        number: &Decimal,
        min_fraction: usize,
        exponent: i32,
    ) -> Category {
        let operands = operands(number, min_fraction, exponent);
        self.of(operands)
    }

    fn of(&self, operands: PluralOperands) -> Category {
        self.rules.as_ref().map_or(Category::Other, |rules| {
            Category::of(rules.category_for(operands))
        })
    }

    /// The category of a range by those of its ends.
    pub(crate) fn range(&self, start: Category, end: Category) -> Category {
        let rule = format!("{}+{}=", start.name(), end.name());
        SUPPLEMENT
            .plural_ranges
            .get(self.language.as_str())
            .and_then(|rules| rules.split(' ').find_map(|r| r.strip_prefix(rule.as_str())))
            .and_then(PluralCategory::get_for_cldr_string)
            .map_or(end, Category::of)
    }

    pub(crate) fn categories(&self) -> impl Iterator<Item = Category> + '_ {
        let rules = self.rules.as_ref();
        let named = rules
            .into_iter()
            .flat_map(icu_plurals::PluralRules::categories);
        let none = rules.is_none().then_some(Category::Other);
        named.map(Category::of).chain(none)
    }

    /// Texts that go by category, taken out of the form the library keeps them
    /// in, which only answers for a number: so with a number of each category.
    pub(crate) fn texts<V>(&self, packed: &PluralElementsPackedULE<V>) -> Vec<(Category, Box<V>)>
    where
        V: zerovec::ule::VarULE + ?Sized,
    {
        let Some(rules) = &self.rules else {
            return vec![(Category::Other, packed.get_default().1.to_boxed())];
        };
        let mut texts = vec![(Category::Other, packed.get_default().1.to_boxed())];
        let whole = (0_u32..=200).chain([1_000_000]).map(PluralOperands::from);
        let tenths = (0_u64..20).map(|tenth| {
            PluralOperands::from(RawPluralOperands {
                i: tenth / 10,
                v: 1,
                w: usize::from(tenth % 10 != 0),
                f: tenth % 10,
                t: tenth % 10,
                c: 0,
            })
        });
        for operands in whole.chain(tenths) {
            let category = self.of(operands);
            if texts.iter().all(|(known, _)| *known != category) {
                texts.push((category, packed.get(operands, rules).1.to_boxed()));
            }
        }
        texts
    }
}

/// The text of a category, or the usual one.
pub(crate) fn pick<V: ?Sized>(texts: &[(Category, Box<V>)], category: Category) -> Option<&V> {
    let find = |wanted| texts.iter().find(|(category, _)| *category == wanted);
    find(category)
        .or_else(|| find(Category::Other))
        .map(|(_, text)| &**text)
}

fn operands(number: &Decimal, min_fraction: usize, exponent: i32) -> PluralOperands {
    // As ICU has it: the digits are those one sees, `1.2` of a million.
    let (before, after) = number.write(1, min_fraction);
    // The library keeps 18 digits of each, and marks where there were more.
    const KEPT: usize = 18;
    let value = |digits: &[u8]| {
        digits
            .iter()
            .fold(0_u64, |value, digit| value * 10 + u64::from(*digit))
    };
    let last = &before[before.len().saturating_sub(KEPT)..];
    let mut i = value(last);
    if before.len() > KEPT {
        i += 10_u64.pow(18);
    }
    let after = &after[..after.len().min(KEPT)];
    let without_zeros = after
        .iter()
        .rposition(|digit| *digit != 0)
        .map_or(0, |at| at + 1);
    PluralOperands::from(RawPluralOperands {
        i,
        v: after.len(),
        w: without_zeros,
        f: value(after),
        t: value(&after[..without_zeros]),
        c: usize::try_from(exponent).unwrap_or(0),
    })
}

/// The answers of `Intl.PluralRules`.
pub struct PluralRules {
    rules: Rules,
    /// Says how the number is written, which the category depends on.
    format: NumberFormat,
}

impl PluralRules {
    /// Reads `cardinal` or `ordinal` and then what [`NumberFormat::new`] does.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let (kind, format) = key.split_once('|')?;
        let locale = format.split('|').next()?;
        Some(Self {
            rules: Rules::new(locale, kind == "ordinal"),
            format: NumberFormat::new(format)?,
        })
    }

    #[must_use]
    pub fn select(&self, number: &str) -> Option<&'static str> {
        self.category(number).map(Category::name)
    }

    /// The category of a range; `None` if an end of it is no number.
    #[must_use]
    pub fn select_range(&self, start: &str, end: &str) -> Option<&'static str> {
        if start == "NaN" || end == "NaN" {
            return None;
        }
        let (first, second) = (self.category(start)?, self.category(end)?);
        // One number twice is that number.
        if self.format.format(start)? == self.format.format(end)? {
            return Some(first.name());
        }
        Some(self.rules.range(first, second).name())
    }

    pub(crate) fn category(&self, number: &str) -> Option<Category> {
        Some(match Number::parse(number)? {
            Number::Finite(mut number) => {
                let (exponent, min_fraction) = self.format.round(&mut number);
                // The rules are for the whole amount, not for the `1` that one
                // sees of a million.
                number.scale(exponent);
                let hidden = usize::try_from(exponent).unwrap_or(0);
                let min_fraction = min_fraction.saturating_sub(hidden);
                self.rules.category(&number, min_fraction, exponent)
            }
            _ => Category::Other,
        })
    }

    /// The categories there are, in the order of CLDR.
    #[must_use]
    pub fn categories(&self) -> Vec<&'static str> {
        let mut categories: Vec<_> = self.rules.categories().collect();
        categories.sort_unstable();
        categories.into_iter().map(Category::name).collect()
    }
}
