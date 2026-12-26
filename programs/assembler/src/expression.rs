//! Numbers, symbols, and what can be calculated with them.

use iced_x86::Register;

use crate::names;

/// A symbol, and the kind of its address, such as `gotpcrel`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub name: String,
    pub modifier: Option<String>,
}

/// A number, or a distance from a symbol, perhaps to another one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Value {
    pub plus: Option<Reference>,
    pub minus: Option<String>,
    pub constant: i128,
}

impl Value {
    pub fn number(constant: i128) -> Self {
        Self {
            constant,
            ..Self::default()
        }
    }

    pub fn symbol(name: impl Into<String>) -> Self {
        Self {
            plus: Some(Reference {
                name: name.into(),
                modifier: None,
            }),
            ..Self::default()
        }
    }

    pub fn as_number(&self) -> Option<i128> {
        (self.plus.is_none() && self.minus.is_none()).then_some(self.constant)
    }

    pub fn add(mut self, other: Self) -> Result<Self, String> {
        if let Some(reference) = other.plus {
            if self.minus.as_ref() == Some(&reference.name) && reference.modifier.is_none() {
                self.minus = None;
            } else if self.plus.is_none() {
                self.plus = Some(reference);
            } else {
                return Err("two symbols cannot be added".into());
            }
        }
        if let Some(name) = other.minus {
            if (self.plus.as_ref()).is_some_and(|plus| plus.name == name && plus.modifier.is_none())
            {
                self.plus = None;
            } else if self.minus.is_none() {
                self.minus = Some(name);
            } else {
                return Err("two symbols cannot be subtracted".into());
            }
        }
        self.constant += other.constant;
        Ok(self)
    }

    fn negate(self) -> Result<Self, String> {
        if (self.plus.as_ref()).is_some_and(|plus| plus.modifier.is_some()) {
            return Err("such an address cannot be subtracted".into());
        }
        Ok(Self {
            plus: self.minus.map(|name| Reference {
                name,
                modifier: None,
            }),
            minus: self.plus.map(|plus| plus.name),
            constant: -self.constant,
        })
    }
}

/// What an expression is in an operand: registers can be part of an address.
#[derive(Clone, Debug, Default)]
pub struct Sum {
    pub registers: Vec<(Register, i128)>,
    pub value: Value,
    /// There were brackets, so that it is the address of a place in memory.
    pub is_address: bool,
    /// `offset` was in front of the symbol.
    pub is_offset: bool,
    pub segment: Option<Register>,
}

impl Sum {
    fn number(&self) -> Option<i128> {
        if !self.registers.is_empty() || self.is_address {
            return None;
        }
        self.value.as_number()
    }

    fn add(mut self, other: Self) -> Result<Self, String> {
        for (register, times) in other.registers {
            match self
                .registers
                .iter_mut()
                .find(|(known, _)| *known == register)
            {
                Some((_, known)) => *known += times,
                None => self.registers.push((register, times)),
            }
        }
        self.value = self.value.add(other.value)?;
        self.is_address |= other.is_address;
        self.is_offset |= other.is_offset;
        self.segment = self.segment.or(other.segment);
        Ok(self)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Number(i128),
    Name(String),
    /// `"..."`: contents of a string, or a name with unusual characters.
    Text(Vec<u8>),
    /// `1b` or `1f`: the last or the next label with this number.
    Near(u32, bool),
    Sign(&'static str),
}

const SIGNS: [&str; 34] = [
    "<<", ">>", "==", "!=", "<>", "<=", ">=", "&&", "||", "+", "-", "*", "/", "%", "&", "|", "^",
    "~", "!", "<", ">", "=", "(", ")", "[", "]", "{", "}", ",", ":", "$", "@", "?", "\\",
];

pub fn tokens(line: &str) -> Result<Vec<Token>, String> {
    let mut found = Vec::new();
    let mut rest = line.trim_start();
    while let Some(first) = rest.chars().next() {
        let (token, length) = if first == '"' {
            text(rest)?
        } else if first == '\'' {
            character(rest)?
        } else if first.is_ascii_digit() {
            number(rest)?
        } else if is_name_start(first) {
            let end = rest.find(|c| !is_in_name(c)).unwrap_or(rest.len());
            (Token::Name(rest[..end].into()), end)
        } else {
            let sign = (SIGNS.iter().find(|sign| rest.starts_with(**sign)))
                .ok_or_else(|| format!("unexpected character '{first}'"))?;
            (Token::Sign(sign), sign.len())
        };
        found.push(token);
        rest = rest[length..].trim_start();
    }
    Ok(found)
}

pub fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c, '_' | '.') || !c.is_ascii()
}

