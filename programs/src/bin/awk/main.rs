//! Works on text line by line, with programs of patterns and actions.

mod lex;
mod parse;
mod run;
mod streams;
mod tree;
mod value;

use std::{env, fs, io::Read, os::unix::ffi::OsStringExt, process::ExitCode, thread};

use ristux_programs::{
    args::{self, Known},
    describe, path, regex,
};
use run::{Awk, NAMES, Stop};

const HELP: &str = "\
Usage: awk [OPTION]... 'program' [FILE | VAR=VALUE]...
       awk [OPTION]... -f program-file [FILE | VAR=VALUE]...

  -F, --field-separator=FS  what stands between fields
  -v, --assign=VAR=VALUE    set a variable before the program starts
  -f, --file=FILE           read the program from a file, also several times
  -e, --source=TEXT         add to the program
      --help                print this text
      --version             print the version

The language is that of POSIX, with these additions of GNU awk: ** and **=,
BEGINFILE, ENDFILE, nextfile, switch, length and delete for whole arrays,
gensub, patsplit, asort, asorti, strtonum, and, or, xor, lshift, rshift, compl,
systime, strftime, mktime, IGNORECASE, FPAT, RT, ERRNO, PROCINFO[\"sorted_in\"],
and regular expressions in RS. In `for (key in array)`, keys come in the order
in which they were added.
";

const KNOWN: Known = Known {
    short: "F:v:f:e:E:i:l:VhbcOPrSW:MnNtsCgIo::d::p::D::L::",
    long: &[
        ("field-separator=", 'F'),
        ("assign=", 'v'),
        ("file=", 'f'),
        ("exec=", 'E'),
        ("include=", 'i'),
        ("load=", 'l'),
        ("bignum", 'M'),
        ("non-decimal-data", 'n'),
        ("use-lc-numeric", 'N'),
        ("lint-old", 't'),
        ("no-optimize", 's'),
        ("optimize", 'O'),
        ("copyright", 'C'),
        ("gen-pot", 'g'),
        ("trace", 'I'),
        ("pretty-print=?", 'o'),
        ("dump-variables=?", 'd'),
        ("profile=?", 'p'),
        ("debug=?", 'D'),
        ("lint=?", 'L'),
        ("source=", 'e'),
        ("version", 'V'),
        ("help", 'h'),
        ("posix", 'P'),
        ("traditional", 'P'),
        ("re-interval", 'r'),
        ("characters-as-bytes", 'b'),
        ("sandbox", 'S'),
    ],
    stops_early: true,
};

fn read(name: &[u8]) -> Result<Vec<u8>, String> {
    let mut text = Vec::new();
    let result = match name {
        b"-" | b"/dev/stdin" => std::io::stdin().read_to_end(&mut text),
        _ => fs::File::open(path(name)).and_then(|mut file| file.read_to_end(&mut text)),
    };
    let name = String::from_utf8_lossy(name);
    match result {
        Ok(_) => Ok(text),
        Err(err) => Err(format!(
            "fatal: cannot open source file `{name}' for reading: {}",
            describe(&err)
        )),
    }
}

/// Gives the exit status, or a message and the status for it.
fn run() -> Result<u8, (String, u8)> {
    let usage = "Usage: awk [OPTION]... 'program' [FILE | VAR=VALUE]...";
    let found = KNOWN
        .parse(args::all())
        .map_err(|err| (format!("{err}\n{usage}"), 1))?;
    let mut program: Option<Vec<u8>> = None;
    let mut separator = None;
    let mut assignments = Vec::new();
    let (mut edits, mut is_sandboxed) = (false, false);
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        match letter {
            'F' => separator = Some(value),
            'v' => assignments.push(value),
            'i' if value == b"inplace" => edits = true,
            'l' if value == b"inplace" => edits = true,
            'l' => {}
            'b' => regex::use_bytes(),
            'S' => is_sandboxed = true,
            'f' | 'e' | 'E' | 'i' => {
                let text = if letter != 'e' {
                    read(&value).map_err(|err| (err, 2))?
                } else {
                    value
                };
                let program = program.get_or_insert_default();
                program.extend(text);
                program.push(b'\n');
            }
            'h' => {
                print!("{HELP}");
                return Ok(0);
            }
            'V' => {
                println!(
                    "awk (ristux) {}, compatible with GNU Awk 5.2.1",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(0);
            }
            _ => {}
        }
    }
    let mut arguments = found.rest;
    let program = match program {
        Some(program) => program,
        None if arguments.is_empty() => return Err((String::from(usage), 1)),
        None => arguments.remove(0),
    };
    let program = parse::parse(&program, NAMES).map_err(|err| (err, 1))?;
    let mut awk = Awk::new(program);
    awk.is_sandboxed = is_sandboxed;
    arguments.insert(0, b"awk".to_vec());
    awk.set_arguments(arguments);
    awk.set_information();
    awk.set_environment(env::vars_os().map(|(name, value)| (name.into_vec(), value.into_vec())));
    let message = |stop| match stop {
        Stop::Error(message) => (format!("fatal: {message}"), 2),
        _ => (String::new(), 2),
    };
    if let Some(separator) = separator {
        awk.assign(b"FS", &separator).map_err(message)?;
    }
    if edits {
        let suffix = [&b"inplace::suffix="[..], b"INPLACE_SUFFIX="];
        let suffix = assignments
            .iter()
            .find_map(|text| suffix.iter().find_map(|start| text.strip_prefix(*start)));
        awk.edits = Some(suffix.unwrap_or_default().to_vec());
    }
    for assignment in assignments {
        if assignment.starts_with(b"inplace::") {
            continue;
        }
        let Some((name, value)) = Awk::assignment(&assignment) else {
            let shown = String::from_utf8_lossy(&assignment);
            let message = format!("fatal: `{shown}' argument to `-v' not in `var=value' form");
            return Err((message, 1));
        };
        awk.assign(name, value).map_err(message)?;
    }
    let status = awk.start();
    if regex::gave_up() {
        eprintln!("awk: a search took too long, and results may be wrong");
        return Ok(2);
    }
    Ok(status)
}

fn main() -> ExitCode {
    regex::use_locale();
    // Functions that call themselves need more room than the first thread has.
    let result = thread::Builder::new().stack_size(256 << 20).spawn(run);
    let result = result
        .map_err(|err| (describe(&err), 2))
        .and_then(|thread| {
            thread
                .join()
                .unwrap_or_else(|_| Err((String::from("fatal: internal error"), 2)))
        });
    match result {
        Ok(status) => ExitCode::from(status),
        Err((err, status)) => {
            eprintln!("awk: {err}");
            ExitCode::from(status)
        }
    }
}
