//! Addresses and names of computers.

use alloc::{string::String, vec::Vec};
use core::{fmt, net::IpAddr};

use crate::sys;

/// The formats are the same as in the C library, so there is only one copy of the code.
#[path = "../../toolchain/rust-overlay/libc/src/unix/ristux/names.rs"]
pub mod names;

pub use names::parse_number as parse_port;
use names::{Address, Addresses, Answer, Kind, Question};

/// These programs do not look for the names of cards.
fn no_cards(_: &[u8]) -> Option<u32> {
    None
}

pub fn parse_ipv4(text: &[u8]) -> Option<[u8; 4]> {
    names::parse_address(text, &no_cards).and_then(octets)
}

fn octets(address: Address) -> Option<[u8; 4]> {
    match address.ip {
        IpAddr::V4(ip) => Some(ip.octets()),
        IpAddr::V6(_) => None,
    }
}

fn first(found: &Addresses) -> Option<[u8; 4]> {
    found.as_slice().iter().copied().find_map(octets)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookupError {
    /// The name is not one that a computer can have.
    Invalid,
    /// There is no such computer.
    Unknown,
    /// Nobody to ask: there is no network, or it named no server.
    NoServer,
    NoAnswer,
}

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "not a valid name",
            Self::Unknown => "no such host",
            Self::NoServer => "no server for names; is there a network?",
            Self::NoAnswer => "the server for names does not answer",
        })
    }
}

/// The address of a computer with IPv4, given as such or by name.
pub fn lookup(host: &[u8]) -> Result<[u8; 4], LookupError> {
    if let Some(ip) = parse_ipv4(host) {
        return Ok(ip);
    }
    let host = host.strip_suffix(b".").unwrap_or(host);
    if Question::new(host, Kind::V4).is_none() {
        return Err(LookupError::Invalid);
    }
    let known = names::find_in_hosts(&read_file(c"/etc/hosts"), host, &no_cards);
    if let Some(ip) = first(&known) {
        return Ok(ip);
    }
    let servers = names::servers(&read_file(c"/etc/resolv.conf"), &no_cards);
    let servers = servers.as_slice().iter().copied().filter_map(octets);
    let servers: Vec<_> = servers
        .map(|ip| sys::SockAddrIn::new(ip, names::PORT))
        .collect();
    ask_servers(&servers, host)
}

/// Asks servers for the address of a name, one after the other.
pub fn ask_servers(servers: &[sys::SockAddrIn], host: &[u8]) -> Result<[u8; 4], LookupError> {
    let mut question = Question::new(host, Kind::V4).ok_or(LookupError::Invalid)?;
    if servers.is_empty() {
        return Err(LookupError::NoServer);
    }
    for _ in 0..names::ATTEMPTS {
        for server in servers {
            match ask(server, &mut question) {
                Some(Answer::Found(found)) => return first(&found).ok_or(LookupError::Unknown),
                Some(Answer::Unknown) => return Err(LookupError::Unknown),
                None => {}
            }
        }
    }
    Err(LookupError::NoAnswer)
}

fn read_file(path: &core::ffi::CStr) -> Vec<u8> {
    let mut data = Vec::new();
    let fd = sys::open(path.as_ptr().cast(), 0, 0) as i32;
    if fd < 0 {
        return data;
    }
    let mut buffer = [0; 1024];
    while let Ok(len @ 1..) = usize::try_from(sys::read(fd, &mut buffer)) {
        data.extend_from_slice(&buffer[..len]);
    }
    let _ = sys::close(fd);
    data
}

/// Asks one server once. Nothing means that no useful answer came.
fn ask(server: &sys::SockAddrIn, question: &mut Question) -> Option<Answer> {
    let mut id = [0; 2];
    if sys::getrandom(&mut id, 0) != 2 {
        return None;
    }
    question.set_id(id);
    let message = question.message();
    let fd = sys::socket(sys::AF_INET, sys::SOCK_DGRAM, 0) as i32;
    // A connected socket ignores what others send.
    let is_connected = sys::connect(fd, server) == 0;
    let mut result = None;
    if is_connected && sys::sendto(fd, message, 0) == message.len() as isize {
        let end = crate::checks::millis() + names::PATIENCE;
        let mut buffer = [0; names::MAX_MESSAGE];
        while result.is_none() {
            let left = end.saturating_sub(crate::checks::millis());
            let mut poll = sys::PollFd {
                fd,
                events: sys::POLLIN,
                revents: 0,
            };
            if left == 0 || sys::poll(&mut poll, 1, left as i32) <= 0 {
                break;
            }
            let Ok(len) = usize::try_from(sys::recvfrom(fd, &mut buffer, 0)) else {
                break;
            };
            result = question.read_answer(&buffer[..len]);
        }
    }
    let _ = sys::close(fd);
    result
}

