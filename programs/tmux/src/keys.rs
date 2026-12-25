//! The names of keys, and what a terminal sends for them.

/// What is sent for a key with a name such as `C-c`, `Up`, or `M-x`, if it is one.
pub fn bytes(name: &str, has_application_keys: bool) -> Option<Vec<u8>> {
    let (mut has_ctrl, mut has_alt, mut has_shift) = (false, false, false);
    let mut key = name;
    while let Some((modifier, rest)) = key.split_once('-')
        && !rest.is_empty()
    {
        match modifier {
            "C" | "c" => has_ctrl = true,
            "M" | "m" => has_alt = true,
            "S" | "s" => has_shift = true,
            _ => return None,
        }
        key = rest;
    }
    // `^c` is the same as `C-c`.
    if let Some(rest) = key.strip_prefix('^').filter(|rest| !rest.is_empty()) {
        (has_ctrl, key) = (true, rest);
    }
    let modifiers = 1 + u8::from(has_shift) + 2 * u8::from(has_alt) + 4 * u8::from(has_ctrl);
    let letter = |end: char| match modifiers {
        1 if has_application_keys => format!("\x1bO{end}"),
        1 => format!("\x1b[{end}"),
        _ => format!("\x1b[1;{modifiers}{end}"),
    };
    let number = |number: u8| match modifiers {
        1 => format!("\x1b[{number}~"),
        _ => format!("\x1b[{number};{modifiers}~"),
    };
    // The first four are different, for the sake of old terminals.
    let function = |end: char| match modifiers {
        1 => format!("\x1bO{end}"),
        _ => format!("\x1b[1;{modifiers}{end}"),
    };
    let sequence = match key {
        "Up" => letter('A'),
        "Down" => letter('B'),
        "Right" => letter('C'),
        "Left" => letter('D'),
        "Home" => letter('H'),
        "End" => letter('F'),
        "IC" | "Insert" => number(2),
        "DC" | "Delete" => number(3),
        "PageUp" | "PPage" | "PgUp" => number(5),
        "PageDown" | "NPage" | "PgDn" => number(6),
        "F1" => function('P'),
        "F2" => function('Q'),
        "F3" => function('R'),
        "F4" => function('S'),
        "F5" => number(15),
        "F6" => number(17),
        "F7" => number(18),
        "F8" => number(19),
        "F9" => number(20),
        "F10" => number(21),
        "F11" => number(23),
        "F12" => number(24),
        "BTab" => "\x1b[Z".to_owned(),
        "Tab" if has_shift => "\x1b[Z".to_owned(),
        _ => String::new(),
    };
    if !sequence.is_empty() {
        return Some(sequence.into_bytes());
    }
    let mut character = match key {
        "Enter" | "KPEnter" => '\r',
        "Escape" => '\x1b',
        "Space" => ' ',
        "Tab" => '\t',
        "BSpace" => '\x7f',
        _ => {
            let mut letters = key.chars();
            // A longer text is no key.
            letters.next().filter(|_| letters.next().is_none())?
        }
    };
    if has_ctrl {
        character = match character.to_ascii_lowercase() {
            letter @ 'a'..='z' => char::from(letter as u8 & 0x1f),
            ' ' | '@' | '2' => '\0',
            '[' | '3' => '\x1b',
            '\\' | '4' => '\x1c',
            ']' | '5' => '\x1d',
            '^' | '6' => '\x1e',
            '_' | '/' | '-' | '7' => '\x1f',
            '?' | '8' => '\x7f',
            '\r' => '\r',
            '\t' => '\t',
            '\x7f' => '\x08',
            _ => return None,
        };
    }
    let mut bytes = Vec::new();
    if has_alt {
        bytes.push(0x1b);
    }
    bytes.extend(character.encode_utf8(&mut [0; 4]).as_bytes());
    Some(bytes)
}

