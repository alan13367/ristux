//! The only way in which the kernel reads and writes the memory of programs.
//!
//! Another thread can unmap or protect that memory at any time, so data is copied,
//! and an access that faults ends the copy instead of the kernel. CPUs that can do so
//! also stop every other access (SMAP), and running code of programs (SMEP).
//!
//! Copying can wait for other threads. Do not hold a lock while doing it.

use alloc::vec::Vec;
use core::{
    arch::{asm, global_asm, x86_64::__cpuid_count},
    sync::atomic::{AtomicBool, Ordering},
};

use super::address_space::{self, UserAccess};
use crate::{arch::x86_64::speculation, process::Unusable, sched};

/// The kernel itself cannot write to pages that are only for reading, so it notices when a program
/// shares one with others until somebody writes to it.
const CR0_WP: u64 = 1 << 16;
const CR4_UMIP: u64 = 1 << 11;
const CR4_SMEP: u64 = 1 << 20;
const CR4_SMAP: u64 = 1 << 21;

static HAS_SMAP: AtomicBool = AtomicBool::new(false);

// Every access between the first and the last label can fault, and then the function returns -1.
global_asm!(
    r#"
.text
.global uaccess_copy
.global uaccess_copy_text
.global uaccess_exchange
.global uaccess_fault
.balign 32
# (target, source, length) -> 0
uaccess_copy:
    cmp rdx, 256
    ja 30f
    cmp edx, 16
    jb 20f
    mov r8, [rsi + rdx - 16]
    mov r9, [rsi + rdx - 8]
    lea r10, [rdi + rdx - 16]
10: mov rcx, [rsi]
    mov r11, [rsi + 8]
    mov [rdi], rcx
    mov [rdi + 8], r11
    add rsi, 16
    add rdi, 16
    sub edx, 16
    cmp edx, 16
    jae 10b
    mov [r10], r8
    mov [r10 + 8], r9
    xor eax, eax
    ret
20: cmp edx, 8
    jb 21f
    mov rcx, [rsi]
    mov [rdi], rcx
    add rsi, 8
    add rdi, 8
    sub edx, 8
21: test edx, edx
    jz 23f
22: mov cl, [rsi]
    mov [rdi], cl
    inc rsi
    inc rdi
    dec edx
    jnz 22b
23: xor eax, eax
    ret
30: mov rcx, rdx
    rep movsb
    xor eax, eax
    ret

# (target, source, length) -> how many bytes are ahead of the first 0, or the length. Reads no page
# behind that. The length and the size of the target are multiples of 8.
.balign 32
uaccess_copy_text:
    xor eax, eax
    movabs r10, 0x0101010101010101
    movabs r11, 0x8080808080808080
40: test esi, 7                      // Eight bytes in their own place are never in two pages.
    jnz 45f
    lea rcx, [rax + 8]
    cmp rcx, rdx
    ja 45f
    mov rcx, [rsi]
    mov [rdi + rax], rcx
    mov r8, rcx
    not r8
    sub rcx, r10
    and rcx, r8
    and rcx, r11
    jnz 50f
    add rsi, 8
    add rax, 8
    jmp 40b
45: cmp rax, rdx
    je 51f
    mov cl, [rsi]
    mov [rdi + rax], cl
    test cl, cl
    jz 51f
    inc rsi
    inc rax
    jmp 40b
50: bsf rcx, rcx
    shr ecx, 3
    add rax, rcx
51: ret

# (address, old, new) -> what was there. The new number is only written if that was the old one.
.balign 32
uaccess_exchange:
    mov eax, esi
    lock cmpxchg [rdi], edx
    mov eax, eax
    ret
uaccess_fault:
    mov rax, -1
    ret
"#
);

unsafe extern "C" {
    fn uaccess_copy(target: *mut u8, source: *const u8, len: usize) -> usize;
    fn uaccess_copy_text(target: *mut u8, source: *const u8, len: usize) -> usize;
    fn uaccess_exchange(place: *mut u32, old: u32, new: u32) -> usize;
    fn uaccess_fault();
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserError {
    /// The program may not use this memory in this way.
    Fault,
    OutOfMemory,
}

impl From<UserError> for i64 {
    /// The error number for the program.
    fn from(err: UserError) -> Self {
        match err {
            UserError::Fault => -14,
            UserError::OutOfMemory => -12,
        }
    }
}

pub type UserResult<T> = Result<T, UserError>;

/// Turns the protection on for this CPU. Every CPU has to do so.
pub fn init_cpu() {
    if core::arch::x86_64::__cpuid(0).eax < 7 {
        return;
    }
    let leaf = __cpuid_count(7, 0);
    let features = leaf.ebx;
    let mut protection = 0;
    if leaf.ecx & (1 << 2) != 0 {
        protection |= CR4_UMIP;
    }
    if features & (1 << 7) != 0 {
        protection |= CR4_SMEP;
    }
    if features & (1 << 20) != 0 {
        protection |= CR4_SMAP;
        HAS_SMAP.store(true, Ordering::Relaxed);
    }
    // SAFETY: the kernel never runs code of programs, and reads and writes their
    // memory only in `copy`.
    unsafe {
        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        cr4 |= protection;
        asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));
        let mut cr0: u64;
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        cr0 |= CR0_WP;
        asm!("mov cr0, {}", in(reg) cr0, options(nostack, preserves_flags));
    }
}

