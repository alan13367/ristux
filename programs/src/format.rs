//! Writes values in the way of `printf`.

/// What stands between `%` and the letter.
#[derive(Clone, Copy, Debug, Default)]
pub struct Spec {
    pub left: bool,
    pub plus: bool,
    pub space: bool,
    pub alternate: bool,
    pub zero: bool,
    pub width: usize,
    pub precision: Option<usize>,
}

/// More digits than this are never exact, and would only take memory.
const MOST_DIGITS: usize = 2000;

impl Spec {
    /// Reads one of the flags.
    pub fn set_flag(&mut self, flag: u8) -> bool {
        match flag {
            b'-' => self.left = true,
            b'+' => self.plus = true,
            b' ' => self.space = true,
            b'#' => self.alternate = true,
            b'0' => self.zero = true,
            _ => return false,
        }
        true
    }

    fn sign(&self, is_negative: bool) -> &'static str {
        match (is_negative, self.plus, self.space) {
            (true, ..) => "-",
            (_, true, _) => "+",
            (_, _, true) => " ",
            _ => "",
        }
    }

    /// Fills up to the width: with zeros behind the first `head` bytes, or with spaces.
    fn fill(&self, text: Vec<u8>, head: usize, with_zeros: bool) -> Vec<u8> {
        let len = String::from_utf8_lossy(&text).chars().count();
        let missing = self.width.saturating_sub(len);
        if missing == 0 {
            return text;
        }
        let mut filled = Vec::with_capacity(text.len() + missing);
        if self.left {
            filled.extend(&text);
            filled.resize(text.len() + missing, b' ');
        } else if with_zeros {
            filled.extend(&text[..head]);
            filled.resize(head + missing, b'0');
            filled.extend(&text[head..]);
        } else {
            filled.resize(missing, b' ');
            filled.extend(text);
        }
        filled
    }

    pub fn text(&self, text: &[u8]) -> Vec<u8> {
        let mut end = text.len();
        if let Some(most) = self.precision {
            end = 0;
            for _ in 0..most {
                if end >= text.len() {
                    break;
                }
                end += crate::regex::char_len(text, end);
            }
        }
        self.fill(text[..end].to_vec(), 0, false)
    }

    /// Writes a number for `d`, `i`, `u`, `o`, `x`, or `X`.
    pub fn integer(&self, letter: u8, value: i128) -> Vec<u8> {
        let size = value.unsigned_abs();
        let digits = match letter {
            b'o' => format!("{size:o}"),
            b'x' => format!("{size:x}"),
            b'X' => format!("{size:X}"),
            _ => size.to_string(),
        };
        let digits = match self.precision {
            Some(0) if size == 0 => String::new(),
            Some(least) => format!("{digits:0>width$}", width = least.min(MOST_DIGITS)),
            None => digits,
        };
        let mut text = match letter {
            b'd' | b'i' => String::from(self.sign(value < 0)),
            _ => String::new(),
        };
        if self.alternate && size != 0 {
            text += match letter {
                b'x' => "0x",
                b'X' => "0X",
                b'o' if !digits.starts_with('0') => "0",
                _ => "",
            };
        }
        let head = text.len();
        text += &digits;
        let with_zeros = self.zero && self.precision.is_none();
        self.fill(text.into_bytes(), head, with_zeros)
    }

    /// Writes a number for `f`, `e`, `g`, or `a`, and the same in capitals.
    pub fn float(&self, letter: u8, value: f64) -> Vec<u8> {
        let mut text = String::from(self.sign(value.is_sign_negative()));
        let size = value.abs();
        if !size.is_finite() {
            text += if size.is_nan() { "nan" } else { "inf" };
            if letter.is_ascii_uppercase() {
                text.make_ascii_uppercase();
            }
            return self.fill(text.into_bytes(), 0, false);
        }
        let head = text.len();
        let digits = self.precision.unwrap_or(6).min(MOST_DIGITS);
        match letter.to_ascii_lowercase() {
            b'f' => {
                text += &format!("{size:.digits$}");
                if self.alternate && digits == 0 {
                    text.push('.');
                }
            }
            b'e' => text += &exponential(size, digits, self.alternate).0,
            b'a' => text += &hexadecimal(size, self.precision),
            _ => {
                let digits = digits.max(1);
                let (long, exponent) = exponential(size, digits - 1, self.alternate);
                let mut short = if exponent < -4 || exponent >= digits as i32 {
                    long
                } else {
                    let digits = (digits as i32 - 1 - exponent) as usize;
                    format!("{size:.digits$}")
                };
                if !self.alternate && short.contains('.') {
                    let end = short.find('e').unwrap_or(short.len());
                    let exponent = short.split_off(end);
                    let short_len = short.trim_end_matches('0').trim_end_matches('.').len();
                    short.truncate(short_len);
                    short += &exponent;
                }
                text += &short;
            }
        }
        if letter.is_ascii_uppercase() {
            text.make_ascii_uppercase();
        }
        self.fill(text.into_bytes(), head, self.zero)
    }
}

