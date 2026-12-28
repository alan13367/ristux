//! Keys that say who somebody is: for computers, and for people.

use std::fmt::Write;

use aes::{
    Aes256,
    cipher::{KeyIvInit, StreamCipher},
};
use graviola::{
    hashing::{Hash, Sha256},
    signing::{
        ecdsa::{self, P256},
        eddsa::{Ed25519SigningKey, Ed25519VerifyingKey},
        rsa,
    },
};

use crate::wire::{
    Error, Put, Reader, Result, forget, from_base64, random, to_base64, without_zeros,
};

pub const ED25519: &str = "ssh-ed25519";
pub const P256_NAME: &str = "ecdsa-sha2-nistp256";
pub const RSA: &str = "ssh-rsa";
pub const RSA_SHA512: &str = "rsa-sha2-512";
pub const RSA_SHA256: &str = "rsa-sha2-256";
/// How something can be signed, the best first.
pub const SIGNATURES: [&str; 4] = [ED25519, P256_NAME, RSA_SHA512, RSA_SHA256];
/// Shorter ones of RSA are not safe.
const LEAST_RSA_BITS: usize = 2048;

const BAD_KEY: Error = Error::Protocol("a key makes no sense");
const BAD_SIGNATURE: Error = Error::Protocol("a signature is wrong");

/// A public key, as it is sent.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PublicKey(Vec<u8>);

/// The length and the value of something in DER, the format of certificates.
fn der(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut bytes = vec![tag];
    match value.len() {
        len @ 0..128 => bytes.push(len as u8),
        len => {
            let len = len.to_be_bytes();
            let len = without_zeros(&len);
            bytes.push(0x80 | len.len() as u8);
            bytes.extend(len);
        }
    }
    bytes.extend(value);
    bytes
}

fn der_number(value: &[u8]) -> Vec<u8> {
    let value = without_zeros(value);
    let mut bytes = Vec::with_capacity(value.len() + 1);
    if value.first().is_none_or(|first| first & 0x80 != 0) {
        bytes.push(0);
    }
    bytes.extend(value);
    der(2, &bytes)
}

/// Fills up with zeros at the start.
fn padded(value: &[u8], len: usize) -> Option<Vec<u8>> {
    let value = without_zeros(value);
    let mut bytes = vec![0; len.checked_sub(value.len())?];
    bytes.extend(value);
    Some(bytes)
}

impl PublicKey {
    /// Takes a key that somebody has sent. It is one that can be used.
    pub fn parse(blob: &[u8]) -> Result<Self> {
        let mut reader = Reader(blob);
        match reader.text()? {
            ED25519 => {
                Ed25519VerifyingKey::from_bytes(reader.bytes()?).map_err(|_| BAD_KEY)?;
            }
            P256_NAME => {
                let is_right = reader.text()? == "nistp256";
                let point = reader.bytes()?;
                let key = ecdsa::VerifyingKey::<P256>::from_x962_uncompressed(point);
                key.ok().filter(|_| is_right).ok_or(BAD_KEY)?;
            }
            RSA => {
                let _ = reader.number()?;
                let modulus = reader.number()?;
                if modulus.len() * 8 < LEAST_RSA_BITS {
                    return Err(Error::Refused("this RSA key is too short".into()));
                }
            }
            _ => return Err(Error::Refused("this kind of key is not supported".into())),
        }
        match reader.is_empty() {
            true => Ok(Self(blob.to_vec())),
            false => Err(BAD_KEY),
        }
    }

    /// The part of a line in `authorized_keys`, such as `ssh-ed25519 AAAA...`.
    pub fn from_text(kind: &str, data: &str) -> Option<Self> {
        let key = Self::parse(&from_base64(data)?).ok()?;
        (key.kind() == kind).then_some(key)
    }

    pub fn blob(&self) -> &[u8] {
        &self.0
    }

    pub fn kind(&self) -> &str {
        Reader(&self.0).text().unwrap_or_default()
    }

