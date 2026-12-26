//! The sockets of this computer, as `/proc/net` lists them.

use std::{
    collections::HashMap,
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use crate::processes;

pub struct Socket {
    pub kind: &'static str,
    pub state: &'static str,
    pub received: u64,
    pub sent: u64,
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub number: u64,
    pub user: u32,
}

pub const STATES: [&str; 12] = [
    "UNKNOWN",
    "ESTAB",
    "SYN-SENT",
    "SYN-RECV",
    "FIN-WAIT-1",
    "FIN-WAIT-2",
    "TIME-WAIT",
    "UNCONN",
    "CLOSE-WAIT",
    "LAST-ACK",
    "LISTEN",
    "CLOSING",
];

fn address(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    // Each group of four bytes is a number of this processor.
    let words: Option<Vec<[u8; 4]>> = (0..ip.len() / 8)
        .map(|index| {
            let word = ip.get(index * 8..index * 8 + 8)?;
            Some(u32::from_str_radix(word, 16).ok()?.to_ne_bytes())
        })
        .collect();
    let ip = match words?.as_slice() {
        [only] => IpAddr::V4(Ipv4Addr::from(*only)),
        all => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(all.concat()).ok()?)),
    };
    Some(SocketAddr::new(ip, port))
}

/// The sockets of TCP and UDP.
pub fn all() -> Vec<Socket> {
    let mut found = Vec::new();
    for (kind, file) in [
        ("udp", "udp"),
        ("udp", "udp6"),
        ("tcp", "tcp"),
        ("tcp", "tcp6"),
    ] {
        let text = fs::read_to_string(format!("/proc/net/{file}")).unwrap_or_default();
        found.extend(text.lines().skip(1).filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (sent, received) = fields.get(4)?.split_once(':')?;
            let state = usize::from_str_radix(fields.get(3)?, 16).ok()?;
            Some(Socket {
                kind,
                state: STATES.get(state).copied().unwrap_or(STATES[0]),
                received: u64::from_str_radix(received, 16).ok()?,
                sent: u64::from_str_radix(sent, 16).ok()?,
                local: address(fields.get(1)?)?,
                remote: address(fields.get(2)?)?,
                number: fields.get(9)?.parse().ok()?,
                user: fields.get(7)?.parse().ok()?,
            })
        }));
    }
    found
}

/// The processes that have each socket open, with the number of the file.
pub fn owners() -> HashMap<u64, Vec<(String, i64, u64)>> {
    let mut found: HashMap<u64, Vec<(String, i64, u64)>> = HashMap::new();
    for process in processes::all() {
        let files = fs::read_dir(format!("/proc/{}/fd", process.pid));
        for file in files.into_iter().flatten().flatten() {
            let Ok(target) = fs::read_link(file.path()) else {
                continue;
            };
            let target = target.to_string_lossy().into_owned();
            let number = target.strip_prefix("socket:[");
            let number = number.and_then(|text| text.strip_suffix(']')?.parse().ok());
            let file = file.file_name().to_string_lossy().parse().ok();
            if let (Some(number), Some(file)) = (number, file) {
                let owner = (process.name.clone(), process.pid, file);
                found.entry(number).or_default().push(owner);
            }
        }
    }
    found
}

/// The names of services with their ports and protocols.
pub fn services() -> HashMap<(u16, String), String> {
    let text = fs::read_to_string("/etc/services").unwrap_or_default();
    let mut found = HashMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let (Some(name), Some(place)) = (words.next(), words.next()) else {
            continue;
        };
        if let Some((port, kind)) = place.split_once('/')
            && let Ok(port) = port.parse()
        {
            let place = (port, kind.to_owned());
            found.entry(place).or_insert_with(|| name.to_owned());
        }
    }
    found
}

/// A socket between programs on this computer.
pub struct Local {
    pub kind: &'static str,
    pub users: u32,
    pub is_listening: bool,
    pub is_connected: bool,
    pub number: u64,
    /// Empty if it has none.
    pub place: String,
}

pub fn local() -> Vec<Local> {
    let text = fs::read_to_string("/proc/net/unix").unwrap_or_default();
    let read = |line: &str| {
        let mut rest = line;
        let mut next = || {
            rest = rest.trim_start();
            let (word, after) = rest.split_at(rest.find(' ').unwrap_or(rest.len()));
            rest = after;
            word
        };
        let (_, users, _) = (next(), next(), next());
        let (flags, kind, state, number) = (next(), next(), next(), next());
        Some(Local {
            kind: match kind {
                "0001" => "stream",
                "0002" => "dgram",
                "0005" => "seqpacket",
                _ => "raw",
            },
            users: u32::from_str_radix(users, 16).ok()?,
            is_listening: u32::from_str_radix(flags, 16).ok()? & 0x10000 != 0,
            is_connected: state == "03",
            number: number.parse().ok()?,
            place: rest.trim_start().to_owned(),
        })
    };
    text.lines().skip(1).filter_map(read).collect()
}
