//! Questions about names, and what servers say, as RFC 1035 has it.

use std::{
    fmt::Write as _,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket},
    time::{Duration, Instant},
};

use ristux_programs::http::base64;

const KINDS: [(&str, u16); 34] = [
    ("A", 1),
    ("NS", 2),
    ("CNAME", 5),
    ("SOA", 6),
    ("PTR", 12),
    ("HINFO", 13),
    ("MX", 15),
    ("TXT", 16),
    ("RP", 17),
    ("AFSDB", 18),
    ("AAAA", 28),
    ("LOC", 29),
    ("SRV", 33),
    ("NAPTR", 35),
    ("CERT", 37),
    ("DNAME", 39),
    ("OPT", 41),
    ("DS", 43),
    ("SSHFP", 44),
    ("RRSIG", 46),
    ("NSEC", 47),
    ("DNSKEY", 48),
    ("NSEC3", 50),
    ("NSEC3PARAM", 51),
    ("TLSA", 52),
    ("CDS", 59),
    ("CDNSKEY", 60),
    ("OPENPGPKEY", 61),
    ("SVCB", 64),
    ("HTTPS", 65),
    ("AXFR", 252),
    ("ANY", 255),
    ("URI", 256),
    ("CAA", 257),
];

pub const SOA: u16 = 6;
pub const CNAME: u16 = 5;
pub const OPT: u16 = 41;
pub const ANY: u16 = 255;

const STATES: [&str; 11] = [
    "NOERROR", "FORMERR", "SERVFAIL", "NXDOMAIN", "NOTIMP", "REFUSED", "YXDOMAIN", "YXRRSET",
    "NXRRSET", "NOTAUTH", "NOTZONE",
];

pub fn kind(name: &str) -> Option<u16> {
    let name = name.to_uppercase();
    let known = KINDS.iter().find(|it| it.0 == name).map(|it| it.1);
    known.or_else(|| name.strip_prefix("TYPE")?.parse().ok())
}

pub fn kind_name(kind: u16) -> String {
    let known = KINDS.iter().find(|it| it.1 == kind);
    known.map_or_else(|| format!("TYPE{kind}"), |it| it.0.into())
}

pub fn class(name: &str) -> Option<u16> {
    match name.to_uppercase().as_str() {
        "IN" => Some(1),
        "CH" | "CHAOS" => Some(3),
        "HS" | "HESIOD" => Some(4),
        _ => None,
    }
}

pub fn class_name(class: u16) -> String {
    match class {
        1 => "IN".into(),
        3 => "CH".into(),
        4 => "HS".into(),
        255 => "ANY".into(),
        other => format!("CLASS{other}"),
    }
}

pub fn state_name(state: u16) -> String {
    STATES
        .get(usize::from(state))
        .map_or_else(|| format!("RESERVED{state}"), |it| (*it).into())
}

/// The name under which the name of an address is found.
pub fn reversed(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, d] = ip.octets();
            format!("{d}.{c}.{b}.{a}.in-addr.arpa.")
        }
        IpAddr::V6(ip) => {
            let mut name = String::new();
            for byte in ip.octets().iter().rev() {
                let _ = write!(name, "{:x}.{:x}.", byte & 15, byte >> 4);
            }
            name + "ip6.arpa."
        }
    }
}

pub struct Question {
    pub name: String,
    pub kind: u16,
    pub class: u16,
    pub wants_recursion: bool,
    pub wants_checking_off: bool,
    pub wants_proofs: bool,
    pub wants_verified: bool,
    /// How long an answer may be, if the server is told.
    pub size: Option<u16>,
}

