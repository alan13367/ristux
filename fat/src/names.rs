//! Names of files: the long ones, the short ones of old systems, and when two are the same.

use alloc::{string::String, vec::Vec};

use crate::{Error, Result};

/// The most units of UTF-16 in a name.
pub const MOST_UNITS: usize = 255;

/// What old systems mean with bytes from 128 on: code page 437.
const OLD: &str = "\
ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐\
    └┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// A name in the way in which names are compared.
pub fn fold(name: &str) -> String {
    name.chars().map(upper).collect()
}

pub fn upper(letter: char) -> char {
    let mut upper = letter.to_uppercase();
    match (upper.next(), upper.next()) {
        // One that becomes two letters stays, as on all systems.
        (Some(upper), None) if upper.len_utf16() == letter.len_utf16() => upper,
        _ => letter,
    }
}

/// The units of a name that somebody wants to give to a file. Dots at the end do not count.
pub fn units(name: &str) -> Result<Vec<u16>> {
    let name = trim(name);
    let is_wrong = |it: char| it < ' ' || "\"*/:<>?\\|\u{7f}".contains(it);
    if name.is_empty() || name.ends_with(' ') || name.contains(is_wrong) {
        return Err(Error::WrongName);
    }
    let units: Vec<u16> = name.encode_utf16().collect();
    match units.len() <= MOST_UNITS {
        true => Ok(units),
        false => Err(Error::LongName),
    }
}

/// What counts of a name.
pub fn trim(name: &str) -> &str {
    name.trim_end_matches('.')
}

/// The text of a name on a disk, where nobody has checked it.
pub fn text(units: &[u16]) -> Option<String> {
    let units = units.split(|unit| *unit == 0).next()?.iter().copied();
    let letters = char::decode_utf16(units).map(|it| it.unwrap_or(char::REPLACEMENT_CHARACTER));
    let name: String = letters.collect();
    // These would lead somewhere else.
    let is_wrong = name.is_empty() || name == "." || name == ".." || name.contains('/');
    (!is_wrong).then_some(name)
}

/// A name with eight letters and three for the kind, with spaces after them.
pub type Short = [u8; 11];

/// `lower` says which of the two parts Windows shows with small letters.
pub fn short_text(short: &Short, lower: u8) -> Option<String> {
    let mut name = String::new();
    let mut first = [0; 8];
    first.copy_from_slice(&short[..8]);
    // The real first byte would mean that the entry is free.
    if first[0] == 0x05 {
        first[0] = 0xe5;
    }
    for (part, flag, dot) in [(&first[..], 8, ""), (&short[8..], 16, ".")] {
        let len = part.iter().rposition(|byte| *byte != b' ');
        let Some(last) = len else { continue };
        name += dot;
        for byte in &part[..=last] {
            let letter = match byte.checked_sub(128) {
                Some(index) => OLD.chars().nth(index.into()).unwrap_or('_'),
                None => char::from(*byte),
            };
            name.push(match lower & flag != 0 {
                true => letter.to_ascii_lowercase(),
                false => letter,
            });
        }
    }
    let is_wrong = |it: char| it < ' ' || it == '/';
    (!name.is_empty() && !name.starts_with('.') && !name.contains(is_wrong)).then_some(name)
}

/// The sum that connects the parts of a long name with the short one.
pub fn short_sum(short: &Short) -> u8 {
    short
        .iter()
        .fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte))
}

fn is_short_letter(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit() || b"!#$%&'()-@^_`{}~".contains(&byte)
}

/// The short name that says all of a name.
pub fn exact_short(name: &str) -> Option<Short> {
    let (base, kind) = match name.rsplit_once('.') {
        Some((base, kind)) if !kind.is_empty() => (base, kind),
        Some(_) => return None,
        None => (name, ""),
    };
    let fits = (1..=8).contains(&base.len()) && kind.len() <= 3;
    if !fits || !base.bytes().chain(kind.bytes()).all(is_short_letter) {
        return None;
    }
    let mut short = [b' '; 11];
    short[..base.len()].copy_from_slice(base.as_bytes());
    short[8..8 + kind.len()].copy_from_slice(kind.as_bytes());
    Some(short)
}

