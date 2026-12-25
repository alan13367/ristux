//! How the protocol writes numbers and texts, and what can go wrong.

use std::{fmt, io};

#[derive(Debug)]
pub enum Error {
    /// The other side does not follow the protocol.
    Protocol(&'static str),
    /// The other side says why it goes.
    Disconnected(String),
    /// There is no way that both know, for this purpose.
    NothingInCommon(&'static str, String),
    /// The other side is not who it should be, or must not come in.
    Refused(String),
    Io(io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(what) => {
                write!(f, "the other side does not follow the protocol: {what}")
            }
            Self::Disconnected(why) => write!(f, "the other side ended the connection: {why}"),
            Self::NothingInCommon(what, theirs) => {
                write!(f, "no matching {what} found. Their offer: {theirs}")
            }
            Self::Refused(why) => f.write_str(why),
            Self::Io(err) => f.write_str(&ristux_programs::describe(err)),
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

const SHORT: Error = Error::Protocol("a message ends too early");

/// Takes a message apart.
#[derive(Clone, Copy)]
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(len).ok_or(SHORT)?;
        self.0 = rest;
        Ok(part)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (part, rest) = self.0.split_first_chunk().ok_or(SHORT)?;
        self.0 = rest;
        Ok(*part)
    }

    pub fn u8(&mut self) -> Result<u8> {
        self.array::<1>().map(|[byte]| byte)
    }

    pub fn bool(&mut self) -> Result<bool> {
        self.u8().map(|byte| byte != 0)
    }

    pub fn u32(&mut self) -> Result<u32> {
        self.array().map(u32::from_be_bytes)
    }

    pub fn u64(&mut self) -> Result<u64> {
        self.array().map(u64::from_be_bytes)
    }

    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.u32()?;
        self.take(len as usize)
    }

    pub fn text(&mut self) -> Result<&'a str> {
        std::str::from_utf8(self.bytes()?).map_err(|_| Error::Protocol("a text is not UTF-8"))
    }

    /// A positive number, without zeros at its start.
    pub fn number(&mut self) -> Result<&'a [u8]> {
        let bytes = self.bytes()?;
        if bytes.first().is_some_and(|first| first & 0x80 != 0) {
            return Err(Error::Protocol("a number is negative"));
        }
        Ok(without_zeros(bytes))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub fn without_zeros(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len());
    &bytes[start..]
}

/// Puts a message together.
pub trait Put {
    fn put_u32(&mut self, value: u32);
    fn put_u64(&mut self, value: u64);
    fn put_bool(&mut self, value: bool);
    fn put_bytes(&mut self, bytes: &[u8]);
    fn put_number(&mut self, bytes: &[u8]);

    fn put_text(&mut self, text: &str) {
        self.put_bytes(text.as_bytes());
    }
}

impl Put for Vec<u8> {
    fn put_u32(&mut self, value: u32) {
        self.extend(value.to_be_bytes());
    }

    fn put_u64(&mut self, value: u64) {
        self.extend(value.to_be_bytes());
    }

    fn put_bool(&mut self, value: bool) {
        self.push(value.into());
    }

    fn put_bytes(&mut self, bytes: &[u8]) {
        self.put_u32(bytes.len() as u32);
        self.extend(bytes);
    }

    fn put_number(&mut self, bytes: &[u8]) {
        let bytes = without_zeros(bytes);
        // The first bit would say that it is negative.
        let has_sign = bytes.first().is_some_and(|first| first & 0x80 != 0);
        self.put_u32((bytes.len() + usize::from(has_sign)) as u32);
        if has_sign {
            self.push(0);
        }
        self.extend(bytes);
    }
}

/// Overwrites a secret that is not needed any more.
pub fn forget(secret: &mut [u8]) {
    for byte in secret {
        // SAFETY: The place is valid. Without this, the compiler would leave it out.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    let failed = |_| Error::Io(io::Error::other("there are no random numbers"));
    graviola::random::fill(&mut bytes).map_err(failed)?;
    Ok(bytes)
}

const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn to_base64(bytes: &[u8]) -> String {
    let mut text = String::new();
    for part in bytes.chunks(3) {
        let byte = |at: usize| u32::from(part.get(at).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for at in 0..4 {
            match at <= part.len() {
                true => text.push(DIGITS[(bits >> (18 - 6 * at) & 63) as usize].into()),
                false => text.push('='),
            }
        }
    }
    text
}

pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let (mut bits, mut count) = (0u32, 0);
    for letter in text.trim_end_matches('=').bytes() {
        let digit = DIGITS.iter().position(|digit| *digit == letter)?;
        bits = bits << 6 | digit as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_can_be_read_again() {
        let mut bytes = Vec::new();
        bytes.put_u32(7);
        bytes.put_text("ñ");
        bytes.put_number(&[0, 0, 0x80, 1]);
        bytes.put_number(&[]);
        assert_eq!(
            bytes[bytes.len() - 11..],
            [0, 0, 0, 3, 0, 0x80, 1, 0, 0, 0, 0]
        );
        let mut reader = Reader(&bytes);
        assert_eq!(reader.u32().unwrap(), 7);
        assert_eq!(reader.text().unwrap(), "ñ");
        assert_eq!(reader.number().unwrap(), [0x80, 1]);
        assert_eq!(reader.number().unwrap(), [0u8; 0]);
        assert!(reader.is_empty() && reader.u8().is_err());
        assert!(Reader(&[0, 0, 0, 9, 1]).bytes().is_err());
        assert!(Reader(&[255, 255, 255, 255]).bytes().is_err());
        assert!(Reader(&[0, 0, 0, 1, 0x80]).number().is_err());
    }

    #[test]
    fn base64() {
        for (bytes, text) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foob", "Zm9vYg=="),
        ] {
            assert_eq!(to_base64(bytes.as_bytes()), text);
            assert_eq!(from_base64(text).unwrap(), bytes.as_bytes());
        }
        assert_eq!(from_base64("a b"), None);
    }
}
