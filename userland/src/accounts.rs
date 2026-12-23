//! User accounts: `/etc/passwd` and `/etc/shadow`.

use alloc::vec::Vec;

use crate::installer_support::{password_hash, print, read_file, read_password};

pub struct Account {
    pub name: Vec<u8>,
    pub uid: u32,
    pub gid: u32,
    pub home: Vec<u8>,
    pub shell: Vec<u8>,
}

/// Name of a user, from the contents of `/etc/passwd`, or of a group, from
/// `/etc/group`. Both have the number in the third field.
pub fn name_of(file: &[u8], id: u32) -> Option<&[u8]> {
    file.split(|byte| *byte == b'\n').find_map(|line| {
        let mut fields = line.split(|byte| *byte == b':');
        let name = fields.next()?;
        (parse_u32(fields.nth(1)?)? == id).then_some(name)
    })
}

fn parse_u32(bytes: &[u8]) -> Option<u32> {
    let mut value = 0u32;
    if bytes.is_empty() {
        return None;
    }
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u32)?;
    }
    Some(value)
}

pub fn find_account(passwd: &[u8], name: &[u8]) -> Option<Account> {
    for line in passwd.split(|byte| *byte == b'\n') {
        let fields: Vec<&[u8]> = line.split(|byte| *byte == b':').collect();
        if fields.len() < 7 || fields[0] != name {
            continue;
        }
        return Some(Account {
            name: fields[0].to_vec(),
            uid: parse_u32(fields[2])?,
            gid: parse_u32(fields[3])?,
            home: fields[5].to_vec(),
            shell: fields[6].to_vec(),
        });
    }
    None
}

fn find_shadow_hash(shadow: &[u8], name: &[u8]) -> Option<Vec<u8>> {
    for line in shadow.split(|byte| *byte == b'\n') {
        let fields: Vec<&[u8]> = line.split(|byte| *byte == b':').collect();
        if fields.len() >= 2 && fields[0] == name {
            return Some(fields[1].to_vec());
        }
    }
    None
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_hex(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut index = 0usize;
    while index < bytes.len() {
        let high = hex_nibble(bytes[index])?;
        let low = hex_nibble(bytes[index + 1])?;
        out.push((high << 4) | low);
        index += 2;
    }
    Some(out)
}

fn parse_hex_u64(bytes: &[u8]) -> Option<u64> {
    let mut value = 0u64;
    if bytes.is_empty() {
        return None;
    }
    for &byte in bytes {
        value = value.checked_mul(16)?;
        value = value.checked_add(hex_nibble(byte)? as u64)?;
    }
    Some(value)
}

fn verify_password(encoded: &[u8], password: &[u8]) -> bool {
    if encoded.is_empty() {
        return true;
    }
    let fields: Vec<&[u8]> = encoded.split(|byte| *byte == b'$').collect();
    if fields.len() != 3 || fields[0] != b"ristux1" {
        return false;
    }
    let Some(salt) = decode_hex(fields[1]) else {
        return false;
    };
    let Some(expected) = parse_hex_u64(fields[2]) else {
        return false;
    };
    password_hash(&salt, password) == expected
}

/// Asks for the password, if the account has one.
pub fn authenticate(name: &[u8]) -> bool {
    let shadow = read_file(b"/etc/shadow").unwrap_or_default();
    let Some(hash) = find_shadow_hash(&shadow, name) else {
        return false;
    };
    if hash.is_empty() {
        return true;
    }
    print(b"Password: ");
    let password = read_password();
    print(b"\n");
    verify_password(&hash, &password)
}
