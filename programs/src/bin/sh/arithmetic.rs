//! Calculates with whole numbers.

/// Gives and changes the values of variables. The index is the text between `[` and `]`.
pub trait Access {
    fn get(&mut self, name: &str, index: Option<&[u8]>) -> Result<Vec<u8>, String>;
    fn set(&mut self, name: &str, index: Option<&[u8]>, value: i64) -> Result<(), String>;
}

struct Calculation<'a> {
    text: &'a [u8],
    at: usize,
    access: &'a mut dyn Access,
    /// How many parts surround this one whose value nobody needs.
    skipped: usize,
    depth: usize,
}

struct Target<'a> {
    name: &'a str,
    index: Option<&'a [u8]>,
}

const ASSIGNMENTS: &[&str] = &[
    "<<=", ">>=", "**=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "=",
];

/// The signs between two values, and how strong they bind.
const OPERATORS: &[(&str, u8)] = &[
    ("**", 12),
    ("<<", 9),
    (">>", 9),
    ("<=", 8),
    (">=", 8),
    ("==", 7),
    ("!=", 7),
    ("&&", 3),
    ("||", 2),
    ("*", 11),
    ("/", 11),
    ("%", 11),
    ("+", 10),
    ("-", 10),
    ("<", 8),
    (">", 8),
    ("&", 6),
    ("^", 5),
    ("|", 4),
];

/// Calculates an expression. An empty one is 0.
pub fn calculate(text: &[u8], access: &mut dyn Access, depth: usize) -> Result<i64, String> {
    let mut calculation = Calculation {
        text,
        at: 0,
        access,
        skipped: 0,
        depth,
    };
    calculation.skip_blanks();
    if calculation.at == text.len() {
        return Ok(0);
    }
    let value = calculation.all()?;
    calculation.skip_blanks();
    if calculation.at < text.len() {
        return Err(calculation.error("syntax error in expression"));
    }
    Ok(value)
}

impl<'a> Calculation<'a> {
    fn error(&self, message: &str) -> String {
        let rest = &self.text[self.at.min(self.text.len())..];
        format!(
            "{}: {message} (error token is \"{}\")",
            String::from_utf8_lossy(self.text).trim(),
            String::from_utf8_lossy(rest)
        )
    }

    fn skip_blanks(&mut self) {
        while self.text.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }

