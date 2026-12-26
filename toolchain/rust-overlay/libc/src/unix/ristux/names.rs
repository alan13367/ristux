//! Names and addresses of computers: the formats of `/etc/hosts`, `/etc/resolv.conf`, and
//! of messages to servers.
//!
//! This needs no other part of the library, and no memory allocator. The programs of the
//! system in `userland/` use the same file.

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
#[allow(unused_imports)]
use core::prelude::rust_2021::*;

/// An address, with the number of the card for those that only mean something there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Address {
    pub ip: IpAddr,
    pub card: u32,
}

impl From<IpAddr> for Address {
    fn from(ip: IpAddr) -> Self {
        Self { ip, card: 0 }
    }
}

/// Finds the number of a card by its name.
pub type Cards<'a> = &'a dyn Fn(&[u8]) -> Option<u32>;

/// Where servers for names listen.
pub const PORT: u16 = 53;
/// The largest answer that fits into one packet.
pub const MAX_MESSAGE: usize = 1500;
/// How often to ask, and how many milliseconds to wait each time.
pub const ATTEMPTS: usize = 3;
pub const PATIENCE: u64 = 2000;
/// How long to wait for the addresses of the other kind, when there are some of one.
pub const MORE_PATIENCE: u64 = 400;
/// How many servers to ask, and how many addresses of a computer to remember.
pub const MAX_SERVERS: usize = 3;
pub const MAX_ADDRESSES: usize = 16;

/// Kinds of addresses, with their numbers in questions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    V4 = 1,
    V6 = 28,
}

const INTERNET: u16 = 1;
const HEADER: usize = 12;
/// The longest name, and the two numbers after it.
const MAX_QUESTION: usize = 255 + 4;

/// An address as such. After one of IPv6 can be the name or the number of a card.
pub fn parse_address(text: &[u8], cards: Cards<'_>) -> Option<Address> {
    let (ip, card) = match text.iter().position(|byte| *byte == b'%') {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let ip: IpAddr = core::str::from_utf8(ip).ok()?.parse().ok()?;
    let card = match card {
        None => 0,
        Some(_) if ip.is_ipv4() => return None,
        Some(card) => parse_number(card).map(u32::from).or_else(|| cards(card))?,
    };
    Some(Address { ip, card })
}

/// How good it is to try an address first, as RFC 6724 says. `from` is the own address that
/// packets there would have, or nothing if there is no way.
pub fn rank(to: IpAddr, from: Option<IpAddr>) -> u32 {
    fn mapped(ip: IpAddr) -> Ipv6Addr {
        match ip {
            IpAddr::V4(ip) => ip.to_ipv6_mapped(),
            IpAddr::V6(ip) => ip,
        }
    }
    /// What the network is for, and how much it is liked.
    fn label(ip: Ipv6Addr) -> (u32, u32) {
        match ip.segments() {
            [0, 0, 0, 0, 0, 0, 0, 1] => (0, 50),
            [0, 0, 0, 0, 0, 0xffff, ..] => (4, 35),
            [0x2002, ..] => (2, 30),
            [0x2001, 0, ..] => (5, 5),
            [first, ..] if first & 0xfe00 == 0xfc00 => (13, 3),
            [first, ..] if first & 0xffc0 == 0xfec0 => (11, 1),
            _ => (1, 40),
        }
    }
    /// How far away others may be: on this computer, nearby, or anywhere.
    fn scope(ip: Ipv6Addr) -> u32 {
        match (ip.to_ipv4_mapped(), ip.segments()[0]) {
            (Some(ip), _) if ip.is_loopback() || ip.is_link_local() => 2,
            (Some(_), _) => 14,
            (_, first) if first & 0xff00 == 0xff00 => u32::from(first & 0xf),
            (_, first) if first & 0xffc0 == 0xfe80 || ip.is_loopback() => 2,
            (_, first) if first & 0xffc0 == 0xfec0 => 5,
            _ => 14,
        }
    }
    let Some(from) = from else {
        return 0;
    };
    // The order of the networks of IPv4 says nothing.
    let same = match (to, from) {
        (IpAddr::V6(to), IpAddr::V6(from)) => (to.to_bits() ^ from.to_bits()).leading_zeros(),
        _ => 0,
    };
    let (to, from) = (mapped(to), mapped(from));
    let has_same_scope = scope(to) == scope(from);
    let has_same_label = label(to).0 == label(from).0;
    1 << 31
        | u32::from(has_same_scope) << 30
        | u32::from(has_same_label) << 29
        | label(to).1 << 16
        | (15 - scope(to)) << 8
        | same.min(64)
}

/// A decimal number. The parser of the standard library would allow a sign.
pub fn parse_number(text: &[u8]) -> Option<u16> {
    if text.is_empty() {
        return None;
    }
    text.iter().try_fold(0u16, |number, byte| {
        let digit = byte.is_ascii_digit().then(|| u16::from(byte - b'0'))?;
        number.checked_mul(10)?.checked_add(digit)
    })
}

/// Some addresses, without a memory allocator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Addresses {
    list: [Address; MAX_ADDRESSES],
    len: usize,
}

