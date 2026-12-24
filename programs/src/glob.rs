//! Patterns for file names and other short texts, as the shell knows them.

use crate::regex::char_len;

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Knows `@(a|b)`, `*(a)`, `+(a)`, `?(a)`, and `!(a)`.
    pub extended: bool,
    pub ignore_case: bool,
    /// Only a `/` in the pattern stands for a `/`.
    pub is_path: bool,
}

/// Whether a pattern can match anything but itself.
pub fn is_pattern(pattern: &[u8], extended: bool) -> bool {
    let mut at = 0;
    while let Some(byte) = pattern.get(at) {
        match byte {
            b'\\' => at += 1,
            b'*' | b'?' => return true,
            b'[' if pattern[at + 1..].contains(&b']') => return true,
            b'@' | b'+' | b'!' if extended && pattern.get(at + 1) == Some(&b'(') => return true,
            _ => {}
        }
        at += 1;
    }
    false
}

/// Protects all characters that have a meaning in patterns.
pub fn escape(text: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(text.len());
    for byte in text {
        if b"*?[]\\()|!@+-^".contains(byte) {
            escaped.push(b'\\');
        }
        escaped.push(*byte);
    }
    escaped
}

/// Takes the protection away again.
pub fn unescape(pattern: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(pattern.len());
    let mut bytes = pattern.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => text.extend(bytes.next().or(Some(byte))),
            _ => text.push(*byte),
        }
    }
    text
}

fn char_at(text: &[u8]) -> Option<(u32, usize)> {
    let len = char_len(text, 0);
    let bytes = text.get(..len)?;
    let char = std::str::from_utf8(bytes)
        .ok()
        .and_then(|char| char.chars().next());
    // Bytes that are no text get numbers behind those of all characters.
    Some((char.map_or(0x11_0000 + u32::from(bytes[0]), u32::from), len))
}

fn other_case(char: u32) -> u32 {
    let Some(char) = char::from_u32(char) else {
        return char;
    };
    let mut other = char.to_lowercase();
    if other.clone().eq([char]) {
        return char.to_uppercase().next().map_or(char.into(), u32::from);
    }
    other.next().map_or(char.into(), u32::from)
}

fn is_in_class(name: &[u8], char: u32) -> bool {
    let Some(char) = char::from_u32(char) else {
        return false;
    };
    match name {
        b"alpha" => char.is_alphabetic(),
        b"digit" => char.is_ascii_digit(),
        b"alnum" => char.is_alphanumeric(),
        b"upper" => char.is_uppercase(),
        b"lower" => char.is_lowercase(),
        b"space" => char.is_whitespace(),
        b"blank" => char == ' ' || char == '\t',
        b"punct" if char.is_ascii() => char.is_ascii_punctuation(),
        b"punct" => !char.is_alphanumeric() && !char.is_whitespace() && !char.is_control(),
        b"xdigit" => char.is_ascii_hexdigit(),
        b"cntrl" => char.is_control(),
        b"print" => !char.is_control(),
        b"graph" => !char.is_control() && !char.is_whitespace(),
        b"word" => char.is_alphanumeric() || char == '_',
        _ => false,
    }
}