impl Question {
    /// The bytes to send, or an explanation why the name cannot be one.
    pub fn encode(&self, id: u16) -> Result<Vec<u8>, String> {
        let mut flags = 0u16;
        flags |= if self.wants_recursion { 0x100 } else { 0 };
        flags |= if self.wants_verified { 0x20 } else { 0 };
        flags |= if self.wants_checking_off { 0x10 } else { 0 };
        let more = u16::from(self.size.is_some());
        let mut bytes = Vec::new();
        for number in [id, flags, 1, 0, 0, more] {
            bytes.extend(number.to_be_bytes());
        }
        let name = self.name.trim_end_matches('.');
        for part in name.split('.').filter(|_| !name.is_empty()) {
            let failed = |why: &str| Err(format!("'{name}' is not a legal name ({why})"));
            let part = ascii(part);
            match part.len() {
                0 => return failed("empty label"),
                64.. => return failed("label too long"),
                len => bytes.push(len as u8),
            }
            bytes.extend(part.bytes());
        }
        bytes.push(0);
        if bytes.len() > 12 + 255 {
            return Err(format!("'{name}' is not a legal name (ran out of space)"));
        }
        bytes.extend(self.kind.to_be_bytes());
        bytes.extend(self.class.to_be_bytes());
        if let Some(size) = self.size {
            bytes.push(0);
            bytes.extend(OPT.to_be_bytes());
            bytes.extend(size.to_be_bytes());
            bytes.extend([0, 0, if self.wants_proofs { 0x80 } else { 0 }, 0, 0, 0]);
        }
        Ok(bytes)
    }
}

/// A part of a name with other letters, as it is sent: `bücher` is `xn--bcher-kva`.
pub fn ascii(part: &str) -> String {
    if part.is_ascii() {
        return part.to_owned();
    }
    let letters: Vec<u32> = part.to_lowercase().chars().map(u32::from).collect();
    let mut result: String = letters
        .iter()
        .filter(|it| **it < 128)
        .filter_map(|it| char::from_u32(*it))
        .collect();
    let plain = result.len() as u32;
    if plain > 0 {
        result.push('-');
    }
    // RFC 3492
    let (mut next, mut delta, mut bias, mut done) = (128u32, 0u32, 72u32, plain);
    while done < letters.len() as u32 {
        let Some(least) = letters.iter().copied().filter(|it| *it >= next).min() else {
            break;
        };
        delta = delta.saturating_add((least - next).saturating_mul(done + 1));
        next = least;
        for letter in &letters {
            if *letter < next {
                delta = delta.saturating_add(1);
            }
            if *letter != next {
                continue;
            }
            let mut rest = delta;
            let mut base = 36;
            loop {
                let limit = if base <= bias {
                    1
                } else {
                    (base - bias).min(26)
                };
                if rest < limit {
                    break;
                }
                let digit = limit + (rest - limit) % (36 - limit);
                result.push(char::from(
                    b"abcdefghijklmnopqrstuvwxyz0123456789"[digit as usize],
                ));
                rest = (rest - limit) / (36 - limit);
                base += 36;
            }
            result.push(char::from(
                b"abcdefghijklmnopqrstuvwxyz0123456789"[rest as usize],
            ));
            let mut change = if done == plain {
                delta / 700
            } else {
                delta / 2
            };
            change += change / (done + 1);
            let mut steps = 0;
            while change > 455 {
                change /= 35;
                steps += 36;
            }
            bias = steps + 36 * change / (change + 38);
            delta = 0;
            done += 1;
        }
        delta = delta.saturating_add(1);
        next += 1;
    }
    format!("xn--{result}")
}

#[derive(Clone, Debug)]
pub struct Record {
    pub name: String,
    pub kind: u16,
    pub class: u16,
    pub ttl: u32,
    pub data: Vec<u8>,
    /// Where the data was, because names in it can point to others.
    at: usize,
}

