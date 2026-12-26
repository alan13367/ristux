//! `as`: assembles a file for x86-64. The compiler calls it `ristux-as`.

use std::{
    env, fs,
    io::{self, Read},
    process::ExitCode,
};

const HELP: &str = "\
Usage: as [option...] [file]
Turns assembly for x86-64 into an object file. Without a file, it reads its input.

  -o FILE     Write the object file there, and not to a.out
  --64        Assemble for 64 bits, which is always so
  --help      Say this
  --version   Say the version

The options -g, -I DIRECTORY, --noexecstack, --fatal-warnings, and -W change nothing.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut output = "a.out".to_owned();
    let mut input = None;
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "-o" => output = arguments.next().ok_or("as: a file is missing after '-o'")?,
            "-I" => drop(arguments.next()),
            "--64" | "-g" | "--noexecstack" | "--execstack" | "--fatal-warnings" | "-W" | "--" => {}
            "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("as (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-" => input = None,
            _ if argument.starts_with("-I") => {}
            _ if argument.starts_with('-') => {
                return Err(format!(
                    "as: there is no option '{argument}'\nTry 'as --help'."
                ));
            }
            _ if input.is_some() => return Err("as: only one file is possible".into()),
            _ => input = Some(argument),
        }
    }
    let name = input.as_deref().unwrap_or("{standard input}");
    let mut source = Vec::new();
    match &input {
        Some(path) => fs::read(path).map(|bytes| source = bytes),
        None => io::stdin().read_to_end(&mut source).map(drop),
    }
    .map_err(|error| format!("as: {name}: {error}"))?;
    let object =
        ristux_assembler::assemble(&String::from_utf8_lossy(&source)).map_err(|errors| {
            let errors = errors.iter().map(|error| match error.line {
                0 => format!("{name}: Error: {}", error.message),
                line => format!("{name}:{line}: Error: {}", error.message),
            });
            errors.collect::<Vec<_>>().join("\n")
        })?;
    fs::write(&output, object).map_err(|error| format!("as: {output}: {error}"))
}
