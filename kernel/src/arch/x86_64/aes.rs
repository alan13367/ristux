//! AES with 256 bits in the mode XTS, for encrypted disks, with the instructions of the processor.
//! Without these, there are no encrypted disks: tables in memory would tell others about the keys.
//!
//! The kernel is compiled without vector registers. These functions borrow some of them from the
//! program that runs, and put them back.

use core::{arch::global_asm, arch::x86_64::__cpuid};

use super::instructions;

const ROUND_KEYS: usize = 15;
/// What the processor reads at once.
const BLOCK: usize = 16;
/// The assembly code handles four of these together.
const GROUP: usize = 4 * BLOCK;
pub const KEY_BYTES: usize = 64;

#[repr(C, align(16))]
struct RoundKeys([[u32; 4]; ROUND_KEYS]);

/// The two keys of XTS, ready for use.
pub struct Keys {
    encrypt: RoundKeys,
    decrypt: RoundKeys,
    tweak: RoundKeys,
}

impl Drop for Keys {
    fn drop(&mut self) {
        for keys in [&mut self.encrypt, &mut self.decrypt, &mut self.tweak] {
            // SAFETY: this is ordinary memory. The compiler may not leave this out.
            unsafe { (&raw mut keys.0).write_volatile([[0; 4]; ROUND_KEYS]) };
        }
    }
}

global_asm!(
    r#"
.section .rodata
.balign 16
xts_carry:
    .long 0x87, 0, 1, 0

.text
.macro save_vectors
    sub rsp, 184
    .irp number, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10
    movdqu [rsp + 16 * \number], xmm\number
    .endr
.endm

.macro restore_vectors
    .irp number, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10
    movdqu xmm\number, [rsp + 16 * \number]
    .endr
    add rsp, 184
.endm

// Multiplies the tweak by x, after keeping it for one block.
.macro next_tweak kept
    movdqa \kept, xmm8
    pshufd xmm10, xmm8, 0x13
    psrad xmm10, 31
    pand xmm10, xmm9
    paddq xmm8, xmm8
    pxor xmm8, xmm10
.endm

.macro four instruction, key
    \instruction xmm0, \key
    \instruction xmm1, \key
    \instruction xmm2, \key
    \instruction xmm3, \key
.endm

.macro mix
    pxor xmm0, xmm4
    pxor xmm1, xmm5
    pxor xmm2, xmm6
    pxor xmm3, xmm7
.endm

// rdi: round keys, rsi: the tweak, rdx: data, rcx: how many times four blocks
.macro all_blocks round, last
    save_vectors
    movdqu xmm8, [rsi]
    movdqa xmm9, [rip + xts_carry]
1:
    next_tweak xmm4
    next_tweak xmm5
    next_tweak xmm6
    next_tweak xmm7
    movdqu xmm0, [rdx]
    movdqu xmm1, [rdx + 16]
    movdqu xmm2, [rdx + 32]
    movdqu xmm3, [rdx + 48]
    mix
    four pxor, [rdi]
    .irp number, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13
    four \round, "[rdi + 16 * \number]"
    .endr
    four \last, "[rdi + 16 * 14]"
    mix
    movdqu [rdx], xmm0
    movdqu [rdx + 16], xmm1
    movdqu [rdx + 32], xmm2
    movdqu [rdx + 48], xmm3
    add rdx, 64
    dec rcx
    jnz 1b
    restore_vectors
    ret
.endm

.global aes_xts_encrypt
aes_xts_encrypt:
    all_blocks aesenc, aesenclast

.global aes_xts_decrypt
aes_xts_decrypt:
    all_blocks aesdec, aesdeclast

// rdi: round keys, rsi: one block
.global aes_encrypt_block
aes_encrypt_block:
    save_vectors
    movdqu xmm0, [rsi]
    pxor xmm0, [rdi]
    .irp number, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13
    aesenc xmm0, [rdi + 16 * \number]
    .endr
    aesenclast xmm0, [rdi + 16 * 14]
    movdqu [rsi], xmm0
    restore_vectors
    ret

// edi: four bytes, which are replaced as in the S-box
.global aes_substitute
aes_substitute:
    save_vectors
    movd xmm0, edi
    pshufd xmm0, xmm0, 0
    aeskeygenassist xmm0, xmm0, 0
    movd eax, xmm0
    restore_vectors
    ret

// rdi: a round key, which becomes one for decryption
.global aes_invert
aes_invert:
    save_vectors
    aesimc xmm0, [rdi]
    movdqa [rdi], xmm0
    restore_vectors
    ret
"#
);

unsafe extern "C" {
    fn aes_xts_encrypt(keys: *const RoundKeys, tweak: *const u8, data: *mut u8, groups: usize);
    fn aes_xts_decrypt(keys: *const RoundKeys, tweak: *const u8, data: *mut u8, groups: usize);
    fn aes_encrypt_block(keys: *const RoundKeys, block: *mut u8);
    fn aes_substitute(word: u32) -> u32;
    fn aes_invert(key: *mut [u32; 4]);
}

