//! Compares two files byte by byte.

use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader, path,
};

const HELP: &str = "\
Usage: cmp [OPTION]... FILE1 [FILE2 [SKIP1 [SKIP2]]]
Say where two files begin to differ. `-` or no FILE2 is the standard input. The
first SKIP1 and SKIP2 bytes are left out.

  -b, --print-bytes           show the bytes that differ
  -i, --ignore-initial=SKIP   leave out the first SKIP bytes, or SKIP1:SKIP2
  -l, --verbose               show all bytes that differ
  -n, --bytes=LIMIT           compare at most LIMIT bytes
  -s, --quiet, --silent       print nothing

Numbers can end with K, M, or G. The exit status is 0 if nothing differs, 1 if
something does, and 2 for errors.
";

const KNOWN: Known = Known {
    short: "bi:ln:sv",
    long: &[
        ("print-bytes", 'b'),
        ("ignore-initial=", 'i'),
        ("verbose", 'l'),
        ("bytes=", 'n'),
        ("quiet", 's'),
        ("silent", 's'),
        ("help", 'h'),
        ("version", 'v'),
    ],
    stops_early: false,
};

struct Input {
    name: String,
    /// The size, if that is known before.
    size: Option<u64>,
    file: BufReader<Box<dyn Read>>,
}

fn open(name: &[u8], skip: u64) -> Result<Input, String> {
    let shown = String::from_utf8_lossy(name).into_owned();
    let fail = |err: io::Error| format!("{shown}: {}", describe(&err));
    let mut size = None;
    let file: Box<dyn Read> = match name {
        b"-" => Box::new(io::stdin()),
        _ => {
            let file = File::open(path(name)).map_err(fail)?;
            let info = file.metadata().map_err(fail)?;
            size = info.is_file().then_some(info.len());
            Box::new(file)
        }
    };
    let mut file = BufReader::with_capacity(1 << 16, file);
    io::copy(&mut file.by_ref().take(skip), &mut io::sink()).map_err(fail)?;
    Ok(Input {
        name: shown,
        size,
        file,
    })
}

fn number(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|char: char| !char.is_ascii_digit());
    let factor = match &text[digits.len()..] {
        "" => 1,
        "k" | "K" | "KiB" => 1 << 10,
        "kB" => 1000,
        "M" | "MiB" => 1 << 20,
        "MB" => 1_000_000,
        "G" | "GiB" => 1 << 30,
        "GB" => 1_000_000_000,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(factor)
}

