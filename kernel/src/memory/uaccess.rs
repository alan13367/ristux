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

global_asm!(
    r#"
.text
.global uaccess_copy
.global uaccess_copy_access
.global uaccess_copy_fault
uaccess_copy:
    mov rcx, rdx
uaccess_copy_access:
    rep movsb
uaccess_copy_fault:
    mov rax, rcx
    ret
"#
);

unsafe extern "C" {
    /// Returns how many bytes were not copied.
    fn uaccess_copy(target: *mut u8, source: *const u8, len: usize) -> usize;
    fn uaccess_copy_access();
    fn uaccess_copy_fault();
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

type UserResult<T> = Result<T, UserError>;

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
    rip == uaccess_copy_access as *const () as u64
}

/// Where the kernel goes on when copying faulted.
pub fn after_fault() -> u64 {
    uaccess_copy_fault as *const () as u64
}

/// The memory at one of the two pointers belongs to the program, and was checked to
/// be in its part of the address space.
unsafe fn copy(target: *mut u8, source: *const u8, len: usize) -> UserResult<()> {
    speculation::barrier();
    permit();
    // SAFETY: the caller passes one pointer to kernel memory of this size. Faults at
    // the other one end the copy.
    let left = unsafe { uaccess_copy(target, source, len) };
    forbid();
    if left == 0 {
        Ok(())
    } else {
        Err(UserError::Fault)
    }
}

/// Whether the current thread has memory of a program, and this is an address for that.
fn check_range(addr: usize, len: usize) -> UserResult<()> {
    let has_memory = || sched::current().is_some_and(|thread| thread.has_memory());
    if len == 0 || address_space::is_user_range(addr, len) && has_memory() {
        Ok(())
    } else {
        Err(UserError::Fault)
    }
}

fn check(addr: usize, len: usize, access: UserAccess) -> UserResult<()> {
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

pub fn read_array<const N: usize>(addr: usize) -> UserResult<[u8; N]> {
    let mut bytes = [0; N];
    read_bytes(addr, &mut bytes)?;
    Ok(bytes)
}

pub fn read_vec(addr: usize, len: usize) -> UserResult<Vec<u8>> {
    check_read(addr, len)?;
    let mut bytes = zeroed(len)?;
    read_bytes(addr, &mut bytes)?;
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
