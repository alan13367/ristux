//! Names and addresses of computers: the formats of `/etc/hosts`, `/etc/resolv.conf`, and
//! of messages to servers.
//!
//! This needs no other part of the library, and no memory allocator. The programs of the
//! system in `userland/` use the same file.

#[allow(unused_imports)]
use core::prelude::rust_2021::*;

pub type Address = [u8; 4];

/// Where servers for names listen.
pub const PORT: u16 = 53;
/// The largest answer that fits into one packet.
pub const MAX_MESSAGE: usize = 1500;
/// How often to ask, and how many milliseconds to wait each time.
pub const ATTEMPTS: usize = 3;
pub const PATIENCE: u64 = 2000;
/// How many servers to ask, and how many addresses of a computer to remember.
pub const MAX_SERVERS: usize = 3;
pub const MAX_ADDRESSES: usize = 8;

const A: u16 = 1;
const INTERNET: u16 = 1;
const HEADER: usize = 12;
/// The longest name, and the two numbers after it.
const MAX_QUESTION: usize = 255 + 4;

pub fn parse_address(text: &[u8]) -> Option<Address> {
    let mut parts = text.split(|byte| *byte == b'.');
    let mut address = [0; 4];
    for byte in &mut address {
        *byte = parse_number(parts.next()?)?.try_into().ok()?;
    }
    parts.next().is_none().then_some(address)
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
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Addresses {
    list: [Address; MAX_ADDRESSES],
    len: usize,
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
pub fn find_in_hosts(text: &[u8], host: &[u8]) -> Addresses {
    let mut found = Addresses::default();
    for mut words in lines(text) {
        let address = words.next().and_then(parse_address);
        let is_here = words.any(|name| name.eq_ignore_ascii_case(host));
        if let (Some(address), true) = (address, is_here) {
            found.push(address);
        }
    }
    found
}

/// The servers in the text of `/etc/resolv.conf`.
pub fn servers(text: &[u8]) -> Addresses {
    let mut found = Addresses::default();
    for mut words in lines(text) {
        if words.next() == Some(b"nameserver") {
            if let Some(address) = words.next().and_then(parse_address) {
                found.push(address);
            }
        }
    }
    found.len = found.len.min(MAX_SERVERS);
    found
}

/// A message that asks for the addresses of a computer.
pub struct Question {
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
    pub fn new(host: &[u8]) -> Option<Self> {
        let host = host.strip_suffix(b".").unwrap_or(host);
        let mut question = Self {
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
        question.push(&A.to_be_bytes())?;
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
            let Some((address, next)) = read_record(message, at) else {
                is_whole = false;
                break;
            };
            if let Some(address) = address {
                found.push(address);
            }
            at = next;
        }
        if !found.as_slice().is_empty() {
            Some(Answer::Found(found))
        } else {
            is_whole.then_some(Answer::Unknown)
        }
    }
}

/// Reads one part of an answer. Returns its address, if it has one, and where the next one
/// starts. Other parts say that the name stands for another one, which follows.
fn read_record(message: &[u8], at: usize) -> Option<(Option<Address>, usize)> {
    let at = skip_name(message, at)?;
    let (fixed, data) = message.get(at..)?.split_first_chunk::<10>()?;
    let len = usize::from(u16::from_be_bytes([fixed[8], fixed[9]]));
    let data = data.get(..len)?;
    let is_address = fixed[..4] == [0, A as u8, 0, INTERNET as u8];
    let address = data.try_into().ok().filter(|_| is_address);
    Some((address, at + fixed.len() + len))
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