/// The first key of what somebody has typed: its name, and how many bytes it has. Nothing if the
/// rest is still missing.
pub fn first(input: &[u8]) -> Option<(String, usize)> {
    let name = |byte: u8| match byte {
        b'\r' => "Enter".to_owned(),
        b'\t' => "Tab".to_owned(),
        0x1b => "Escape".to_owned(),
        b' ' => "Space".to_owned(),
        0x7f => "BSpace".to_owned(),
        0 => "C-Space".to_owned(),
        1..0x1b => format!("C-{}", char::from(byte + 0x60)),
        0x1c..0x20 => format!("C-{}", char::from(byte + 0x40)),
        _ => char::from(byte).to_string(),
    };
    match *input {
        [] => None,
        [0x1b, start @ (b'[' | b'O'), ref rest @ ..] => {
            let end = rest.iter().position(|byte| (0x40..0x7f).contains(byte))?;
            let text = std::str::from_utf8(&rest[..end]).ok()?;
            let mut numbers = text.split(';').map(|part| part.parse::<u8>().unwrap_or(1));
            let first = numbers.next().unwrap_or(1);
            let modifiers = numbers.next().unwrap_or(1).saturating_sub(1);
            let key = match (rest[end], first) {
                (b'A', _) => "Up",
                (b'B', _) => "Down",
                (b'C', _) => "Right",
                (b'D', _) => "Left",
                (b'H', _) | (b'~', 1 | 7) => "Home",
                (b'F', _) | (b'~', 4 | 8) => "End",
                (b'P', _) => "F1",
                (b'Q', _) => "F2",
                (b'R', _) if start == b'O' => "F3",
                (b'S', _) => "F4",
                (b'Z', _) => "BTab",
                (b'~', 2) => "IC",
                (b'~', 3) => "DC",
                (b'~', 5) => "PageUp",
                (b'~', 6) => "PageDown",
                (b'~', 15) => "F5",
                (b'~', number @ 17..=21) => ["F6", "F7", "F8", "F9", "F10"][number as usize - 17],
                (b'~', 23) => "F11",
                (b'~', 24) => "F12",
                _ => "Unknown",
            };
            let has = |bit: u8, name: &'static str| if modifiers & bit != 0 { name } else { "" };
            let name = [has(4, "C-"), has(2, "M-"), has(1, "S-"), key].concat();
            Some((name, 3 + end))
        }
        [0x1b, byte, ..] if byte != 0x1b => Some((format!("M-{}", name(byte)), 2)),
        [byte @ 0xc2..=0xff, ..] => {
            let len = byte.leading_ones() as usize;
            let bytes = input.get(..len)?;
            Some((String::from_utf8_lossy(bytes).into_owned(), len))
        }
        [byte, ..] => Some((name(byte), 1)),
    }
}

/// The usual form of a name, to compare it.
pub fn normal(name: &str) -> String {
    match bytes(name, false) {
        Some(bytes) => first(&bytes).map_or_else(|| name.to_owned(), |(name, _)| name),
        None => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(name: &str) -> String {
        String::from_utf8(bytes(name, false).unwrap()).unwrap()
    }

    #[test]
    fn names_have_bytes() {
        assert_eq!(text("Enter"), "\r");
        assert_eq!(text("C-c"), "\x03");
        assert_eq!(text("^D"), "\x04");
        assert_eq!(text("M-x"), "\x1bx");
        assert_eq!(text("C-M-a"), "\x1b\x01");
        assert_eq!(text("Up"), "\x1b[A");
        assert_eq!(bytes("Up", true).unwrap(), b"\x1bOA");
        assert_eq!(text("C-Left"), "\x1b[1;5D");
        assert_eq!(text("S-F5"), "\x1b[15;2~");
        assert_eq!(text("ñ"), "ñ");
        assert_eq!(text("-"), "-");
        assert_eq!(text("C--"), "\x1f");
        for no_key in ["ls", "Enter ", "x-y", "Foo", ""] {
            assert_eq!(bytes(no_key, false), None, "{no_key}");
        }
    }

    #[test]
    fn bytes_have_names() {
        for name in [
            "Up", "C-Left", "S-F5", "M-x", "C-b", "Enter", "BTab", "PageUp", "F1", "%", "ñ",
        ] {
            let bytes = bytes(name, false).unwrap();
            assert_eq!(first(&bytes), Some((name.to_owned(), bytes.len())));
        }
        assert_eq!(first(b"\x1b"), Some(("Escape".into(), 1)));
        assert_eq!(first(b"\x1b[1;5"), None);
        assert_eq!(first("ñ".as_bytes().split_at(1).0), None);
        assert_eq!(first(b"cd").unwrap().1, 1);
        assert_eq!(normal("^b"), "C-b");
        assert_eq!(normal("PPage"), "PageUp");
    }
}