pub fn is_in_name(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '$'
}

fn number(text: &str) -> Result<(Token, usize), String> {
    let end = text
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(text.len());
    let word = text[..end].to_ascii_lowercase();
    let wrong = || format!("'{}' is not a number", &text[..end]);
    let parse = |digits: &str, radix| i128::from_str_radix(digits, radix).ok();
    let digits = word.trim_end_matches(['b', 'f']);
    if digits.len() + 1 == word.len()
        && let Ok(label) = digits.parse()
    {
        return Ok((Token::Near(label, word.ends_with('f')), end));
    }
    // `{1to8}` says how often a value is used.
    if word.starts_with("1to") {
        return Ok((Token::Name(word), end));
    }
    let value = if let Some(digits) = word.strip_prefix("0x") {
        parse(digits, 16)
    } else if let Some(digits) = word.strip_prefix("0b") {
        parse(digits, 2)
    } else if let Some(digits) = word.strip_suffix('h') {
        parse(digits, 16)
    } else if word.len() > 1 && word.starts_with('0') {
        parse(word.strip_prefix("0o").unwrap_or(&word), 8)
    } else {
        // `1ull` and the like, as in the headers of C.
        parse(word.trim_end_matches(['u', 'l']), 10)
    };
    Ok((Token::Number(value.ok_or_else(wrong)?), end))
}

fn character(text: &str) -> Result<(Token, usize), String> {
    let mut chars = text.char_indices().skip(1);
    let (_, mut c) = chars.next().ok_or("a character is missing after '")?;
    if c == '\\' {
        c = match chars.next().ok_or("a character is missing after \\")?.1 {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            '0' => '\0',
            other => other,
        };
    }
    let end = match chars.next() {
        Some((at, '\'')) => at + 1,
        Some((at, _)) => at,
        None => text.len(),
    };
    Ok((Token::Number(i128::from(u32::from(c))), end))
}

fn text(source: &str) -> Result<(Token, usize), String> {
    let bytes = source.as_bytes();
    let mut contents = Vec::new();
    let mut at = 1;
    loop {
        let byte = *bytes.get(at).ok_or("a \" is missing at the end")?;
        at += 1;
        if byte == b'"' {
            return Ok((Token::Text(contents), at));
        }
        if byte != b'\\' {
            contents.push(byte);
            continue;
        }
        let escaped = *bytes.get(at).ok_or("a \" is missing at the end")?;
        at += 1;
        contents.push(match escaped {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 8,
            b'f' => 12,
            b'x' | b'X' => {
                let digits = (bytes[at..].iter()).take_while(|byte| byte.is_ascii_hexdigit());
                let end = at + digits.count();
                // As in C, all digits belong to it, and the last ones count.
                let digits = &source[end.saturating_sub(2).max(at)..end];
                at = end;
                u8::from_str_radix(digits, 16).map_err(|_| "digits are missing after \\x")?
            }
            b'0'..=b'7' => {
                let digits = bytes[at - 1..].iter().take(3);
                let count = digits
                    .take_while(|byte| (b'0'..=b'7').contains(byte))
                    .count();
                let value = u32::from_str_radix(&source[at - 1..at - 1 + count], 8);
                at += count - 1;
                value.map_err(|error| error.to_string())? as u8
            }
            other => other,
        });
    }
}

/// What an expression needs to know about the rest of the program.
pub trait Symbols {
    /// The value of a symbol that was set to one.
    fn set_value(&self, name: &str) -> Option<Value>;
    /// A name for the current place.
    fn here(&mut self) -> String;
    /// The name of a label that is only a number.
    fn near(&self, label: u32, is_ahead: bool) -> Result<String, String>;
}

pub struct Parser<'a> {
    pub tokens: &'a [Token],
    pub at: usize,
    /// In an operand in the syntax of Intel, where words can be registers and operators.
    pub is_intel: bool,
    pub symbols: &'a mut dyn Symbols,
}