    /// The ways in which this key can sign.
    pub fn signatures(&self) -> &'static [&'static str] {
        match self.kind() {
            ED25519 => &[ED25519],
            P256_NAME => &[P256_NAME],
            _ => &[RSA_SHA512, RSA_SHA256],
        }
    }

    pub fn text(&self) -> String {
        format!("{} {}", self.kind(), to_base64(&self.0))
    }

    /// What people compare.
    pub fn fingerprint(&self) -> String {
        let hash = Sha256::hash(&self.0);
        format!("SHA256:{}", to_base64(hash.as_ref()).trim_end_matches('='))
    }

    /// Such as `ED25519`.
    pub fn short_kind(&self) -> &'static str {
        match self.kind() {
            ED25519 => "ED25519",
            P256_NAME => "ECDSA",
            _ => "RSA",
        }
    }

    pub fn bits(&self) -> usize {
        match self.kind() {
            RSA => {
                let mut reader = Reader(&self.0);
                let _ = reader.bytes().and_then(|_| reader.bytes());
                reader.number().map_or(0, |modulus| {
                    modulus.len() * 8
                        - modulus
                            .first()
                            .map_or(0, |first| first.leading_zeros() as usize)
                })
            }
            _ => 256,
        }
    }

    /// Checks a signature that was made in a way that both have agreed on.
    pub fn verify(&self, way: &str, signature: &[u8], message: &[u8]) -> Result<()> {
        let mut parts = Reader(signature);
        let (own, value) = (parts.text()?, parts.bytes()?);
        if own != way || !self.signatures().contains(&way) || !parts.is_empty() {
            return Err(BAD_SIGNATURE);
        }
        let mut reader = Reader(&self.0);
        reader.bytes()?;
        let result = match way {
            ED25519 => Ed25519VerifyingKey::from_bytes(reader.bytes()?)
                .and_then(|key| key.verify(value, message)),
            P256_NAME => {
                reader.bytes()?;
                let key = ecdsa::VerifyingKey::<P256>::from_x962_uncompressed(reader.bytes()?);
                let mut parts = Reader(value);
                let mut fixed = padded(parts.number()?, 32).ok_or(BAD_SIGNATURE)?;
                fixed.extend(padded(parts.number()?, 32).ok_or(BAD_SIGNATURE)?);
                key.and_then(|key| key.verify::<Sha256>(&[message], &fixed))
            }
            _ => {
                let (exponent, modulus) = (reader.number()?, reader.number()?);
                let key = der(0x30, &[der_number(modulus), der_number(exponent)].concat());
                let value = padded(value, modulus.len()).ok_or(BAD_SIGNATURE)?;
                rsa::VerifyingKey::from_pkcs1_der(&key).and_then(|key| match way {
                    RSA_SHA512 => key.verify_pkcs1_sha512(&value, message),
                    _ => key.verify_pkcs1_sha256(&value, message),
                })
            }
        };
        result.map_err(|_| BAD_SIGNATURE)
    }
}

enum Secret {
    Ed25519(Ed25519SigningKey),
    P256(ecdsa::SigningKey<P256>),
    Rsa(rsa::SigningKey),
}

pub struct PrivateKey {
    pub public: PublicKey,
    pub comment: String,
    secret: Secret,
    /// Its name and its numbers, as they are in files and as an agent gets them.
    fields: Vec<u8>,
}

impl Drop for PrivateKey {
    fn drop(&mut self) {
        forget(&mut self.fields);
    }
}

/// What is wrong with a file that should have a private key.
#[derive(Debug, Eq, PartialEq)]
pub enum BadFile {
    /// It has a password, and none or a wrong one was given.
    NeedsPassword,
    NotSupported(&'static str),
}

const HEAD: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
const TAIL: &str = "-----END OPENSSH PRIVATE KEY-----";
const MAGIC: &[u8] = b"openssh-key-v1\0";
/// How hard it is to try passwords, as with `ssh-keygen`.
const ROUNDS: u32 = 24;
/// More would only keep the computer busy.
const MOST_ROUNDS: u32 = 10_000;

/// `value % modulus`, for numbers with the first byte first.
fn remainder(value: &[u8], modulus: &[u8]) -> Vec<u8> {
    let mut rest = vec![0u8; modulus.len() + 1];
    let modulus: Vec<_> = [0].iter().chain(modulus).copied().collect();
    for bit in value
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |bit| byte >> bit & 1))
    {
        let mut carry = bit;
        for byte in rest.iter_mut().rev() {
            let next = *byte >> 7;
            *byte = *byte << 1 | carry;
            carry = next;
        }
        if rest >= modulus {
            let mut borrow = false;
            for (byte, other) in rest.iter_mut().zip(&modulus).rev() {
                let (part, one) = byte.overflowing_sub(*other);
                let (part, two) = part.overflowing_sub(borrow.into());
                (*byte, borrow) = (part, one || two);
            }
        }
    }
    rest
}

