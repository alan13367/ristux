//! Shows data as numbers, in the usual ways or in one of your own.

use std::{
    env,
    fs::File,
    io::{self, BufWriter, Read, Write},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader, path,
};

const HELP: &str = "\
Usage: hexdump [OPTION]... [FILE]...
Show data as numbers. `hd` is the same as `hexdump -C`.

  -C, --canonical        bytes as two hexadecimal digits, and as characters
  -b, --one-byte-octal   bytes as three octal digits
  -c, --one-byte-char    bytes as characters
  -d, --two-bytes-decimal  pairs of bytes as decimal numbers
  -o, --two-bytes-octal  pairs of bytes as octal numbers
  -x, --two-bytes-hex    pairs of bytes as hexadecimal numbers (the default)
  -e, --format=FORMAT    a format such as '16/1 \"%02x \" \"\\n\"'
  -f, --format-file=FILE  take formats from FILE
  -n, --length=LEN       stop after LEN bytes
  -s, --skip=LEN         leave out the first LEN bytes
  -v, --no-squeezing     show lines also when they are the same as before
";

const KNOWN: Known = Known {
    short: "bcCde:f:hL::n:os:vVxX",
    long: &[
        ("one-byte-octal", 'b'),
        ("one-byte-char", 'c'),
        ("canonical", 'C'),
        ("color=?", 'L'),
        ("two-bytes-decimal", 'd'),
        ("two-bytes-octal", 'o'),
        ("two-bytes-hex", 'x'),
        ("format=", 'e'),
        ("format-file=", 'f'),
        ("length=", 'n'),
        ("skip=", 's'),
        ("no-squeezing", 'v'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

/// A part of a format: how often, for how many bytes, and what to write.
struct Unit {
    repeat: Option<usize>,
    size: Option<usize>,
    pieces: Vec<Piece>,
}

enum Piece {
    Text(Vec<u8>),
    /// The flags and the width, the precision, the letter, and how many bytes it takes.
    Value {
        flags: String,
        width: usize,
        precision: Option<usize>,
        letter: String,
        size: usize,
    },
}

impl Unit {
    fn size(&self) -> usize {
        self.size.unwrap_or_else(|| {
            let size = |piece: &Piece| {
                if let Piece::Value { size, .. } = piece {
                    *size
                } else {
                    0
                }
            };
            self.pieces.iter().map(size).sum()
        })
    }
}

fn unescape(text: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    let mut bytes = text.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            result.push(byte);
            continue;
        }
        result.push(match bytes.next() {
            Some(b'n') => b'\n',
            Some(b't') => b'\t',
            Some(b'0') => 0,
            Some(b'a') => 7,
            Some(b'b') => 8,
            Some(b'f') => 12,
            Some(b'r') => b'\r',
            Some(b'v') => 11,
            Some(other) => other,
            None => b'\\',
        });
    }
    result
}

fn pieces(text: &[u8], size: Option<usize>) -> Result<Vec<Piece>, String> {
    let bad = |letter: &str| format!("bad conversion character %{letter}");
    let mut pieces = Vec::new();
    let mut plain = Vec::new();
    let mut at = 0;
    while at < text.len() {
        if text[at] != b'%' {
            plain.push(text[at]);
            at += 1;
            continue;
        }
        at += 1;
        if text.get(at) == Some(&b'%') {
            plain.push(b'%');
            at += 1;
            continue;
        }
        let mut take = |is_part: fn(&u8) -> bool| {
            let len = text[at..].iter().take_while(|byte| is_part(byte)).count();
            at += len;
            String::from_utf8_lossy(&text[at - len..at]).into_owned()
        };
        let flags = take(|byte| b"#-+ 0".contains(byte));
        let width = take(u8::is_ascii_digit).parse().unwrap_or(0);
        let precision = match take(|byte| *byte == b'.').is_empty() {
            true => None,
            false => Some(take(u8::is_ascii_digit).parse().unwrap_or(0)),
        };
        let mut letter = take(|byte| *byte == b'_');
        let count = if letter.is_empty() {
            1
        } else {
            1 + usize::from(matches!(text.get(at), Some(b'a' | b'A')))
        };
        let end = (at + count).min(text.len());
        letter += &String::from_utf8_lossy(&text[at..end]);
        at = end;
        let usual = match letter.as_str() {
            "c" | "_c" | "_p" | "_u" => 1,
            "s" => precision.unwrap_or(1),
            "d" | "i" | "o" | "u" | "x" | "X" => 4,
            "e" | "E" | "f" | "g" | "G" => 8,
            "_ax" | "_ad" | "_ao" | "_Ax" | "_Ad" | "_Ao" => 0,
            _ => return Err(bad(&letter)),
        };
        if !plain.is_empty() {
            pieces.push(Piece::Text(unescape(&std::mem::take(&mut plain))));
        }
        let size = if usual == 0 || letter == "s" {
            usual
        } else {
            size.unwrap_or(usual)
        };
        pieces.push(Piece::Value {
            flags,
            width,
            precision,
            letter,
            size,
        });
    }
    if !plain.is_empty() {
        pieces.push(Piece::Text(unescape(&plain)));
    }
    Ok(pieces)
}

/// Reads a format: units such as `16/1 "%02x "`, with blanks between them.
fn parse(text: &[u8]) -> Result<Vec<Unit>, String> {
    let shown = || format!("bad format {{{}}}", String::from_utf8_lossy(text));
    let mut units = Vec::new();
    let mut rest = text.trim_ascii_start();
    while !rest.is_empty() {
        let number = |rest: &mut &[u8]| {
            let len = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let value = str::from_utf8(&rest[..len])
                .ok()
                .and_then(|digits| digits.parse::<usize>().ok());
            *rest = rest[len..].trim_ascii_start();
            value
        };
        let repeat = number(&mut rest);
        let mut size = None;
        if let Some(more) = rest.strip_prefix(b"/") {
            rest = more.trim_ascii_start();
            size = Some(number(&mut rest).ok_or_else(shown)?);
        }
        let start = rest.strip_prefix(b"\"").ok_or_else(shown)?;
        let mut end = 0;
        while *start.get(end).ok_or_else(shown)? != b'"' {
            end += if start[end] == b'\\' { 2 } else { 1 };
        }
        units.push(Unit {
            repeat,
            size,
            pieces: pieces(&start[..end], size)?,
        });
        rest = start[end + 1..].trim_ascii_start();
    }
    Ok(units)
}

/// Reads one file after the other.
struct Input {
    names: std::vec::IntoIter<Vec<u8>>,
    current: Option<Box<dyn Read>>,
    is_fine: bool,
}

impl Input {
    fn fill(&mut self, buffer: &mut [u8]) -> usize {
        let mut len = 0;
        while len < buffer.len() {
            let Some(file) = &mut self.current else {
                let Some(name) = self.names.next() else {
                    break;
                };
                match File::open(path(&name)) {
                    Ok(file) => self.current = Some(Box::new(file)),
                    Err(err) => self.complain(&name, &err),
                }
                continue;
            };
            match file.read(&mut buffer[len..]) {
                Ok(0) => self.current = None,
                Ok(count) => len += count,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    self.complain(b"input", &err);
                    self.current = None;
                }
            }
        }
        len
    }

    fn complain(&mut self, name: &[u8], err: &io::Error) {
        eprintln!(
            "hexdump: {}: {}",
            String::from_utf8_lossy(name),
            describe(err)
        );
        self.is_fine = false;
    }
}