impl Parser<'_> {
    pub fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    pub fn is_sign(&self, sign: &str) -> bool {
        matches!(self.peek(), Some(Token::Sign(found)) if *found == sign)
    }

    pub fn take_sign(&mut self, sign: &str) -> bool {
        let is_there = self.is_sign(sign);
        self.at += usize::from(is_there);
        is_there
    }

    pub fn expect(&mut self, sign: &str) -> Result<(), String> {
        match self.take_sign(sign) {
            true => Ok(()),
            false => Err(format!("'{sign}' is missing")),
        }
    }

    /// The next word, without a difference between large and small letters.
    pub fn word(&self) -> Option<String> {
        match self.peek() {
            Some(Token::Name(name)) => Some(name.to_ascii_lowercase()),
            _ => None,
        }
    }

    pub fn is_at_end(&self) -> bool {
        self.at >= self.tokens.len()
    }

    pub fn finish(&self) -> Result<(), String> {
        match self.is_at_end() {
            true => Ok(()),
            false => Err("there is something after the end of this".into()),
        }
    }

    /// An expression without registers.
    pub fn value(&mut self) -> Result<Value, String> {
        let sum = self.sum()?;
        match sum.registers.is_empty() && !sum.is_address {
            true => Ok(sum.value),
            false => Err("a register cannot be used here".into()),
        }
    }

    pub fn number(&mut self) -> Result<i128, String> {
        (self.value()?.as_number()).ok_or_else(|| "the value has to be known here".into())
    }

    pub fn sum(&mut self) -> Result<Sum, String> {
        self.binary(0)
    }

    /// The next operator and how strongly it binds. Assemblers do not agree with C, except in
    /// operands in the syntax of Intel.
    fn operator(&self) -> Option<(&'static str, u32)> {
        let sign = match self.peek()? {
            Token::Sign(sign) => *sign,
            Token::Name(name) if self.is_intel => match name.to_ascii_lowercase().as_str() {
                "shl" => "<<",
                "shr" => ">>",
                "and" => "&",
                "or" => "|",
                "xor" => "^",
                "mod" => "%",
                _ => return None,
            },
            _ => return None,
        };
        let strength = match sign {
            "&&" | "||" => 1,
            "==" | "!=" | "<>" | "<" | "<=" | ">" | ">=" => 2,
            "|" if self.is_intel => 3,
            "^" if self.is_intel => 4,
            "&" if self.is_intel => 5,
            "<<" | ">>" if self.is_intel => 6,
            "+" | "-" => 7,
            "|" | "^" | "&" => 8,
            "*" | "/" | "%" | "<<" | ">>" => 9,
            _ => return None,
        };
        Some((sign, strength))
    }

    fn binary(&mut self, weakest: u32) -> Result<Sum, String> {
        let mut left = self.unary()?;
        loop {
            // `[rax][rbx]` and `symbol[rip]` are sums.
            if self.is_intel && self.is_sign("[") {
                let right = self.unary()?;
                left = left.add(right)?;
                continue;
            }
            let Some((sign, strength)) = self.operator().filter(|(_, found)| *found > weakest)
            else {
                return Ok(left);
            };
            self.at += 1;
            let right = self.binary(strength)?;
            left = combine(left, sign, right)?;
        }
    }

    fn unary(&mut self) -> Result<Sum, String> {
        if self.take_sign("-") {
            let mut sum = self.unary()?;
            sum.value = sum.value.negate()?;
            for (_, times) in &mut sum.registers {
                *times = -*times;
            }
            return Ok(sum);
        }
        if self.take_sign("+") {
            return self.unary();
        }
        let is_not = self.is_intel && self.word().is_some_and(|word| word == "not");
        if self.is_sign("~") || self.is_sign("!") || is_not {
            let is_logical = self.is_sign("!");
            self.at += 1;
            let number = (self.unary()?.number()).ok_or("the value has to be known here")?;
            return Ok(constant(match is_logical {
                true => i128::from(number == 0),
                false => !number,
            }));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Sum, String> {
        for (open, close) in [("(", ")"), ("[", "]")] {
            if (open == "(" || self.is_intel) && self.take_sign(open) {
                let mut sum = self.binary(0)?;
                self.expect(close)?;
                sum.is_address |= open == "[";
                return Ok(sum);
            }
        }
        let token = self.peek().ok_or("a value is missing")?.clone();
        self.at += 1;
        let name = match token {
            Token::Number(number) => return Ok(constant(number)),
            Token::Near(label, is_ahead) => {
                return Ok(symbol(self.symbols.near(label, is_ahead)?, None));
            }
            Token::Name(name) if name == "." => return Ok(symbol(self.symbols.here(), None)),
            Token::Name(name) => name,
            Token::Text(name) => String::from_utf8(name).map_err(|error| error.to_string())?,
            Token::Sign(sign) => return Err(format!("a value is missing before '{sign}'")),
        };
        if self.is_intel {
            let word = name.to_ascii_lowercase();
            if word == "offset" {
                let mut sum = self.unary()?;
                sum.is_offset = true;
                return Ok(sum);
            }
            if let Some(register) = self.register(&word)? {
                if register.is_segment_register() && self.take_sign(":") {
                    let mut sum = self.binary(0)?;
                    sum.segment = Some(register);
                    sum.is_address = true;
                    return Ok(sum);
                }
                return Ok(Sum {
                    registers: vec![(register, 1)],
                    ..Sum::default()
                });
            }
        }
        let modifier = match self.take_sign("@") {
            true => {
                let word = self.word().ok_or("a word is missing after '@'")?;
                self.at += 1;
                Some(word)
            }
            false => None,
        };
        if modifier.is_none()
            && let Some(value) = self.symbols.set_value(&name)
        {
            return Ok(Sum {
                value,
                ..Sum::default()
            });
        }
        Ok(symbol(name, modifier))
    }

    /// The register with a name, of which `st(1)` has more than one part.
    pub fn register(&mut self, word: &str) -> Result<Option<Register>, String> {
        if word == "st" {
            let mut number = 0;
            if self.take_sign("(") {
                let Some(Token::Number(found @ 0..=7)) = self.peek() else {
                    return Err("there is no such register".into());
                };
                number = *found as u32;
                self.at += 1;
                self.expect(")")?;
            }
            return Ok(Some(Register::ST0 + number));
        }
        Ok(names::register(word))
    }
}

fn constant(number: i128) -> Sum {
    Sum {
        value: Value::number(number),
        ..Sum::default()
    }
}

fn symbol(name: String, modifier: Option<String>) -> Sum {
    Sum {
        value: Value {
            plus: Some(Reference { name, modifier }),
            ..Value::default()
        },
        ..Sum::default()
    }
}

fn combine(left: Sum, sign: &str, right: Sum) -> Result<Sum, String> {
    match sign {
        "+" => return left.add(right),
        "-" => {
            if !right.registers.is_empty() {
                return Err("a register cannot be subtracted".into());
            }
            let mut negative = right;
            negative.value = negative.value.negate()?;
            return left.add(negative);
        }
        "*" => {
            // A register, or a symbol once.
            let (mut sum, times) = match (left.number(), right.number()) {
                (_, Some(times)) => (left, times),
                (Some(times), None) => (right, times),
                (None, None) => return Err("only numbers can be multiplied".into()),
            };
            if times != 1 && (sum.value.plus.is_some() || sum.value.minus.is_some()) {
                return Err("a symbol cannot be multiplied".into());
            }
            sum.value.constant *= times;
            for (_, known) in &mut sum.registers {
                *known *= times;
            }
            return Ok(sum);
        }
        _ => {}
    }
    let (Some(a), Some(b)) = (left.number(), right.number()) else {
        return Err(format!("'{sign}' only works with numbers"));
    };
    let shift = || {
        u32::try_from(b)
            .ok()
            .filter(|by| *by < 128)
            .ok_or("the shift is too far")
    };
    // Assemblers use all bits for true.
    let truth = |is_true: bool| -i128::from(is_true);
    Ok(constant(match sign {
        "/" => a
            .checked_div(b)
            .ok_or("a number cannot be divided by zero")?,
        "%" => a
            .checked_rem(b)
            .ok_or("a number cannot be divided by zero")?,
        "&" => a & b,
        "|" => a | b,
        "^" => a ^ b,
        "<<" => a << shift()?,
        ">>" => i128::from((a as u64).checked_shr(shift()?).unwrap_or(0)),
        "==" => truth(a == b),
        "!=" | "<>" => truth(a != b),
        "<" => truth(a < b),
        "<=" => truth(a <= b),
        ">" => truth(a > b),
        ">=" => truth(a >= b),
        "&&" => i128::from(a != 0 && b != 0),
        "||" => i128::from(a != 0 || b != 0),
        _ => return Err(format!("'{sign}' cannot be used here")),
    }))
}
