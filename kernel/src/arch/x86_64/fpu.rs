use core::{arch::asm, ptr};

const CR0_MP: u64 = 1 << 1;
const CR0_EM: u64 = 1 << 2;
const CR0_TS: u64 = 1 << 3;
const CR0_NE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
const MXCSR_DEFAULT: u32 = 0x1f80;
const MXCSR_MASK_DEFAULT: u32 = 0xffff;
const X87_CONTROL_WORD_DEFAULT: u16 = 0x037f;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct FpuState {
    bytes: [u8; 512],
}

impl FpuState {
    pub const SIZE: usize = 512;

    /// The registers of the program that runs, which the kernel itself never uses.
    pub fn of_program() -> Self {
        let mut state = Self::synthetic_initial();
        save(&mut state);
        state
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
        Some(state)
    }

    pub fn load(&self) {
        restore(self);
    }

    const fn synthetic_initial() -> Self {
        let mut bytes = [0u8; 512];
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

pub fn init_cpu() {
    unsafe {
        let mut cr0: u64;
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        cr0 &= !(CR0_EM | CR0_TS);
        cr0 |= CR0_MP | CR0_NE;
        asm!("mov cr0, {}", in(reg) cr0, options(nostack, preserves_flags));

        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        cr4 |= CR4_OSFXSR | CR4_OSXMMEXCPT;
        asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));

        asm!("fninit", options(nostack));
        asm!("ldmxcsr [{}]", in(reg) &MXCSR_DEFAULT, options(nostack, preserves_flags));
        asm!(
            "fxsave64 [{}]",
            in(reg) ptr::addr_of_mut!(INITIAL_STATE) as *mut u8,
            options(nostack, preserves_flags)
        );
    }
}

pub fn initial_state() -> FpuState {
    unsafe { ptr::read_volatile(ptr::addr_of!(INITIAL_STATE)) }
}

#[inline]
pub fn save(state: &mut FpuState) {
    unsafe {
        asm!("fxsave64 [{}]", in(reg) state.bytes.as_mut_ptr(), options(nostack, preserves_flags));
    }
}

#[inline]
pub fn restore(state: &FpuState) {
    unsafe {
        asm!("fxrstor64 [{}]", in(reg) state.bytes.as_ptr(), options(nostack, preserves_flags));
    }
}