fn number(text: &[u8]) -> Result<u64, String> {
    let text = String::from_utf8_lossy(text);
    let end =
        text.trim_end_matches(|char: char| "KMGkmgiB".contains(char) && !text.starts_with("0x"));
    let factor = match &text[end.len()..] {
        "" => 1,
        "K" | "k" | "KiB" => 1 << 10,
        "M" | "m" | "MiB" => 1 << 20,
        "G" | "g" | "GiB" => 1 << 30,
        _ => return Err(format!("failed to parse length: '{text}'")),
    };
    let value = match (end.strip_prefix("0x"), end.strip_prefix('0')) {
        (Some(digits), _) => u64::from_str_radix(digits, 16),
        (_, Some(digits)) if !digits.is_empty() => u64::from_str_radix(digits, 8),
        _ => end.parse(),
    };
    value
        .map(|value| value * factor)
        .map_err(|_| format!("failed to parse length: '{text}'"))
}

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("hexdump: {message}");
            ExitCode::FAILURE
        }
    }
}

const CANONICAL: [&str; 3] = [
    r#""%08.8_Ax\n""#,
    r#""%08.8_ax  " 8/1 "%02x " "  " 8/1 "%02x " "#,
    r#""  |" 16/1 "%_p" "|\n""#,
];

fn run() -> Result<bool, String> {
    let found = KNOWN.parse(args::all())?;
    let name = env::args().next().unwrap_or_default();
    let mut formats: Vec<Vec<u8>> = Vec::new();
    let (mut skip, mut len, mut shows_all) = (0, u64::MAX, false);
    let mut add =
        |texts: &[&str]| formats.extend(texts.iter().map(|text| text.as_bytes().to_vec()));
    if name.rsplit('/').next() == Some("hd") {
        add(&CANONICAL);
    }
    let end = r#""%07.7_Ax\n""#;
    for (letter, value) in found.options {
        match letter {
            'b' => add(&[end, r#""%07.7_ax " 16/1 "%03o " "\n""#]),
            'c' => add(&[end, r#""%07.7_ax " 16/1 "%3_c " "\n""#]),
            'C' => add(&CANONICAL),
            'd' => add(&[end, r#""%07.7_ax " 8/2 "  %05u " "\n""#]),
            'o' => add(&[end, r#""%07.7_ax " 8/2 " %06o " "\n""#]),
            'x' => add(&[end, r#""%07.7_ax " 8/2 "   %04x " "\n""#]),
            'e' => add(&[&String::from_utf8_lossy(&value.unwrap_or_default())]),
            'f' => {
                let name = value.unwrap_or_default();
                let text = std::fs::read(path(&name)).map_err(|err| {
                    format!("{}: {}", String::from_utf8_lossy(&name), describe(&err))
                })?;
                let text = String::from_utf8_lossy(&text).into_owned();
                add(&text
                    .lines()
                    .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
                    .collect::<Vec<_>>());
            }
            'n' => len = number(&value.unwrap_or_default())?,
            's' => skip = number(&value.unwrap_or_default())?,
            'v' => shows_all = true,
            'h' => {
                print!("{HELP}");
                return Ok(true);
            }
            _ => {
                println!("hexdump (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(true);
            }
        }
    }
    if formats.is_empty() {
        formats = [end, r#""%07.7_ax " 8/2 "%04x " "\n""#]
            .map(|text| text.as_bytes().to_vec())
            .to_vec();
    }
    let mut formats = formats
        .iter()
        .map(|text| parse(text))
        .collect::<Result<Vec<_>, _>>()?;
    let mut input = Input {
        names: found.rest.clone().into_iter(),
        current: None,
        is_fine: true,
    };
    if found.rest.is_empty() {
        input.current = Some(Box::new(io::stdin()));
    }
    // All formats are applied to the same block, whose size is that of the longest one.
    let size_of = |units: &Vec<Unit>| {
        units
            .iter()
            .map(|unit| unit.size() * unit.repeat.unwrap_or(1))
            .sum::<usize>()
    };
    let block = formats.iter().map(size_of).max().unwrap_or(0).max(1);
    for units in &mut formats {
        // The last unit without a number is used as often as there is something left.
        let size = size_of(units);
        if let Some(unit) = units.iter_mut().rev().find(|unit| unit.size() > 0)
            && unit.repeat.is_none()
        {
            unit.repeat = Some(1 + (block - size) / unit.size());
        }
    }
    let mut out = BufWriter::with_capacity(1 << 16, io::stdout().lock());
    let mut place = 0_u64;
    while place < skip {
        let mut buffer = vec![0; (skip - place).min(1 << 16) as usize];
        match input.fill(&mut buffer) {
            0 => break,
            count => place += count as u64,
        }
    }
    let mut buffer = vec![0; block];
    let mut last: Option<Vec<u8>> = None;
    let mut is_hidden = false;
    let mut left = len;
    let fail = |err: io::Error| format!("stdout: {}", describe(&err));
    loop {
        let wanted = left.min(block as u64) as usize;
        let count = input.fill(&mut buffer[..wanted]);
        if count == 0 {
            break;
        }
        left -= count as u64;
        if !shows_all && count == block && last.as_ref() == Some(&buffer) {
            if !is_hidden {
                out.write_all(b"*\n").map_err(fail)?;
            }
            is_hidden = true;
        } else {
            is_hidden = false;
            for units in &formats {
                line(&mut out, units, &buffer[..count], place).map_err(fail)?;
            }
            last = Some(buffer.clone());
        }
        place += count as u64;
    }
    // What is written only once, at the end. The last format decides.
    let ending = formats
        .iter()
        .flatten()
        .flat_map(|unit| &unit.pieces)
        .rev()
        .find_map(|piece| match piece {
            Piece::Value {
                flags,
                width,
                letter,
                ..
            } => letter.strip_prefix("_A").map(|kind| (flags, *width, kind)),
            Piece::Text(_) => None,
        });
    if let Some((flags, width, kind)) = ending.filter(|_| place > 0) {
        out.write_all(&address(flags, width, kind, place))
            .map_err(fail)?;
        out.write_all(b"\n").map_err(fail)?;
    }
    if !input.is_fine && place == 0 {
        eprintln!("hexdump: all input file arguments failed");
    }
    out.flush().map_err(fail)?;
    Ok(input.is_fine)
}

fn address(flags: &str, width: usize, kind: &str, place: u64) -> Vec<u8> {
    let text = match kind {
        "d" => place.to_string(),
        "o" => format!("{place:o}"),
        _ => format!("{place:x}"),
    };
    pad(text, flags, width).into_bytes()
}

fn pad(text: String, flags: &str, width: usize) -> String {
    match (flags.contains('-'), flags.contains('0')) {
        (true, _) => format!("{text:<width$}"),
        (_, true) => format!("{text:0>width$}"),
        _ => format!("{text:>width$}"),
    }
}

fn line(out: &mut impl Write, units: &[Unit], block: &[u8], place: u64) -> io::Result<()> {
    let is_final =
        |piece: &Piece| matches!(piece, Piece::Value { letter, .. } if letter.starts_with("_A"));
    if units.iter().flat_map(|unit| &unit.pieces).any(is_final) {
        return Ok(());
    }
    let mut at = 0;
    for unit in units {
        let repeat = unit.repeat.unwrap_or(1);
        for turn in 0..repeat {
            let last_text = unit.pieces.len() - 1;
            for (index, piece) in unit.pieces.iter().enumerate() {
                match piece {
                    Piece::Text(text) => {
                        // A blank at the end is only between the values of a unit.
                        let is_last = index == last_text && repeat > 1 && turn + 1 == repeat;
                        let text = match text.split_last() {
                            Some((last, start)) if is_last && last.is_ascii_whitespace() => start,
                            _ => text,
                        };
                        out.write_all(text)?;
                    }
                    Piece::Value {
                        flags,
                        width,
                        precision,
                        letter,
                        size,
                    } => {
                        if let Some(kind) = letter.strip_prefix("_a") {
                            out.write_all(&address(flags, *width, kind, place + at as u64))?;
                            continue;
                        }
                        let bytes = &block[at.min(block.len())..(at + size).min(block.len())];
                        at += size;
                        let text = match bytes.is_empty() {
                            // Values that are missing leave room, so that what follows lines up.
                            true => " ".repeat(*width),
                            false => value(bytes, letter, flags, *precision, *width),
                        };
                        out.write_all(text.as_bytes())?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn value(
    bytes: &[u8],
    letter: &str,
    flags: &str,
    precision: Option<usize>,
    width: usize,
) -> String {
    let mut wide = [0; 8];
    let len = bytes.len().min(8);
    wide[..len].copy_from_slice(&bytes[..len]);
    let number = u64::from_le_bytes(wide);
    let signed = match len {
        1 => i64::from(number as i8),
        2 => i64::from(number as i16),
        4 => i64::from(number as i32),
        _ => number as i64,
    };
    let is_visible = |byte: u8| matches!(byte, 32..127);
    let digits = |text: String| match precision {
        Some(precision) => format!("{text:0>precision$}"),
        None => text,
    };
    let special = |byte: u8| match byte {
        0 => Some("\\0"),
        7 => Some("\\a"),
        8 => Some("\\b"),
        9 => Some("\\t"),
        10 => Some("\\n"),
        11 => Some("\\v"),
        12 => Some("\\f"),
        13 => Some("\\r"),
        _ => None,
    };
    const NAMES: [&str; 32] = [
        "nul", "soh", "stx", "etx", "eot", "enq", "ack", "bel", "bs", "ht", "lf", "vt", "ff", "cr",
        "so", "si", "dle", "dc1", "dc2", "dc3", "dc4", "nak", "syn", "etb", "can", "em", "sub",
        "esc", "fs", "gs", "rs", "us",
    ];
    let float = || match len {
        4 => f64::from(f32::from_bits(number as u32)),
        _ => f64::from_bits(number),
    };
    let text = match letter {
        "d" | "i" => {
            let text = digits(signed.unsigned_abs().to_string());
            let sign = match signed {
                ..0 => "-",
                _ if flags.contains('+') => "+",
                _ => "",
            };
            format!("{sign}{text}")
        }
        "u" => digits(number.to_string()),
        "o" => digits(format!("{number:o}")),
        "x" if flags.contains('#') => format!("0x{}", digits(format!("{number:x}"))),
        "x" => digits(format!("{number:x}")),
        "X" => digits(format!("{number:X}")),
        "c" | "_p" if is_visible(bytes[0]) => char::from(bytes[0]).to_string(),
        "c" => char::from(bytes[0]).to_string(),
        "_p" => String::from("."),
        "_c" => match (special(bytes[0]), is_visible(bytes[0])) {
            (Some(text), _) => text.to_owned(),
            (_, true) => char::from(bytes[0]).to_string(),
            _ => format!("{:03o}", bytes[0]),
        },
        "_u" => match bytes[0] {
            byte @ 0..32 => NAMES[usize::from(byte)].to_owned(),
            127 => String::from("del"),
            byte @ 32..127 => char::from(byte).to_string(),
            byte => format!("{byte:02x}"),
        },
        "s" => String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_owned(),
        "e" | "E" => format!("{:.1$e}", float(), precision.unwrap_or(6)),
        _ => format!("{:.1$}", float(), precision.unwrap_or(6)),
    };
    pad(text, flags, width)
}
