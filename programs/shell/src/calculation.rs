//! What the calculator and the launcher understand, such as `2 (3 + 4)^2`.

use ristux_language::tr;
use std::f64::consts::{E, PI};

/// More digits than these are the noise of numbers with a point.
const DIGITS: usize = 13;
/// So that many brackets cannot use up the stack.
const DEEPEST: usize = 64;

struct Reader<'a> {
    rest: &'a str,
    last: f64,
    depth: usize,
}

type Result<T = f64> = std::result::Result<T, String>;

/// Calculates. `ans` is the last result.
pub fn calculate(text: &str, last: f64) -> Result {
    let mut reader = Reader {
        rest: text,
        last,
        depth: 0,
    };
    let value = reader.sum()?;
    match reader.peek() {
        None if value.is_finite() => Ok(value),
        None if value.is_nan() => Err(tr!("this has no result").into()),
        None => Err(tr!("this is too large").into()),
        Some(')') => Err("a ( is missing".into()),
        Some(sign) => Err(tr!("{} does not fit here", sign)),
    }
}

impl Reader<'_> {
    fn peek(&mut self) -> Option<char> {
        self.rest = self.rest.trim_start();
        self.rest.chars().next()
    }

    /// Takes the next sign if it is one of these.
    fn take(&mut self, signs: &[char]) -> Option<char> {
        let sign = self.peek().filter(|sign| signs.contains(sign))?;
        self.rest = &self.rest[sign.len_utf8()..];
        Some(sign)
    }

    fn sum(&mut self) -> Result {
        let mut value = self.product()?;
        while let Some(sign) = self.take(&['+', '-', '\u{2212}']) {
            let other = self.product()?;
            value += if sign == '+' { other } else { -other };
        }
        Ok(value)
    }

    fn product(&mut self) -> Result {
        let mut value = self.signed()?;
        loop {
            if self.take(&['*', '×', '·']).is_some() {
                value *= self.signed()?;
            } else if self.take(&['/', '÷', ':']).is_some() {
                let other = self.signed()?;
                if other == 0.0 {
                    return Err(tr!("nothing can be divided by 0").into());
                }
                value /= other;
            } else if self
                .peek()
                .is_some_and(|it| it == '(' || it.is_alphabetic())
            {
                // `2 (3 + 4)` and `2 pi`
                value *= match self.word() == "mod" {
                    true => {
                        self.rest = &self.rest[3..];
                        let other = self.signed()?;
                        value = value.rem_euclid(other);
                        continue;
                    }
                    false => self.power()?,
                };
            } else {
                return Ok(value);
            }
        }
    }

    fn signed(&mut self) -> Result {
        match self.take(&['-', '\u{2212}', '+']) {
            Some('+') => self.deeper(Self::signed),
            Some(_) => Ok(-self.deeper(Self::signed)?),
            None => self.power(),
        }
    }

    fn deeper(&mut self, read: impl FnOnce(&mut Self) -> Result) -> Result {
        self.depth += 1;
        if self.depth > DEEPEST {
            return Err(tr!("this has too many brackets").into());
        }
        let value = read(self);
        self.depth -= 1;
        value
    }

    fn power(&mut self) -> Result {
        let mut value = self.value()?;
        while let Some(sign) = self.take(&['%', '!', '²', '³']) {
            value = match sign {
                '%' => value / 100.0,
                '!' => factorial(value)?,
                '²' => value * value,
                _ => value * value * value,
            };
        }
        // `2^3^2` is `2^9`, and `2^-1` is a half.
        match self.take(&['^']) {
            Some(_) => Ok(value.powf(self.deeper(Self::signed)?)),
            None => Ok(value),
        }
    }

    /// The letters that come next.
    fn word(&self) -> &str {
        let end = self.rest.find(|it: char| !it.is_alphabetic());
        &self.rest[..end.unwrap_or(self.rest.len())]
    }

    fn value(&mut self) -> Result {
        if self.take(&['(']).is_some() {
            let value = self.deeper(Self::sum)?;
            // The one at the end may still be missing while somebody types.
            return match self.peek() {
                None => Ok(value),
                _ if self.take(&[')']).is_some() => Ok(value),
                Some(sign) => Err(tr!("{} does not fit here", sign)),
            };
        }
        if self.take(&['√']).is_some() {
            return Ok(self.deeper(Self::power)?.sqrt());
        }
        let Some(first) = self.peek() else {
            return Err(tr!("something is missing at the end").into());
        };
        if first.is_ascii_digit() || matches!(first, '.' | ',') {
            return self.number();
        }
        if !first.is_alphabetic() {
            return Err(tr!("{} does not fit here", first));
        }
        let word = self.word().to_owned();
        self.rest = &self.rest[word.len()..];
        let function: fn(f64) -> f64 = match &*word.to_lowercase() {
            "pi" | "π" => return Ok(PI),
            "e" => return Ok(E),
            "ans" => return Ok(self.last),
            "sqrt" => f64::sqrt,
            "sin" => f64::sin,
            "cos" => f64::cos,
            "tan" => f64::tan,
            "asin" => f64::asin,
            "acos" => f64::acos,
            "atan" => f64::atan,
            "ln" => f64::ln,
            "log" => f64::log10,
            "exp" => f64::exp,
            "abs" => f64::abs,
            "round" => f64::round,
            "floor" => f64::floor,
            "ceil" => f64::ceil,
            "deg" => f64::to_degrees,
            "rad" => f64::to_radians,
            _ => return Err(tr!("{} is not known", word)),
        };
        Ok(function(self.deeper(Self::power)?))
    }

    fn number(&mut self) -> Result {
        for (start, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
            let Some(rest) = self.rest.strip_prefix(start) else {
                continue;
            };
            let end = rest.find(|it: char| !it.is_digit(radix));
            let (digits, rest) = rest.split_at(end.unwrap_or(rest.len()));
            let value = u64::from_str_radix(digits, radix);
            self.rest = rest;
            return value
                .map(|value| value as f64)
                .map_err(|_| tr!("{}{} is no number", start, digits));
        }
        let is_digit = |it: char| it.is_ascii_digit() || matches!(it, '.' | ',');
        let mut end = self
            .rest
            .find(|it| !is_digit(it))
            .unwrap_or(self.rest.len());
        // `1e6`, but not `2 e`.
        let after = &self.rest[end..];
        if let Some(power) = after.strip_prefix(['e', 'E']) {
            let sign = power.starts_with(['+', '-']) as usize;
            let digits = &power[sign..];
            let len = digits.find(|it: char| !it.is_ascii_digit());
            let len = len.unwrap_or(digits.len());
            if len > 0 {
                end += 1 + sign + len;
            }
        }
        let (number, rest) = self.rest.split_at(end);
        self.rest = rest;
        // Half of the world writes a comma.
        let number = number.replace(',', ".");
        number.parse().map_err(|_| tr!("{} is no number", number))
    }
}

