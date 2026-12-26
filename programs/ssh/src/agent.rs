//! What programs and `ssh-agent` say to each other. The agent has the private keys, and only gives
//! signatures away. The protocol is that of OpenSSH.

use std::{
    env,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    keys::{PrivateKey, PublicKey, RSA_SHA256, RSA_SHA512},
    wire::{Error, Put, Reader, Result, forget},
};

pub mod kind {
    pub const FAILURE: u8 = 5;
    pub const SUCCESS: u8 = 6;
    pub const REQUEST_IDENTITIES: u8 = 11;
    pub const IDENTITIES: u8 = 12;
    pub const SIGN: u8 = 13;
    pub const SIGNATURE: u8 = 14;
    pub const ADD: u8 = 17;
    pub const REMOVE: u8 = 18;
    pub const REMOVE_ALL: u8 = 19;
    pub const LOCK: u8 = 22;
    pub const UNLOCK: u8 = 23;
    pub const ADD_WITH_LIMITS: u8 = 25;
}

pub const LIFETIME: u8 = 1;
pub const CONFIRM: u8 = 2;
/// With these, an RSA key signs in the way of today.
const SHA256: u32 = 2;
const SHA512: u32 = 4;

pub const VARIABLE: &str = "SSH_AUTH_SOCK";
/// Where the agent listens that the environment names.
pub fn socket() -> Option<PathBuf> {
    let path = env::var_os(VARIABLE).filter(|path| !path.is_empty())?;
    Some(path.into())
}

pub const LONGEST: usize = 256 << 10;

/// In which way the agent should sign, as the number in a request.
fn flags(way: &str) -> u32 {
    match way {
        RSA_SHA256 => SHA256,
        RSA_SHA512 => SHA512,
        _ => 0,
    }
}

/// The way that a number in a request stands for. The oldest one for RSA is not safe any more.
pub fn way(key: &PublicKey, flags: u32) -> Option<&'static str> {
    let ways = key.signatures();
    match ways {
        [only] => Some(only),
        _ if flags & SHA512 != 0 => Some(RSA_SHA512),
        _ if flags & SHA256 != 0 => Some(RSA_SHA256),
        _ => None,
    }
}

pub fn send(stream: &mut impl Write, message: &[u8]) -> io::Result<()> {
    let mut data = Vec::with_capacity(message.len() + 4);
    data.put_bytes(message);
    let result = stream.write_all(&data);
    forget(&mut data);
    result
}

pub fn receive(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > LONGEST {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut message = vec![0; len];
    stream.read_exact(&mut message)?;
    Ok(message)
}

/// A key of an agent, with its comment.
pub type Known = (PublicKey, String);

/// A connection to an agent.
pub struct Agent(UnixStream);

impl Agent {
    /// The one that the environment names.
    pub fn of_environment() -> Option<io::Result<Self>> {
        socket().map(|path| Self::connect(&path))
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        // Somebody may have to confirm something, but not for ever.
        stream.set_read_timeout(Some(Duration::from_secs(300)))?;
        Ok(Self(stream))
    }

    fn ask(&mut self, message: &[u8]) -> Result<Vec<u8>> {
        send(&mut self.0, message)?;
        Ok(receive(&mut self.0)?)
    }

    /// Whether the agent did what it was asked for.
    fn tell(&mut self, message: &[u8]) -> Result<()> {
        match self.ask(message)?.first() {
            Some(&kind::SUCCESS) => Ok(()),
            _ => Err(Error::Refused("agent refused operation".into())),
        }
    }

    pub fn keys(&mut self) -> Result<Vec<Known>> {
        let answer = self.ask(&[kind::REQUEST_IDENTITIES])?;
        let mut reader = Reader(&answer);
        if reader.u8()? != kind::IDENTITIES {
            return Err(Error::Refused("agent refused operation".into()));
        }
        let mut keys = Vec::new();
        for _ in 0..reader.u32()? {
            let (blob, comment) = (reader.bytes()?, reader.bytes()?);
            // Another agent can have kinds of keys that nobody here can use.
            if let Ok(key) = PublicKey::parse(blob) {
                keys.push((key, String::from_utf8_lossy(comment).into_owned()));
            }
        }
        Ok(keys)
    }

    pub fn sign(&mut self, key: &PublicKey, way: &str, data: &[u8]) -> Result<Vec<u8>> {
        let mut message = vec![kind::SIGN];
        message.put_bytes(key.blob());
        message.put_bytes(data);
        message.put_u32(flags(way));
        let answer = self.ask(&message)?;
        let mut reader = Reader(&answer);
        if reader.u8()? != kind::SIGNATURE {
            return Err(Error::Refused("agent refused operation".into()));
        }
        Ok(reader.bytes()?.to_vec())
    }

    /// Gives a key to the agent, for so many seconds, or with a question before each use.
    pub fn add(&mut self, key: &PrivateKey, seconds: Option<u32>, confirms: bool) -> Result<()> {
        let has_limits = seconds.is_some() || confirms;
        let mut message = vec![if has_limits {
            kind::ADD_WITH_LIMITS
        } else {
            kind::ADD
        }];
        let mut secret = key.to_wire();
        message.extend(&secret);
        if let Some(seconds) = seconds {
            message.push(LIFETIME);
            message.put_u32(seconds);
        }
        if confirms {
            message.push(CONFIRM);
        }
        let result = self.tell(&message);
        forget(&mut secret);
        forget(&mut message);
        result
    }

    pub fn remove(&mut self, key: &PublicKey) -> Result<()> {
        let mut message = vec![kind::REMOVE];
        message.put_bytes(key.blob());
        self.tell(&message)
    }

    pub fn remove_all(&mut self) -> Result<()> {
        self.tell(&[kind::REMOVE_ALL])
    }

    pub fn lock(&mut self, password: &str, is_locked: bool) -> Result<()> {
        let mut message = vec![if is_locked { kind::LOCK } else { kind::UNLOCK }];
        message.put_text(password);
        let result = self.tell(&message);
        forget(&mut message);
        result
    }
}

/// Reads a time such as `90`, `10m`, or `1h30m`.
pub fn seconds(text: &str) -> Option<u32> {
    let (mut total, mut number) = (0u32, None);
    for letter in text.chars() {
        if let Some(digit) = letter.to_digit(10) {
            number = Some(number.unwrap_or(0u32).checked_mul(10)?.checked_add(digit)?);
            continue;
        }
        let unit = match letter.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return None,
        };
        total = total.checked_add(number.take()?.checked_mul(unit)?)?;
    }
    let total = total.checked_add(number.unwrap_or(0))?;
    (!text.is_empty()).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let cases = [
            ("90", Some(90)),
            ("1h30m", Some(5400)),
            ("2d", Some(172_800)),
            ("1m5", Some(65)),
        ];
        for (text, wanted) in cases {
            assert_eq!(seconds(text), wanted, "{text}");
        }
        for text in ["", "h", "5x", "99999999999", "9999999w", "-1"] {
            assert_eq!(seconds(text), None, "{text}");
        }
    }

    #[test]
    fn messages_have_a_size() {
        let mut data = Vec::new();
        send(&mut data, b"\x0b").unwrap();
        assert_eq!(data, b"\0\0\0\x01\x0b");
        assert_eq!(receive(&mut &data[..]).unwrap(), b"\x0b");
        for bad in [&b"\0\0\0\0"[..], b"\xff\0\0\0abc", b"\0\0\0\x05ab"] {
            assert!(receive(&mut &bad[..]).is_err());
        }
    }
}
