//! What the programs here share.

pub mod accounts;
pub mod args;
pub mod boot_entries;
pub mod dates;
pub mod devices;
pub mod disks;
pub mod ext2;
pub mod fat;
pub mod format;
pub mod frames;
pub mod glob;
pub mod highlight;
pub mod http;
pub mod link;
pub mod markdown;
pub mod models;
pub mod pack;
pub mod peer;
pub mod people;
pub mod processes;
pub mod sandbox;
pub mod signals;
pub mod symbols;
pub mod terminal;
pub mod volumes;
pub use ristux_regex as regex;

use std::{io, path::PathBuf};

/// Ends quietly when nobody reads the output any more, as other programs do. The standard
/// library turns this off.
pub fn end_with_reader() {
    // SAFETY: This only sets how a signal is handled, before other threads exist.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
}

/// The message of an error without the number that the standard library adds.
pub fn describe(err: &io::Error) -> String {
    let text = err.to_string();
    match text.rfind(" (os error ") {
        Some(end) => text[..end].to_owned(),
        None => text,
    }
}

/// The port of a service such as `ssh`, for `tcp` or `udp`.
pub fn port_of(service: &str, kind: &str) -> Option<u16> {
    let text = std::fs::read_to_string("/etc/services").ok()?;
    text.lines().find_map(|line| {
        let mut words = line.split('#').next()?.split_whitespace();
        let (name, place) = (words.next()?, words.next()?);
        let port = place.strip_suffix(kind)?.strip_suffix('/')?;
        let is_it = name == service || words.any(|other| other == service);
        port.parse().ok().filter(|_| is_it)
    })
}

pub fn path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}
