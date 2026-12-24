//! Splits a program into its words.

use std::rc::Rc;

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Number(f64),
    Text(Rc<[u8]>),
    Regex(Vec<u8>),
    Name(Rc<str>),
    /// A name with a `(` right behind it.
    Call(Rc<str>),
    /// A function that awk itself has.
    Builtin(&'static str),
    Word(&'static str),
    Sign(&'static str),
    Line,
    End,
}

const WORDS: &[&str] = &[
    "BEGIN",
    "BEGINFILE",
    "END",
    "ENDFILE",
    "break",
    "case",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "exit",
    "for",
    "function",
    "getline",
    "if",
    "in",
    "next",
    "nextfile",
    "print",
    "printf",
    "return",
    "switch",
    "while",
];

const BUILTINS: &[&str] = &[
    "and", "asort", "asorti", "atan2", "close", "compl", "cos", "exp", "fflush", "gensub", "gsub",
    "index", "int", "isarray", "length", "log", "lshift", "match", "mktime", "or", "patsplit",
    "rand", "rshift", "sin", "split", "sprintf", "sqrt", "srand", "strftime", "strtonum", "sub",
    "substr", "system", "systime", "tolower", "toupper", "typeof", "xor",
];

/// Longer signs come before their beginnings.
const SIGNS: &[&str] = &[
    "**=", "|&", "&&", "||", "==", "!=", "<=", ">=", ">>", "++", "--", "+=", "-=", "*=", "/=",
    "%=", "^=", "**", "!~", "{", "}", "(", ")", "[", "]", ";", ",", "+", "-", "*", "/", "%", "^",
    "!", ">", "<", "|", "?", ":", "~", "$", "=",
];

/// Reads the escapes of a string, up to its end. Gives how long it is, too.
pub fn unescape(text: &[u8], end: Option<u8>) -> Option<(Vec<u8>, usize)> {
    let mut result = Vec::new();
    let mut at = 0;
    loop {
        let Some(byte) = text.get(at) else {
            return end.is_none().then_some((result, at));
        };
        at += 1;
        if Some(*byte) == end {
            return Some((result, at));
        }
        if *byte == b'\n' && end.is_some() {
            return None;
        }
        if *byte != b'\\' {
            result.push(*byte);
            continue;
        }
        let Some(next) = text.get(at) else {
            result.push(b'\\');
            continue;
        };
        at += 1;
        match next {
            b'n' => result.push(b'\n'),
            b't' => result.push(b'\t'),
            b'r' => result.push(b'\r'),
            b'a' => result.push(7),
            b'b' => result.push(8),
            b'f' => result.push(12),
            b'v' => result.push(11),
            b'\\' | b'"' | b'/' => result.push(*next),
            b'\n' => {}
            b'0'..=b'7' => {
                let digits = text[at - 1..].iter().take(3);
                let digits = digits.take_while(|byte| (b'0'..=b'7').contains(byte));
                let (value, len) = digits.fold((0_u32, 0), |(value, len), byte| {
                    (value * 8 + u32::from(byte - b'0'), len + 1)
                });
                result.push(value as u8);
                at += len - 1;
            }
            b'x' if text.get(at).is_some_and(u8::is_ascii_hexdigit) => {
                let digits = text[at..]
                    .iter()
                    .take(2)
                    .map_while(|byte| char::from(*byte).to_digit(16));
                let (value, len) =
                    digits.fold((0, 0), |(value, len), digit| (value * 16 + digit, len + 1));
                result.push(value as u8);
                at += len;
            }
            _ => {
                let shown = char::from(*next);
                eprintln!(
                    "awk: cmd. line:1: warning: escape sequence `\\{shown}' treated as plain `{shown}'"
                );
                result.push(*next);
            }
        }
    }
}

pub struct Source {
    pub tokens: Vec<Token>,
    /// The number of the line of each of them.
    pub lines: Vec<u32>,
}

/// How long the number at the start of a text is, and its value. Knows numbers such as `0x1f`
/// only in programs.
pub fn number(text: &[u8], in_program: bool) -> (f64, usize) {
    if in_program && text.len() > 2 && text[0] == b'0' && matches!(text[1], b'x' | b'X') {
        let digits = text[2..]
            .iter()
            .map_while(|byte| char::from(*byte).to_digit(16));
        let (value, len) = digits.fold((0.0, 0), |(value, len), digit| {
            (value * 16.0 + f64::from(digit), len + 1)
        });
        if len > 0 {
            return (value, len + 2);
        }
    }
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit());
    let is_octal = in_program
        && text.first() == Some(&b'0')
        && digits.clone().all(|byte| *byte < b'8')
        && !matches!(text.get(digits.clone().count()), Some(b'.' | b'e' | b'E'));
    if is_octal {
        let value = digits
            .clone()
            .fold(0.0, |value, digit| value * 8.0 + f64::from(digit - b'0'));
        return (value, digits.count());
    }
    let count = |at: usize| {
        text[at.min(text.len())..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let mut end = usize::from(matches!(text.first(), Some(b'+' | b'-')));
    let whole = count(end);
    end += whole;
    let mut part = 0;
    if text.get(end) == Some(&b'.') {
        part = count(end + 1);
        if whole + part > 0 {
            end += part + 1;
        }
    }
    if whole + part == 0 {
        return (0.0, 0);
    }
    if matches!(text.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(text.get(end + 1), Some(b'+' | b'-')));
        let digits = count(end + 1 + sign);
        if digits > 0 {
            end += 1 + sign + digits;
        }
    }
    let text = std::str::from_utf8(&text[..end]).unwrap_or("0");
    (text.parse().unwrap_or(0.0), end)
}

/// Splits a program. Errors come with the number of the line.
pub fn split(text: &[u8]) -> Result<Source, (u32, String)> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut lines = Vec::new();
    let mut line = 1;
    let mut at = 0;
    while let Some(byte) = text.get(at) {
        let rest = &text[at..];
        let start_line = line;
        let (token, len) = match byte {
            b' ' | b'\t' | b'\r' => {
                at += 1;
                continue;
            }
            b'\\' if rest.starts_with(b"\\\n") || rest.starts_with(b"\\\r\n") => {
                at += rest.iter().position(|byte| *byte == b'\n').unwrap_or(0) + 1;
                line += 1;
                continue;
            }
            b'#' => {
                at += rest
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .unwrap_or(rest.len());
                continue;
            }
            b'\n' => {
                line += 1;
                (Token::Line, 1)
            }
            b'"' => match unescape(&rest[1..], Some(b'"')) {
                Some((text, len)) => {
                    line += rest[..len].iter().filter(|byte| **byte == b'\n').count() as u32;
                    (Token::Text(text.into()), len + 1)
                }
                None => return Err((line, String::from("unterminated string"))),
            },
            b'0'..=b'9' | b'.' if number(rest, true).1 > 0 => {
                let (value, len) = number(rest, true);
                (Token::Number(value), len)
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let len = rest
                    .iter()
                    .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
                    .count();
                let name = String::from_utf8_lossy(&rest[..len]);
                let find =
                    |words: &[&'static str]| words.iter().find(|word| **word == name).copied();
                let token = if name == "func" {
                    Token::Word("function")
                } else if let Some(word) = find(WORDS) {
                    Token::Word(word)
                } else if let Some(name) = find(BUILTINS) {
                    Token::Builtin(name)
                } else if rest.get(len) == Some(&b'(') {
                    Token::Call(name.into())
                } else {
                    Token::Name(name.into())
                };
                (token, len)
            }
            b'/' if !can_divide(tokens.last()) => {
                let Some(len) = regex_len(&rest[1..]) else {
                    return Err((line, String::from("unterminated regexp")));
                };
                (Token::Regex(rest[1..=len].to_vec()), len + 2)
            }
            _ => match SIGNS.iter().find(|sign| rest.starts_with(sign.as_bytes())) {
                Some(sign) => (Token::Sign(sign), sign.len()),
                None => {
                    let char = String::from_utf8_lossy(rest).chars().next().unwrap_or(' ');
                    return Err((line, format!("invalid character '{char}' in the program")));
                }
            },
        };
        tokens.push(token);
        lines.push(start_line);
        at += len;
    }
    tokens.extend([Token::Line, Token::End]);
    lines.extend([line, line]);
    Ok(Source { tokens, lines })
}

/// Whether a `/` after this means a division.
fn can_divide(before: Option<&Token>) -> bool {
    match before {
        Some(Token::Number(_) | Token::Text(_) | Token::Name(_) | Token::Regex(_)) => true,
        Some(Token::Builtin(name)) => *name == "length",
        Some(Token::Sign(sign)) => matches!(*sign, ")" | "]" | "$" | "++" | "--"),
        _ => false,
    }
}

/// How long a regular expression is up to its `/`.
fn regex_len(text: &[u8]) -> Option<usize> {
    let mut at = 0;
    let mut in_set = false;
    loop {
        match text.get(at)? {
            b'\n' => return None,
            b'\\' => at += 1,
            b'[' if !in_set => {
                in_set = true;
                at += usize::from(text.get(at + 1) == Some(&b'^'));
                at += usize::from(text.get(at + 1) == Some(&b']'));
            }
            b'[' if text.get(at + 1) == Some(&b':') => {
                let end = text[at + 2..].windows(2).position(|pair| pair == b":]");
                at += end.map_or(0, |len| len + 3);
            }
            b']' => in_set = false,
            b'/' if !in_set => return Some(at),
            _ => {}
        }
        at += 1;
    }
}