/// Tests a set, given what follows `[`. Gives the length of the set with its end, or nothing
/// if it has no end, and so is no set.
fn set(pattern: &[u8], char: u32, ignore_case: bool) -> Option<(bool, usize)> {
    let mut at = 0;
    let is_negative = matches!(pattern.first(), Some(b'!' | b'^'));
    at += usize::from(is_negative);
    let first = at;
    let mut is_in = false;
    let other = if ignore_case { other_case(char) } else { char };
    let one = |at: &mut usize| -> Option<u32> {
        if pattern.get(*at) == Some(&b'\\') && *at + 1 < pattern.len() {
            *at += 1;
        }
        let (char, len) = char_at(&pattern[*at..])?;
        *at += len;
        Some(char)
    };
    loop {
        let next = *pattern.get(at)?;
        if next == b']' && at > first {
            return Some((is_in != is_negative, at + 1));
        }
        if next == b'['
            && let Some(kind @ (b':' | b'.' | b'=')) = pattern.get(at + 1)
            && let rest = &pattern[at + 2..]
            && let Some(len) = rest.windows(2).position(|end| end == [*kind, b']'])
        {
            let name = &rest[..len];
            at += len + 4;
            is_in |= match kind {
                b':' => is_in_class(name, char) || ignore_case && is_in_class(name, other),
                _ => char_at(name).is_some_and(|(only, _)| only == char),
            };
            continue;
        }
        let start = one(&mut at)?;
        let mut end = start;
        if pattern.get(at) == Some(&b'-') && pattern.get(at + 1).is_some_and(|next| *next != b']') {
            at += 1;
            end = one(&mut at)?;
        }
        is_in |= (start..=end).contains(&char) || (start..=end).contains(&other);
    }
}

/// Splits what follows `@(` into the alternatives and what comes after `)`.
fn alternatives(pattern: &[u8]) -> Option<(Vec<&[u8]>, &[u8])> {
    let mut parts = Vec::new();
    let (mut depth, mut start, mut at) = (0, 0, 0);
    while let Some(byte) = pattern.get(at) {
        match byte {
            b'\\' => at += 1,
            b'[' => {
                if let Some((_, len)) = set(&pattern[at + 1..], 0, false) {
                    at += len;
                }
            }
            b'(' => depth += 1,
            b')' if depth == 0 => {
                parts.push(&pattern[start..at]);
                return Some((parts, &pattern[at + 1..]));
            }
            b')' => depth -= 1,
            b'|' if depth == 0 => {
                parts.push(&pattern[start..at]);
                start = at + 1;
            }
            _ => {}
        }
        at += 1;
    }
    None
}

struct Glob {
    options: Options,
}

impl Glob {
    /// Tests a pattern together with what has to follow it.
    fn group(&self, sign: u8, pattern: &[u8], text: &[u8]) -> Option<bool> {
        let (parts, rest) = alternatives(pattern)?;
        let ends =
            || (0..=text.len()).filter(|end| text.get(*end).is_none_or(|b| b & 0xc0 != 0x80));
        let is_one = |part: &[u8]| parts.iter().any(|pattern| self.matches(pattern, part));
        let is_good = |end: usize| self.matches(rest, &text[end..]);
        Some(match sign {
            b'@' => ends().any(|end| is_good(end) && is_one(&text[..end])),
            b'?' => is_good(0) || ends().any(|end| is_good(end) && is_one(&text[..end])),
            b'!' => ends().any(|end| {
                let crosses = self.options.is_path && text[..end].contains(&b'/');
                !crosses && is_good(end) && !is_one(&text[..end])
            }),
            _ => {
                if sign == b'*' && is_good(0) {
                    return Some(true);
                }
                // The places that some number of repetitions can end at.
                let mut is_end = vec![false; text.len() + 1];
                let mut open = vec![0];
                while let Some(start) = open.pop() {
                    for end in ends().filter(|end| *end >= start) {
                        if is_end[end] || end == start && start > 0 || !is_one(&text[start..end]) {
                            continue;
                        }
                        if is_good(end) {
                            return Some(true);
                        }
                        is_end[end] = true;
                        open.push(end);
                    }
                }
                false
            }
        })
    }