/// One less. The number is odd.
fn before(value: &[u8]) -> Vec<u8> {
    let mut bytes = value.to_vec();
    if let Some(last) = bytes.last_mut() {
        *last &= !1;
    }
    bytes
}

fn unlock(password: &str, options: &[u8], data: &mut [u8]) -> Option<()> {
    let mut options = Reader(options);
    let (salt, rounds) = (options.bytes().ok()?, options.u32().ok()?);
    if password.is_empty() || rounds == 0 || rounds > MOST_ROUNDS {
        return None;
    }
    let mut both = [0; 48];
    bcrypt_pbkdf::bcrypt_pbkdf(password, salt, rounds, &mut both).ok()?;
    let mut cipher = ctr::Ctr128BE::<Aes256>::new_from_slices(&both[..32], &both[32..]).ok()?;
    cipher.apply_keystream(data);
    forget(&mut both);
    Some(())
}

impl PrivateKey {
    /// A new one, of the best kind.
    pub fn generate(comment: &str) -> Result<Self> {
        let failed = |_| Error::Io(std::io::Error::other("cannot make a key"));
        let secret = Ed25519SigningKey::generate().map_err(failed)?;
        let mut blob = Vec::new();
        blob.put_text(ED25519);
        let public = secret.public_key().as_bytes();
        blob.put_bytes(&public);
        let mut fields = blob.clone();
        fields.put_bytes(&[secret.as_seed(), public].concat());
        Ok(Self {
            fields,
            public: PublicKey(blob),
            comment: comment.to_owned(),
            secret: Secret::Ed25519(secret),
        })
    }

    pub fn sign(&self, way: &str, message: &[u8]) -> Result<Vec<u8>> {
        const FAILED: Error = Error::Protocol("this key cannot sign like that");
        if !self.public.signatures().contains(&way) {
            return Err(FAILED);
        }
        let value = match &self.secret {
            Secret::Ed25519(key) => key.sign(message).to_vec(),
            Secret::P256(key) => {
                let mut fixed = [0; 64];
                key.sign::<Sha256>(&[message], &mut fixed)
                    .map_err(|_| FAILED)?;
                let mut value = Vec::new();
                value.put_number(&fixed[..32]);
                value.put_number(&fixed[32..]);
                value
            }
            Secret::Rsa(key) => {
                let mut value = vec![0; key.modulus_len_bytes()];
                match way {
                    RSA_SHA512 => key.sign_pkcs1_sha512(&mut value, message),
                    _ => key.sign_pkcs1_sha256(&mut value, message),
                }
                .map_err(|_| FAILED)?;
                value
            }
        };
        let mut signature = Vec::new();
        signature.put_text(way);
        signature.put_bytes(&value);
        Ok(signature)
    }

