//! Addresses and names of computers.

use alloc::{string::String, vec::Vec};
use core::fmt;

use crate::sys;

const A: u16 = 1;
const INTERNET: u16 = 1;
const HEADER: usize = 12;
const MAX_MESSAGE: usize = 1500;
const NAMES_PORT: u16 = 53;
/// How often to ask, and how many seconds to wait each time.
const ATTEMPTS: usize = 3;
const PATIENCE: u64 = 2000;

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

pub fn parse_ipv4(text: &[u8]) -> Option<[u8; 4]> {
    let mut parts = text.split(|byte| *byte == b'.');
    let mut ip = [0; 4];
    for byte in &mut ip {
        *byte = parse_number(parts.next()?)?.try_into().ok()?;
    }
    parts.next().is_none().then_some(ip)
}

pub fn parse_port(text: &[u8]) -> Option<u16> {
    parse_number(text)
}

fn parse_number(text: &[u8]) -> Option<u16> {
    // The parser of the standard library would allow a sign.
    if !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    core::str::from_utf8(text).ok()?.parse().ok()
}

/// The address of a computer, given as such or by name.
pub fn lookup(host: &[u8]) -> Result<[u8; 4], LookupError> {
    if let Some(ip) = parse_ipv4(host) {
        return Ok(ip);
    }
    let host = host.strip_suffix(b".").unwrap_or(host);
    if question(host).is_none() {
        return Err(LookupError::Invalid);
    }
    if let Some(ip) = find_in_hosts(&read_file(c"/etc/hosts"), host) {
        return Ok(ip);
    }
    let servers = name_servers(&read_file(c"/etc/resolv.conf"));
    let servers: Vec<_> = servers
        .into_iter()
        .map(|ip| sys::SockAddrIn::new(ip, NAMES_PORT))
        .collect();
    ask_servers(&servers, host)
}