impl Default for Addresses {
    fn default() -> Self {
        let none = Address {
            ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            card: 0,
        };
        Self {
            list: [none; MAX_ADDRESSES],
            len: 0,
        }
    }
}

impl Addresses {
    /// Leaves out those that are there already, and those for which there is no space.
    pub fn push(&mut self, address: Address) {
        if self.len < MAX_ADDRESSES && !self.as_slice().contains(&address) {
            self.list[self.len] = address;
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[Address] {
        &self.list[..self.len]
    }

    /// Those that are wanted.
    pub fn filter(&self, is_wanted: impl Fn(&Address) -> bool) -> Self {
        let mut found = Self::default();
        let all = self.as_slice().iter();
        all.filter(|address| is_wanted(address))
            .for_each(|address| found.push(*address));
        found
    }

    /// Puts those first that have a high rank. Others stay in their order.
    pub fn sort(&mut self, rank: impl Fn(&Address) -> u32) {
        let mut ranks = [0; MAX_ADDRESSES];
        for (rank_of, address) in ranks.iter_mut().zip(self.as_slice()) {
            *rank_of = rank(address);
        }
        for end in 1..self.len {
            let mut at = end;
            while at > 0 && ranks[at - 1] < ranks[at] {
                ranks.swap(at - 1, at);
                self.list.swap(at - 1, at);
                at -= 1;
            }
        }
    }
}

/// The words of each line, without comments.
fn lines(text: &[u8]) -> impl Iterator<Item = impl Iterator<Item = &[u8]>> {
    text.split(|byte| *byte == b'\n').map(|line| {
        let line = line.split(|byte| *byte == b'#').next().unwrap_or_default();
        line.split(u8::is_ascii_whitespace)
            .filter(|word| !word.is_empty())
    })
}

/// The addresses of a computer in the text of `/etc/hosts`.
pub fn find_in_hosts(text: &[u8], host: &[u8], cards: Cards<'_>) -> Addresses {
    let mut found = Addresses::default();
    for mut words in lines(text) {
        let address = words.next().and_then(|text| parse_address(text, cards));
        let is_here = words.any(|name| name.eq_ignore_ascii_case(host));
        if let (Some(address), true) = (address, is_here) {
            found.push(address);
        }
    }
    found
}

/// The servers in the text of `/etc/resolv.conf`.
pub fn servers(text: &[u8], cards: Cards<'_>) -> Addresses {
    let mut found = Addresses::default();
    for mut words in lines(text) {
        if words.next() == Some(b"nameserver") {
            if let Some(address) = words.next().and_then(|text| parse_address(text, cards)) {
                found.push(address);
            }
        }
    }
    found.len = found.len.min(MAX_SERVERS);
    found
}

/// A message that asks for the addresses of a computer.
pub struct Question {
    kind: Kind,
    message: [u8; HEADER + MAX_QUESTION],
    len: usize,
}

/// What a server says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    Found(Addresses),
    /// There is no such computer, or it has no address.
    Unknown,
}

impl Question {
    /// Returns nothing if no computer can have this name.
    pub fn new(host: &[u8], kind: Kind) -> Option<Self> {
        let host = host.strip_suffix(b".").unwrap_or(host);
        let mut question = Self {
            kind,
            message: [0; HEADER + MAX_QUESTION],
            len: HEADER,
        };
        // The server should do all the work. One question, and no answers.
        question.message[2] = 1;
        question.message[5] = 1;
        for label in host.split(|byte| *byte == b'.') {
            let is_valid = (1..64).contains(&label.len())
                && label
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(byte));
            if !is_valid {
                return None;
            }
            question.push(&[label.len() as u8])?;
            question.push(label)?;
        }
        question.push(&[0])?;
        if question.len - HEADER > 255 {
            return None;
        }
        question.push(&(kind as u16).to_be_bytes())?;
        question.push(&INTERNET.to_be_bytes())?;
        Some(question)
    }

