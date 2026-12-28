//! A decimal number of any length, and rounding it as ECMA-402 has it.

use std::cmp::Ordering;

/// More digits than this are refused: the time of everything that goes over
/// them is outside of what the time limit of a script can stop.
const MAX_DIGITS: usize = 32_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Ceil,
    Floor,
    Expand,
    Trunc,
    HalfCeil,
    HalfFloor,
    HalfExpand,
    HalfTrunc,
    HalfEven,
}

impl Mode {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "ceil" => Self::Ceil,
            "floor" => Self::Floor,
            "expand" => Self::Expand,
            "trunc" => Self::Trunc,
            "halfCeil" => Self::HalfCeil,
            "halfFloor" => Self::HalfFloor,
            "halfExpand" => Self::HalfExpand,
            "halfTrunc" => Self::HalfTrunc,
            "halfEven" => Self::HalfEven,
            _ => return None,
        })
    }

    /// Whether to go away from zero, for what is left over compared to half.
    fn is_away(self, half: Ordering, negative: bool, odd: bool) -> bool {
        match self {
            Self::Ceil => !negative,
            Self::Floor => negative,
            Self::Expand => true,
            Self::Trunc => false,
            _ if half != Ordering::Equal => half == Ordering::Greater,
            Self::HalfCeil => !negative,
            Self::HalfFloor => negative,
            Self::HalfExpand => true,
            Self::HalfTrunc => false,
            Self::HalfEven => odd,
        }
    }
}

/// `0.d₁d₂d₃… × 10^point`, without zeros at either end. Zero has no digits.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Decimal {
    pub(crate) negative: bool,
    digits: Vec<u8>,
    point: i32,
}

/// What a caller may ask to have formatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Number {
    Finite(Decimal),
    Infinite { negative: bool },
    Nan,
}

impl Number {
    /// Reads `NaN`, `-Infinity`, `12.5e-3`; `None` for anything else and for
    /// what is too long.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (negative, unsigned) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        Some(match unsigned {
            "NaN" => Self::Nan,
            "Infinity" => Self::Infinite { negative },
            _ => Self::Finite(Decimal::parse(unsigned, negative)?),
        })
    }

    /// Reads what a script converts to a number, without losing a digit: spaces
    /// at the ends, `0x1F`, `.5`. What means nothing is not a number; `None` is
    /// for what is too long.
    pub(crate) fn from_literal(text: &str) -> Option<Self> {
        let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if text.is_empty() {
            return Some(Self::Finite(Decimal::default()));
        }
        let radix = match text.get(..2) {
            Some("0x" | "0X") => 16,
            Some("0o" | "0O") => 8,
            Some("0b" | "0B") => 2,
            _ => 10,
        };
        if radix != 10 {
            return Decimal::from_radix(&text[2..], radix);
        }
        let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
        let is_number = unsigned == "Infinity"
            || unsigned.starts_with(|c: char| c.is_ascii_digit() || c == '.')
                && unsigned.parse::<f64>().is_ok();
        if !is_number {
            return Some(Self::Nan);
        }
        // Beyond the range of a script's numbers it is what they make of it.
        let negative = text.starts_with('-');
        match unsigned.parse::<f64>() {
            Ok(value) if value.is_infinite() => Some(Self::Infinite { negative }),
            Ok(0.0) => Some(Self::Finite(Decimal {
                negative,
                ..Decimal::default()
            })),
            _ => Decimal::parse(unsigned, negative).map(Self::Finite),
        }
    }

    pub(crate) fn is_negative(&self) -> bool {
        match self {
            Self::Finite(decimal) => decimal.negative,
            Self::Infinite { negative } => *negative,
            Self::Nan => false,
        }
    }
}

impl Decimal {
    fn from_radix(text: &str, radix: u32) -> Option<Number> {
        if text.is_empty() || !text.chars().all(|c| c.is_digit(radix)) {
            return Some(Number::Nan);
        }
        // Past the greatest number there is, 1024 bits long, it is infinite.
        let text = text.trim_start_matches('0');
        if text.len() > 1024 {
            return Some(Number::Infinite { negative: false });
        }
        let mut digits = vec![0u8; 1];
        for digit in text.chars().filter_map(|c| c.to_digit(radix)) {
            let mut carry = digit;
            for place in digits.iter_mut().rev() {
                carry += u32::from(*place) * radix;
                *place = (carry % 10) as u8;
                carry /= 10;
            }
            while carry > 0 {
                digits.insert(0, (carry % 10) as u8);
                carry /= 10;
            }
        }
        let point = i32::try_from(digits.len()).ok()?;
        let decimal = Self::from_digits(digits, point, false);
        Some(match decimal.to_plain(0).parse::<f64>() {
            Ok(value) if value.is_infinite() => Number::Infinite { negative: false },
            _ => Number::Finite(decimal),
        })
    }

