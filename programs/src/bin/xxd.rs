//! Shows data as hexadecimal digits, and makes data of them again.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader, path,
};

const HELP: &str = "\
Usage: xxd [OPTION]... [INPUT [OUTPUT]]
Show data as hexadecimal digits, or with -r make data of them.

  -a          show lines with only zeros once
  -b          show bits
  -c COLUMNS  show COLUMNS bytes per line (16; for -i 12, for -p 30, for -b 6)
  -d          show places as decimal numbers
  -e          show the bytes of each group backwards
  -E          show characters in EBCDIC (not supported)
  -g SIZE     put a blank after SIZE bytes (2; for -e 4, for -b 1)
  -i          write a table in the language C
  -l LEN      stop after LEN bytes
  -n NAME     the name of the table for -i
  -o OFFSET   add OFFSET to the places
  -p          write only the digits
  -r          make data of digits, also of those of -p
  -s [+][-]PLACE  begin at PLACE; with `-`, counted from the end
  -u          use capital letters
";

const KNOWN: Known = Known {
    short: "abc:deEg:hil:n:o:prR:s:uvC",
    long: &[
        ("help", 'h'),
        ("version", 'v'),
        ("ps", 'p'),
        ("plain", 'p'),
        ("revert", 'r'),
        ("bits", 'b'),
        ("cols=", 'c'),
        ("len=", 'l'),
        ("include", 'i'),
        ("seek=", 's'),
    ],
    stops_early: false,
};

#[derive(Default)]
struct Options {
    skips_zeros: bool,
    bits: bool,
    columns: Option<usize>,
    decimal: bool,
    is_little: bool,
    group: Option<usize>,
    is_table: bool,
    len: Option<u64>,
    name: Option<String>,
    offset: u64,
    is_plain: bool,
    is_backwards: bool,
    start: i64,
    from_end: bool,
    is_upper: bool,
    capital_name: bool,
}

/// A number in decimal, or in hexadecimal or octal digits in the way of C.
fn number(text: &str) -> Option<i64> {
    let (sign, text) = match text.strip_prefix('-') {
        Some(text) => (-1, text),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let value = match (
        text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")),
        text.strip_prefix('0'),
    ) {
        (Some(digits), _) => i64::from_str_radix(digits, 16),
        (_, Some(digits)) if !digits.is_empty() => i64::from_str_radix(digits, 8),
        _ => text.parse(),
    };
    value.ok().map(|value| value * sign)
}

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err((status, message)) => {
            eprintln!("xxd: {message}");
            ExitCode::from(status)
        }
    }
}

