//! Checks `asm!`, `global_asm!`, and an object of `as`.

use std::arch::{asm, global_asm, naked_asm};
use std::ffi::{CStr, c_char};

unsafe extern "C" {
    fn sum_of(numbers: *const u64, count: usize) -> u64;
    static greeting: *const c_char;
    fn twice(number: u64) -> u64;
    fn shifted(number: u64) -> u64;
}

static TABLE: [u32; 3] = [10, 20, 30];

global_asm!(
    ".globl twice",
    "twice:",
    "lea rax, [rdi + rdi]",
    "ret",
    ".macro shift by",
    "shl rax, \\by",
    ".endm",
    ".globl shifted",
    "shifted:",
    "mov rax, rdi",
    "shift {by}",
    "ret",
    by = const 3,
);

#[unsafe(naked)]
extern "C" fn second(_first: u64, _second: u64) -> u64 {
    naked_asm!("mov rax, rsi", "ret")
}

extern "C" fn seven() -> u64 {
    7
}

fn main() {
    let numbers = [1, 2, 3, 40];
    assert_eq!(unsafe { sum_of(numbers.as_ptr(), numbers.len()) }, 46);
    assert_eq!(unsafe { sum_of(numbers.as_ptr(), 0) }, 0);
    assert_eq!(unsafe { CStr::from_ptr(greeting) }, c"from as");
    assert_eq!(unsafe { twice(21) }, 42);
    assert_eq!(unsafe { shifted(5) }, 40);
    assert_eq!(second(1, 2), 2);

    let mut number = 5_u64;
    unsafe { asm!("add {}, {}", inout(reg) number, in(reg) 6_u64, options(nomem, nostack)) };
    assert_eq!(number, 11);
    unsafe { asm!("shlq $2, {0}", inout(reg) number, options(att_syntax, nomem, nostack)) };
    assert_eq!(number, 44);

    let (low, high): (u64, u64);
    unsafe { asm!("mul {}", in(reg) 1_u64 << 63, inout("rax") 6_u64 => low, out("rdx") high) };
    assert_eq!((low, high), (0, 3));

    let mut left = 0_u32;
    unsafe {
        asm!("2:", "add {sum:e}, {count:e}", "dec {count:e}", "jnz 2b",
            sum = inout(reg) left, count = inout(reg) 10 => _);
    }
    assert_eq!(left, 55);

    let vendor: u32;
    unsafe { asm!("push rbx", "cpuid", "mov {0:e}, ebx", "pop rbx", out(reg) vendor,
        inout("eax") 0 => _, out("ecx") _, out("edx") _) };
    assert_ne!(vendor, 0);

    let half: f64;
    unsafe { asm!("divsd {0}, {1}", inout(xmm_reg) 1.0_f64 => half, in(xmm_reg) 2.0_f64) };
    assert_eq!(half, 0.5);

    let result: u64;
    unsafe { asm!("call {}", sym seven, out("rax") result, clobber_abi("C")) };
    assert_eq!(result, 7);
    let entry: u32;
    unsafe { asm!("mov {0:e}, dword ptr [rip + {1} + 4]", out(reg) entry, sym TABLE) };
    assert_eq!(entry, 20);
    println!("asm_check: fine");
}
