//! What Cargo and gix use of the crate `curl`, on the HTTP client of our own programs.
//!
//! It speaks HTTP/1.1, over several connections that stay open. HTTP/2 and proxies are
//! missing; asking for a proxy is an error.

pub mod easy;
pub mod multi;
mod transfer;

use std::{fmt, io};

use ristux_http::{Failure, describe};

pub(crate) const UNSUPPORTED: u32 = 4;
pub(crate) const NO_PROXY: u32 = 5;
pub(crate) const NOT_TAKEN: u32 = 23;
pub(crate) const NOT_READ: u32 = 26;
pub(crate) const ABORTED: u32 = 42;
pub(crate) const TOO_MANY_REDIRECTS: u32 = 47;
pub(crate) const NOT_SENT: u32 = 55;
pub(crate) const NOT_REPEATABLE: u32 = 65;

/// Why a transfer failed, with the numbers of libcurl.
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    code: u32,
    extra: Option<String>,
}

impl Error {
    pub fn new(code: u32) -> Self {
        Self { code, extra: None }
    }

    pub(crate) fn with(code: u32, extra: impl Into<String>) -> Self {
        let extra = Some(extra.into());
        Self { code, extra }
    }

    /// What went wrong while the content of an answer was read.
    pub(crate) fn receiving(err: &io::Error) -> Self {
        let code = match err.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => 28,
            io::ErrorKind::UnexpectedEof => 18,
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => 61,
            _ => 56,
        };
        Self::with(code, describe(err))
    }

    pub fn code(&self) -> u32 {
        self.code
    }

    pub fn description(&self) -> &str {
        match self.code {
            1 => "Unsupported protocol",
            3 => "URL using bad/illegal format or missing URL",
            4 => "A requested feature is not built in",
            5 => "Couldn't resolve proxy name",
            6 => "Couldn't resolve host name",
            7 => "Couldn't connect to server",
            18 => "Transferred a partial file",
            23 => "Failed writing received data to disk/application",
            26 => "Failed to open/read local data from file/application",
            28 => "Timeout was reached",
            35 => "SSL connect error",
            42 => "Operation was aborted by an application callback",
            47 => "Number of redirects hit maximum amount",
            52 => "Server returned nothing (no headers, no data)",
            55 => "Failed sending data to the peer",
            56 => "Failure when receiving data from the peer",
            60 => "SSL peer certificate or SSH remote key was not OK",
            61 => "Unrecognized or bad HTTP Content or Transfer-Encoding",
            65 => "Send failed since rewinding of the data stream failed",
            77 => "Problem with the SSL CA cert (path? access rights?)",
            _ => "Unknown error",
        }
    }

    pub fn extra_description(&self) -> Option<&str> {
        self.extra.as_deref()
    }

    pub fn set_extra(&mut self, extra: String) {
        self.extra = Some(extra);
    }

    pub fn is_aborted_by_callback(&self) -> bool {
        self.code == ABORTED
    }

    pub fn is_couldnt_connect(&self) -> bool {
        self.code == 7
    }

    pub fn is_couldnt_resolve_host(&self) -> bool {
        self.code == 6
    }

    /// Never, because this is not what fails: there are no proxies, so trying again is useless.
    pub fn is_couldnt_resolve_proxy(&self) -> bool {
        false
    }

    pub fn is_file_couldnt_read_file(&self) -> bool {
        self.code == 37
    }

    pub fn is_http2_error(&self) -> bool {
        self.code == 16
    }

    pub fn is_http2_stream_error(&self) -> bool {
        self.code == 92
    }

    pub fn is_operation_timedout(&self) -> bool {
        self.code == 28
    }

    pub fn is_partial_file(&self) -> bool {
        self.code == 18
    }

    pub fn is_recv_error(&self) -> bool {
        self.code == 52 || self.code == 56
    }

    pub fn is_send_error(&self) -> bool {
        self.code == NOT_SENT
    }

    pub fn is_ssl_connect_error(&self) -> bool {
        self.code == 35
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        Self::with(failure.status.into(), failure.message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.description())?;
        match &self.extra {
            Some(extra) => write!(f, " ({extra})"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for Error {}

/// A handle that is used for something it cannot do now.
#[derive(Clone, Debug)]
pub struct MultiError(());

impl MultiError {
    pub(crate) fn new() -> Self {
        Self(())
    }

    pub fn is_call_perform(&self) -> bool {
        false
    }
}

impl fmt::Display for MultiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the transfer is not over")
    }
}

impl std::error::Error for MultiError {}

#[derive(Debug)]
pub struct Version(());

impl Version {
    pub fn get() -> Self {
        Self(())
    }

    pub fn version(&self) -> &str {
        "ristux-http"
    }

    pub fn vendored(&self) -> bool {
        true
    }

    pub fn ssl_version(&self) -> Option<&str> {
        Some("rustls")
    }
}