    fn push(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.len + bytes.len();
        self.message.get_mut(self.len..end)?.copy_from_slice(bytes);
        self.len = end;
        Some(())
    }

    /// Gives it a number that nobody can guess, so that others cannot answer.
    pub fn set_id(&mut self, id: [u8; 2]) {
        self.message[..2].copy_from_slice(&id);
    }

    pub fn message(&self) -> &[u8] {
        &self.message[..self.len]
    }

    /// Reads a message. Nothing means that it is no useful answer to this question.
    pub fn read_answer(&self, message: &[u8]) -> Option<Answer> {
        let header = message.first_chunk::<HEADER>()?;
        let question = &self.message()[HEADER..];
        let repeated = message[HEADER..].get(..question.len())?;
        let is_answer = header[..2] == self.message[..2] && header[2] & 0x80 != 0;
        if !is_answer || !repeated.eq_ignore_ascii_case(question) {
            return None;
        }
        match header[3] & 0xf {
            0 => {}
            3 => return Some(Answer::Unknown),
            _ => return None,
        }
        let count = u16::from_be_bytes([header[6], header[7]]);
        let mut found = Addresses::default();
        let mut at = HEADER + question.len();
        let mut is_whole = true;
        for _ in 0..count {
            // The rest may be missing when the answer was too long.
            let Some((address, next)) = self.read_record(message, at) else {
                is_whole = false;
                break;
            };
            if let Some(address) = address {
                found.push(address.into());
            }
            at = next;
        }
        if !found.as_slice().is_empty() {
            Some(Answer::Found(found))
        } else {
            is_whole.then_some(Answer::Unknown)
        }
    }

    /// Reads one part of an answer. Returns its address, if it has one, and where the next one
    /// starts. Other parts say that the name stands for another one, which follows.
    fn read_record(&self, message: &[u8], at: usize) -> Option<(Option<IpAddr>, usize)> {
        let at = skip_name(message, at)?;
        let (fixed, data) = message.get(at..)?.split_first_chunk::<10>()?;
        let len = usize::from(u16::from_be_bytes([fixed[8], fixed[9]]));
        let data = data.get(..len)?;
        let is_wanted = fixed[..4] == [0, self.kind as u8, 0, INTERNET as u8];
        let address = match self.kind {
            Kind::V4 => <[u8; 4]>::try_from(data).ok().map(IpAddr::from),
            Kind::V6 => <[u8; 16]>::try_from(data).ok().map(IpAddr::from),
        };
        let address = address.filter(|_| is_wanted);
        Some((address, at + fixed.len() + len))
    }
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
