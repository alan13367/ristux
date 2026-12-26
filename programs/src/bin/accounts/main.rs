//! `useradd`, `usermod`, `userdel`, `groupadd`, `groupmod`, `groupdel`, `gpasswd`, `chpasswd`,
//! `chage`, `chsh`, `adduser`, `deluser`, `addgroup`, `delgroup`, and `nologin`.

mod files;
#[path = "../../../../userland/src/password.rs"]
#[allow(dead_code, reason = "only `su` and others check passwords")]
mod password;
mod people;
mod teams;

extern crate alloc;

use std::{env, process::ExitCode};

use files::Failure;
use ristux_programs::{
    args::{self, Found, Known},
    end_with_reader,
};

type Outcome = Result<u8, Failure>;

const COMMANDS: &[(&str, fn() -> Outcome)] = &[
    ("addgroup", people::add_easily),
    ("adduser", people::add_easily),
    ("chage", people::chage),
    ("chpasswd", people::chpasswd),
    ("chsh", people::chsh),
    ("delgroup", teams::remove_easily),
    ("deluser", people::remove_easily),
    ("gpasswd", teams::gpasswd),
    ("groupadd", teams::groupadd),
    ("groupdel", teams::groupdel),
    ("groupmod", teams::groupmod),
    ("nologin", nologin),
    ("useradd", people::useradd),
    ("userdel", people::userdel),
    ("usermod", people::usermod),
];

fn nologin() -> Outcome {
    println!("This account is currently not available.");
    Ok(1)
}

fn name() -> String {
    let called = env::args_os()
        .next()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    // A login shell has a dash before its name.
    let name = called.rsplit('/').next().unwrap_or_default();
    name.trim_start_matches('-').to_owned()
}

/// Reads the options, and answers `--help`.
fn options(known: &Known, help: &str) -> Result<Option<Found>, Failure> {
    let found = known.parse(args::all());
    let found = found.map_err(|err| (2, format!("{err}\n{}", help.trim_end())))?;
    if found.has('\u{1}') {
        print!("{help}");
        return Ok(None);
    }
    Ok(Some(found))
}

fn text(found: &Found, letter: char) -> Option<String> {
    found
        .value(letter)
        .map(|it| String::from_utf8_lossy(it).into_owned())
}

/// The only word that is no option.
fn only_word(found: &Found, help: &str) -> Result<String, Failure> {
    match found.rest.as_slice() {
        [word] => Ok(String::from_utf8_lossy(word).into_owned()),
        _ => {
            eprint!("{help}");
            Err((2, String::new()))
        }
    }
}

/// Whether nothing in a value could break the files.
fn is_clean(value: &str) -> bool {
    !value.contains([':', '\n', '\r', '\0'])
}

fn is_good_name(name: &str) -> bool {
    let is_first = |it: char| it.is_ascii_alphabetic() || it == '_';
    let is_next = |it: char| it.is_ascii_alphanumeric() || "_-.".contains(it);
    let name = name.strip_suffix('$').unwrap_or(name);
    name.len() < 32 && name.starts_with(is_first) && name.chars().all(is_next)
}

fn main() -> ExitCode {
    end_with_reader();
    let name = name();
    let Some((_, run)) = COMMANDS.iter().find(|it| it.0 == name) else {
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
            if !message.is_empty() {
                eprintln!("{name}: {message}");
            }
            ExitCode::from(status)
        }
    }
}
