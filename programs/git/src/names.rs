//! How names of files and commands are compared and shown.

use gix::bstr::{BStr, BString, ByteSlice};

/// How many letters have to change to turn one word into the other. Two that changed places
/// count as one.
pub fn distance(one: &str, other: &str) -> usize {
    let (one, other): (Vec<_>, Vec<_>) = (one.chars().collect(), other.chars().collect());
    let mut rows = vec![vec![0; other.len() + 1]; one.len() + 1];
    for i in 0..=one.len() {
        for j in 0..=other.len() {
            rows[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                let differs = usize::from(one[i - 1] != other[j - 1]);
                let mut best = (rows[i - 1][j - 1] + differs)
                    .min(rows[i - 1][j] + 1)
                    .min(rows[i][j - 1] + 1);
                if i > 1 && j > 1 && one[i - 1] == other[j - 2] && one[i - 2] == other[j - 1] {
                    best = best.min(rows[i - 2][j - 2] + 1);
                }
                best
            };
        }
    }
    rows[one.len()][other.len()]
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

/// How much of a file is still there in another, as Git measures it: both are cut into lines,
/// or pieces of 64 bytes, and those that are in both are counted by their size.
pub fn similarity(before: &[u8], after: &[u8]) -> u32 {
    use std::collections::HashMap;
    let is_text = |data: &[u8]| !data.iter().take(8000).any(|byte| *byte == 0);
    fn pieces(data: &[u8], is_text: bool) -> HashMap<Vec<u8>, usize> {
        let mut found: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut piece = Vec::new();
        for (at, byte) in data.iter().copied().enumerate() {
            // The end of a line is the same on all systems.
            if is_text && byte == b'\r' && data.get(at + 1) == Some(&b'\n') {
                continue;
            }
            piece.push(byte);
            if piece.len() == 64 || byte == b'\n' {
                let len = piece.len();
                *found.entry(std::mem::take(&mut piece)).or_default() += len;
            }
        }
        if !piece.is_empty() {
            let len = piece.len();
            *found.entry(piece).or_default() += len;
        }
        found
    }
    let largest = before.len().max(after.len());
    if largest == 0 {
        return MOST_ALIKE;
    }
    let after = pieces(after, is_text(after));
    let copied: usize = pieces(before, is_text(before))
        .into_iter()
        .map(|(piece, size)| size.min(after.get(&piece).copied().unwrap_or(0)))
        .sum();
    u32::try_from(copied as u64 * u64::from(MOST_ALIKE) / largest as u64).unwrap_or(MOST_ALIKE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        assert_eq!(distance("status", "status"), 0);
        assert_eq!(distance("stauts", "status"), 1);
        assert_eq!(distance("comit", "commit"), 1);
        assert_eq!(distance("", "abc"), 3);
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
