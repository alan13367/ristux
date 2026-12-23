//! Password hashes in the format of `/etc/shadow` on Linux: SHA-512 crypt, as
//! `$6$rounds=N$salt$hash`. A hash made by Linux works here, and the other way
//! round. The method is described in https://www.akkadia.org/drepper/SHA-crypt.txt

use alloc::{format, vec::Vec};
use core::str;

/// Each guess costs this many hashes. The number is stored with every password,
/// so it can grow later.
const ROUNDS: u32 = 200_000;
/// What a hash without a number means.
const DEFAULT_ROUNDS: u32 = 5000;
const MIN_ROUNDS: u32 = 1000;
const MAX_ROUNDS: u32 = 10_000_000;
const SALT_LEN: usize = 16;
const LETTERS: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

const START: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];
#[rustfmt::skip]
const K: [u64; 80] = [
    0x428a_2f98_d728_ae22, 0x7137_4491_23ef_65cd, 0xb5c0_fbcf_ec4d_3b2f, 0xe9b5_dba5_8189_dbbc,
    0x3956_c25b_f348_b538, 0x59f1_11f1_b605_d019, 0x923f_82a4_af19_4f9b, 0xab1c_5ed5_da6d_8118,
    0xd807_aa98_a303_0242, 0x1283_5b01_4570_6fbe, 0x2431_85be_4ee4_b28c, 0x550c_7dc3_d5ff_b4e2,
    0x72be_5d74_f27b_896f, 0x80de_b1fe_3b16_96b1, 0x9bdc_06a7_25c7_1235, 0xc19b_f174_cf69_2694,
    0xe49b_69c1_9ef1_4ad2, 0xefbe_4786_384f_25e3, 0x0fc1_9dc6_8b8c_d5b5, 0x240c_a1cc_77ac_9c65,
    0x2de9_2c6f_592b_0275, 0x4a74_84aa_6ea6_e483, 0x5cb0_a9dc_bd41_fbd4, 0x76f9_88da_8311_53b5,
    0x983e_5152_ee66_dfab, 0xa831_c66d_2db4_3210, 0xb003_27c8_98fb_213f, 0xbf59_7fc7_beef_0ee4,
    0xc6e0_0bf3_3da8_8fc2, 0xd5a7_9147_930a_a725, 0x06ca_6351_e003_826f, 0x1429_2967_0a0e_6e70,
    0x27b7_0a85_46d2_2ffc, 0x2e1b_2138_5c26_c926, 0x4d2c_6dfc_5ac4_2aed, 0x5338_0d13_9d95_b3df,
    0x650a_7354_8baf_63de, 0x766a_0abb_3c77_b2a8, 0x81c2_c92e_47ed_aee6, 0x9272_2c85_1482_353b,
    0xa2bf_e8a1_4cf1_0364, 0xa81a_664b_bc42_3001, 0xc24b_8b70_d0f8_9791, 0xc76c_51a3_0654_be30,
    0xd192_e819_d6ef_5218, 0xd699_0624_5565_a910, 0xf40e_3585_5771_202a, 0x106a_a070_32bb_d1b8,
    0x19a4_c116_b8d2_d0c8, 0x1e37_6c08_5141_ab53, 0x2748_774c_df8e_eb99, 0x34b0_bcb5_e19b_48a8,
    0x391c_0cb3_c5c9_5a63, 0x4ed8_aa4a_e341_8acb, 0x5b9c_ca4f_7763_e373, 0x682e_6ff3_d6b2_b8a3,
    0x748f_82ee_5def_b2fc, 0x78a5_636f_4317_2f60, 0x84c8_7814_a1f0_ab72, 0x8cc7_0208_1a64_39ec,
    0x90be_fffa_2363_1e28, 0xa450_6ceb_de82_bde9, 0xbef9_a3f7_b2c6_7915, 0xc671_78f2_e372_532b,
    0xca27_3ece_ea26_619c, 0xd186_b8c7_21c0_c207, 0xeada_7dd6_cde0_eb1e, 0xf57d_4f7f_ee6e_d178,
    0x06f0_67aa_7217_6fba, 0x0a63_7dc5_a2c8_98a6, 0x113f_9804_bef9_0dae, 0x1b71_0b35_131c_471b,
    0x28db_77f5_2304_7d84, 0x32ca_ab7b_40c7_2493, 0x3c9e_be0a_15c9_bebc, 0x431d_67c4_9c10_0d4c,
    0x4cc5_d4be_cb3e_42b6, 0x597f_299c_fc65_7e2a, 0x5fcb_6fab_3ad6_faec, 0x6c44_198c_4a47_5817,
];

struct Sha512 {
    state: [u64; 8],
    block: [u8; 128],
    len: usize,
}

impl Sha512 {
    fn new() -> Self {
        Self {
            state: START,
            block: [0; 128],
            len: 0,
        }
    }

