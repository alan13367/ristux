//! How a network protects what is sent, as it says so itself (RSN).

use alloc::vec::Vec;

use crate::{Reader, Writer};

const STANDARD: [u8; 3] = [0x00, 0x0f, 0xac];
const VERSION: u16 = 1;
/// In the capabilities: management frames have to be protected.
const PROTECTION_REQUIRED: u16 = 1 << 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cipher {
    /// What WPA2 and WPA3 use.
    Ccmp,
    /// Broken, and only for old devices.
    Tkip,
    Other,
}

/// How somebody proves that they may join.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Login {
    /// A password that all share: WPA2.
    Password,
    /// The same with SHA-256.
    PasswordSha256,
    /// WPA3, where nobody can try passwords without the network.
    Sae,
    /// Accounts of a company or school.
    Account,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Security {
    Open,
    /// Broken since 2001.
    Wep,
    /// The first WPA, without anything newer.
    OldWpa,
    Protected {
        group: Cipher,
        ciphers: Vec<Cipher>,
        logins: Vec<Login>,
        /// Only for those who protect management frames, too.
        needs_protected_management: bool,
    },
}

impl Cipher {
    fn from_suite(suite: [u8; 4]) -> Self {
        match suite {
            [0x00, 0x0f, 0xac, 4] => Self::Ccmp,
            [0x00, 0x0f, 0xac, 2] => Self::Tkip,
            _ => Self::Other,
        }
    }
}

impl Login {
    fn from_suite(suite: [u8; 4]) -> Self {
        match suite {
            [0x00, 0x0f, 0xac, 2] => Self::Password,
            [0x00, 0x0f, 0xac, 6] => Self::PasswordSha256,
            [0x00, 0x0f, 0xac, 8] => Self::Sae,
            [0x00, 0x0f, 0xac, 1 | 5] => Self::Account,
            _ => Self::Other,
        }
    }
}

impl Security {
    /// Reads the contents of the element.
    pub fn parse(element: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(element);
        if reader.u16()? != VERSION {
            return None;
        }
        // What is left out at the end has these values.
        let group = reader.array().map_or(Cipher::Ccmp, Cipher::from_suite);
        let ciphers = suites(&mut reader, Cipher::from_suite)?;
        let logins = suites(&mut reader, Login::from_suite)?;
        let capabilities = reader.u16().unwrap_or(0);
        Some(Self::Protected {
            group,
            ciphers: ciphers.unwrap_or_else(|| Vec::from([Cipher::Ccmp])),
            logins: logins.unwrap_or_else(|| Vec::from([Login::Account])),
            needs_protected_management: capabilities & PROTECTION_REQUIRED != 0,
        })
    }

    /// Whether a password is enough, in a way that Ristux knows.
    pub fn takes_password(&self) -> bool {
        match self {
            Self::Protected {
                group,
                ciphers,
                logins,
                needs_protected_management,
            } => {
                *group == Cipher::Ccmp
                    && ciphers.contains(&Cipher::Ccmp)
                    && logins.contains(&Login::Password)
                    && !needs_protected_management
            }
            _ => false,
        }
    }
}

/// None if the list is broken, and nothing in it if the element ends before.
fn suites<T>(reader: &mut Reader, read: impl Fn([u8; 4]) -> T) -> Option<Option<Vec<T>>> {
    if reader.is_empty() {
        return Some(None);
    }
    let count = reader.u16()?;
    let mut list = Vec::new();
    for _ in 0..count {
        list.push(read(reader.array()?));
    }
    Some(Some(list))
}

/// What a station asks for when it joins with a password: CCMP for everything. The network compares
/// it with what the handshake says later, so both must be the same.
pub fn password_element() -> Vec<u8> {
    let suite = |writer: Writer, number| writer.bytes(&STANDARD).u8(number);
    let writer = suite(Writer::new().u16(VERSION), 4);
    let writer = suite(writer.u16(1), 4);
    let writer = suite(writer.u16(1), 2);
    writer.u16(0).finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_element_is_understood() {
        let security = Security::parse(&password_element()).unwrap();
        assert!(security.takes_password());
    }

    #[test]
    fn mixed_networks_take_passwords_but_only_wpa3_does_not() {
        let element = |logins: &[u8], capabilities: u16| {
            let writer = Writer::new().u16(1).bytes(&[0, 0x0f, 0xac, 4]);
            let writer = writer.u16(1).bytes(&[0, 0x0f, 0xac, 4]);
            let writer = writer.u16(logins.len() as u16);
            let writer = logins
                .iter()
                .fold(writer, |writer, login| writer.bytes(&[0, 0x0f, 0xac, *login]));
            Security::parse(&writer.u16(capabilities).finish()).unwrap()
        };
        assert!(element(&[2, 8], 1 << 7).takes_password());
        assert!(!element(&[8], PROTECTION_REQUIRED | 1 << 7).takes_password());
        assert!(!element(&[1], 0).takes_password());
    }

    #[test]
    fn broken_elements_are_refused() {
        let whole = password_element();
        assert_eq!(Security::parse(&[]), None);
        assert_eq!(Security::parse(&[2, 0]), None);
        // In the middle of a list.
        assert_eq!(Security::parse(&whole[..9]), None);
        // A list that says to be longer than everything.
        let mut long = whole.clone();
        (long[6], long[7]) = (0xff, 0xff);
        assert_eq!(Security::parse(&long), None);
    }
}