pub struct Answer {
    bytes: Vec<u8>,
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<(String, u16, u16)>,
    /// The answers, who is responsible, and what else could be of use.
    pub parts: [Vec<Record>; 3],
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    fn half(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes([self.byte()?, self.byte()?]))
    }

    fn word(&mut self) -> Option<u32> {
        Some(u32::from(self.half()?) << 16 | u32::from(self.half()?))
    }

    fn take(&mut self, len: usize) -> Option<&[u8]> {
        let part = self.bytes.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        Some(part)
    }

    fn name(&mut self) -> Option<String> {
        let mut name = String::new();
        let mut after = None;
        let mut jumps = 0;
        loop {
            let len = self.byte()?;
            match len {
                0 => break,
                1..=63 => {
                    for byte in self.take(len.into())?.to_vec() {
                        match byte {
                            b'.' | b'\\' | b'"' | b';' | b'(' | b')' | b'@' | b'$' => {
                                name.push('\\');
                                name.push(byte.into());
                            }
                            0x21..=0x7e => name.push(byte.into()),
                            _ => drop(write!(name, "\\{byte:03}")),
                        }
                    }
                    name.push('.');
                    if name.len() > 4 * 256 {
                        return None;
                    }
                }
                192.. => {
                    let place = usize::from(len & 63) << 8 | usize::from(self.byte()?);
                    after.get_or_insert(self.at);
                    jumps += 1;
                    // Names that go round in circles have no end.
                    if jumps > 64 {
                        return None;
                    }
                    self.at = place;
                }
                _ => return None,
            }
        }
        self.at = after.unwrap_or(self.at);
        Some(if name.is_empty() { ".".into() } else { name })
    }

    fn text(&mut self) -> Option<String> {
        let len = self.byte()?;
        let text = self.take(len.into())?;
        Some(quoted(text))
    }
}

fn quoted(text: &[u8]) -> String {
    let mut result = String::from("\"");
    for byte in text {
        match byte {
            b'"' | b'\\' => {
                result.push('\\');
                result.push((*byte).into());
            }
            0x20..=0x7e => result.push((*byte).into()),
            _ => drop(write!(result, "\\{byte:03}")),
        }
    }
    result + "\""
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|it| format!("{it:02X}")).collect()
}