    /// Reads a file of OpenSSH.
    pub fn parse(text: &str, password: Option<&str>) -> std::result::Result<Self, BadFile> {
        const BROKEN: BadFile = BadFile::NotSupported("the file is broken");
        if text.contains("PRIVATE KEY-----") && !text.contains(HEAD) {
            return Err(BadFile::NotSupported(
                "it is in an old format, which 'ssh-keygen -p' of OpenSSH changes",
            ));
        }
        let start = text
            .find(HEAD)
            .ok_or(BadFile::NotSupported("it has no private key"))?;
        let inner = &text[start + HEAD.len()..];
        let inner = &inner[..inner.find(TAIL).ok_or(BROKEN)?];
        let inner: String = inner.split_whitespace().collect();
        let data = from_base64(&inner).ok_or(BROKEN)?;
        let mut reader = Reader(data.strip_prefix(MAGIC).ok_or(BROKEN)?);
        let read = |reader: &mut Reader| {
            let (cipher, way) = (reader.text()?.to_owned(), reader.text()?.to_owned());
            let options = reader.bytes()?.to_vec();
            let count = reader.u32()?;
            let _public = reader.bytes()?;
            Ok::<_, Error>((cipher, way, options, count, reader.bytes()?.to_vec()))
        };
        let (cipher, way, options, count, mut secret) = read(&mut reader).map_err(|_| BROKEN)?;
        if count != 1 {
            return Err(BROKEN);
        }
        match (cipher.as_str(), way.as_str()) {
            ("none", "none") => {}
            ("aes256-ctr", "bcrypt") => {
                unlock(password.unwrap_or(""), &options, &mut secret)
                    .ok_or(BadFile::NeedsPassword)?;
            }
            _ => {
                return Err(BadFile::NotSupported(
                    "its password is used in a way that is not known here",
                ));
            }
        }
        let is_locked = cipher != "none";
        let mut reader = Reader(&secret);
        let checks = (reader.u32(), reader.u32());
        let is_right = matches!(checks, (Ok(one), Ok(other)) if one == other);
        if !is_right {
            return Err(if is_locked {
                BadFile::NeedsPassword
            } else {
                BROKEN
            });
        }
        let key = Self::from_wire(&mut reader)
            .map_err(|_| BadFile::NotSupported("this kind of key is not supported"));
        forget(&mut secret);
        key
    }

    /// Reads a key and its comment, as they are in files and in messages for an agent.
    pub fn from_wire(reader: &mut Reader) -> Result<Self> {
        let all = reader.0;
        let kind = reader.text()?;
        let mut blob = Vec::new();
        blob.put_text(kind);
        let secret = match kind {
            ED25519 => {
                let public = reader.bytes()?;
                let both = reader.bytes()?;
                let seed = both.get(..32).ok_or(BAD_KEY)?;
                blob.put_bytes(public);
                let key = Ed25519SigningKey::from_bytes(seed).map_err(|_| BAD_KEY)?;
                if key.public_key().as_bytes() != public {
                    return Err(BAD_KEY);
                }
                Secret::Ed25519(key)
            }
            P256_NAME => {
                let (curve, point, number) = (reader.text()?, reader.bytes()?, reader.number()?);
                blob.put_text(curve);
                blob.put_bytes(point);
                // The structure of SEC 1, with the curve
                let number = padded(number, 32).ok_or(BAD_KEY)?;
                let curve = der(0xa0, &[6, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 3, 1, 7]);
                let key = der(0x30, &[der(2, &[1]), der(4, &number), curve].concat());
                Secret::P256(ecdsa::SigningKey::from_sec1_der(&key).map_err(|_| BAD_KEY)?)
            }
            RSA => {
                let mut next = || reader.number().map(<[u8]>::to_vec);
                let (n, e, d, inverse, p, q) =
                    (next()?, next()?, next()?, next()?, next()?, next()?);
                blob.put_number(&e);
                blob.put_number(&n);
                let parts = [remainder(&d, &before(&p)), remainder(&d, &before(&q))];
                let numbers = [&[0][..], &n, &e, &d, &p, &q, &parts[0], &parts[1], &inverse];
                let numbers: Vec<_> = numbers
                    .iter()
                    .flat_map(|number| der_number(number))
                    .collect();
                Secret::Rsa(
                    rsa::SigningKey::from_pkcs1_der(&der(0x30, &numbers)).map_err(|_| BAD_KEY)?,
                )
            }
            _ => return Err(BAD_KEY),
        };
        Ok(Self {
            fields: all[..all.len() - reader.0.len()].to_vec(),
            public: PublicKey::parse(&blob)?,
            comment: reader.text()?.to_owned(),
            secret,
        })
    }

