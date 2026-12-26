//! Changes how the letters of a text are written as bytes.

use std::{
    fs::File,
    io::{self, BufWriter, Read, Write},
    process::ExitCode,
};

use encoding_rs::{DecoderResult, EncoderResult, Encoding};
use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader, letters, path,
};

const HELP: &str = "\
Usage: iconv [OPTION]... [-f ENCODING] [-t ENCODING] [FILE]...
Change how the letters of a text are written as bytes. Without FILE, or for `-`, read the standard
input. Without -f or -t, the encoding is UTF-8.

  -f, --from-code=NAME  how the text is now
  -t, --to-code=NAME    how it shall be. After NAME//TRANSLIT, letters that do not exist there are
                          written with similar ones, and after NAME//IGNORE left out
  -c                    leave out what cannot be written
  -l, --list            show the names of all encodings
  -o, --output=FILE     write the result into FILE
  -s, --silent          no warnings
      --verbose         accepted
";

const KNOWN: Known = Known {
    short: "f:t:clo:sV",
    long: &[
        ("from-code=", 'f'),
        ("to-code=", 't'),
        ("list", 'l'),
        ("output=", 'o'),
        ("silent", 's'),
        ("verbose", 's'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

/// Names for `-l`. Many others work, too.
const NAMES: &str = "\
ASCII// US-ASCII//
BIG5// BIG5-HKSCS//
CP437// IBM437//
CP850// IBM850//
CP866// IBM866//
EUC-JP//
EUC-KR// CP949//
GB18030//
GBK// GB2312// CP936//
ISO-2022-JP//
ISO-8859-1// LATIN1// L1//
ISO-8859-2// LATIN2//
ISO-8859-3// LATIN3//
ISO-8859-4// LATIN4//
ISO-8859-5// CYRILLIC//
ISO-8859-6// ARABIC//
ISO-8859-7// GREEK//
ISO-8859-8// HEBREW//
ISO-8859-9// LATIN5//
ISO-8859-10// LATIN6//
ISO-8859-11// TIS-620//
ISO-8859-13//
ISO-8859-14//
ISO-8859-15// LATIN-9//
ISO-8859-16//
KOI8-R//
KOI8-U//
MACINTOSH// MAC//
SHIFT-JIS// SJIS// CP932//
UCS-2// UCS-2BE// UCS-2LE//
UCS-4// UCS-4BE// UCS-4LE//
UTF-8// UTF8//
UTF-16// UTF-16BE// UTF-16LE//
UTF-32// UTF-32BE// UTF-32LE//
WINDOWS-874// CP874//
WINDOWS-1250// CP1250//
WINDOWS-1251// CP1251//
WINDOWS-1252// CP1252//
WINDOWS-1253// CP1253//
WINDOWS-1254// CP1254//
WINDOWS-1255// CP1255//
WINDOWS-1256// CP1256//
WINDOWS-1257// CP1257//
WINDOWS-1258// CP1258//
";

#[derive(Clone, Copy, PartialEq)]
enum Order {
    Big,
    Little,
    /// As the first two bytes of the text say, and little for a new one.
    Marked,
}

#[derive(Clone, Copy)]
enum Code {
    Ascii,
    Latin1,
    Table(&'static str),
    Units2(Order),
    Units4(Order),
    /// The flag is for those whose bytes from 128 to 159 are no letters, but which the library
    /// takes for those of Windows.
    Other(&'static Encoding, bool),
}

fn code(name: &str) -> Option<Code> {
    let plain: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
    let plain = plain.to_ascii_uppercase();
    let label = |label: &str| Encoding::for_label(label.as_bytes());
    Some(match plain.as_str() {
        "" | "UTF8" | "UTF8MAC" | "CHAR" => Code::Other(encoding_rs::UTF_8, false),
        "ASCII" | "USASCII" | "ANSIX341968" | "646" | "C" | "POSIX" | "ISO646US" => Code::Ascii,
        "ISO88591" | "LATIN1" | "L1" | "CP819" | "IBM819" | "88591" => Code::Latin1,
        "CP437" | "IBM437" | "437" => Code::Table(letters::CP437),
        "CP850" | "IBM850" | "850" => Code::Table(letters::CP850),
        "UTF16" | "UNICODE" => Code::Units2(Order::Marked),
        "UTF16LE" | "UCS2LE" | "UCS2" | "UNICODELITTLE" | "WCHART16" => Code::Units2(Order::Little),
        "UTF16BE" | "UCS2BE" | "ISO10646UCS2" | "UNICODEBIG" => Code::Units2(Order::Big),
        "UTF32" => Code::Units4(Order::Marked),
        "UTF32LE" | "UCS4LE" | "WCHART" | "INTERNAL" => Code::Units4(Order::Little),
        "UTF32BE" | "UCS4BE" | "UCS4" | "ISO10646UCS4" => Code::Units4(Order::Big),
        "ISO88599" | "LATIN5" | "L5" => Code::Other(encoding_rs::WINDOWS_1254, true),
        "ISO885911" | "TIS620" => Code::Other(encoding_rs::WINDOWS_874, true),
        "SJIS" | "SHIFTJIS" | "CP932" | "MSKANJI" => Code::Other(encoding_rs::SHIFT_JIS, false),
        "EUCJP" | "UJIS" => Code::Other(encoding_rs::EUC_JP, false),
        "EUCKR" | "CP949" | "UHC" => Code::Other(encoding_rs::EUC_KR, false),
        "GBK" | "GB2312" | "CP936" | "EUCCN" => Code::Other(encoding_rs::GBK, false),
        "BIG5" | "BIG5HKSCS" | "CP950" => Code::Other(encoding_rs::BIG5, false),
        "KOI8R" => Code::Other(encoding_rs::KOI8_R, false),
        "KOI8U" => Code::Other(encoding_rs::KOI8_U, false),
        "CP866" | "IBM866" | "866" => Code::Other(encoding_rs::IBM866, false),
        "LATIN9" => Code::Other(encoding_rs::ISO_8859_15, false),
        "MAC" | "MACINTOSH" => Code::Other(encoding_rs::MACINTOSH, false),
        plain => {
            let windows = plain.strip_prefix("CP").or(plain.strip_prefix("WINDOWS"));
            let found = match windows.or(plain.strip_prefix("MSCP")) {
                Some(number) => label(&format!("windows-{number}")),
                None => match plain.strip_prefix("ISO8859") {
                    Some(number) => label(&format!("iso-8859-{number}")),
                    None => label(&name.to_ascii_lowercase()),
                },
            };
            Code::Other(found?, false)
        }
    })
}

/// What is wrong with a text, after what is fine.
enum Problem {
    /// Bytes that mean nothing, and how many of them.
    Illegal(usize),
    /// The text ends within a letter.
    Incomplete,
}

/// Reads letters until there is a problem. Returns how many bytes that were.
fn decode(code: Code, input: &[u8], out: &mut String) -> (usize, Option<Problem>) {
    let units = |size: usize, is_big: bool| {
        input.chunks_exact(size).map(move |unit| {
            let add = |value, byte: &u8| value << 8 | u32::from(*byte);
            match is_big {
                true => unit.iter().fold(0, add),
                false => unit.iter().rev().fold(0, add),
            }
        })
    };
    let single = |letter: &dyn Fn(u8) -> Option<char>, out: &mut String| {
        for (at, byte) in input.iter().enumerate() {
            match letter(*byte) {
                Some(letter) => out.push(letter),
                None => return (at, Some(Problem::Illegal(1))),
            }
        }
        (input.len(), None)
    };
    match code {
        Code::Ascii => single(&|byte| byte.is_ascii().then_some(byte.into()), out),
        Code::Latin1 => single(&|byte| Some(byte.into()), out),
        Code::Table(upper) => {
            let upper: Vec<char> = upper.chars().collect();
            let letter = |byte: u8| match byte.checked_sub(128) {
                Some(at) => upper.get(usize::from(at)).copied(),
                None => Some(byte.into()),
            };
            single(&letter, out)
        }
        Code::Units2(order) => {
            let mut at = 0;
            let mut units = units(2, order == Order::Big).peekable();
            while let Some(unit) = units.next() {
                let mut len = 2;
                let letter = match unit {
                    0xd800..0xdc00 => match units.next_if(|it| (0xdc00..0xe000).contains(it)) {
                        Some(low) => {
                            len = 4;
                            char::from_u32(0x1_0000 + ((unit - 0xd800) << 10 | (low - 0xdc00)))
                        }
                        None if units.peek().is_none() => return (at, Some(Problem::Incomplete)),
                        None => None,
                    },
                    unit => char::from_u32(unit),
                };
                let Some(letter) = letter else {
                    return (at, Some(Problem::Illegal(2)));
                };
                out.push(letter);
                at += len;
            }
            (at, (at < input.len()).then_some(Problem::Incomplete))
        }
        Code::Units4(order) => {
            let mut at = 0;
            for unit in units(4, order == Order::Big) {
                let Some(letter) = char::from_u32(unit) else {
                    return (at, Some(Problem::Illegal(4)));
                };
                out.push(letter);
                at += 4;
            }
            (at, (at < input.len()).then_some(Problem::Incomplete))
        }
        Code::Other(encoding, has_controls) => {
            if has_controls && let Some(at) = input.iter().position(|it| (128..160).contains(it)) {
                let (read, problem) = decode(Code::Other(encoding, false), &input[..at], out);
                if problem.is_some() {
                    return (read, problem);
                }
                out.push(input[at].into());
                let (read, problem) = decode(code, &input[at + 1..], out);
                return (at + 1 + read, problem);
            }
            let start = out.len();
            let mut decoder = encoding.new_decoder_without_bom_handling();
            let most = decoder.max_utf8_buffer_length_without_replacement(input.len());
            out.reserve(most.unwrap_or(input.len() * 4) + 16);
            let (result, read) = decoder.decode_to_string_without_replacement(input, out, true);
            // The library reads bytes of Windows that mean nothing as control characters.
            if encoding.is_single_byte() && encoding != encoding_rs::MACINTOSH {
                let is_gap = |it: char| ('\u{80}'..'\u{a0}').contains(&it);
                if encoding.name().starts_with("windows")
                    && let Some((at, letter)) = out[start..].char_indices().find(|it| is_gap(it.1))
                {
                    let place = out[start..start + at].chars().count();
                    let _ = letter;
                    out.truncate(start + at);
                    return (place, Some(Problem::Illegal(1)));
                }
            }
            match result {
                DecoderResult::Malformed(len, after) => {
                    let len = usize::from(len);
                    let at = read - len - usize::from(after);
                    // All that is left is the beginning of a letter.
                    let is_end = at + len == input.len() && encoding == encoding_rs::UTF_8;
                    let is_begun = is_end && input[at] >= 0xc2 && input[at] < 0xf5;
                    let problem = if is_begun {
                        Problem::Incomplete
                    } else {
                        Problem::Illegal(len)
                    };
                    (at, Some(problem))
                }
                _ => (input.len(), None),
            }
        }
    }
}

/// Writes letters until one does not exist. Returns how many bytes of the text that were.
fn encode(code: Code, text: &str, out: &mut Vec<u8>) -> usize {
    let mut single = |byte: &dyn Fn(char) -> Option<u8>| {
        for (at, letter) in text.char_indices() {
            match byte(letter) {
                Some(byte) => out.push(byte),
                None => return at,
            }
        }
        text.len()
    };
    match code {
        Code::Ascii => single(&|it| u8::try_from(it).ok().filter(u8::is_ascii)),
        Code::Latin1 => single(&|it| u8::try_from(it).ok()),
        Code::Table(upper) => {
            let upper: Vec<char> = upper.chars().collect();
            single(&|letter| match letter.is_ascii() {
                true => u8::try_from(letter).ok(),
                false => upper
                    .iter()
                    .position(|it| *it == letter)
                    .map(|it| it as u8 + 128),
            })
        }
        Code::Units2(order) => {
            for unit in text.encode_utf16() {
                out.extend(match order {
                    Order::Big => unit.to_be_bytes(),
                    _ => unit.to_le_bytes(),
                });
            }
            text.len()
        }
        Code::Units4(order) => {
            for letter in text.chars() {
                out.extend(match order {
                    Order::Big => u32::from(letter).to_be_bytes(),
                    _ => u32::from(letter).to_le_bytes(),
                });
            }
            text.len()
        }
        Code::Other(encoding, _) if encoding == encoding_rs::UTF_8 => {
            out.extend_from_slice(text.as_bytes());
            text.len()
        }
        Code::Other(encoding, _) => {
            let mut encoder = encoding.new_encoder();
            let most = encoder.max_buffer_length_from_utf8_without_replacement(text.len());
            out.reserve(most.unwrap_or(text.len() * 4) + 16);
            let (result, read) =
                encoder.encode_from_utf8_to_vec_without_replacement(text, out, true);
            match result {
                EncoderResult::Unmappable(letter) => read - letter.len_utf8(),
                _ => read,
            }
        }
    }
}

/// A letter, written with others that look similar.
fn similar(letter: char) -> &'static str {
    const SIMILAR: &[(&str, &str)] = &[
        ("‘’‚‛′", "'"),
        ("“”„‟″", "\""),
        ("‐‑‒–−", "-"),
        ("—―", "-"),
        ("…", "..."),
        ("€", "EUR"),
        ("£", "GBP"),
        ("¥", "JPY"),
        ("©", "(C)"),
        ("®", "(R)"),
        ("™", "(TM)"),
        ("«", "<<"),
        ("»", ">>"),
        ("½", " 1/2 "),
        ("¼", " 1/4 "),
        ("¾", " 3/4 "),
        ("×", "x"),
        ("•·", "."),
        ("→", "->"),
        ("←", "<-"),
        ("⇒", "=>"),
        ("≤", "<="),
        ("≥", ">="),
        ("≠", "/="),
        ("\u{a0}\u{2002}\u{2003}\u{2009}\u{202f}", " "),
        ("\u{ad}", "-"),
        ("µμ", "u"),
        ("²", "^2"),
        ("³", "^3"),
        ("¹", "^1"),
        ("ß", "ss"),
        ("ẞ", "SS"),
        ("æ", "ae"),
        ("Æ", "AE"),
        ("œ", "oe"),
        ("Œ", "OE"),
        ("ﬁ", "fi"),
        ("ﬂ", "fl"),
        ("þ", "th"),
        ("Þ", "TH"),
        ("àáâãäåāăą", "a"),
        ("ÀÁÂÃÄÅĀĂĄ", "A"),
        ("çćĉċč", "c"),
        ("ÇĆĈĊČ", "C"),
        ("ðďđ", "d"),
        ("ÐĎĐ", "D"),
        ("èéêëēĕėęě", "e"),
        ("ÈÉÊËĒĔĖĘĚ", "E"),
        ("ĝğġģ", "g"),
        ("ĜĞĠĢ", "G"),
        ("ĥħ", "h"),
        ("ĤĦ", "H"),
        ("ìíîïĩīĭįı", "i"),
        ("ÌÍÎÏĨĪĬĮİ", "I"),
        ("ĵ", "j"),
        ("Ĵ", "J"),
        ("ķ", "k"),
        ("Ķ", "K"),
        ("ĺļľł", "l"),
        ("ĹĻĽŁ", "L"),
        ("ñńņň", "n"),
        ("ÑŃŅŇ", "N"),
        ("òóôõöøōŏő", "o"),
        ("ÒÓÔÕÖØŌŎŐ", "O"),
        ("ŕŗř", "r"),
        ("ŔŖŘ", "R"),
        ("śŝşšș", "s"),
        ("ŚŜŞŠȘ", "S"),
        ("ţťŧț", "t"),
        ("ŢŤŦȚ", "T"),
        ("ùúûüũūŭůűų", "u"),
        ("ÙÚÛÜŨŪŬŮŰŲ", "U"),
        ("ŵ", "w"),
        ("Ŵ", "W"),
        ("ýÿŷ", "y"),
        ("ÝŶŸ", "Y"),
        ("źżž", "z"),
        ("ŹŻŽ", "Z"),
    ];
    SIMILAR
        .iter()
        .find(|it| it.0.contains(letter))
        .map_or("?", |it| it.1)
}

struct Converter {
    from: Code,
    to: Code,
    /// Whether similar letters are taken.
    is_similar: bool,
    /// Whether to go on after a letter that does not exist, and whether to say so at the end.
    skips: bool,
    says: bool,
    out: Box<dyn Write>,
    has_begun: bool,
}

impl Converter {
    /// Returns whether all could be written.
    fn convert(&mut self, mut input: &[u8]) -> Result<bool, String> {
        let whole = input.len();
        let mark = match self.from {
            Code::Units2(Order::Marked) => Some((2, &[0xff, 0xfe][..], &[0xfe, 0xff][..])),
            Code::Units4(Order::Marked) => {
                Some((4, &[0xff, 0xfe, 0, 0][..], &[0, 0, 0xfe, 0xff][..]))
            }
            _ => None,
        };
        let mut from = self.from;
        if let Some((len, little, big)) = mark {
            let is_big = input.starts_with(big);
            if is_big || input.starts_with(little) {
                input = &input[len..];
            }
            let order = if is_big { Order::Big } else { Order::Little };
            from = if len == 2 {
                Code::Units2(order)
            } else {
                Code::Units4(order)
            };
        }
        if !std::mem::replace(&mut self.has_begun, true)
            && matches!(
                self.to,
                Code::Units2(Order::Marked) | Code::Units4(Order::Marked)
            )
        {
            let mut start = Vec::new();
            encode(self.to, "\u{feff}", &mut start);
            self.write(&start)?;
        }
        let illegal = |at: usize| format!("illegal input sequence at position {at}");
        let mut is_fine = true;
        while !input.is_empty() {
            let mut text = String::new();
            let (read, problem) = decode(from, input, &mut text);
            let mut rest = text.as_str();
            while !rest.is_empty() {
                let mut out = Vec::new();
                let done = encode(self.to, rest, &mut out);
                self.write(&out)?;
                rest = &rest[done..];
                let Some(letter) = rest.chars().next() else {
                    break;
                };
                if self.is_similar {
                    let mut out = Vec::new();
                    encode(self.to, similar(letter), &mut out);
                    self.write(&out)?;
                } else if self.skips {
                    is_fine = false;
                } else {
                    // How far that is in the input: as long as what was read, written again.
                    let mut before = Vec::new();
                    encode(from, &text[..text.len() - rest.len()], &mut before);
                    return Err(illegal(whole - input.len() + before.len()));
                }
                rest = &rest[letter.len_utf8()..];
            }
            input = &input[read..];
            match problem {
                None => break,
                Some(Problem::Incomplete) => {
                    let text = "incomplete character or shift sequence at end of buffer";
                    return Err(text.into());
                }
                Some(Problem::Illegal(len)) if self.skips => {
                    is_fine = false;
                    input = &input[len.min(input.len())..];
                }
                Some(Problem::Illegal(_)) => return Err(illegal(whole - input.len())),
            }
        }
        if !is_fine && self.says {
            return Err(illegal(whole));
        }
        Ok(is_fine)
    }

    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let result = self.out.write_all(data);
        result.map_err(|err| format!("unable to write output: {}", describe(&err)))
    }
}

fn main() -> ExitCode {
    end_with_reader();
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprintln!("iconv: {message}\nTry `iconv --help' for more information.");
            return ExitCode::from(64);
        }
    };
    if found.has('h') {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if found.has('V') {
        println!("iconv (ristux) {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if found.has('l') {
        print!("{NAMES}");
        return ExitCode::SUCCESS;
    }
    let text =
        |letter| String::from_utf8_lossy(found.value(letter).unwrap_or_default()).into_owned();
    let (from, to) = (text('f'), text('t'));
    let mut parts = to.split("//");
    let to = parts.next().unwrap_or_default();
    let additions: Vec<String> = parts.map(str::to_ascii_uppercase).collect();
    let has = |name: &str| {
        additions
            .iter()
            .any(|it| it.split(',').any(|it| it == name))
    };
    let from = from.split("//").next().unwrap_or_default();
    let (from_code, to_code) = match (code(from), code(to)) {
        (Some(from), Some(to)) => (from, to),
        (None, _) | (_, None) => {
            let (way, name) = if code(from).is_none() {
                ("from", from)
            } else {
                ("to", to)
            };
            eprintln!(
                "iconv: conversion {way} `{name}' is not supported\n\
                 Try `iconv --help' for more information."
            );
            return ExitCode::FAILURE;
        }
    };
    // The files are read before the result is created, which can be one of them.
    let mut names = found.rest.clone();
    if names.is_empty() {
        names.push(b"-".to_vec());
    }
    let mut status = ExitCode::SUCCESS;
    let mut inputs = Vec::new();
    for name in &names {
        let mut data = Vec::new();
        let result = match name.as_slice() {
            b"-" => io::stdin().read_to_end(&mut data),
            name => File::open(path(name)).and_then(|mut file| file.read_to_end(&mut data)),
        };
        match result {
            Ok(_) => inputs.push(data),
            Err(err) => {
                let name = String::from_utf8_lossy(name);
                eprintln!("iconv: cannot open input file `{name}': {}", describe(&err));
                status = ExitCode::FAILURE;
            }
        }
    }
    let out: Box<dyn Write> = match found.value('o') {
        Some(name) => match File::create(path(name)) {
            Ok(file) => Box::new(BufWriter::new(file)),
            Err(err) => {
                eprintln!("iconv: cannot open output file: {}", describe(&err));
                return ExitCode::FAILURE;
            }
        },
        None => Box::new(BufWriter::new(io::stdout())),
    };
    let mut converter = Converter {
        from: from_code,
        to: to_code,
        is_similar: has("TRANSLIT"),
        skips: found.has('c') || has("IGNORE"),
        says: has("IGNORE") && !found.has('c'),
        out,
        has_begun: false,
    };
    for input in inputs {
        let result = converter.convert(&input);
        if let Err(err) = converter.out.flush() {
            eprintln!("iconv: unable to write output: {}", describe(&err));
            return ExitCode::FAILURE;
        }
        match result {
            Ok(true) => {}
            Ok(false) => status = ExitCode::FAILURE,
            Err(message) => {
                eprintln!("iconv: {message}");
                return ExitCode::FAILURE;
            }
        }
    }
    status
}
