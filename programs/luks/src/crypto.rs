//! What the header needs of cryptography, put together from the crates that have it.

use std::{
    fs::File,
    io::{self, Read},
    ops::{Deref, DerefMut},
    sync::atomic::{Ordering, compiler_fence},
};

use aes::{
    Aes128, Aes256, Block,
    cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit},
};
use sha2::{Digest, Sha256, Sha512};

use super::{Error, Result, damaged};

/// Bytes that are erased before their memory is used for something else.
pub struct Secret(Box<[u8]>);

impl Secret {
    pub fn zeroed(len: usize) -> Self {
        Self(vec![0; len].into())
    }

    pub fn random(len: usize) -> io::Result<Self> {
        Ok(Self(random(len)?.into()))
    }
}

impl From<Vec<u8>> for Secret {
    fn from(mut bytes: Vec<u8>) -> Self {
        let copy = Self(bytes.as_slice().into());
        erase(&mut bytes);
        copy
    }
}

fn erase(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: this is an ordinary reference. The compiler may not leave this out.
        unsafe { (&raw mut *byte).write_volatile(0) };
    }
    compiler_fence(Ordering::SeqCst);
}

impl Drop for Secret {
    fn drop(&mut self) {
        erase(&mut self.0);
    }
}

impl Deref for Secret {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for Secret {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

pub fn random(len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn pbkdf2(hash: &str, rounds: u32, salt: &[u8], from: &[u8], key: &mut [u8]) -> Result<()> {
    if rounds == 0 {
        return Err(damaged("a number of rounds"));
    }
    match hash {
        "sha1" => pbkdf2::pbkdf2_hmac::<sha1::Sha1>(from, salt, rounds, key),
        "sha256" => pbkdf2::pbkdf2_hmac::<Sha256>(from, salt, rounds, key),
        "sha512" => pbkdf2::pbkdf2_hmac::<Sha512>(from, salt, rounds, key),
        _ => return Err(Error::Unsupported(format!("the hash {hash}"))),
    }
    Ok(())
}

/// `numbers` are the memory in KiB, the rounds, and the lanes.
pub fn argon2(
    kind: &str,
    numbers: [u32; 3],
    salt: &[u8],
    from: &[u8],
    key: &mut [u8],
) -> Result<()> {
    let [memory, rounds, lanes] = numbers;
    let algorithm = match kind {
        "argon2i" => argon2::Algorithm::Argon2i,
        _ => argon2::Algorithm::Argon2id,
    };
    let bad = |_| damaged("the numbers of a slot");
    // A header can come from anybody. This is what `cryptsetup` allows.
    if memory > 4 << 20 || lanes > 16 {
        return Err(damaged("the numbers of a slot"));
    }
    let numbers = argon2::Params::new(memory, rounds, lanes, Some(key.len())).map_err(bad)?;
    let count = numbers.block_count();
    let mut blocks = Vec::new();
    blocks
        .try_reserve_exact(count)
        .map_err(|_| Error::Io(io::ErrorKind::OutOfMemory.into()))?;
    blocks.resize(count, argon2::Block::default());
    argon2::Argon2::new(algorithm, argon2::Version::V0x13, numbers)
        .hash_password_into_with_memory(from, salt, key, &mut blocks)
        .map_err(bad)
}

/// Encrypts or decrypts sectors with 512 bytes, which are numbered from 0.
pub fn xts(key: &[u8], data: &mut [u8], encrypts: bool) -> Result<()> {
    let (first, second) = key.split_at(key.len() / 2);
    fn all<C: BlockCipherEncrypt<BlockSize = aes::cipher::consts::U16>>(
        tweaks: &C,
        data: &mut [u8],
        change: impl Fn(&mut Block),
    ) {
        for (number, sector) in data.chunks_exact_mut(512).enumerate() {
            let mut tweak = Block::default();
            tweak[..8].copy_from_slice(&(number as u64).to_le_bytes());
            tweaks.encrypt_block(&mut tweak);
            let mut tweak = u128::from_le_bytes(tweak.into());
            for bytes in sector.chunks_exact_mut(16) {
                let mut block = Block::default();
                block.copy_from_slice(bytes);
                mix(&mut block, tweak);
                change(&mut block);
                mix(&mut block, tweak);
                bytes.copy_from_slice(&block);
                tweak = tweak << 1 ^ if tweak >> 127 == 1 { 0x87 } else { 0 };
            }
        }
    }
    fn mix(block: &mut Block, tweak: u128) {
        for (byte, other) in block.iter_mut().zip(tweak.to_le_bytes()) {
            *byte ^= other;
        }
    }
    macro_rules! with {
        ($cipher:ty) => {{
            let bad = |_| damaged("a key");
            let cipher = <$cipher>::new_from_slice(first).map_err(bad)?;
            let tweaks = <$cipher>::new_from_slice(second).map_err(bad)?;
            match encrypts {
                true => all(&tweaks, data, |block| cipher.encrypt_block(block)),
                false => all(&tweaks, data, |block| cipher.decrypt_block(block)),
            }
        }};
    }
    match key.len() {
        32 => with!(Aes128),
        64 => with!(Aes256),
        _ => return Err(damaged("a key")),
    }
    Ok(())
}

/// Changes all bytes so that each depends on many others.
fn diffuse(block: &mut [u8], hash: &str) -> Result<()> {
    fn all<H: Digest>(block: &mut [u8]) {
        for (number, part) in block.chunks_mut(<H as Digest>::output_size()).enumerate() {
            let sum = H::new()
                .chain_update((number as u32).to_be_bytes())
                .chain_update(&*part)
                .finalize();
            part.copy_from_slice(&sum[..part.len()]);
        }
    }
    match hash {
        "sha1" => all::<sha1::Sha1>(block),
        "sha256" => all::<Sha256>(block),
        "sha512" => all::<Sha512>(block),
        _ => return Err(Error::Unsupported(format!("the hash {hash}"))),
    }
    Ok(())
}

/// Spreads a key over many blocks, so that it is gone when any one of them is overwritten. Disks can
/// keep old sectors that programs cannot reach.
pub fn split(key: &[u8], material: &mut [u8]) -> Result<()> {
    let mut mixed = Secret::zeroed(key.len());
    let count = material.len() / key.len();
    for (index, stripe) in material.chunks_exact_mut(key.len()).enumerate() {
        if index == count - 1 {
            for (byte, (key, mixed)) in stripe.iter_mut().zip(key.iter().zip(&*mixed)) {
                *byte = key ^ mixed;
            }
            break;
        }
        stripe.copy_from_slice(&Secret::random(key.len())?);
        for (mixed, byte) in mixed.iter_mut().zip(&*stripe) {
            *mixed ^= byte;
        }
        diffuse(&mut mixed, "sha256")?;
    }
    Ok(())
}

pub fn merge(material: &[u8], len: usize, hash: &str) -> Result<Secret> {
    let mut key = Secret::zeroed(len);
    let count = material.len() / len;
    for (index, stripe) in material.chunks_exact(len).enumerate() {
        for (byte, other) in key.iter_mut().zip(stripe) {
            *byte ^= other;
        }
        if index + 1 < count {
            diffuse(&mut key, hash)?;
        }
    }
    Ok(key)
}