/// Checks the parts that need no network. Used by `net_check`.
pub fn self_check() -> Result<(), &'static str> {
    let mut question = Question::new(b"www.example.org", Kind::V4).ok_or("a normal name")?;
    question.set_id([7, 9]);
    let wrong = [b"a..b".as_slice(), &[b'a'; 64], b"", b"a b", &[b'.'; 300]];
    if wrong
        .iter()
        .any(|name| Question::new(name, Kind::V4).is_some())
    {
        return Err("names that cannot exist");
    }
    // An alias first, and then two addresses of the other name.
    let mut message = Vec::from([7, 9, 0x81, 0x80, 0, 1, 0, 3, 0, 0, 0, 0]);
    message.extend_from_slice(&question.message()[message.len()..]);
    message.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9, 0, 4, 1, b'x', 0xc0, 16]);
    let first_end = message.len() + 18;
    for last in [4, 5] {
        message.extend_from_slice(&[1, b'x', 0xc0, 16, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 1, 2, 3]);
        message.push(last);
    }
    let found = |message: &[u8]| -> Vec<[u8; 4]> {
        match question.read_answer(message) {
            Some(Answer::Found(found)) => found
                .as_slice()
                .iter()
                .copied()
                .filter_map(octets)
                .collect(),
            _ => Vec::new(),
        }
    };
    if found(&message) != [[1, 2, 3, 4], [1, 2, 3, 5]] {
        return Err("an answer with an alias");
    }
    for len in 0..message.len() {
        let is_right = if len < first_end {
            question.read_answer(&message[..len]).is_none()
        } else {
            found(&message[..len]) == [[1, 2, 3, 4]]
        };
        if !is_right {
            return Err("answers that are cut off");
        }
    }
    message[1] = 8;
    if question.read_answer(&message).is_some() {
        return Err("an answer to somebody else");
    }
    message[1] = 9;
    message[3] = 0x83;
    if question.read_answer(&message) != Some(Answer::Unknown) {
        return Err("an unknown name");
    }
    let v6 = |text: &str| Some(Address::from(IpAddr::V6(text.parse().ok()?)));
    let mut question = Question::new(b"a", Kind::V6).ok_or("a short name")?;
    question.set_id([1, 2]);
    let mut message = Vec::from([1, 2, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
    message.extend_from_slice(&question.message()[message.len()..]);
    message.extend_from_slice(&[
        0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 9, 0, 16, 0x20, 1, 0x0d, 0xb8,
    ]);
    message.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5]);
    let Some(Answer::Found(found)) = question.read_answer(&message) else {
        return Err("an answer with IPv6");
    };
    if found.as_slice().first().copied() != v6("2001:db8::5") {
        return Err("the address of IPv6");
    }
    let hosts = b"# names\n127.0.0.1 localhost # this one\n10.0.0.7\tprinter Printer.home\n\
        fe80::7%2 printer.home\n";
    let printer = names::find_in_hosts(hosts, b"printer.HOME", &no_cards);
    if first(&printer) != Some([10, 0, 0, 7])
        || printer.as_slice()[1..]
            != [Address {
                card: 2,
                ..v6("fe80::7").ok_or("")?
            }]
        || !names::find_in_hosts(hosts, b"names", &no_cards)
            .as_slice()
            .is_empty()
    {
        return Err("the file with names");
    }
    let text = b"#nameserver 1.1.1.1\nsearch home\nnameserver 10.0.2.3\nnameserver fe80::1%x\n";
    let servers = names::servers(text, &|name| (name == b"x").then_some(3));
    if first(&servers) != Some([10, 0, 2, 3]) || servers.as_slice()[1].card != 3 {
        return Err("the file with servers");
    }
    // Whoever cannot be reached comes last, and otherwise IPv6 comes first.
    let mut all = Addresses::default();
    let some = ["2001:db8::5", "10.0.0.7", "2002::1"]
        .map(|text| text.parse::<IpAddr>().map(Address::from));
    some.into_iter()
        .flatten()
        .for_each(|address| all.push(address));
    let own = |to: &Address, has_v6: bool| match to.ip {
        IpAddr::V4(_) => Some(IpAddr::from([10, 0, 0, 2])),
        IpAddr::V6(_) => v6("2001:db8::9").map(|own| own.ip).filter(|_| has_v6),
    };
    for (has_v6, expected) in [
        (true, ["2001:db8::5", "10.0.0.7", "2002::1"]),
        (false, ["10.0.0.7", "2001:db8::5", "2002::1"]),
    ] {
        all.sort(|to| names::rank(to.ip, own(to, has_v6)));
        let order = all.as_slice().iter().map(|address| address.ip);
        if !order.eq(expected
            .into_iter()
            .filter_map(|text| text.parse::<IpAddr>().ok()))
        {
            return Err("the order of addresses");
        }
    }
    let wrong = [
        b"1.2.3".as_slice(),
        b"1.2.3.4.5",
        b"1.2.3.256",
        b"1..2.3",
        b"+1.2.3.4",
        b"",
    ];
    if wrong.iter().any(|text| parse_ipv4(text).is_some()) {
        return Err("wrong addresses");
    }
    Ok(())
}

/// Finds a computer for a program, or says why that failed.
pub fn lookup_or_say(program: &str, host: &[u8]) -> Option<[u8; 4]> {
    match lookup(host) {
        Ok(ip) => Some(ip),
        Err(err) => {
            let host = String::from_utf8_lossy(host);
            let text = alloc::format!("{program}: {host}: {err}\n");
            let _ = sys::write(2, text.as_bytes());
            None
        }
    }
}