impl Answer {
    pub fn decode(bytes: Vec<u8>) -> Option<Self> {
        let mut reader = Reader {
            bytes: &bytes,
            at: 0,
        };
        let (id, flags) = (reader.half()?, reader.half()?);
        let mut counts = [0; 4];
        for count in &mut counts {
            *count = reader.half()?;
        }
        let mut questions = Vec::new();
        for _ in 0..counts[0] {
            questions.push((reader.name()?, reader.half()?, reader.half()?));
        }
        let mut parts = [const { Vec::new() }; 3];
        for (part, count) in parts.iter_mut().zip(&counts[1..]) {
            for _ in 0..*count {
                let name = reader.name()?;
                let (kind, class, ttl) = (reader.half()?, reader.half()?, reader.word()?);
                let len = reader.half()?;
                let at = reader.at;
                let data = reader.take(len.into())?.to_vec();
                part.push(Record {
                    name,
                    kind,
                    class,
                    ttl,
                    data,
                    at,
                });
            }
        }
        Some(Self {
            id,
            flags,
            questions,
            parts,
            bytes,
        })
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn state(&self) -> u16 {
        let more = self.parts[2].iter().find(|it| it.kind == OPT);
        self.flags & 15 | more.map_or(0, |it| (it.ttl >> 24 << 4) as u16)
    }

    pub fn is_cut_off(&self) -> bool {
        self.flags & 0x200 != 0
    }

    /// The value of a record as it is written in files of servers.
    pub fn value(&self, record: &Record) -> String {
        let shown = self.known_value(record);
        shown.unwrap_or_else(|| match record.data.is_empty() {
            true => "\\# 0".into(),
            false => format!("\\# {} {}", record.data.len(), hex(&record.data)),
        })
    }

    fn known_value(&self, record: &Record) -> Option<String> {
        let end = record.at + record.data.len();
        let mut it = Reader {
            bytes: self.bytes.get(..end)?,
            at: record.at,
        };
        let text = match record.kind {
            1 => Ipv4Addr::from(<[u8; 4]>::try_from(&record.data[..]).ok()?).to_string(),
            28 => Ipv6Addr::from(<[u8; 16]>::try_from(&record.data[..]).ok()?).to_string(),
            2 | 5 | 12 | 39 => it.name()?,
            6 => {
                let names = format!("{} {}", it.name()?, it.name()?);
                let mut numbers = String::new();
                for _ in 0..5 {
                    let _ = write!(numbers, " {}", it.word()?);
                }
                names + &numbers
            }
            15 | 18 => format!("{} {}", it.half()?, it.name()?),
            17 => format!("{} {}", it.name()?, it.name()?),
            13 | 16 => {
                let mut texts = Vec::new();
                while it.at < end {
                    texts.push(it.text()?);
                }
                texts.join(" ")
            }
            33 => format!(
                "{} {} {} {}",
                it.half()?,
                it.half()?,
                it.half()?,
                it.name()?
            ),
            35 => {
                let numbers = format!("{} {}", it.half()?, it.half()?);
                format!(
                    "{numbers} {} {} {} {}",
                    it.text()?,
                    it.text()?,
                    it.text()?,
                    it.name()?
                )
            }
            43 | 59 => {
                let head = format!("{} {} {}", it.half()?, it.byte()?, it.byte()?);
                format!("{head} {}", hex(it.take(end - it.at)?))
            }
            44 => format!(
                "{} {} {}",
                it.byte()?,
                it.byte()?,
                hex(it.take(end - it.at)?)
            ),
            52 => {
                let head = format!("{} {} {}", it.byte()?, it.byte()?, it.byte()?);
                format!("{head} {}", hex(it.take(end - it.at)?))
            }
            48 | 60 => {
                let head = format!("{} {} {}", it.half()?, it.byte()?, it.byte()?);
                format!("{head} {}", base64(it.take(end - it.at)?))
            }
            46 => {
                let covered = kind_name(it.half()?);
                let head = format!("{covered} {} {} {}", it.byte()?, it.byte()?, it.word()?);
                let (until, from, key) = (it.word()?, it.word()?, it.half()?);
                let name = it.name()?;
                let time = |seconds: u32| {
                    let parts = ristux_programs::dates::parts(seconds.into(), true);
                    let time =
                        ristux_programs::dates::format(b"%Y%m%d%H%M%S", seconds.into(), &parts);
                    String::from_utf8_lossy(&time).into_owned()
                };
                let rest = base64(it.take(end - it.at)?);
                format!("{head} {} {} {key} {name} {rest}", time(until), time(from))
            }
            64 | 65 => {
                let mut text = format!("{} {}", it.half()?, it.name()?);
                while it.at < end {
                    let (key, len) = (it.half()?, it.half()?);
                    let value = it.take(len.into())?.to_vec();
                    text += &service_value(key, &value)?;
                }
                text
            }
            256 => {
                let numbers = format!("{} {}", it.half()?, it.half()?);
                format!("{numbers} {}", quoted(it.take(end - it.at)?))
            }
            257 => {
                let flags = it.byte()?;
                let len = it.byte()?;
                let tag = String::from_utf8_lossy(it.take(len.into())?).into_owned();
                format!("{flags} {tag} {}", quoted(it.take(end - it.at)?))
            }
            _ => return None,
        };
        Some(text)
    }
}

/// What a server says about its services, such as ` alpn="h2,h3"`.
fn service_value(key: u16, value: &[u8]) -> Option<String> {
    let mut it = Reader {
        bytes: value,
        at: 0,
    };
    let mut list = Vec::new();
    let name = match key {
        1 => {
            while it.at < value.len() {
                let text = it.text()?;
                list.push(text.trim_matches('"').to_owned());
            }
            return Some(format!(" alpn=\"{}\"", list.join(",")));
        }
        2 => return Some(" no-default-alpn".into()),
        3 => return Some(format!(" port={}", it.half()?)),
        5 => return Some(format!(" ech={}", base64(value))),
        4 => {
            for ip in value.chunks_exact(4) {
                list.push(Ipv4Addr::from(<[u8; 4]>::try_from(ip).ok()?).to_string());
            }
            "ipv4hint"
        }
        6 => {
            for ip in value.chunks_exact(16) {
                list.push(Ipv6Addr::from(<[u8; 16]>::try_from(ip).ok()?).to_string());
            }
            "ipv6hint"
        }
        _ => return Some(format!(" key{key}={}", quoted(value))),
    };
    Some(format!(" {name}={}", list.join(",")))
}

/// How a server is asked.
#[derive(Clone)]
pub struct Way {
    pub by_tcp: bool,
    pub accepts_cut_off: bool,
    pub time: Duration,
}

pub struct Reply {
    pub answer: Answer,
    pub by_tcp: bool,
    pub time: Duration,
}

/// A number that somebody who wants to give a wrong answer cannot know.
fn random() -> io::Result<u16> {
    let mut bytes = [0; 2];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u16::from_ne_bytes(bytes))
}