    fn rest(&self) -> &'a [u8] {
        &self.text[self.at..]
    }

    fn takes(&mut self, sign: &str) -> bool {
        self.skip_blanks();
        let is_there = self.rest().starts_with(sign.as_bytes());
        self.at += if is_there { sign.len() } else { 0 };
        is_there
    }

    fn all(&mut self) -> Result<i64, String> {
        let mut value = self.assignment()?;
        while self.takes(",") {
            value = self.assignment()?;
        }
        Ok(value)
    }

    /// The variable that comes next, if there is one.
    fn target(&mut self) -> Result<Option<Target<'a>>, String> {
        self.skip_blanks();
        let rest = self.rest();
        let len = crate::parse::name_len(rest);
        if len == 0 {
            return Ok(None);
        }
        let name = std::str::from_utf8(&rest[..len]).unwrap_or_default();
        self.at += len;
        let mut index = None;
        if rest.get(len) == Some(&b'[') {
            let mut depth = 0;
            let end = rest[len..].iter().position(|byte| {
                depth += match byte {
                    b'[' => 1,
                    b']' => -1,
                    _ => 0,
                };
                depth == 0
            });
            let Some(end) = end else {
                return Err(self.error("bad array subscript"));
            };
            index = Some(&rest[len + 1..len + end]);
            self.at += end + 1;
        }
        Ok(Some(Target { name, index }))
    }

    fn get(&mut self, target: &Target<'_>) -> Result<i64, String> {
        if self.skipped > 0 {
            return Ok(0);
        }
        let text = self.access.get(target.name, target.index)?;
        let text = text.trim_ascii();
        if text.is_empty() {
            return Ok(0);
        }
        // Most values are numbers, and others are expressions again.
        if let Some(value) = simple_number(text) {
            return Ok(value);
        }
        if self.depth > 100 {
            return Err(self.error("expression recursion level exceeded"));
        }
        calculate(text, self.access, self.depth + 1)
    }

    fn set(&mut self, target: &Target<'_>, value: i64) -> Result<(), String> {
        match self.skipped {
            0 => self.access.set(target.name, target.index, value),
            _ => Ok(()),
        }
    }

    fn assignment(&mut self) -> Result<i64, String> {
        self.depth += 1;
        if self.depth > 500 {
            return Err(self.error("expression recursion level exceeded"));
        }
        let value = self.assignment_inside();
        self.depth -= 1;
        value
    }

    fn assignment_inside(&mut self) -> Result<i64, String> {
        let start = self.at;
        if let Some(target) = self.target()? {
            self.skip_blanks();
            let rest = self.rest();
            let sign = ASSIGNMENTS
                .iter()
                .find(|sign| rest.starts_with(sign.as_bytes()));
            if let Some(sign) = sign.filter(|_| !rest.starts_with(b"==")) {
                self.at += sign.len();
                let right = self.assignment()?;
                let value = match sign.strip_suffix('=') {
                    None | Some("") => right,
                    Some(operator) => {
                        let left = self.get(&target)?;
                        self.apply(operator, left, right)?
                    }
                };
                self.set(&target, value)?;
                return Ok(value);
            }
        }
        self.at = start;
        self.condition()
    }

    fn condition(&mut self) -> Result<i64, String> {
        let condition = self.binary(2)?;
        if !self.takes("?") {
            return Ok(condition);
        }
        self.skipped += usize::from(condition == 0);
        let yes = self.assignment()?;
        self.skipped -= usize::from(condition == 0);
        if !self.takes(":") {
            return Err(self.error("`:' expected for conditional expression"));
        }
        self.skipped += usize::from(condition != 0);
        let no = self.assignment()?;
        self.skipped -= usize::from(condition != 0);
        Ok(if condition != 0 { yes } else { no })
    }

    fn binary(&mut self, least: u8) -> Result<i64, String> {
        let mut left = self.unary()?;
        loop {
            self.skip_blanks();
            let rest = self.rest();
            let found = OPERATORS
                .iter()
                .find(|(sign, _)| rest.starts_with(sign.as_bytes()));
            let Some((sign, strength)) = found.copied().filter(|(_, strength)| *strength >= least)
            else {
                return Ok(left);
            };
            // Such as `+=`, which has no target here.
            if !matches!(sign, "<=" | ">=" | "==" | "!=")
                && rest.get(sign.len()) == Some(&b'=')
                && rest.get(sign.len() + 1) != Some(&b'=')
            {
                return Err(self.error("attempted assignment to non-variable"));
            }
            self.at += sign.len();
            let is_decided = sign == "&&" && left == 0 || sign == "||" && left != 0;
            self.skipped += usize::from(is_decided);
            // Powers bind to the right, and all others to the left.
            let right = self.binary(if sign == "**" { strength } else { strength + 1 });
            self.skipped -= usize::from(is_decided);
            left = self.apply(sign, left, right?)?;
        }
    }

    fn apply(&self, sign: &str, left: i64, right: i64) -> Result<i64, String> {
        Ok(match sign {
            "+" => left.wrapping_add(right),
            "-" => left.wrapping_sub(right),
            "*" => left.wrapping_mul(right),
            "/" | "%" if right == 0 && self.skipped > 0 => 0,
            "/" | "%" if right == 0 => return Err(self.error("division by 0")),
            "/" => left.wrapping_div(right),
            "%" => left.wrapping_rem(right),
            "**" if right < 0 => return Err(self.error("exponent less than 0")),
            "**" => {
                let (mut result, mut base, mut exponent) = (1_i64, left, right);
                while exponent > 0 {
                    if exponent & 1 == 1 {
                        result = result.wrapping_mul(base);
                    }
                    base = base.wrapping_mul(base);
                    exponent >>= 1;
                }
                result
            }
            "<<" => left.wrapping_shl(right as u32),
            ">>" => left.wrapping_shr(right as u32),
            "&" => left & right,
            "|" => left | right,
            "^" => left ^ right,
            "<" => i64::from(left < right),
            ">" => i64::from(left > right),
            "<=" => i64::from(left <= right),
            ">=" => i64::from(left >= right),
            "==" => i64::from(left == right),
            "!=" => i64::from(left != right),
            "&&" => i64::from(left != 0 && right != 0),
            _ => i64::from(left != 0 || right != 0),
        })
    }

    fn unary(&mut self) -> Result<i64, String> {
        self.depth += 1;
        if self.depth > 500 {
            return Err(self.error("expression recursion level exceeded"));
        }
        let value = self.unary_inside();
        self.depth -= 1;
        value
    }

    fn unary_inside(&mut self) -> Result<i64, String> {
        for (sign, step) in [("++", 1), ("--", -1)] {
            let start = self.at;
            if self.takes(sign) {
                if let Some(target) = self.target()? {
                    let value = self.get(&target)?.wrapping_add(step);
                    self.set(&target, value)?;
                    return Ok(value);
                }
                // Two signs, such as in `--5`.
                self.at = start;
            }
        }
        if self.takes("!") {
            return Ok(i64::from(self.unary()? == 0));
        }
        if self.takes("~") {
            return Ok(!self.unary()?);
        }
        if self.takes("+") {
            return self.unary();
        }
        if self.takes("-") {
            return Ok(self.unary()?.wrapping_neg());
        }
        if self.takes("(") {
            let value = self.all()?;
            return match self.takes(")") {
                true => Ok(value),
                false => Err(self.error("missing `)'")),
            };
        }
        if let Some(target) = self.target()? {
            let value = self.get(&target)?;
            for (sign, step) in [("++", 1), ("--", -1)] {
                if self.takes(sign) {
                    self.set(&target, value.wrapping_add(step))?;
                    break;
                }
            }
            return Ok(value);
        }
        self.number()
    }

    fn number(&mut self) -> Result<i64, String> {
        self.skip_blanks();
        let rest = self.rest();
        let is_part =
            |byte: &&u8| byte.is_ascii_alphanumeric() || matches!(byte, b'#' | b'@' | b'_');
        let len = rest.iter().take_while(is_part).count();
        if len == 0 {
            return Err(self.error("syntax error: operand expected"));
        }
        let text = &rest[..len];
        let (base, digits) = match text {
            [b'0', b'x' | b'X', digits @ ..] => (16, digits),
            [b'0', digits @ ..] if !digits.is_empty() && !text.contains(&b'#') => (8, digits),
            _ => match text.iter().position(|byte| *byte == b'#') {
                Some(at) => {
                    let base = simple_number(&text[..at]).filter(|base| (2..=64).contains(base));
                    let base = base.ok_or_else(|| self.error("invalid arithmetic base"))?;
                    (base, &text[at + 1..])
                }
                None => (10, text),
            },
        };
        let mut value = 0_i64;
        for byte in digits {
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'z' => byte - b'a' + 10,
                b'A'..=b'Z' if base <= 36 => byte - b'A' + 10,
                b'A'..=b'Z' => byte - b'A' + 36,
                b'@' => 62,
                _ => 63,
            };
            if i64::from(digit) >= base {
                return Err(self.error("value too great for base"));
            }
            value = value.wrapping_mul(base).wrapping_add(i64::from(digit));
        }
        self.at += len;
        Ok(value)
    }
}

/// A number in the usual form, without a sign that means another base.
fn simple_number(text: &[u8]) -> Option<i64> {
    let digits = text.strip_prefix(b"-").unwrap_or(text);
    let is_simple = digits.len() < 19
        && !digits.is_empty()
        && digits.iter().all(u8::is_ascii_digit)
        && (digits.len() == 1 || digits[0] != b'0');
    if !is_simple {
        return None;
    }
    let value = digits
        .iter()
        .fold(0, |value, digit| value * 10 + i64::from(digit - b'0'));
    Some(if digits.len() < text.len() {
        -value
    } else {
        value
    })
}