    fn parse(text: &str, negative: bool) -> Option<Self> {
        let (mantissa, exponent) = match text.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => {
                // Far out of reach either way, but not a mistake.
                let exponent = exponent.strip_prefix('+').unwrap_or(exponent);
                (mantissa, exponent.parse::<i32>().ok()?)
            }
            None => (text, 0),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if whole.len() + fraction.len() == 0 || whole.len() + fraction.len() > MAX_DIGITS {
            return None;
        }
        let digits: Option<Vec<u8>> = whole
            .bytes()
            .chain(fraction.bytes())
            .map(|b| b.is_ascii_digit().then(|| b - b'0'))
            .collect();
        let point = exponent.checked_add(i32::try_from(whole.len()).ok()?)?;
        let decimal = Self::from_digits(digits?, point, negative);
        // The zeros in between are digits as well once it is written out.
        let written = usize::try_from(decimal.point.abs()).ok()?;
        (written + decimal.digits.len() <= MAX_DIGITS).then_some(decimal)
    }

    fn from_digits(mut digits: Vec<u8>, mut point: i32, negative: bool) -> Self {
        let zeros = digits.iter().take_while(|digit| **digit == 0).count();
        digits.drain(..zeros);
        point -= i32::try_from(zeros).unwrap_or(0);
        while digits.last() == Some(&0) {
            digits.pop();
        }
        if digits.is_empty() {
            point = 0;
        }
        Self {
            negative,
            digits,
            point,
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    pub(crate) fn is_one(&self) -> bool {
        self.digits == [1] && self.point == 1
    }

    /// The power of ten of the first digit; 0 for zero.
    pub(crate) fn magnitude(&self) -> i32 {
        if self.is_zero() { 0 } else { self.point - 1 }
    }

    pub(crate) fn is_integer(&self) -> bool {
        i32::try_from(self.digits.len()).is_ok_and(|len| len <= self.point) || self.is_zero()
    }

    pub(crate) fn scale(&mut self, power: i32) {
        if !self.is_zero() {
            self.point += power;
        }
    }

    /// The digit before 10^`power`.
    fn digit(&self, power: i32) -> u8 {
        usize::try_from(self.point - 1 - power)
            .ok()
            .and_then(|at| self.digits.get(at))
            .copied()
            .unwrap_or(0)
    }

    /// Rounds to a multiple of `increment` × 10^`position`.
    pub(crate) fn round(&mut self, position: i32, increment: u32, mode: Mode) {
        let increment = increment.max(1);
        let kept = usize::try_from(self.point - position).unwrap_or(0);
        if increment == 1 && kept >= self.digits.len() {
            return;
        }
        // The last few digits of the part that is kept say what is over; the
        // increments ECMA-402 knows go into a million evenly, even twice.
        let tail = (0..6).rev().fold(0_u32, |tail, at| {
            tail * 10 + u32::from(self.digit(position + at))
        });
        let over = tail % increment;
        let odd = (tail / increment) % 2 == 1;
        // What is behind that, against a half and against nothing.
        let next = self.digit(position - 1);
        let after = kept
            .checked_add(1)
            .is_some_and(|from| self.digits.len() > from && self.point >= position)
            || (self.point < position && !self.is_zero());
        let nothing = next == 0 && !after;
        if over == 0 && nothing {
            return;
        }
        let half = (over * 2).cmp(&increment);
        let half = match half {
            Ordering::Equal if nothing => Ordering::Equal,
            Ordering::Equal | Ordering::Greater => Ordering::Greater,
            Ordering::Less if over * 2 + 1 == increment => next.cmp(&5).then(if after {
                Ordering::Greater
            } else {
                Ordering::Equal
            }),
            Ordering::Less => Ordering::Less,
        };
        let away = mode.is_away(half, self.negative, odd);
        let mut whole: Vec<u8> = (0..kept)
            .map(|at| self.digits.get(at).copied().unwrap_or(0))
            .collect();
        // Down by what is over, then up by one step.
        let mut borrow = over;
        for digit in whole.iter_mut().rev() {
            if borrow == 0 {
                break;
            }
            let take = u8::try_from(borrow % 10).unwrap_or(0);
            borrow /= 10;
            if *digit < take {
                *digit += 10;
                borrow += 1;
            }
            *digit -= take;
        }
        if away {
            let mut carry = increment;
            for digit in whole.iter_mut().rev() {
                if carry == 0 {
                    break;
                }
                let sum = carry + u32::from(*digit);
                *digit = u8::try_from(sum % 10).unwrap_or(0);
                carry = sum / 10;
            }
            while carry > 0 {
                whole.insert(0, u8::try_from(carry % 10).unwrap_or(0));
                carry /= 10;
            }
        }
        let point = position + i32::try_from(whole.len()).unwrap_or(0);
        *self = Self::from_digits(whole, point, self.negative);
    }

    /// The digits before and after the point, with at least so many of each.
    pub(crate) fn write(&self, min_whole: usize, min_fraction: usize) -> (Vec<u8>, Vec<u8>) {
        let whole = usize::try_from(self.point).unwrap_or(0);
        let mut before: Vec<u8> = vec![0; min_whole.saturating_sub(whole)];
        before.extend((0..whole).map(|at| self.digits.get(at).copied().unwrap_or(0)));
        let mut after = vec![0; usize::try_from(-self.point).unwrap_or(0)];
        after.extend(self.digits.iter().skip(whole));
        if self.is_zero() {
            after.clear();
        }
        after.resize(after.len().max(min_fraction), 0);
        (before, after)
    }

    /// As a script would write it.
    pub(crate) fn to_plain(&self, min_fraction: usize) -> String {
        let (whole, fraction) = self.write(1, min_fraction);
        let mut text = String::with_capacity(whole.len() + fraction.len() + 2);
        if self.negative {
            text.push('-');
        }
        text.extend(whole.iter().map(|digit| char::from(b'0' + digit)));
        if !fraction.is_empty() {
            text.push('.');
            text.extend(fraction.iter().map(|digit| char::from(b'0' + digit)));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimal(text: &str) -> Decimal {
        match Number::parse(text) {
            Some(Number::Finite(decimal)) => decimal,
            other => panic!("{text}: {other:?}"),
        }
    }

    fn rounded(text: &str, position: i32, increment: u32, mode: Mode) -> String {
        let mut decimal = decimal(text);
        decimal.round(position, increment, mode);
        decimal.to_plain(0)
    }

    #[test]
    fn reads_what_a_script_writes() {
        for (text, plain) in [
            ("0", "0"),
            ("00120.0500", "120.05"),
            ("1.5e3", "1500"),
            ("12e-4", "0.0012"),
            ("1e+21", "1000000000000000000000"),
        ] {
            assert_eq!(decimal(text).to_plain(0), plain);
        }
        assert!(decimal("-0").negative);
        for text in [
            "",
            "x",
            "1e99999",
            "1e-99999",
            "1.2.3",
            "0x10",
            "1e99999999999",
        ] {
            assert_eq!(Number::parse(text), None, "{text}");
        }
        assert!(Number::parse(&"9".repeat(MAX_DIGITS + 1)).is_none());
    }

    #[test]
    fn rounds_every_way() {
        use Mode::*;
        for (mode, answers) in [
            (Ceil, ["2", "3", "3", "-1", "-2"]),
            (Floor, ["1", "2", "2", "-2", "-3"]),
            (Expand, ["2", "3", "3", "-2", "-3"]),
            (Trunc, ["1", "2", "2", "-1", "-2"]),
            (HalfCeil, ["2", "3", "2", "-1", "-2"]),
            (HalfFloor, ["1", "2", "2", "-2", "-3"]),
            (HalfExpand, ["2", "3", "2", "-2", "-3"]),
            (HalfTrunc, ["1", "2", "2", "-1", "-2"]),
            (HalfEven, ["2", "2", "2", "-2", "-2"]),
        ] {
            let texts = ["1.5", "2.5", "2.4", "-1.5", "-2.5"];
            assert_eq!(
                texts.map(|text| rounded(text, 0, 1, mode)),
                answers,
                "{mode:?}"
            );
        }
        assert_eq!(rounded("999.96", -1, 1, HalfExpand), "1000");
        assert_eq!(rounded("0.004", -2, 1, HalfExpand), "0");
        assert_eq!(rounded("0.006", -2, 1, HalfExpand), "0.01");
        assert_eq!(rounded("0.0006", -2, 1, Expand), "0.01");
        assert_eq!(rounded("4", 1, 1, HalfExpand), "0");
        assert_eq!(rounded("6", 1, 1, HalfExpand), "10");
        assert_eq!(rounded("1.24", -2, 5, HalfExpand), "1.25");
        assert_eq!(rounded("1.225", -2, 5, HalfExpand), "1.25");
        assert_eq!(rounded("1.2249", -2, 5, HalfExpand), "1.2");
        assert_eq!(rounded("1.225", -2, 5, HalfEven), "1.2");
        assert_eq!(rounded("6000", 0, 5000, HalfExpand), "5000");
        assert_eq!(rounded("7500", 0, 5000, HalfEven), "10000");
        assert_eq!(rounded("11000", 0, 2000, HalfEven), "12000");
        assert_eq!(rounded("9999", 0, 2500, HalfExpand), "10000");
    }
}