/// Asks one server once. Whether something about the answer was wrong is said by an error.
pub fn ask(server: SocketAddr, question: &Question, way: &Way) -> io::Result<Reply> {
    let invalid = |text: String| io::Error::new(io::ErrorKind::InvalidInput, text);
    let id = random()?;
    let bytes = question.encode(id).map_err(invalid)?;
    let start = Instant::now();
    if !way.by_tcp {
        let own: SocketAddr = match server {
            SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let socket = UdpSocket::bind(own)?;
        socket.connect(server)?;
        socket.send(&bytes)?;
        let mut buffer = vec![0; 65_535];
        loop {
            let left = way.time.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            socket.set_read_timeout(Some(left))?;
            let len = socket.recv(&mut buffer)?;
            // Something else than the answer to this question does not count.
            let Some(answer) = Answer::decode(buffer[..len].to_vec()) else {
                continue;
            };
            if answer.id != id || answer.flags & 0x8000 == 0 {
                continue;
            }
            if answer.is_cut_off() && !way.accepts_cut_off {
                break;
            }
            return Ok(Reply {
                answer,
                by_tcp: false,
                time: start.elapsed(),
            });
        }
    }
    let mut stream = TcpStream::connect_timeout(&server, way.time)?;
    stream.set_read_timeout(Some(way.time))?;
    let mut message = (bytes.len() as u16).to_be_bytes().to_vec();
    message.extend(&bytes);
    stream.write_all(&message)?;
    let mut len = [0; 2];
    stream.read_exact(&mut len)?;
    let mut answer = vec![0; u16::from_be_bytes(len).into()];
    stream.read_exact(&mut answer)?;
    let answer = Answer::decode(answer).filter(|it| it.id == id);
    let answer = answer.ok_or_else(|| io::Error::other("the answer makes no sense"))?;
    Ok(Reply {
        answer,
        by_tcp: true,
        time: start.elapsed(),
    })
}

/// The servers of this computer, and what is added to short names.
#[derive(Default)]
pub struct Settings {
    pub servers: Vec<IpAddr>,
    pub search: Vec<String>,
    pub dots: usize,
}

pub fn settings() -> Settings {
    let mut settings = Settings {
        dots: 1,
        ..Settings::default()
    };
    let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("nameserver") => {
                // An address can have the name of a card at its end.
                let ip = words
                    .next()
                    .and_then(|it| it.split('%').next()?.parse::<IpAddr>().ok());
                settings.servers.extend(ip);
            }
            Some("search" | "domain") => {
                settings.search = words
                    .map(|it| it.trim_end_matches('.').to_owned())
                    .collect();
                settings.search.retain(|it| !it.is_empty());
            }
            Some("options") => {
                let dots = words.find_map(|it| it.strip_prefix("ndots:")?.parse().ok());
                settings.dots = dots.unwrap_or(1);
            }
            _ => {}
        }
    }
    if settings.servers.is_empty() {
        settings.servers.push(Ipv4Addr::LOCALHOST.into());
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_letters() {
        assert_eq!(ascii("bücher"), "xn--bcher-kva");
        assert_eq!(ascii("münchen"), "xn--mnchen-3ya");
        assert_eq!(ascii("例え"), "xn--r8jz45g");
        assert_eq!(ascii("пример"), "xn--e1afmkfd");
        assert_eq!(ascii("plain"), "plain");
    }

    #[test]
    fn damaged_answers() {
        // A name that points to itself
        let mut bytes = vec![0, 1, 0x80, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 12, 0, 1, 0, 1];
        assert!(Answer::decode(bytes.clone()).is_none());
        bytes[12] = 5;
        assert!(Answer::decode(bytes).is_none());
        assert!(Answer::decode(Vec::new()).is_none());
    }

    #[test]
    fn addresses_backwards() {
        assert_eq!(
            reversed("1.2.3.4".parse().unwrap()),
            "4.3.2.1.in-addr.arpa."
        );
        assert!(reversed("2001:db8::1".parse().unwrap()).starts_with("1.0.0.0."));
    }
}
