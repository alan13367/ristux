//! Shows Markdown in the terminal.

use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
    markdown::{self, Settings},
    path, terminal,
};

const KNOWN: Known = Known {
    short: "w:c:ph",
    long: &[
        ("width=", 'w'),
        ("color=", 'c'),
        ("colour=", 'c'),
        ("pager", 'p'),
        ("help", 'h'),
    ],
    stops_early: false,
};

const HELP: &str = "\
Usage: md [OPTION]... [FILE]...
Show Markdown in the terminal. Without a FILE, or when it is -, read standard input.

  -w, --width=N        the longest line; usually that of the terminal, and at most 100
  -c, --color=WHEN     use colours always, never, or auto, which is only in a terminal
  -p, --pager          show it with 'less'
  -h, --help           show this help
";

/// Longer lines are hard to read.
const WIDEST: usize = 100;

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("md: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let found = KNOWN.parse(args::all())?;
    let mut has_colors = io::stdout().is_terminal();
    let mut width = terminal::width().min(WIDEST);
    let mut has_pager = false;
    for (letter, value) in found.options {
        let value = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
        match letter {
            'w' => {
                width = value
                    .parse()
                    .map_err(|_| format!("not a width: '{value}'"))?
            }
            'c' => match &*value {
                "always" => has_colors = true,
                "never" => has_colors = false,
                "auto" => {}
                _ => {
                    return Err(format!(
                        "colours can be always, never, or auto, not '{value}'"
                    ));
                }
            },
            'p' => has_pager = io::stdout().is_terminal(),
            _ => {
                print!("{HELP}");
                return Ok(());
            }
        }
    }
    let mut files = found.rest;
    if files.is_empty() {
        files.push(b"-".to_vec());
    }
    let mut output = String::new();
    for name in &files {
        let mut text = Vec::new();
        let result = match &**name {
            b"-" => io::stdin().read_to_end(&mut text).map(drop),
            _ => fs::read(path(name)).map(|found| text = found),
        };
        result.map_err(|err| format!("{}: {}", path(name).display(), describe(&err)))?;
        let text = String::from_utf8_lossy(&text);
        if !output.is_empty() {
            output.push('\n');
        }
        output += &markdown::show(&text, Settings { width, has_colors });
    }
    let result = match has_pager {
        true => terminal::page(&output),
        false => io::stdout().write_all(output.as_bytes()),
    };
    result.map_err(|err| describe(&err))
}