/// Asks servers for the address of a name, one after the other.
pub fn ask_servers(servers: &[sys::SockAddrIn], host: &[u8]) -> Result<[u8; 4], LookupError> {
    let question = question(host).ok_or(LookupError::Invalid)?;
    if servers.is_empty() {
        return Err(LookupError::NoServer);
    }
    for _ in 0..ATTEMPTS {
        for server in servers {
            if let Some(result) = ask(server, &question) {
                return result;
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

/// The words of each line, without comments.
fn lines(text: &[u8]) -> impl Iterator<Item = Vec<&[u8]>> {
    text.split(|byte| *byte == b'\n').map(|line| {
        let line = line.split(|byte| *byte == b'#').next().unwrap_or_default();
        line.split(u8::is_ascii_whitespace)
            .filter(|word| !word.is_empty())
            .collect()
    })
}

fn find_in_hosts(text: &[u8], host: &[u8]) -> Option<[u8; 4]> {
    lines(text).find_map(|words| {
        let (ip, names) = words.split_first()?;
        let is_here = names.iter().any(|name| name.eq_ignore_ascii_case(host));
        is_here.then(|| parse_ipv4(ip)).flatten()
    })
}

fn name_servers(text: &[u8]) -> Vec<[u8; 4]> {
    lines(text)
        .filter(|words| words.first() == Some(&b"nameserver".as_slice()))
        .filter_map(|words| parse_ipv4(words.get(1)?))
        .collect()
}

/// The question for the address of a name, as the last part of a message.
fn question(host: &[u8]) -> Option<Vec<u8>> {
    let mut question = Vec::new();
    for label in host.split(|byte| *byte == b'.') {
        let is_valid = (1..64).contains(&label.len())
            && label
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(byte));
        if !is_valid {
            return None;
        }
        question.push(label.len() as u8);
        question.extend_from_slice(label);
    }
    question.push(0);
    if question.len() > 255 {
        return None;
    }
    question.extend_from_slice(&A.to_be_bytes());
    question.extend_from_slice(&INTERNET.to_be_bytes());
    Some(question)
}

/// Asks one server once. Nothing means that no useful answer came.
fn ask(server: &sys::SockAddrIn, question: &[u8]) -> Option<Result<[u8; 4], LookupError>> {
    let mut id = [0; 2];
    if sys::getrandom(&mut id, 0) != 2 {
        return None;
    }
    let mut message = Vec::from(id);
    // The server should do all the work. One question, and no answers.
    message.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    message.extend_from_slice(question);

    let fd = sys::socket(sys::AF_INET, sys::SOCK_DGRAM, 0) as i32;
    // A connected socket ignores what others send.
    let is_connected = sys::connect(fd, server) == 0;
    let mut result = None;
    if is_connected && sys::sendto(fd, &message, 0) == message.len() as isize {
        let end = crate::checks::millis() + PATIENCE;
        let mut buffer = [0; MAX_MESSAGE];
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
            result = read_answer(&buffer[..len], id, question);
        }
    }
    let _ = sys::close(fd);
    result
}

/// The first address in an answer to a question.
fn read_answer(
    message: &[u8],
    id: [u8; 2],
    question: &[u8],
) -> Option<Result<[u8; 4], LookupError>> {
    let header = message.first_chunk::<HEADER>()?;
    let rest = message[HEADER..].get(..question.len())?;
    let is_answer = header[..2] == id && header[2] & 0x80 != 0;
    if !is_answer || !rest.eq_ignore_ascii_case(question) {
        return None;
    }
    match header[3] & 0xf {
        0 => {}
        3 => return Some(Err(LookupError::Unknown)),
        _ => return None,
    }
    let count = u16::from_be_bytes([header[6], header[7]]);
    let mut at = HEADER + question.len();
    for _ in 0..count {
        at = skip_name(message, at)?;
        let record = message.get(at..)?;
        let (fixed, data) = record.split_first_chunk::<10>()?;
        let len = usize::from(u16::from_be_bytes([fixed[8], fixed[9]]));
        let data = data.get(..len)?;
        // Other records say that the name stands for another one, which follows.
        if fixed[..4] == [0, A as u8, 0, INTERNET as u8]
            && let Ok(ip) = data.try_into()
        {
            return Some(Ok(ip));
        }
        at += fixed.len() + len;
    }
    Some(Err(LookupError::Unknown))
}

/// The position after a name, which may end with a reference to an earlier one.
fn skip_name(message: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *message.get(at)? {
            0 => return Some(at + 1),
            len if len & 0xc0 == 0xc0 => return Some(at + 2),
            len => at += 1 + usize::from(len),
        }
    }
}

/// Checks the parts that need no network. Used by `net_check`.
pub fn self_check() -> Result<(), &'static str> {
    let id = [7, 9];
    let asked = question(b"www.example.org").ok_or("a normal name")?;
    if question(b"a..b").is_some() || question(&[b'a'; 64]).is_some() || question(b"").is_some() {
        return Err("names that cannot exist");
    }
    // An alias first, and then the address of the other name.
    let mut message = Vec::from(id);
    message.extend_from_slice(&[0x81, 0x80, 0, 1, 0, 2, 0, 0, 0, 0]);
    message.extend_from_slice(&asked);
    message.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9, 0, 4, 1, b'x', 0xc0, 16]);
    message.extend_from_slice(&[1, b'x', 0xc0, 16, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 1, 2, 3, 4]);
    if read_answer(&message, id, &asked) != Some(Ok([1, 2, 3, 4])) {
        return Err("an answer with an alias");
    }
    if (0..message.len()).any(|len| matches!(read_answer(&message[..len], id, &asked), Some(Ok(_))))
    {
        return Err("answers that are cut off");
    }
    if read_answer(&message, [7, 8], &asked).is_some() {
        return Err("an answer to somebody else");
    }
    message[3] = 0x83;
    if read_answer(&message, id, &asked) != Some(Err(LookupError::Unknown)) {
        return Err("an unknown name");
    }
    let hosts = b"# names\n127.0.0.1 localhost # this one\n10.0.0.7\tprinter Printer.home\n";
    if find_in_hosts(hosts, b"printer.HOME") != Some([10, 0, 0, 7])
        || find_in_hosts(hosts, b"names").is_some()
    {
        return Err("the file with names");
    }
    if name_servers(b"#nameserver 1.1.1.1\nsearch home\nnameserver 10.0.2.3\n") != [[10, 0, 2, 3]] {
        return Err("the file with servers");
    }
    let wrong = [
        b"1.2.3".as_slice(),
        b"1.2.3.4.5",
        b"1.2.3.256",
        b"1..2.3",
        b"+1.2.3.4",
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