/// Such as `1.5e+03`, together with the exponent.
fn exponential(size: f64, digits: usize, keeps_point: bool) -> (String, i32) {
    let text = format!("{size:.digits$e}");
    let (number, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let point = if keeps_point && digits == 0 { "." } else { "" };
    let sign = if exponent < 0 { '-' } else { '+' };
    let size = exponent.unsigned_abs();
    (format!("{number}{point}e{sign}{size:02}"), exponent)
}

fn hexadecimal(size: f64, precision: Option<usize>) -> String {
    let bits = size.to_bits();
    let mut exponent = (bits >> 52) as i32 - 1023;
    let mut digits = bits & ((1 << 52) - 1);
    let mut first = 1;
    if exponent == -1023 {
        (first, exponent) = if digits == 0 { (0, 0) } else { (0, -1022) };
    }
    if let Some(precision) = precision.filter(|digits| *digits < 13) {
        let shift = 52 - precision as u32 * 4;
        let whole = (first << 52) | digits;
        let half = 1 << (shift - 1);
        let mut rounded = whole >> shift;
        let rest = whole & ((1 << shift) - 1);
        if rest > half || rest == half && rounded & 1 == 1 {
            rounded += 1;
        }
        first = rounded >> (precision * 4);
        digits = rounded & ((1 << (precision * 4)) - 1);
        let point = if precision > 0 { "." } else { "" };
        let fraction = if precision > 0 {
            format!("{digits:0precision$x}")
        } else {
            String::new()
        };
        return format!("0x{first:x}{point}{fraction}p{exponent:+}");
    }
    let mut fraction = format!("{digits:013x}");
    match precision {
        Some(precision) => fraction = format!("{fraction:0<precision$}"),
        None => fraction.truncate(fraction.trim_end_matches('0').len()),
    }
    let point = if fraction.is_empty() { "" } else { "." };
    format!("0x{first}{point}{fraction}p{exponent:+}")
}

/// How many columns a text takes on a terminal. Characters of East Asia and pictures take two,
/// marks that belong to the character before none.
pub fn width_of(text: &str) -> usize {
    let width = |char: char| match char as u32 {
        0..0x300 => 1,
        0x300..0x370 | 0x200b..=0x200f | 0xfe00..=0xfe0f | 0x20d0..=0x20ff => 0,
        0x1100..=0x115f | 0x2e80..=0x303e | 0x3041..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff => {
            2
        }
        0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6 | 0x20000..=0x3fffd => 2,
        0x231a..=0x231b | 0x23e9..=0x23ec | 0x23f0 | 0x23f3 | 0x25fd..=0x25fe => 2,
        0x2614..=0x2615 | 0x2648..=0x2653 | 0x267f | 0x2693 | 0x26a1 | 0x26aa..=0x26ab => 2,
        0x26bd..=0x26be | 0x26c4..=0x26c5 | 0x26ce | 0x26d4 | 0x26ea | 0x26f2..=0x26f3 => 2,
        0x26f5 | 0x26fa | 0x26fd | 0x2705 | 0x270a..=0x270b | 0x2728 | 0x274c | 0x274e => 2,
        0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27b0 | 0x27bf | 0x2b1b..=0x2b1c => 2,
        0x2b50 | 0x2b55 | 0x1f004 | 0x1f0cf | 0x1f18e | 0x1f191..=0x1f19a => 2,
        0x1f200..=0x1f265 | 0x1f7e0..=0x1f7eb => 2,
        0x1f300..=0x1f64f | 0x1f680..=0x1f6ff | 0x1f900..=0x1f9ff | 0x1fa70..=0x1faff => 2,
        _ => 1,
    };
    text.chars().map(width).sum()
}

/// Reads a name in quotes, as `diff` and `git` write those with special characters. Also gives how
/// long the text was.
pub fn unquote_name(text: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut name = Vec::new();
    let mut at = 1;
    text.first().filter(|byte| **byte == b'"')?;
    loop {
        let byte = *text.get(at)?;
        at += 1;
        if byte == b'"' {
            return Some((name, at));
        }
        if byte != b'\\' {
            name.push(byte);
            continue;
        }
        let letter = *text.get(at)?;
        at += 1;
        name.push(match letter {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            b'0'..=b'3' => {
                let digits = str::from_utf8(text.get(at - 1..at + 2)?).ok()?;
                at += 2;
                u8::from_str_radix(digits, 8).ok()?
            }
            other => other,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(text: &str) -> (Spec, u8) {
        let mut spec = Spec::default();
        let mut rest = text.as_bytes();
        while let Some(flag) = rest.first()
            && spec.set_flag(*flag)
        {
            rest = &rest[1..];
        }
        let end = rest.len() - 1;
        let numbers = std::str::from_utf8(&rest[..end]).unwrap_or_default();
        let (width, precision) = match numbers.split_once('.') {
            Some((width, precision)) => (width, Some(precision.parse().unwrap_or(0))),
            None => (numbers, None),
        };
        spec.width = width.parse().unwrap_or(0);
        spec.precision = precision;
        (spec, rest[end])
    }

    #[test]
    fn numbers() {
        for (format, value, wanted) in [
            ("f", 3.14159, "3.141590"),
            (".2f", 2.675, "2.67"),
            (".0f", 2.5, "2"),
            ("8.3f", -1.5, "  -1.500"),
            ("08.3f", -1.5, "-001.500"),
            ("-8.1f", 1.5, "1.5     "),
            ("+f", 1.0, "+1.000000"),
            ("e", 12345.678, "1.234568e+04"),
            (".0e", 0.00015, "1e-04"),
            ("g", 100000.0, "100000"),
            ("g", 1000000.0, "1e+06"),
            ("g", 0.0001, "0.0001"),
            ("g", 0.00001, "1e-05"),
            ("g", 0.1 + 0.2, "0.3"),
            (".17g", 0.1, "0.10000000000000001"),
            ("G", 1e-10, "1E-10"),
            ("#g", 1.0, "1.00000"),
            ("g", 0.0, "0"),
            ("f", f64::INFINITY, "inf"),
            ("06f", f64::NEG_INFINITY, "  -inf"),
            ("a", 1.0, "0x1p+0"),
            ("a", 0.5, "0x1p-1"),
            (".1a", 1.99, "0x2.0p+0"),
        ] {
            let (spec, letter) = spec(format);
            let text = String::from_utf8(spec.float(letter, value)).unwrap_or_default();
            assert_eq!(text, wanted, "{format} {value}");
        }
        for (format, value, wanted) in [
            ("5d", 42, "   42"),
            ("-5d", 42, "42   "),
            ("05d", -42, "-0042"),
            (".4d", 42, "0042"),
            ("08.4d", 42, "    0042"),
            ("+d", 0, "+0"),
            ("#x", 255, "0xff"),
            ("#o", 8, "010"),
            ("X", 255, "FF"),
            ("#08x", 255, "0x0000ff"),
            (".0d", 0, ""),
        ] {
            let (spec, letter) = spec(format);
            let text = String::from_utf8(spec.integer(letter, value)).unwrap_or_default();
            assert_eq!(text, wanted, "{format} {value}");
        }
        assert_eq!(spec("5.2s").0.text("héé".as_bytes()), "   hé".as_bytes());
    }
}