    fn matches(&self, mut pattern: &[u8], mut text: &[u8]) -> bool {
        // Where to go on when something does not match: after the last `*`, one further.
        let mut retry: Option<(&[u8], &[u8])> = None;
        loop {
            let next = match (pattern.first(), text.first()) {
                (Some(sign @ (b'@' | b'*' | b'+' | b'?' | b'!')), _)
                    if self.options.extended && pattern.get(1) == Some(&b'(') =>
                {
                    match self.group(*sign, &pattern[2..], text) {
                        Some(true) => return true,
                        Some(false) => None,
                        None => self.one(pattern, text),
                    }
                }
                (Some(b'*'), _) => {
                    let rest = &pattern[1..];
                    if rest.is_empty() {
                        return !(self.options.is_path && text.contains(&b'/'));
                    }
                    retry = Some((rest, text));
                    Some((rest, text))
                }
                (None, None) => return true,
                _ => self.one(pattern, text),
            };
            if let Some(next) = next {
                (pattern, text) = next;
                continue;
            }
            let Some((after_star, from)) = retry else {
                return false;
            };
            if from.is_empty() || self.options.is_path && from[0] == b'/' {
                return false;
            }
            let from = &from[char_len(from, 0)..];
            retry = Some((after_star, from));
            (pattern, text) = (after_star, from);
        }
    }

    /// Compares one character, and gives what follows if it matches.
    fn one<'p, 't>(&self, pattern: &'p [u8], text: &'t [u8]) -> Option<(&'p [u8], &'t [u8])> {
        let (char, len) = char_at(text)?;
        let text = &text[len..];
        let is_separator = self.options.is_path && char == u32::from(b'/');
        match pattern.first()? {
            b'?' => return (!is_separator).then_some((&pattern[1..], text)),
            b'[' => {
                if let Some((is_in, len)) = set(&pattern[1..], char, self.options.ignore_case) {
                    let is_good = is_in && !is_separator;
                    return is_good.then_some((&pattern[1 + len..], text));
                }
            }
            _ => {}
        }
        let pattern = match pattern {
            [b'\\', rest @ ..] if !rest.is_empty() => rest,
            _ => pattern,
        };
        let (wanted, len) = char_at(pattern)?;
        let is_same = wanted == char || self.options.ignore_case && other_case(wanted) == char;
        is_same.then_some((&pattern[len..], text))
    }
}

/// Whether the whole text matches the pattern.
pub fn matches(pattern: &[u8], text: &[u8], options: Options) -> bool {
    Glob { options }.matches(pattern, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        let extended = Options {
            extended: true,
            ..Options::default()
        };
        for (pattern, text, wanted) in [
            ("*.rs", "main.rs", true),
            ("*.rs", "main.rst", false),
            ("a*b*c", "aXbYbZc", true),
            ("a*b*c", "aXbYbZ", false),
            ("?", "é", true),
            ("[a-c]x", "bx", true),
            ("[!a-c]x", "bx", false),
            ("[]a]", "]", true),
            ("[[:digit:]-]", "-", true),
            ("[[:upper:]]", "é", false),
            ("[a", "[a", true),
            (r"\*", "*", true),
            (r"\*", "a", false),
            (r"[\]]", "]", true),
            ("@(a|b)c", "bc", true),
            ("+(ab)", "ababab", true),
            ("+(ab)", "", false),
            ("*(ab|c)d", "abcd", true),
            ("?(a)b", "b", true),
            ("!(*.txt)", "a.rs", true),
            ("!(*.txt)", "a.txt", false),
            ("a!(b)c", "abc", false),
            ("a!(b)c", "abbc", true),
            ("*@(a|b)", "xxa", true),
            ("a+(b|c*(d))", "abcddb", true),
            ("", "", true),
            ("*", "", true),
        ] {
            let found = matches(pattern.as_bytes(), text.as_bytes(), extended);
            assert_eq!(found, wanted, "{pattern} {text}");
        }
        let path = Options {
            is_path: true,
            ..Options::default()
        };
        assert!(!matches(b"*.rs", b"a/b.rs", path));
        assert!(matches(b"*/*.rs", b"a/b.rs", path));
    }

    #[test]
    fn long_texts_end_soon() {
        let text = vec![b'a'; 5000];
        assert!(!matches(b"*a*a*a*a*a*a*a*b", &text, Options::default()));
    }

    #[test]
    fn escaping() {
        assert_eq!(unescape(&escape(b"a*[b]\\")), b"a*[b]\\");
        assert!(!is_pattern(&escape(b"a*[b]"), true));
        assert!(is_pattern(b"a[b]", false));
    }
}
