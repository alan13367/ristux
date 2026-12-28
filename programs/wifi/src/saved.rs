//! The networks that this computer knows, in `/etc/wifi.conf`. Only root can read it.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use crate::login::Secret;

pub const FILE: &str = "/etc/wifi.conf";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Known {
    pub name: Vec<u8>,
    /// What comes from the password. None for a network that is open to everybody.
    pub secret: Option<Secret>,
    /// It does not say its name, so somebody has to call for it.
    pub is_hidden: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Saved {
    pub is_on: bool,
    pub networks: Vec<Known>,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            is_on: true,
            networks: Vec::new(),
        }
    }
}

/// A name in one line. It can have any bytes, so what is no text becomes `\x` and two digits.
pub fn escaped(name: &[u8]) -> String {
    let mut text = String::new();
    for chunk in name.utf8_chunks() {
        for letter in chunk.valid().chars() {
            match letter {
                '\\' => text.push_str("\\\\"),
                letter if is_unclear(letter) => {
                    let mut bytes = [0; 4];
                    for byte in letter.encode_utf8(&mut bytes).bytes() {
                        text.push_str(&format!("\\x{byte:02x}"));
                    }
                }
                letter => text.push(letter),
            }
        }
        for byte in chunk.invalid() {
            text.push_str(&format!("\\x{byte:02x}"));
        }
    }
    text
}

/// Letters that change how a line looks, such as those that turn the direction of the text.
fn is_unclear(letter: char) -> bool {
    let is_direction = matches!(
        letter,
        '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
    );
    letter.is_control() || is_direction
}

pub fn unescaped(text: &str) -> Option<Vec<u8>> {
    let mut name = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((byte, after)) = rest.split_first() {
        rest = after;
        if *byte != b'\\' {
            name.push(*byte);
            continue;
        }
        match rest {
            [b'\\', after @ ..] => {
                name.push(b'\\');
                rest = after;
            }
            [b'x', a, b, after @ ..] => {
                let digits = [*a, *b];
                let digits = std::str::from_utf8(&digits).ok()?;
                name.push(u8::from_str_radix(digits, 16).ok()?);
                rest = after;
            }
            _ => return None,
        }
    }
    (1..=32).contains(&name.len()).then_some(name)
}

impl Saved {
    pub fn read(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Lines that make no sense are left out.
    pub fn parse(text: &str) -> Self {
        let mut saved = Self::default();
        for line in text.lines() {
            if line.trim() == "[network]" {
                saved.networks.push(Known {
                    name: Vec::new(),
                    secret: None,
                    is_hidden: false,
                });
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match (key.trim(), value, saved.networks.last_mut()) {
                ("on", value, None) => saved.is_on = value.trim() != "no",
                // Spaces belong to a name.
                ("name", value, Some(network)) => {
                    network.name = unescaped(value).unwrap_or_default();
                }
                ("key", value, Some(network)) => {
                    network.secret = Secret::from_hex(value.trim());
                    // Never join without protection because of a mistake.
                    if network.secret.is_none() {
                        network.name.clear();
                    }
                }
                ("hidden", value, Some(network)) => network.is_hidden = value.trim() == "yes",
                _ => {}
            }
        }
        saved.networks.retain(|network| !network.name.is_empty());
        saved
    }

    pub fn to_text(&self) -> String {
        let answer = |is_so| if is_so { "yes" } else { "no" };
        let mut text = String::from("# The networks that `wifi` knows. Keep this file secret.\n");
        text.push_str(&format!("on={}\n", answer(self.is_on)));
        for network in &self.networks {
            text.push_str(&format!("\n[network]\nname={}\n", escaped(&network.name)));
            if let Some(secret) = &network.secret {
                text.push_str(&format!("key={}\n", secret.to_hex()));
            }
            if network.is_hidden {
                text.push_str("hidden=yes\n");
            }
        }
        text
    }

    /// Writes a new file and then puts it into its place, so that there is always a whole one.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        let new = path.with_extension("new");
        let _ = fs::remove_file(&new);
        let mut options = OpenOptions::new();
        let mut file = options.write(true).create_new(true).mode(0o600).open(&new)?;
        file.write_all(self.to_text().as_bytes())?;
        file.sync_all()?;
        fs::rename(new, path)
    }

    pub fn find(&self, name: &[u8]) -> Option<&Known> {
        self.networks.iter().find(|network| network.name == name)
    }

    /// The last one that was joined comes first.
    pub fn remember(&mut self, network: Known) {
        self.networks.retain(|known| known.name != network.name);
        self.networks.insert(0, network);
    }

    /// Whether it was there.
    pub fn forget(&mut self, name: &[u8]) -> bool {
        let before = self.networks.len();
        self.networks.retain(|network| network.name != name);
        self.networks.len() < before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_can_have_any_bytes() {
        for name in [&b"caf\xc3\xa9 1"[..], b"a\\b", b"\xff\x00x", b" ", "a\u{202e}b".as_bytes()] {
            let text = escaped(name);
            assert!(!text.chars().any(is_unclear), "{text:?}");
            assert_eq!(unescaped(&text).as_deref(), Some(name), "{text:?}");
        }
        assert_eq!(escaped("café".as_bytes()), "café");
        for wrong in ["", "\\", "\\x1", "\\xzz", &"x".repeat(33)] {
            assert_eq!(unescaped(wrong), None);
        }
    }

    #[test]
    fn the_file_keeps_everything() {
        let known = |name: &[u8], secret: Option<Secret>, is_hidden| Known {
            name: name.to_vec(),
            secret,
            is_hidden,
        };
        let mut saved = Saved {
            is_on: false,
            networks: vec![known(b" home=1 ", Some(Secret([0xab; 32])), true)],
        };
        saved.remember(known(b"cafe", None, false));
        assert_eq!(Saved::parse(&saved.to_text()), saved);
        assert_eq!(saved.networks[0].name, b"cafe");
        saved.remember(known(b"cafe", None, true));
        assert_eq!(saved.networks.len(), 2);
        assert!(saved.forget(b"cafe") && !saved.forget(b"cafe"));
    }

    #[test]
    fn a_damaged_key_does_not_open_a_network() {
        let text = "on=yes\n[network]\nname=home\nkey=12\n[network]\nname=cafe\n";
        let saved = Saved::parse(text);
        assert_eq!(saved.networks.len(), 1);
        assert_eq!(saved.networks[0].name, b"cafe");
    }
}