/// Ends the permission to use memory of programs. Interrupts and exceptions keep it
/// from the code that they interrupt, which can also be a program.
pub fn forbid() {
    if HAS_SMAP.load(Ordering::Relaxed) {
        // SAFETY: the CPU has this instruction.
        unsafe { asm!("clac", options(nomem, nostack)) };
    }
}

fn permit() {
    if HAS_SMAP.load(Ordering::Relaxed) {
        // SAFETY: the CPU has this instruction.
        unsafe { asm!("stac", options(nomem, nostack)) };
    }
}

/// Whether an instruction of the kernel was copying to or from a program.
pub fn is_copy(rip: u64) -> bool {
    (uaccess_copy as *const () as u64..after_fault()).contains(&rip)
}

/// Where the kernel goes on when copying faulted.
pub fn after_fault() -> u64 {
    uaccess_fault as *const () as u64
}

/// Lets a function use the memory of the program, and says whether it could.
fn with_permission(copy: impl FnOnce() -> usize) -> UserResult<usize> {
    speculation::barrier();
    permit();
    let result = copy();
    forbid();
    match result {
        usize::MAX => Err(UserError::Fault),
        result => Ok(result),
    }
}

/// The memory at one of the two pointers belongs to the program, and was checked to
/// be in its part of the address space.
unsafe fn copy(target: *mut u8, source: *const u8, len: usize) -> UserResult<()> {
    // SAFETY: the caller passes one pointer to kernel memory of this size. Faults at
    // the other one end the copy.
    with_permission(|| unsafe { uaccess_copy(target, source, len) }).map(drop)
}

/// Whether the current thread has memory of a program, and this is an address for that.
pub fn check_range(addr: usize, len: usize) -> UserResult<()> {
    let has_memory = || sched::current().is_some_and(|thread| thread.has_memory());
    if len == 0 || address_space::is_user_range(addr, len) && has_memory() {
        Ok(())
    } else {
        Err(UserError::Fault)
    }
}

pub fn check(addr: usize, len: usize, access: UserAccess) -> UserResult<()> {
    if len == 0 {
        return Ok(());
    }
    check_range(addr, len)?;
    let memory = sched::current()
        .and_then(|thread| thread.memory())
        .ok_or(UserError::Fault)?;
    memory.prepare(addr, len, access).map_err(|err| match err {
        Unusable::OutOfMemory => UserError::OutOfMemory,
        Unusable::Forbidden | Unusable::NoContents => UserError::Fault,
    })
}

/// Whether the program can read this memory now.
pub fn check_read(addr: usize, len: usize) -> UserResult<()> {
    check(addr, len, UserAccess::Read)
}

/// Whether the program can write this memory now.
pub fn check_write(addr: usize, len: usize) -> UserResult<()> {
    check(addr, len, UserAccess::Write)
}

/// Whether the program can run code at this address now.
pub fn check_execute(addr: usize) -> UserResult<()> {
    check(addr, 1, UserAccess::Execute)
}

pub fn read_bytes(addr: usize, output: &mut [u8]) -> UserResult<()> {
    check_range(addr, output.len())?;
    // SAFETY: The address belongs to the part of programs.
    let result = unsafe { copy(output.as_mut_ptr(), addr as *const u8, output.len()) };
    // This knows whether there was no memory.
    result.or_else(|_| check_read(addr, output.len()).and(Err(UserError::Fault)))
}

/// Reads up to the first byte that is 0, and says how many are ahead of it. If there is none, it reads
/// as many as there is room for, which is a multiple of 8.
pub fn read_text(addr: usize, output: &mut [u8]) -> UserResult<usize> {
    let len = output.len() & !7;
    check_range(addr, 1)?;
    // SAFETY: The address belongs to the part of programs. Nothing is ever in the page behind that part, so
    // going on until there faults. The output has room for so much.
    with_permission(|| unsafe { uaccess_copy_text(output.as_mut_ptr(), addr as *const u8, len) })
}

pub fn read_array<const N: usize>(addr: usize) -> UserResult<[u8; N]> {
    let mut bytes = [0; N];
    read_bytes(addr, &mut bytes)?;
    Ok(bytes)
}

/// Writes a number if another one is still there, at once for all other threads, and returns what was
/// there.
pub fn exchange(addr: usize, old: u32, new: u32) -> UserResult<u32> {
    check_range(addr, 4)?;
    // SAFETY: The address belongs to the part of programs. A fault ends the function.
    let result = with_permission(|| unsafe { uaccess_exchange(addr as *mut u32, old, new) });
    match result {
        Ok(found) => Ok(found as u32),
        // This knows whether there was no memory.
        Err(err) => check_write(addr, 4).and(Err(err)),
    }
}

pub fn read_vec(addr: usize, len: usize) -> UserResult<Vec<u8>> {
    check_read(addr, len)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| UserError::OutOfMemory)?;
    // SAFETY: There is room for so much. `check_read` has made sure that the address belongs to the program. All of it
    // was written if there is no error, and otherwise the length stays 0.
    unsafe {
        copy(bytes.as_mut_ptr(), addr as *const u8, len)?;
        bytes.set_len(len);
    }
    Ok(bytes)
}

pub fn write_bytes(addr: usize, bytes: &[u8]) -> UserResult<()> {
    check_range(addr, bytes.len())?;
    // SAFETY: The address belongs to the part of programs.
    let result = unsafe { copy(addr as *mut u8, bytes.as_ptr(), bytes.len()) };
    result.or_else(|_| check_write(addr, bytes.len()).and(Err(UserError::Fault)))
}

/// Memory of the kernel to collect data for a program.
pub fn zeroed(len: usize) -> UserResult<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| UserError::OutOfMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}
