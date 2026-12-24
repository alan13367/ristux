//! Writes the characters of each line backwards.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Write},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader, path,
};

const KNOWN: Known = Known {
    short: "0h",
    long: &[("zero", '0'), ("help", 'h')],
    stops_early: false,
};

fn turn(line: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(line.len());
    for chunk in line.utf8_chunks() {
        // The end goes first, so everything is put together backwards.
        result.extend(
            chunk
                .valid()
                .chars()
                .map(|char| char.to_string().into_bytes()),
        );
        result.extend(chunk.invalid().iter().map(|byte| vec![*byte]));
    }
    result.into_iter().rev().flatten().collect()
}

fn main() -> ExitCode {
    end_with_reader();
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprintln!("rev: {message}\nTry 'rev --help' for more information.");
            return ExitCode::FAILURE;
        }
    };
    let mut end = b'\n';
    for (letter, _) in &found.options {
        if *letter == 'h' {
            println!(
                "Usage: rev [-0] [FILE]...\nWrite each line backwards.\n\n  -0, --zero  lines end with a zero byte"
            );
            return ExitCode::SUCCESS;
        }
        end = 0;
    }
    let mut status = ExitCode::SUCCESS;
    let mut out = BufWriter::new(io::stdout().lock());
    let mut show = |input: &mut dyn BufRead| -> io::Result<()> {
        let mut line = Vec::new();
        while input.read_until(end, &mut line)? > 0 {
            let has_end = line.pop_if(|byte| *byte == end).is_some();
            out.write_all(&turn(&line))?;
            if has_end {
                out.write_all(&[end])?;
            }
            line.clear();
        }
        out.flush()
    };
    let mut complain = |name: &[u8], err: &io::Error| {
        eprintln!(
            "rev: cannot open {}: {}",
            String::from_utf8_lossy(name),
            describe(err)
        );
        status = ExitCode::FAILURE;
    };
    if found.rest.is_empty()
        && let Err(err) = show(&mut io::stdin().lock())
    {
        complain(b"stdin", &err);
    }
    for name in &found.rest {
        let result = File::open(path(name)).and_then(|file| show(&mut BufReader::new(file)));
        if let Err(err) = result {
            complain(name, &err);
        }
    }
    status
}
