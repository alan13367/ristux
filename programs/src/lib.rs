//! What the programs here share.

pub mod accounts;
pub mod args;
pub mod boot_entries;
pub mod cards;
pub mod changes;
pub mod cookies;
pub mod dates;
pub mod devices;
pub mod disks;
pub mod ext2;
pub mod fat;
pub mod foreign;
pub mod format;
pub mod frames;
pub mod glob;
pub mod holder;
pub mod letters;
pub mod link;
pub mod logins;
pub mod markdown;
pub mod models;
pub mod pack;
pub mod partitions;
pub mod peer;
pub mod people;
pub mod processes;
pub mod sandbox;
pub mod signals;
pub mod sockets;
pub mod symbols;
pub mod terminal;
pub mod volumes;
pub use ristux_http::{self as http, describe};
pub use ristux_regex as regex;

use std::path::PathBuf;

/// Ends quietly when nobody reads the output any more, as other programs do. The standard
/// library turns this off.
pub fn end_with_reader() {
    // SAFETY: This only sets how a signal is handled, before other threads exist.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
}

/// `/etc/hosts` with a new name for this computer. Many programs look it up, and without this line,
/// some wait for seconds until no server knows it.
pub fn hosts_with_own_name(hosts: &str, name: &str) -> String {
    const OWN: &str = "127.0.1.1";
    let is_other = |line: &&str| line.split_whitespace().next() != Some(OWN);
    let mut text: String = hosts
        .lines()
        .filter(is_other)
        .flat_map(|line| [line, "\n"])
        .collect();
    text.push_str(&format!("{OWN} {name}\n"));
    text
}

/// The port of a service such as `ssh`, for `tcp` or `udp`, or of a number.
pub fn port_of(service: &str, kind: &str) -> Option<u16> {
    if let Ok(port) = service.parse() {
        return Some(port);
    }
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

#[cfg(test)]
mod tests {
    use super::hosts_with_own_name;

    #[test]
    fn own_name() {
        let first = hosts_with_own_name("# names\n127.0.0.1 localhost\n", "one");
        assert_eq!(first, "# names\n127.0.0.1 localhost\n127.0.1.1 one\n");
        let second = hosts_with_own_name(&first, "two");
        assert_eq!(second, "# names\n127.0.0.1 localhost\n127.0.1.1 two\n");
        assert_eq!(hosts_with_own_name("", "one"), "127.0.1.1 one\n");
    }
}
