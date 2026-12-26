//! Commands for the network, as people know them from other systems, in one program.

mod dns;
mod links;
mod names;
mod old;
mod wget;

use std::{env, process::ExitCode};

use ristux_programs::{
    args::{self, Found, Known},
    end_with_reader,
};

/// What a command gives: its exit status, or a message and the status that goes with it.
pub type Outcome = Result<u8, (u8, String)>;

const COMMANDS: &[(&str, fn() -> Outcome)] = &[
    ("arp", old::arp),
    ("dig", names::dig),
    ("dnsdomainname", names::domain),
    ("host", names::host),
    ("ifconfig", old::ifconfig),
    ("netstat", old::netstat),
    ("nslookup", names::nslookup),
    ("route", old::route),
    ("wget", wget::wget),
];

/// Reads the options, and answers `--help` and `--version`.
pub fn options(known: &Known, name: &str, help: &str) -> Result<Option<Found>, (u8, String)> {
    let found = known.parse(args::all());
    let found = found.map_err(|err| (2, format!("{err}\nTry '{name} --help' for more.")))?;
    if found.has('\u{1}') {
        print!("{help}");
        return Ok(None);
    }
    if found.has('\u{2}') {
        println!("{name} (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    Ok(Some(found))
}

fn main() -> ExitCode {
    end_with_reader();
    let called = env::args_os()
        .next()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let called = called.rsplit('/').next().unwrap_or_default();
    let Some((name, run)) = COMMANDS.iter().find(|it| it.0 == called) else {
        let names: Vec<&str> = COMMANDS.iter().map(|it| it.0).collect();
        eprintln!(
            "This program has to be called as one of: {}",
            names.join(" ")
        );
        return ExitCode::FAILURE;
    };
    match run() {
        Ok(status) => ExitCode::from(status),
        Err((status, message)) => {
            // The names of requests to the kernel stand alone, as in net-tools.
            match message.starts_with("SIOC") {
                true => eprintln!("{message}"),
                false if message.is_empty() => {}
                false => eprintln!("{name}: {message}"),
            }
            ExitCode::from(status)
        }
    }
}