fn factorial(value: f64) -> Result {
    if value < 0.0 || value.fract() != 0.0 {
        return Err("! needs a whole number".into());
    }
    if value > 170.0 {
        return Err(tr!("this is too large").into());
    }
    Ok((1..=value as u32).map(f64::from).product())
}

/// The result as people write it, without the noise at the end.
pub fn shown(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let short = format!("{value:.*e}", DIGITS - 1);
    let (digits, power) = short.split_once('e').unwrap_or((&short, "0"));
    let power: i32 = power.parse().unwrap_or(0);
    let rounded: f64 = short.parse().unwrap_or(value);
    if (-7..16).contains(&power) {
        return format!("{rounded}");
    }
    let digits = digits.trim_end_matches('0').trim_end_matches('.');
    format!("{digits}e{power}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_calculates_as_people_expect() {
        for (text, result) in [
            ("1 + 2 * 3", "7"),
            ("(1 + 2) * 3", "9"),
            ("2 (3 + 4)^2", "98"),
            ("-2^2", "-4"),
            ("2^3^2", "512"),
            ("2^-1", "0.5"),
            ("0.1 + 0.2", "0.3"),
            ("1,5 * 2", "3"),
            ("10 / 4", "2.5"),
            ("50% * 80", "40"),
            ("5!", "120"),
            ("√16 + 1", "5"),
            ("sqrt(2)^2", "2"),
            ("2 pi", "6.28318530718"),
            ("17 mod 5", "2"),
            ("-17 mod 5", "3"),
            ("cos pi", "-1"),
            ("0xff + 0b11", "258"),
            ("1e3 + 1", "1001"),
            ("2 e", "5.436563656918"),
            ("ans * 2", "84"),
            ("(1 + 2", "3"),
            ("1 / 3", "0.3333333333333"),
            ("2^64", "1.844674407371e19"),
            ("10^-9", "1e-9"),
            ("100000 * 100000", "10000000000"),
            ("6 ÷ 2 × 3 − 1", "8"),
        ] {
            assert_eq!(
                calculate(text, 42.0).map(shown),
                Ok(result.into()),
                "{text}"
            );
        }
    }

    #[test]
    fn mistakes_have_a_reason() {
        for (text, reason) in [
            ("1 +", "something is missing at the end"),
            ("", "something is missing at the end"),
            ("1 / 0", "nothing can be divided by 0"),
            ("1 + 2)", "a ( is missing"),
            ("foo(2)", "foo is not known"),
            ("1..2", "1..2 is no number"),
            ("√(-1)", "this has no result"),
            ("10^999", "this is too large"),
            ("1.5!", "! needs a whole number"),
            ("$5", "$ does not fit here"),
            ("0x", "0x is no number"),
        ] {
            assert_eq!(calculate(text, 0.0), Err(reason.into()), "{text}");
        }
        assert!(calculate(&"(".repeat(100_000), 0.0).is_err());
        assert!(calculate(&"-".repeat(100_000), 0.0).is_err());
    }
}