fn run() -> Result<(), (u8, String)> {
    let wrong = |message: String| (1, message);
    // Options with one dash can be long here.
    let args = args::all().into_iter().map(|arg| match arg.as_slice() {
        b"-ps" | b"-plain" | b"-postscript" => b"-p".to_vec(),
        b"-revert" => b"-r".to_vec(),
        b"-bits" => b"-b".to_vec(),
        b"-cols" => b"-c".to_vec(),
        b"-groupsize" => b"-g".to_vec(),
        b"-len" | b"-length" => b"-l".to_vec(),
        b"-seek" | b"-skip" => b"-s".to_vec(),
        b"-offset" => b"-o".to_vec(),
        b"-include" => b"-i".to_vec(),
        b"-name" => b"-n".to_vec(),
        b"-uppercase" => b"-u".to_vec(),
        b"-capitalize" => b"-C".to_vec(),
        b"-decimal" => b"-d".to_vec(),
        b"-little-endian" => b"-e".to_vec(),
        b"-autoskip" => b"-a".to_vec(),
        b"-version" => b"-v".to_vec(),
        b"-help" => b"-h".to_vec(),
        _ => arg,
    });
    let found = KNOWN.parse(args).map_err(wrong)?;
    let mut options = Options::default();
    for (letter, value) in found.options {
        let text = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
        let count = || {
            let count = number(&text).and_then(|count| usize::try_from(count).ok());
            count.ok_or_else(|| wrong(format!("invalid number '{text}'")))
        };
        match letter {
            'a' => options.skips_zeros = true,
            'b' => options.bits = true,
            'c' => options.columns = Some(count()?),
            'C' => options.capital_name = true,
            'd' => options.decimal = true,
            'e' => options.is_little = true,
            'g' => options.group = Some(count()?),
            'i' => options.is_table = true,
            'l' => options.len = Some(count()? as u64),
            'n' => options.name = Some(text),
            'o' => options.offset = count()? as u64,
            'p' => options.is_plain = true,
            'r' => options.is_backwards = true,
            's' => {
                options.start =
                    number(&text).ok_or_else(|| wrong(format!("invalid number '{text}'")))?;
                options.from_end = options.start < 0;
            }
            'u' => options.is_upper = true,
            // There are no colors.
            'R' => {}
            'h' => {
                print!("{HELP}");
                return Ok(());
            }
            'v' => {
                println!("xxd (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => return Err(wrong(format!("option -{letter} is not supported"))),
        }
    }
    let mut rest = found.rest.iter();
    let (input, output) = (rest.next(), rest.next());
    let name = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
    let input_name = input.filter(|input| *input != b"-");
    let mut input: Box<dyn Read> = match input_name {
        Some(file) => {
            let fail = |err: io::Error| (2, format!("{}: {}", name(file), describe(&err)));
            let mut opened = File::open(path(file)).map_err(fail)?;
            if options.start != 0 && !options.is_backwards {
                let len = opened.metadata().map_err(fail)?.len();
                if options.from_end && options.start.unsigned_abs() > len {
                    return Err((4, String::from("Sorry, cannot seek.")));
                }
                let place = match options.from_end {
                    true => SeekFrom::End(options.start),
                    false => SeekFrom::Start(options.start as u64),
                };
                let at = opened.seek(place).map_err(fail)?;
                options.start = at as i64;
            }
            Box::new(opened)
        }
        None => {
            let mut stdin = io::stdin().lock();
            if options.from_end {
                return Err((4, String::from("Sorry, cannot seek.")));
            }
            if !options.is_backwards {
                let skipped = io::copy(
                    &mut stdin.by_ref().take(options.start as u64),
                    &mut io::sink(),
                );
                skipped.map_err(|err| (2, describe(&err)))?;
            }
            Box::new(stdin)
        }
    };
    if let Some(len) = options.len {
        input = Box::new(input.take(len));
    }
    let input = BufReader::with_capacity(1 << 16, input);
    let output: Box<dyn Write> = match output.filter(|output| *output != b"-") {
        Some(file) => Box::new(
            File::create(path(file))
                .map_err(|err| (3, format!("{}: {}", name(file), describe(&err))))?,
        ),
        None => Box::new(io::stdout().lock()),
    };
    let mut output = BufWriter::with_capacity(1 << 16, output);
    let result = match (options.is_backwards, options.is_table) {
        (true, _) => backwards(input, &mut output, &options),
        (_, true) => {
            let name = options
                .name
                .clone()
                .or_else(|| input_name.map(|file| name(file)));
            table(input, &mut output, &options, name)
        }
        _ => dump(input, &mut output, &options),
    };
    result
        .and_then(|()| output.flush())
        .map_err(|err| (2, describe(&err)))
}

fn digits(byte: u8, options: &Options) -> String {
    match (options.bits, options.is_upper) {
        (true, _) => format!("{byte:08b}"),
        (_, true) => format!("{byte:02X}"),
        _ => format!("{byte:02x}"),
    }
}

/// Reads as much as fits, or less at the end.
fn fill(input: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut len = 0;
    while len < buffer.len() {
        match input.read(&mut buffer[len..]) {
            Ok(0) => break,
            Ok(count) => len += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(len)
}

fn dump(mut input: impl Read, out: &mut impl Write, options: &Options) -> io::Result<()> {
    let usual = match (options.is_plain, options.bits) {
        (true, _) => 30,
        (_, true) => 6,
        _ => 16,
    };
    let columns = match options.columns {
        Some(0) if options.is_plain => usize::MAX,
        columns => columns.filter(|columns| *columns > 0).unwrap_or(usual),
    };
    let group = match options.group {
        Some(0) => columns,
        Some(group) => group,
        None if options.is_little => 4,
        None if options.bits => 1,
        None => 2,
    };
    if columns == usize::MAX {
        let mut data = Vec::new();
        input.read_to_end(&mut data)?;
        let line: String = data.iter().map(|byte| digits(*byte, options)).collect();
        return if data.is_empty() {
            Ok(())
        } else {
            writeln!(out, "{line}")
        };
    }
    let mut buffer = vec![0; columns];
    let mut place = options.start as u64 + options.offset;
    let width = if options.bits { 8 } else { 2 };
    // How often a line with only zeros came, and the last one.
    let mut zeros = 0;
    let mut hidden = Vec::new();
    loop {
        let len = fill(&mut input, &mut buffer)?;
        if len == 0 {
            break;
        }
        let bytes = &buffer[..len];
        let mut line = String::new();
        if options.is_plain {
            line.extend(bytes.iter().map(|byte| digits(*byte, options)));
        } else {
            line += &match options.decimal {
                true => format!("{place:08}: "),
                false if options.is_upper => format!("{place:08X}: "),
                false => format!("{place:08x}: "),
            };
            for (index, chunk) in (0..columns).collect::<Vec<_>>().chunks(group).enumerate() {
                if index > 0 {
                    line.push(' ');
                }
                let mut order = chunk.to_vec();
                if options.is_little {
                    // Groups that are cut off are filled from the left.
                    order = (chunk[0]..chunk[0] + group).rev().collect();
                }
                for at in order {
                    match bytes.get(at) {
                        Some(byte) => line += &digits(*byte, options),
                        None => line += &" ".repeat(width),
                    }
                }
            }
            line += "  ";
            let char = |byte: &u8| {
                if matches!(byte, 32..127) {
                    char::from(*byte)
                } else {
                    '.'
                }
            };
            line.extend(bytes.iter().map(char));
        }
        line.push('\n');
        place += len as u64;
        if options.skips_zeros && bytes.iter().all(|byte| *byte == 0) {
            zeros += 1;
            match zeros {
                1 => out.write_all(line.as_bytes())?,
                _ => {
                    if zeros == 3 {
                        out.write_all(b"*\n")?;
                    }
                    hidden = line.into_bytes();
                }
            }
            continue;
        }
        if zeros == 2 {
            out.write_all(&hidden)?;
        }
        (zeros, hidden) = (0, Vec::new());
        out.write_all(line.as_bytes())?;
    }
    if zeros > 1 {
        out.write_all(&hidden)?;
    }
    Ok(())
}

fn table(
    mut input: impl Read,
    out: &mut impl Write,
    options: &Options,
    name: Option<String>,
) -> io::Result<()> {
    let columns = options.columns.filter(|columns| *columns > 0).unwrap_or(12);
    let mut data = Vec::new();
    input.read_to_end(&mut data)?;
    let name = name.map(|name| {
        let mut name: String = name
            .chars()
            .map(|char| {
                if char.is_ascii_alphanumeric() {
                    char
                } else {
                    '_'
                }
            })
            .collect();
        if name.starts_with(|char: char| char.is_ascii_digit()) {
            name.insert_str(0, "__");
        }
        if options.capital_name {
            name.to_uppercase()
        } else {
            name
        }
    });
    if let Some(name) = &name {
        writeln!(out, "unsigned char {name}[] = {{")?;
    }
    let sign = if options.is_upper { "0X" } else { "0x" };
    let lines: Vec<String> = data
        .chunks(columns)
        .map(|chunk| {
            let bytes: Vec<_> = chunk
                .iter()
                .map(|byte| format!("{sign}{}", digits(*byte, options)))
                .collect();
            format!("  {}", bytes.join(", "))
        })
        .collect();
    out.write_all(lines.join(",\n").as_bytes())?;
    if !lines.is_empty() {
        out.write_all(b"\n")?;
    }
    if let Some(name) = &name {
        let suffix = if options.capital_name { "_LEN" } else { "_len" };
        writeln!(out, "}};\nunsigned int {name}{suffix} = {};", data.len())?;
    }
    Ok(())
}

fn backwards(input: impl BufRead, out: &mut impl Write, options: &Options) -> io::Result<()> {
    let digit = |byte: u8| char::from(byte).to_digit(16).map(|digit| digit as u8);
    let mut place = 0_i64;
    let mut half = None;
    for line in input.split(b'\n') {
        let line = line?;
        let mut digits = line.as_slice();
        let mut left = usize::MAX;
        if !options.is_plain {
            let Some(end) = line.iter().position(|byte| *byte == b':') else {
                continue;
            };
            let Ok(start) = i64::from_str_radix(String::from_utf8_lossy(&line[..end]).trim(), 16)
            else {
                continue;
            };
            // Gaps between lines are filled with zeros.
            let start = start + options.start;
            if start > place {
                io::copy(&mut io::repeat(0).take((start - place) as u64), out)?;
                place = start;
            }
            digits = &line[end + 1..];
            // Two blanks end the digits.
            let end = digits
                .windows(2)
                .skip(1)
                .position(|pair| pair == b"  ")
                .map_or(digits.len(), |at| at + 1);
            digits = &digits[..end];
            left = options.columns.filter(|columns| *columns > 0).unwrap_or(16);
        }
        if options.bits {
            for word in digits
                .split(|byte| *byte == b' ')
                .filter(|word| word.len() == 8)
            {
                if let Ok(byte) = u8::from_str_radix(&String::from_utf8_lossy(word), 2) {
                    out.write_all(&[byte])?;
                    place += 1;
                }
            }
            continue;
        }
        for byte in digits {
            let Some(value) = digit(*byte) else {
                if !byte.is_ascii_whitespace() {
                    half = None;
                }
                continue;
            };
            match half.take() {
                None => half = Some(value),
                Some(high) if left > 0 => {
                    out.write_all(&[high << 4 | value])?;
                    place += 1;
                    left -= 1;
                }
                Some(_) => break,
            }
        }
        if !options.is_plain {
            half = None;
        }
    }
    Ok(())
}
