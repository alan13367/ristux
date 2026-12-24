//! How names of files and commands are compared and shown.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
};

use gix::bstr::{BStr, BString, ByteSlice};

/// How much work it is to turn a word into another, where some mistakes count more than others.
pub fn distance(one: &str, other: &str) -> usize {
    const CHANGED: usize = 2;
    const MISSING: usize = 1;
    const TOO_MUCH: usize = 3;
    let (one, other): (Vec<_>, Vec<_>) = (one.chars().collect(), other.chars().collect());
    let mut rows = vec![vec![0; other.len() + 1]; one.len() + 1];
    for i in 0..=one.len() {
        for j in 0..=other.len() {
            rows[i][j] = match (i, j) {
                (0, _) => j * MISSING,
                (_, 0) => i * TOO_MUCH,
                _ => {
                    let differs = if one[i - 1] == other[j - 1] {
                        0
                    } else {
                        CHANGED
                    };
                    let mut best = (rows[i - 1][j - 1] + differs)
                        .min(rows[i - 1][j] + TOO_MUCH)
                        .min(rows[i][j - 1] + MISSING);
                    // Two letters in the wrong order are the most common mistake.
                    if i > 1 && j > 1 && one[i - 1] == other[j - 2] && one[i - 2] == other[j - 1] {
                        best = best.min(rows[i - 2][j - 2]);
                    }
                    best
                }
            };
        }
    }
    rows[one.len()][other.len()]
}

/// Splits text into words as a shell does. There are none if a quote does not end.
pub fn split_words(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut signs = text.chars();
    while let Some(sign) = signs.next() {
        match (sign, quote) {
            (sign, Some(end)) if sign == end => quote = None,
            ('\\', None | Some('"')) => word.get_or_insert_default().push(signs.next()?),
            ('"' | '\'', None) => {
                quote = Some(sign);
                word.get_or_insert_default();
            }
            (sign, None) if sign.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(sign),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

/// Puts a name in quotes if it has unusual characters, as in C. Those outside ASCII count as
/// unusual unless `core.quotePath` is off.
pub fn quote(name: &BStr, quotes_all: bool, quotes_spaces: bool) -> BString {
    let is_plain = |byte: u8| match byte {
        b'"' | b'\\' | 0..=31 | 127 => false,
        b' ' => !quotes_spaces,
        128.. => !quotes_all,
        _ => true,
    };
    if name.iter().all(|byte| is_plain(*byte)) {
        return name.to_owned();
    }
    let mut quoted = BString::from("\"");
    for byte in name.iter().copied() {
        match byte {
            b'"' | b'\\' => quoted.extend([b'\\', byte]),
            b' ' => quoted.push(byte),
            7..=13 => quoted.extend([b'\\', b"abtnvfr"[usize::from(byte) - 7]]),
            _ if is_plain(byte) => quoted.push(byte),
            _ => quoted.extend(format!("\\{byte:03o}").bytes()),
        }
    }
    quoted.push(b'"');
    quoted
}

/// A name in the repository as seen from the directory `prefix`, which is empty or ends with
/// `/`.
pub fn relative(name: &BStr, prefix: &BStr) -> BString {
    if prefix.is_empty() {
        return name.to_owned();
    }
    let mut common = 0;
    for (at, (one, other)) in name.iter().zip(prefix.iter()).enumerate() {
        if one != other {
            break;
        }
        if *one == b'/' {
            common = at + 1;
        }
    }
    let ups = prefix[common..].find_iter("/").count();
    let mut shown = BString::from("../".repeat(ups));
    shown.extend_from_slice(&name[common..]);
    if shown.is_empty() {
        shown.extend_from_slice(b"./");
    }
    shown
}

/// What `similarity` gives for equal contents.
pub const MOST_ALIKE: u32 = 60000;

/// Cuts a file into lines, or pieces of 64 bytes if they are longer, and gives the bytes that
/// are in equal ones.
pub fn pieces(data: &[u8]) -> HashMap<u64, usize> {
    let is_text = !data.iter().take(8000).any(|byte| *byte == 0);
    let mut found = HashMap::new();
    let mut piece = Vec::with_capacity(64);
    let mut add = |piece: &mut Vec<u8>| {
        let mut hasher = std::hash::DefaultHasher::new();
        piece.hash(&mut hasher);
        *found.entry(hasher.finish()).or_default() += piece.len();
        piece.clear();
    };
    for (at, byte) in data.iter().copied().enumerate() {
        // The end of a line is the same on all systems.
        if is_text && byte == b'\r' && data.get(at + 1) == Some(&b'\n') {
            continue;
        }
        piece.push(byte);
        if piece.len() == 64 || byte == b'\n' {
            add(&mut piece);
        }
    }
    if !piece.is_empty() {
        add(&mut piece);
    }
    found
}

/// How much of a file is still there in another, as Git measures it. `most` is the size of the
/// larger one.
pub fn score(before: &HashMap<u64, usize>, after: &HashMap<u64, usize>, most: u64) -> u32 {
    if most == 0 {
        return MOST_ALIKE;
    }
    let copied: usize = before
        .iter()
        .map(|(piece, size)| (*size).min(after.get(piece).copied().unwrap_or(0)))
        .sum();
    u32::try_from(copied as u64 * u64::from(MOST_ALIKE) / most).unwrap_or(MOST_ALIKE)
}

/// Like `score`, for two contents.
pub fn similarity(before: &[u8], after: &[u8]) -> u32 {
    let most = before.len().max(after.len()) as u64;
    score(&pieces(before), &pieces(after), most)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        assert_eq!(distance("status", "status"), 0);
        assert_eq!(distance("stauts", "status"), 0);
        assert_eq!(distance("stats", "status"), 1);
        assert_eq!(distance("statuss", "status"), 3);
        assert_eq!(distance("comit", "commit"), 1);
        assert_eq!(distance("", "abc"), 3);
    }

    #[test]
    fn words_are_split() {
        let split = |text| split_words(text).map(|words| words.join("|"));
        assert_eq!(
            split("log  --format='%h %s' \"a b\"\\ c").unwrap(),
            "log|--format=%h %s|a b c"
        );
        assert_eq!(split("a '").as_deref(), None);
        assert_eq!(split("''").as_deref(), Some(""));
    }

    #[test]
    fn quotes() {
        let quote = |name: &str, all, spaces| quote(name.into(), all, spaces).to_string();
        assert_eq!(quote("a.txt", true, true), "a.txt");
        assert_eq!(quote("a b", true, false), "a b");
        assert_eq!(quote("a b", true, true), "\"a b\"");
        assert_eq!(quote("ü", true, false), "\"\\303\\274\"");
        assert_eq!(quote("ü", false, false), "ü");
        assert_eq!(quote("a\tb\"\x01", true, false), "\"a\\tb\\\"\\001\"");
    }

    #[test]
    fn relative_names() {
        let relative = |name: &str, prefix: &str| relative(name.into(), prefix.into()).to_string();
        assert_eq!(relative("a/b", ""), "a/b");
        assert_eq!(relative("a/b", "a/"), "b");
        assert_eq!(relative("x", "a/b/"), "../../x");
        assert_eq!(relative("ab/x", "a/"), "../ab/x");
        assert_eq!(relative("a/", "a/"), "./");
    }
}
