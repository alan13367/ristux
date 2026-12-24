//! The ways in which a command ends early.

use std::{fmt::Display, io};

/// Why a command ends early. Git tells three kinds apart, by their first word and their status.
#[derive(Debug)]
pub enum Stop {
    /// `fatal: ...`, with status 128.
    Fatal(String),
    /// `error: ...`, with the given status.
    Error(String, u8),
    /// Everything was said already.
    Status(u8),
}

pub type Result<T = ()> = std::result::Result<T, Stop>;

impl Stop {
    /// Says why, and gives the status to end with.
    pub fn report(&self) -> u8 {
        match self {
            Self::Fatal(message) => {
                eprintln!("fatal: {message}");
                128
            }
            Self::Error(message, status) => {
                eprintln!("error: {message}");
                *status
            }
            Self::Status(status) => *status,
        }
    }
}

impl From<gix::Error> for Stop {
    fn from(err: gix::Error) -> Self {
        Self::Fatal(err.to_string())
    }
}

impl From<io::Error> for Stop {
    fn from(err: io::Error) -> Self {
        Self::Fatal(ristux_programs::describe(&err))
    }
}

/// Ends with `fatal: ...` and status 128.
pub fn fatal<T>(message: impl Into<String>) -> Result<T> {
    Err(Stop::Fatal(message.into()))
}

/// Ends with `error: ...` and status 1.
pub fn error<T>(message: impl Into<String>) -> Result<T> {
    Err(Stop::Error(message.into(), 1))
}

/// Turns the error of a file into `fatal: <what> '<name>': <reason>`.
pub trait About<T> {
    fn about(self, what: impl Display) -> Result<T>;
}

impl<T> About<T> for io::Result<T> {
    fn about(self, what: impl Display) -> Result<T> {
        self.map_err(|err| Stop::Fatal(format!("{what}: {}", ristux_programs::describe(&err))))
    }
}