/// Whether the processor has the instructions.
pub fn is_usable() -> bool {
    __cpuid(1).ecx & 1 << 25 != 0
}

impl RoundKeys {
    fn new(key: &[u8; 32]) -> Self {
        let mut words = [0u32; 4 * ROUND_KEYS];
        let (parts, _) = key.as_chunks::<4>();
        for (word, bytes) in words.iter_mut().zip(parts) {
            *word = u32::from_le_bytes(*bytes);
        }
        // SAFETY: `Keys::new` has checked that the instructions exist, and turned interrupts off.
        let substitute = |word| unsafe { aes_substitute(word) };
        for index in 8..words.len() {
            let mut word = words[index - 1];
            if index % 8 == 0 {
                word = substitute(word).rotate_right(8) ^ 1 << (index / 8 - 1);
            } else if index % 8 == 4 {
                word = substitute(word);
            }
            words[index] = words[index - 8] ^ word;
        }
        let mut keys = [[0; 4]; ROUND_KEYS];
        let (parts, _) = words.as_chunks::<4>();
        keys.copy_from_slice(parts);
        Self(keys)
    }

    /// The same for the way back.
    fn inverted(&self) -> Self {
        let mut keys = self.0;
        keys.reverse();
        let mut keys = Self(keys);
        for key in &mut keys.0[1..ROUND_KEYS - 1] {
            // SAFETY: as in `new`, and the key is at a multiple of 16.
            unsafe { aes_invert(key) };
        }
        keys
    }
}

impl Keys {
    /// Nothing if the processor cannot do it.
    pub fn new(key: &[u8; KEY_BYTES]) -> Option<Self> {
        if !is_usable() {
            return None;
        }
        let (data, tweak) = key.split_at(KEY_BYTES / 2);
        let (data, tweak) = (data.try_into().ok()?, tweak.try_into().ok()?);
        Some(instructions::without_interrupts(|| {
            let encrypt = RoundKeys::new(data);
            Self {
                decrypt: encrypt.inverted(),
                encrypt,
                tweak: RoundKeys::new(tweak),
            }
        }))
    }

    /// Changes one unit of the disk, whose size is a multiple of 64.
    fn change(&self, number: u64, data: &mut [u8], encrypts: bool) {
        assert!(data.len().is_multiple_of(GROUP) && !data.is_empty());
        let mut tweak = [0; BLOCK];
        tweak[..8].copy_from_slice(&number.to_le_bytes());
        let (groups, data) = (data.len() / GROUP, data.as_mut_ptr());
        // Threads of the kernel do not keep vector registers.
        instructions::without_interrupts(|| {
            // SAFETY: `new` has checked that the instructions exist. The sizes are right.
            unsafe {
                aes_encrypt_block(&self.tweak, tweak.as_mut_ptr());
                match encrypts {
                    true => aes_xts_encrypt(&self.encrypt, tweak.as_ptr(), data, groups),
                    false => aes_xts_decrypt(&self.decrypt, tweak.as_ptr(), data, groups),
                }
            }
        });
    }

    pub fn encrypt(&self, number: u64, data: &mut [u8]) {
        self.change(number, data, true);
    }

    pub fn decrypt(&self, number: u64, data: &mut [u8]) {
        self.change(number, data, false);
    }
}

/// The tenth example of IEEE 1619, as far as it matters.
pub fn self_test() -> bool {
    let key = *b"\x27\x18\x28\x18\x28\x45\x90\x45\x23\x53\x60\x28\x74\x71\x35\x26\
                 \x62\x49\x77\x57\x24\x70\x93\x69\x99\x59\x57\x49\x66\x96\x76\x27\
                 \x31\x41\x59\x26\x53\x58\x97\x93\x23\x84\x62\x64\x33\x83\x27\x95\
                 \x02\x88\x41\x97\x16\x93\x99\x37\x51\x05\x82\x09\x74\x94\x45\x92";
    let Some(keys) = Keys::new(&key) else {
        return !is_usable();
    };
    let mut data: [u8; 512] = core::array::from_fn(|index| index as u8);
    let plain = data;
    keys.encrypt(0xff, &mut data);
    let is_right = data[..16]
        == *b"\x1c\x3b\x3a\x10\x2f\x77\x03\x86\xe4\x83\x6c\x99\xe3\x70\xcf\x9b"
        && data[496..] == *b"\xc4\xf3\x6f\xfd\xa9\xfc\xea\x70\xb9\xc6\xe6\x93\xe1\x48\xc1\x51";
    keys.decrypt(0xff, &mut data);
    is_right && data == plain
}