    /// The file for this key. Only new ones are written, so it is one of Ed25519.
    pub fn to_file(&self, password: &str) -> Result<String> {
        let mut secret = Vec::new();
        let check = u32::from_be_bytes(random()?);
        secret.put_u32(check);
        secret.put_u32(check);
        secret.extend(self.to_wire());
        let block = if password.is_empty() { 8 } else { 16 };
        secret.extend((1..).take(secret.len().next_multiple_of(block) - secret.len()));

        let mut options = Vec::new();
        let mut names = ["none", "none"];
        if !password.is_empty() {
            names = ["aes256-ctr", "bcrypt"];
            options.put_bytes(&random::<16>()?);
            options.put_u32(ROUNDS);
            unlock(password, &options, &mut secret).ok_or(BAD_KEY)?;
        }
        let mut data = MAGIC.to_vec();
        names.iter().for_each(|name| data.put_text(name));
        data.put_bytes(&options);
        data.put_u32(1);
        data.put_bytes(self.public.blob());
        data.put_bytes(&secret);
        let mut text = format!("{HEAD}\n");
        for line in to_base64(&data).as_bytes().chunks(70) {
            let _ = writeln!(text, "{}", String::from_utf8_lossy(line));
        }
        Ok(text + TAIL + "\n")
    }

    /// What `from_wire` reads.
    pub fn to_wire(&self) -> Vec<u8> {
        let mut data = self.fields.clone();
        data.put_text(&self.comment);
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_sign_and_survive_a_file() {
        let key = PrivateKey::generate("me@here").unwrap();
        for password in ["", "secret"] {
            let text = key.to_file(password).unwrap();
            let read = PrivateKey::parse(&text, Some(password)).unwrap();
            assert_eq!((&read.public, &*read.comment), (&key.public, "me@here"));
            let signature = read.sign(ED25519, b"message").unwrap();
            key.public.verify(ED25519, &signature, b"message").unwrap();
            assert!(key.public.verify(ED25519, &signature, b"massage").is_err());
            assert!(
                key.public
                    .verify(RSA_SHA512, &signature, b"message")
                    .is_err()
            );
            if !password.is_empty() {
                assert_eq!(
                    PrivateKey::parse(&text, None).err(),
                    Some(BadFile::NeedsPassword)
                );
                assert_eq!(
                    PrivateKey::parse(&text, Some("wrong")).err(),
                    Some(BadFile::NeedsPassword)
                );
            }
        }
        let (kind, data) = key
            .public
            .text()
            .split_once(' ')
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .unwrap();
        assert_eq!(PublicKey::from_text(&kind, &data), Some(key.public.clone()));
        assert_eq!(PublicKey::from_text("ssh-rsa", &data), None);
    }

    /// Keys that `ssh-keygen` has made, if it is there.
    #[test]
    fn keys_of_openssh() {
        let directory = std::env::temp_dir().join(format!("ristux-ssh-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        for (kind, password) in [
            ("ed25519", ""),
            ("ecdsa", ""),
            ("rsa", ""),
            ("rsa", "secret"),
            ("ed25519", "secret"),
        ] {
            let path = directory.join(format!("{kind}{password}"));
            let made = std::process::Command::new("ssh-keygen")
                .args(["-q", "-C", "a comment", "-t", kind, "-N", password, "-f"])
                .arg(&path)
                .status();
            if !made.is_ok_and(|status| status.success()) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let key = PrivateKey::parse(&text, Some(password)).unwrap();
            let public = std::fs::read_to_string(path.with_extension("pub")).unwrap();
            assert_eq!(public.trim(), format!("{} a comment", key.public.text()));
            for way in key.public.signatures() {
                let signature = key.sign(way, b"message").unwrap();
                key.public.verify(way, &signature, b"message").unwrap();
                assert!(key.public.verify(way, &signature, b"other").is_err());
            }
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn numbers() {
        assert_eq!(remainder(&[1, 0, 0], &[0x64]), [0, 36]);
        assert_eq!(remainder(&[5], &[1, 0]), [0, 0, 5]);
        assert_eq!(der_number(&[0x80]), [2, 2, 0, 0x80]);
        assert_eq!(der(0x30, &[0; 300])[..4], [0x30, 0x82, 1, 44]);
        assert!(PublicKey::parse(b"\0\0\0\x07ssh-dss").is_err());
        assert!(PublicKey::parse(&[]).is_err());
    }
}
