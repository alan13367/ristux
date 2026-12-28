//! What the service for networks without a cable tells programs, and what they can ask it for.
//!
//! A request is a line with fields between tabs: `status`, `list`, `search`, `watch`,
//! `join NAME PASSWORD HIDDEN`, `leave`, `forget NAME`, `on`, or `off`. `status` gives one line,
//! and `watch` one after each change. `list` and `search` give a line for each network, but
//! `search` listens first. The others give `ok`, or `error` with a word that says why.

use std::{
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    time::Duration,
};

use crate::{
    saved::{escaped, unescaped},
    station::Problem,
};

pub const SOCKET: &str = "/run/wifi";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Stage {
    #[default]
    Off,
    Broken,
    Free,
    Joining,
    Joined,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Status {
    pub stage: Stage,
    /// Of the network, or empty.
    pub name: Vec<u8>,
    /// Why the radio does not work.
    pub problem: String,
    /// In dBm, and the channel, if a network is joined.
    pub signal: i8,
    pub channel: u8,
    /// Two letters, or `00`.
    pub country: String,
    pub is_searching: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Open,
    Password,
    /// It wants something that Ristux cannot do.
    Unsupported,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub signal: i8,
    pub channel: u8,
    pub access: Access,
    pub is_known: bool,
    pub is_joined: bool,
}

/// How good a signal is, from 0 to 4.
pub fn bars(signal: i8) -> u8 {
    match signal {
        -55..=i8::MAX => 4,
        -65..=-56 => 3,
        -75..=-66 => 2,
        -85..=-76 => 1,
        i8::MIN..=-86 => 0,
    }
}

const STAGES: [(Stage, &str); 5] = [
    (Stage::Off, "off"),
    (Stage::Broken, "broken"),
    (Stage::Free, "free"),
    (Stage::Joining, "joining"),
    (Stage::Joined, "joined"),
];

const ACCESSES: [(Access, &str); 3] = [
    (Access::Open, "open"),
    (Access::Password, "password"),
    (Access::Unsupported, "unsupported"),
];

fn word<T: PartialEq>(list: &[(T, &'static str)], value: &T) -> &'static str {
    let entry = list.iter().find(|(known, _)| known == value);
    entry.map_or("", |(_, word)| word)
}

fn value<T: Clone>(list: &[(T, &'static str)], word: &str) -> Option<T> {
    let entry = list.iter().find(|(_, known)| *known == word);
    entry.map(|(value, _)| value.clone())
}

impl Status {
    pub fn to_line(&self) -> String {
        let problem: String = self.problem.chars().filter(|it| !it.is_control()).collect();
        format!(
            "{}\t{}\t{problem}\t{}\t{}\t{}\t{}",
            word(&STAGES, &self.stage),
            escaped(&self.name),
            self.signal,
            self.channel,
            self.country,
            u8::from(self.is_searching),
        )
    }

    pub fn from_line(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.split('\t').collect();
        let [stage, name, problem, signal, channel, country, searching] = fields[..] else {
            return None;
        };
        Some(Self {
            stage: value(&STAGES, stage)?,
            name: unescaped(name).unwrap_or_default(),
            problem: problem.to_owned(),
            signal: signal.parse().ok()?,
            channel: channel.parse().ok()?,
            country: country.to_owned(),
            is_searching: searching == "1",
        })
    }
}

impl Entry {
    pub fn to_line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            escaped(&self.name),
            self.signal,
            self.channel,
            word(&ACCESSES, &self.access),
            u8::from(self.is_known),
            u8::from(self.is_joined),
        )
    }

    pub fn from_line(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.split('\t').collect();
        let [name, signal, channel, access, known, joined] = fields[..] else {
            return None;
        };
        Some(Self {
            name: unescaped(name)?,
            signal: signal.parse().ok()?,
            channel: channel.parse().ok()?,
            access: value(&ACCESSES, access)?,
            is_known: known == "1",
            is_joined: joined == "1",
        })
    }
}

/// Why something did not happen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    Problem(Problem),
    /// Only people at the computer may change it.
    NotAllowed,
    /// It has 8 to 63 letters without accents.
    BadPassword,
    /// The radio is off or does not work.
    NoRadio,
    Unknown,
}

const REFUSALS: [(Refusal, &str); 4] = [
    (Refusal::NotAllowed, "not-allowed"),
    (Refusal::BadPassword, "bad-password"),
    (Refusal::NoRadio, "no-radio"),
    (Refusal::Unknown, "unknown"),
];

impl Refusal {
    pub fn to_word(&self) -> String {
        match self {
            Self::Problem(problem) => problem.to_word(),
            other => word(&REFUSALS, other).to_owned(),
        }
    }

    pub fn from_word(word: &str) -> Self {
        let problem = Problem::from_word(word).map(Self::Problem);
        problem.or_else(|| value(&REFUSALS, word)).unwrap_or(Self::Unknown)
    }
}

/// Sends a request and reads everything that comes.
fn ask(line: &str) -> io::Result<String> {
    /// Joining takes some seconds, and searching before it, too.
    const PATIENCE: Duration = Duration::from_secs(90);
    let mut stream = UnixStream::connect(SOCKET)?;
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.write_all(format!("{line}\n").as_bytes())?;
    let mut text = String::new();
    stream.read_to_string(&mut text)?;
    Ok(text)
}

/// Whether this computer has a radio that Ristux knows.
pub fn is_there() -> bool {
    std::path::Path::new("/dev/wifi").exists()
}

pub fn status() -> io::Result<Status> {
    let text = ask("status")?;
    Status::from_line(text.trim_end_matches('\n')).ok_or(ErrorKind::InvalidData.into())
}

/// What was found in the last minute, or what is there now if it searches first.
pub fn list(searches: bool) -> io::Result<Vec<Entry>> {
    let text = ask(if searches { "search" } else { "list" })?;
    Ok(text.lines().filter_map(Entry::from_line).collect())
}

pub fn join(name: &[u8], password: &str, is_hidden: bool) -> io::Result<Result<(), Refusal>> {
    if password.chars().any(char::is_control) {
        return Ok(Err(Refusal::BadPassword));
    }
    let hidden = u8::from(is_hidden);
    change(&format!("join\t{}\t{password}\t{hidden}", escaped(name)))
}

pub fn leave() -> io::Result<Result<(), Refusal>> {
    change("leave")
}

pub fn forget(name: &[u8]) -> io::Result<Result<(), Refusal>> {
    change(&format!("forget\t{}", escaped(name)))
}

pub fn turn(is_on: bool) -> io::Result<Result<(), Refusal>> {
    change(if is_on { "on" } else { "off" })
}

fn change(line: &str) -> io::Result<Result<(), Refusal>> {
    let text = ask(line)?;
    let line = text.trim_end_matches('\n');
    match line.split_once('\t') {
        None if line == "ok" => Ok(Ok(())),
        Some(("error", word)) => Ok(Err(Refusal::from_word(word))),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

/// Hears of every change.
pub struct Watch(BufReader<UnixStream>, String);

impl Watch {
    pub fn new() -> io::Result<Self> {
        let mut stream = UnixStream::connect(SOCKET)?;
        stream.write_all(b"watch\n")?;
        stream.set_nonblocking(true)?;
        Ok(Self(BufReader::new(stream), String::new()))
    }

    /// The last news, or nothing if there is none. Never waits. After an error, the service is
    /// gone.
    pub fn news(&mut self) -> io::Result<Option<Status>> {
        let mut last = None;
        loop {
            match self.0.read_line(&mut self.1) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(_) if self.1.ends_with('\n') => {
                    last = Status::from_line(self.1.trim_end_matches('\n')).or(last);
                    self.1.clear();
                }
                Ok(_) => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(last),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }
}

impl AsFd for Watch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.get_ref().as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_keep_everything() {
        let status = Status {
            stage: Stage::Joined,
            name: b"a\tb\xff".to_vec(),
            problem: String::new(),
            signal: -61,
            channel: 36,
            country: "ES".into(),
            is_searching: true,
        };
        assert_eq!(Status::from_line(&status.to_line()), Some(status));
        let none = Status::default();
        assert_eq!(Status::from_line(&none.to_line()), Some(none));
        let entry = Entry {
            name: "café\\".into(),
            signal: -90,
            channel: 1,
            access: Access::Unsupported,
            is_known: true,
            is_joined: false,
        };
        assert_eq!(Entry::from_line(&entry.to_line()), Some(entry));
        assert_eq!(Entry::from_line("x\t1"), None);
    }

    #[test]
    fn refusals_have_words() {
        let all = [
            Refusal::Problem(Problem::WrongPassword),
            Refusal::Problem(Problem::Refused(17)),
            Refusal::Problem(Problem::Lost),
            Refusal::NotAllowed,
            Refusal::BadPassword,
            Refusal::NoRadio,
        ];
        for refusal in all {
            assert_eq!(Refusal::from_word(&refusal.to_word()), refusal);
        }
        assert_eq!(Refusal::from_word("?"), Refusal::Unknown);
    }
}
