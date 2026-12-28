//! The registers for floating point numbers and vectors, which each thread has its own of.
//!
//! With `xsave`, that includes the 256 bits wide registers of AVX. Programs notice from the
//! processor what they can use: it tells them whether the kernel has turned `xsave` on, and for
//! which registers. The even wider ones of AVX-512 are not turned on.

use core::{
    arch::{asm, x86_64::__cpuid, x86_64::__cpuid_count},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

const CR0_MP: u64 = 1 << 1;
const CR0_EM: u64 = 1 << 2;
const CR0_TS: u64 = 1 << 3;
const CR0_NE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
const CR4_OSXSAVE: u64 = 1 << 18;
const MXCSR_DEFAULT: u32 = 0x1f80;
const MXCSR_MASK_DEFAULT: u32 = 0xffff;
const X87_CONTROL_WORD_DEFAULT: u16 = 0x037f;

const CPUID_XSAVE: u32 = 1 << 26;
const CPUID_AVX: u32 = 1 << 28;
/// The parts that are saved: x87, SSE, and AVX.
const PARTS: u32 = 0b111;
/// What `fxsave` writes, and where `xsave` says which parts are there.
const OLD_SIZE: usize = 512;
const HEADER_SIZE: usize = 64;
/// The upper halves of the 16 registers.
const AVX_SIZE: usize = 256;

/// Whether `xsave` is used. The first CPU decides that for all of them.
static HAS_XSAVE: AtomicBool = AtomicBool::new(false);

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct FpuState {
    bytes: [u8; Self::SIZE],
}

impl FpuState {
    pub const SIZE: usize = OLD_SIZE + HEADER_SIZE + AVX_SIZE;

    /// The registers of the program that runs, which the kernel itself never uses.
    pub fn of_program() -> Self {
        let mut state = Self::synthetic_initial();
        save(&mut state);
        state
    }

    /// The parts that `xsave` saves, as bits, or 0 without it.
    pub fn parts() -> u64 {
        match HAS_XSAVE.load(Ordering::Relaxed) {
            true => PARTS.into(),
            false => 0,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Takes a state from the memory of a program, which could contain anything.
    pub fn from_program(bytes: &[u8]) -> Option<Self> {
        const MXCSR: usize = 24;
        const MXCSR_MASK: usize = 28;
        let mut state = Self {
            bytes: bytes.try_into().ok()?,
        };
        let initial = initial_state();
        let supported = match read_u32(&initial.bytes, MXCSR_MASK) {
            0 => 0xffbf,
            mask => mask,
        };
        // Loading unsupported bits is an error of the kernel.
        let mxcsr = read_u32(&state.bytes, MXCSR) & supported;
        state.bytes[MXCSR..MXCSR + 4].copy_from_slice(&mxcsr.to_le_bytes());
        // So are parts that do not exist, and anything else in the header.
        let parts = read_u32(&state.bytes, OLD_SIZE) & PARTS;
        let header = &mut state.bytes[OLD_SIZE..OLD_SIZE + HEADER_SIZE];
        header.fill(0);
        header[..4].copy_from_slice(&parts.to_le_bytes());
        Some(state)
    }

    pub fn load(&self) {
        restore(self);
    }

    /// With an empty header, all parts are as after a reset.
    const fn synthetic_initial() -> Self {
        let mut bytes = [0u8; Self::SIZE];
        bytes[0] = (X87_CONTROL_WORD_DEFAULT & 0xff) as u8;
        bytes[1] = (X87_CONTROL_WORD_DEFAULT >> 8) as u8;
        bytes[24] = (MXCSR_DEFAULT & 0xff) as u8;
        bytes[25] = ((MXCSR_DEFAULT >> 8) & 0xff) as u8;
        bytes[28] = (MXCSR_MASK_DEFAULT & 0xff) as u8;
        bytes[29] = ((MXCSR_MASK_DEFAULT >> 8) & 0xff) as u8;
        Self { bytes }
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    let [a, b, c, d] = [0, 1, 2, 3].map(|index| bytes[offset + index]);
    u32::from_le_bytes([a, b, c, d])
}

static mut INITIAL_STATE: FpuState = FpuState::synthetic_initial();

/// Whether the processor has `xsave` and AVX, with the usual layout.
fn is_xsave_usable() -> bool {
    const AVX_PART: u32 = 2;
    const XSAVE_LEAF: u32 = 0xd;
    let features = __cpuid(1).ecx;
    if __cpuid(0).eax < XSAVE_LEAF || features & CPUID_XSAVE == 0 || features & CPUID_AVX == 0 {
        return false;
    }
    let layout = __cpuid_count(XSAVE_LEAF, AVX_PART);
    let place = (layout.ebx as usize, layout.eax as usize);
    place == (OLD_SIZE + HEADER_SIZE, AVX_SIZE)
}

pub fn init_cpu(is_first: bool) {
    let has_xsave = is_xsave_usable();
    if is_first {
        HAS_XSAVE.store(has_xsave, Ordering::Relaxed);
    }
    let uses_xsave = HAS_XSAVE.load(Ordering::Relaxed);
    assert!(
        has_xsave || !uses_xsave,
        "a CPU cannot do what the first one can"
    );
    // SAFETY: this only turns on what the CPU has, and no program runs on it yet.
    unsafe {
        let mut cr0: u64;
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        cr0 &= !(CR0_EM | CR0_TS);
        cr0 |= CR0_MP | CR0_NE;
        asm!("mov cr0, {}", in(reg) cr0, options(nostack, preserves_flags));

        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        cr4 |= CR4_OSFXSR | CR4_OSXMMEXCPT;
        if uses_xsave {
            cr4 |= CR4_OSXSAVE;
        }
        asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));
        if uses_xsave {
            asm!("xsetbv", in("ecx") 0, in("eax") PARTS, in("edx") 0, options(nostack, preserves_flags));
        }

        asm!("fninit", options(nostack));
        asm!("ldmxcsr [{}]", in(reg) &MXCSR_DEFAULT, options(nostack, preserves_flags));
        if is_first {
            // This tells also which bits of MXCSR exist. The header stays empty.
            asm!(
                "fxsave64 [{}]",
                in(reg) ptr::addr_of_mut!(INITIAL_STATE) as *mut u8,
                options(nostack, preserves_flags)
            );
        }
    }
}

pub fn initial_state() -> FpuState {
    // SAFETY: it is written only once, before other CPUs start.
    unsafe { ptr::read_volatile(ptr::addr_of!(INITIAL_STATE)) }
}

#[inline]
pub fn save(state: &mut FpuState) {
    let place = state.bytes.as_mut_ptr();
    // SAFETY: there is room for all parts, and the place is a multiple of 64.
    unsafe {
        if HAS_XSAVE.load(Ordering::Relaxed) {
            asm!("xsave64 [{}]", in(reg) place, in("eax") PARTS, in("edx") 0, options(nostack, preserves_flags));
        } else {
            asm!("fxsave64 [{}]", in(reg) place, options(nostack, preserves_flags));
        }
    }
}

#[inline]
pub fn restore(state: &FpuState) {
    let place = state.bytes.as_ptr();
    // SAFETY: the state comes from `save`, or `from_program` has checked it.
    unsafe {
        if HAS_XSAVE.load(Ordering::Relaxed) {
            asm!("xrstor64 [{}]", in(reg) place, in("eax") PARTS, in("edx") 0, options(nostack, preserves_flags));
        } else {
            asm!("fxrstor64 [{}]", in(reg) place, options(nostack, preserves_flags));
        }
    }
}