/// Makes a short name for a long one, which nothing else in the directory has.
pub fn make_short(name: &str, is_taken: impl Fn(&Short) -> bool) -> Result<Short> {
    let name = name.trim_start_matches(['.', ' ']);
    let (base, kind) = match name.rsplit_once('.') {
        Some((base, kind)) => (base, kind),
        None => (name, ""),
    };
    let letters = |text: &str, most: usize| -> Vec<u8> {
        let letters = text.chars().filter(|it| !matches!(it, ' ' | '.'));
        let bytes = letters.map(|it| match u8::try_from(it.to_ascii_uppercase()) {
            Ok(byte) if is_short_letter(byte) => byte,
            _ => b'_',
        });
        bytes.take(most).collect()
    };
    let (mut base, kind) = (letters(base, 8), letters(kind, 3));
    if base.is_empty() {
        base.push(b'_');
    }
    let with_tail = |tail: &str| {
        let mut short = [b' '; 11];
        let len = base.len().min(8 - tail.len());
        short[..len].copy_from_slice(&base[..len]);
        short[len..len + tail.len()].copy_from_slice(tail.as_bytes());
        short[8..8 + kind.len()].copy_from_slice(&kind);
        short
    };
    let mut text = [0; 8];
    // Many files with similar names get something that depends on all of the name.
    let sum = name.bytes().fold(0u32, |sum, byte| {
        sum.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    let few = (1..10u32).map(|number| (number, None));
    let many = (0..0x10000u32).map(|step| (1, Some(sum.wrapping_add(step) & 0xffff)));
    for (number, middle) in few.chain(many) {
        let mut len = 0;
        if let Some(middle) = middle {
            for shift in [12, 8, 4, 0] {
                text[len] = b"0123456789ABCDEF"[(middle >> shift & 15) as usize];
                len += 1;
            }
        }
        text[len] = b'~';
        text[len + 1] = b'0' + number as u8;
        let tail = str::from_utf8(&text[..len + 2]).map_err(|_| Error::WrongName)?;
        let short = with_tail(tail);
        if !is_taken(&short) {
            return Ok(short);
        }
    }
    Err(Error::NoSpace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names() {
        assert_eq!(OLD.chars().count(), 128);
        assert_eq!(exact_short("README.TXT").unwrap(), *b"README  TXT");
        assert_eq!(exact_short("A").unwrap(), *b"A          ");
        for name in ["readme.txt", "A.B.C", "LONGNAME9", ".X", "A.", "A B", "\u{c9}"] {
            assert_eq!(exact_short(name), None, "{name}");
        }
        let free = |_: &Short| false;
        assert_eq!(make_short("readme.txt", free).unwrap(), *b"README~1TXT");
        assert_eq!(make_short("My long file.jpeg", free).unwrap(), *b"MYLONG~1JPE");
        assert_eq!(make_short(".profile", free).unwrap(), *b"PROFIL~1   ");
        assert_eq!(make_short("\u{f1}\u{f1}.c", free).unwrap(), *b"__~1    C  ");
        let few = |short: &Short| short[6] == b'~' && short[2] == b'A';
        let many = make_short("readme.txt", few).unwrap();
        assert_eq!((&many[..2], &many[6..]), (&b"RE"[..], &b"~1TXT"[..]));
    }

    #[test]
    fn text_of_short_names() {
        let text = |short, lower| short_text(short, lower).unwrap();
        assert_eq!(text(b"README  TXT", 0), "README.TXT");
        assert_eq!(text(b"README  TXT", 24), "readme.txt");
        assert_eq!(text(b"README  TXT", 16), "README.txt");
        assert_eq!(text(b"\xa5A         ", 0), "\u{d1}A");
        assert_eq!(text(b"\x05         ".first_chunk().unwrap_or(b"\x05          "), 0), "\u{3c3}");
        assert_eq!(short_text(b"           ", 0), None);
        assert_eq!(short_text(b"A/B        ", 0), None);
    }

    #[test]
    fn names_that_are_the_same() {
        assert_eq!(fold("Stra\u{df}e \u{f1}"), "STRA\u{df}E \u{d1}");
        assert_eq!(units("a. .").unwrap_err(), Error::WrongName);
        assert_eq!(units("a..").unwrap(), [97]);
        for name in ["", ".", "..", "a:b", "a?", "x\n"] {
            assert_eq!(units(name).unwrap_err(), Error::WrongName, "{name}");
        }
        assert_eq!(units(&"x".repeat(256)).unwrap_err(), Error::LongName);
        assert_eq!(text(&[0x61, 0xd800, 0, 0x62]).unwrap(), "a\u{fffd}");
        assert_eq!(text(&[0x2e, 0x2e]), None);
    }
}