    fn add(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let used = self.len % 128;
            let count = data.len().min(128 - used);
            self.block[used..used + count].copy_from_slice(&data[..count]);
            self.len += count;
            data = &data[count..];
            if self.len % 128 == 0 {
                self.compress();
            }
        }
    }

    /// Adds the start of a hash, repeated to `len` bytes.
    fn add_repeated(&mut self, hash: &[u8; 64], len: usize) {
        for _ in 0..len / 64 {
            self.add(hash);
        }
        self.add(&hash[..len % 64]);
    }

    fn finish(mut self) -> [u8; 64] {
        let bits = self.len as u128 * 8;
        self.add(&[0x80]);
        while self.len % 128 != 112 {
            self.add(&[0]);
        }
        self.add(&bits.to_be_bytes());
        let mut out = [0u8; 64];
        for (bytes, word) in out.chunks_exact_mut(8).zip(self.state) {
            bytes.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self) {
        let mut w = [0u64; 80];
        for (word, bytes) in w.iter_mut().zip(self.block.chunks_exact(8)) {
            *word = bytes
                .iter()
                .fold(0, |word, byte| word << 8 | u64::from(*byte));
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (word, value) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *word = word.wrapping_add(value);
        }
    }
}

fn crypt(password: &[u8], salt: &[u8], rounds: u32) -> [u8; 64] {
    let mut other = Sha512::new();
    for part in [password, salt, password] {
        other.add(part);
    }
    let other = other.finish();

    let mut first = Sha512::new();
    first.add(password);
    first.add(salt);
    first.add_repeated(&other, password.len());
    let mut bits = password.len();
    while bits > 0 {
        first.add(if bits & 1 != 0 { &other } else { password });
        bits >>= 1;
    }
    let mut hash = first.finish();

    // The password and the salt, replaced by bytes of the same length.
    let mut passwords = Sha512::new();
    for _ in 0..password.len() {
        passwords.add(password);
    }
    let passwords = passwords.finish();
    let mut salts = Sha512::new();
    for _ in 0..16 + usize::from(hash[0]) {
        salts.add(salt);
    }
    let salts = salts.finish();

    for round in 0..rounds {
        let mut next = Sha512::new();
        if round % 2 != 0 {
            next.add_repeated(&passwords, password.len());
        } else {
            next.add(&hash);
        }
        if round % 3 != 0 {
            next.add_repeated(&salts, salt.len());
        }
        if round % 7 != 0 {
            next.add_repeated(&passwords, password.len());
        }
        if round % 2 != 0 {
            next.add(&hash);
        } else {
            next.add_repeated(&passwords, password.len());
        }
        hash = next.finish();
    }
    hash
}

/// The letters for a hash, in the unusual order that the method prescribes.
fn encode(hash: &[u8; 64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(86);
    let mut push = |mut value: u32, count: usize| {
        for _ in 0..count {
            out.push(LETTERS[value as usize % 64]);
            value >>= 6;
        }
    };
    let (mut a, mut b, mut c) = (0, 21, 42);
    for _ in 0..21 {
        push(
            u32::from(hash[a]) << 16 | u32::from(hash[b]) << 8 | u32::from(hash[c]),
            4,
        );
        (a, b, c) = (b + 1, c + 1, a + 1);
    }
    push(u32::from(hash[63]), 2);
    out
}

/// The text to store for a password.
pub fn hash(password: &[u8], random: &[u8; SALT_LEN]) -> Vec<u8> {
    let salt = random.map(|byte| LETTERS[usize::from(byte) % 64]);
    let mut out = format!("$6$rounds={ROUNDS}$").into_bytes();
    out.extend_from_slice(&salt);
    out.push(b'$');
    out.extend_from_slice(&encode(&crypt(password, &salt, ROUNDS)));
    out
}

pub fn verify(stored: &[u8], password: &[u8]) -> bool {
    check(stored, password).unwrap_or(false)
}

fn check(stored: &[u8], password: &[u8]) -> Option<bool> {
    let mut fields = stored.strip_prefix(b"$6$")?.split(|byte| *byte == b'$');
    let mut salt = fields.next()?;
    let mut rounds = DEFAULT_ROUNDS;
    if let Some(number) = salt.strip_prefix(b"rounds=") {
        rounds = str::from_utf8(number).ok()?.parse().ok()?;
        salt = fields.next()?;
    }
    let expected = fields.next()?;
    if fields.next().is_some() || !(MIN_ROUNDS..=MAX_ROUNDS).contains(&rounds) {
        return None;
    }
    let found = encode(&crypt(password, &salt[..salt.len().min(SALT_LEN)], rounds));
    // Compare everything, so that the time says nothing about the hash.
    let different = found
        .iter()
        .zip(expected)
        .fold(0, |bits, (a, b)| bits | (a ^ b));
    Some(found.len() == expected.len() && different == 0)
}