/// A byte as `cat -v` shows it.
fn visible(byte: u8) -> String {
    let (start, byte) = if byte >= 128 {
        ("M-", byte - 128)
    } else {
        ("", byte)
    };
    match byte {
        127 => format!("{start}^?"),
        0..32 => format!("{start}^{}", char::from(byte + 64)),
        _ => format!("{start}{}", char::from(byte)),
    }
}

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(is_same) => ExitCode::from(u8::from(!is_same)),
        Err(message) => {
            if !message.is_empty() {
                eprintln!("cmp: {message}");
            }
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<bool, String> {
    let hint = |message: String| format!("{message}\ncmp: Try 'cmp --help' for more information.");
    let found = KNOWN.parse(args::all()).map_err(hint)?;
    let (mut shows_bytes, mut is_verbose, mut is_silent) = (false, false, false);
    let mut limit = u64::MAX;
    let mut skips = [0, 0];
    for (letter, value) in &found.options {
        let text = String::from_utf8_lossy(value.as_deref().unwrap_or_default());
        let parse = |what: &str, text: &str| {
            number(text).ok_or_else(|| hint(format!("invalid {what} '{text}'")))
        };
        match letter {
            'b' => shows_bytes = true,
            'l' => is_verbose = true,
            's' => is_silent = true,
            'n' => limit = parse("--bytes value", &text)?,
            'i' => {
                let (first, second) = text.split_once(':').unwrap_or((&text, &text));
                skips = [
                    parse("--ignore-initial value", first)?,
                    parse("--ignore-initial value", second)?,
                ];
            }
            'h' => {
                print!("{HELP}");
                return Ok(true);
            }
            _ => {
                println!(
                    "cmp (ristux) {}, compatible with GNU diffutils 3.10",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(true);
            }
        }
    }
    let rest = &found.rest;
    if rest.is_empty() {
        return Err(hint(String::from("missing operand after 'cmp'")));
    }
    if let Some(extra) = rest.get(4) {
        return Err(hint(format!(
            "extra operand '{}'",
            String::from_utf8_lossy(extra)
        )));
    }
    for (at, skip) in rest.iter().skip(2).enumerate() {
        let text = String::from_utf8_lossy(skip);
        skips[at] = number(&text)
            .ok_or_else(|| hint(format!("invalid --ignore-initial value '{text}'")))?;
    }
    if is_verbose && is_silent {
        return Err(hint(String::from("options -l and -s are incompatible")));
    }
    let second = rest.get(1).map_or(b"-".as_slice(), Vec::as_slice);
    // The status is enough for those who want to hear nothing.
    let quiet = |message: String| if is_silent { String::new() } else { message };
    let mut left = open(&rest[0], skips[0]).map_err(quiet)?;
    let mut right = open(second, skips[1]).map_err(quiet)?;
    let sizes = [&left, &right].map(|input| input.size.unwrap_or(i64::MAX as u64));
    let width = sizes[0].min(sizes[1]).min(limit).to_string().len();
    let mut out = BufWriter::new(io::stdout().lock());
    let is_same = compare(
        &mut left,
        &mut right,
        (limit, width),
        (shows_bytes, is_verbose, is_silent),
        &mut out,
    )?;
    out.flush()
        .map_err(|err| format!("standard output: {}", describe(&err)))?;
    Ok(is_same)
}

fn compare(
    left: &mut Input,
    right: &mut Input,
    (limit, width): (u64, usize),
    (shows_bytes, is_verbose, is_silent): (bool, bool, bool),
    out: &mut impl Write,
) -> Result<bool, String> {
    let write = |err: io::Error| format!("standard output: {}", describe(&err));
    let (mut at, mut line, mut is_same) = (0_u64, 1_u64, true);
    // Whether the last byte ended a line.
    let mut is_at_start = true;
    let mut buffers = (vec![0; 1 << 16], vec![0; 1 << 16]);
    while at < limit {
        let wanted = (limit - at).min(1 << 16) as usize;
        let read = |input: &mut Input, buffer: &mut [u8]| {
            let mut len = 0;
            while len < buffer.len() {
                match input.file.read(&mut buffer[len..]) {
                    Ok(0) => break,
                    Ok(count) => len += count,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(format!("{}: {}", input.name, describe(&err))),
                }
            }
            Ok(len)
        };
        let left_len = read(left, &mut buffers.0[..wanted])?;
        let right_len = read(right, &mut buffers.1[..wanted])?;
        let len = left_len.min(right_len);
        let (old, new) = (&buffers.0[..len], &buffers.1[..len]);
        if old == new {
            line += memchr::memchr_iter(b'\n', old).count() as u64;
        } else {
            for (index, (first, second)) in old.iter().zip(new).enumerate() {
                if first != second {
                    is_same = false;
                    if is_silent {
                        return Ok(false);
                    }
                    let place = at + index as u64 + 1;
                    if is_verbose {
                        match shows_bytes {
                            true => writeln!(
                                out,
                                "{place:width$} {first:3o} {:4} {second:3o} {}",
                                visible(*first),
                                visible(*second)
                            ),
                            false => writeln!(out, "{place:width$} {first:3o} {second:3o}"),
                        }
                        .map_err(write)?;
                    } else {
                        let bytes = match shows_bytes {
                            true => format!(
                                " is {first:3o} {} {second:3o} {}",
                                visible(*first),
                                visible(*second)
                            ),
                            false => String::new(),
                        };
                        writeln!(
                            out,
                            "{} {} differ: byte {place}, line {line}{bytes}",
                            left.name, right.name
                        )
                        .map_err(write)?;
                        return Ok(false);
                    }
                }
                line += u64::from(*first == b'\n');
            }
        }
        if len > 0 {
            is_at_start = old[len - 1] == b'\n';
        }
        at += len as u64;
        if left_len != right_len {
            if !is_silent {
                out.flush().map_err(write)?;
                let name = if left_len < right_len {
                    &left.name
                } else {
                    &right.name
                };
                match (at, is_verbose) {
                    (0, _) => eprintln!("cmp: EOF on {name} which is empty"),
                    (_, true) => eprintln!("cmp: EOF on {name} after byte {at}"),
                    (_, false) if is_at_start => {
                        eprintln!("cmp: EOF on {name} after byte {at}, line {}", line - 1)
                    }
                    _ => eprintln!("cmp: EOF on {name} after byte {at}, in line {line}"),
                }
            }
            return Ok(false);
        }
        if len < wanted {
            break;
        }
    }
    Ok(is_same)
}
