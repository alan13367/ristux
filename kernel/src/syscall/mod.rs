pub mod linux;

use crate::{
    process::{self, SavedSyscallFrame},
    sched,
};

#[repr(C)]
pub struct SyscallInterruptFrame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

pub fn init() {
    crate::arch::x86_64::idt::install_linux_syscall();
    linux::self_test();
    crate::println!("Syscall ABI initialized for the syscall instruction.");
}

fn yield_while_blocked(frame: &mut SyscallInterruptFrame) -> bool {
    let original = process::current_pid();
    let mut saved = saved_from_frame(frame);
    let resumed = sched::yield_from_syscall(&mut saved);
    apply_saved_frame(frame, &saved);
    resumed == original
}

/// Public alias of [`yield_while_blocked`] used by the Linux ABI dispatcher.
pub fn yield_blocked(frame: &mut SyscallInterruptFrame) -> bool {
    yield_while_blocked(frame)
}

pub fn yield_current_process(frame: &mut SyscallInterruptFrame) -> bool {
    let original = process::current_pid();
    let mut saved = saved_from_frame(frame);
    let resumed = sched::yield_current_from_syscall(&mut saved);
    apply_saved_frame(frame, &saved);
    resumed == original
}

/// Yield until a runnable process is dispatched. Used after `exit` empties the
/// current process from the run queue so the kernel can fall back to another
/// task instead of immediately iretq'ing into a torn-down address space.
pub fn yield_until_runnable(frame: &mut SyscallInterruptFrame) -> bool {
    yield_while_blocked(frame)
}

fn saved_from_frame(frame: &SyscallInterruptFrame) -> SavedSyscallFrame {
    SavedSyscallFrame {
        rax: frame.rax,
        rbx: frame.rbx,
        rcx: frame.rcx,
        rdx: frame.rdx,
        rsi: frame.rsi,
        rdi: frame.rdi,
        rbp: frame.rbp,
        r8: frame.r8,
        r9: frame.r9,
        r10: frame.r10,
        r11: frame.r11,
        r12: frame.r12,
        r13: frame.r13,
        r14: frame.r14,
        r15: frame.r15,
        rip: frame.rip,
        cs: frame.cs,
        rflags: frame.rflags,
        rsp: frame.rsp,
        ss: frame.ss,
    }
}

fn apply_saved_frame(frame: &mut SyscallInterruptFrame, saved: &SavedSyscallFrame) {
    frame.rax = saved.rax;
    frame.rbx = saved.rbx;
    frame.rcx = saved.rcx;
    frame.rdx = saved.rdx;
    frame.rsi = saved.rsi;
    frame.rdi = saved.rdi;
    frame.rbp = saved.rbp;
    frame.r8 = saved.r8;
    frame.r9 = saved.r9;
    frame.r10 = saved.r10;
    frame.r11 = saved.r11;
    frame.r12 = saved.r12;
    frame.r13 = saved.r13;
    frame.r14 = saved.r14;
    frame.r15 = saved.r15;
    frame.rip = saved.rip;
    frame.cs = saved.cs;
    frame.rflags = saved.rflags;
    frame.rsp = saved.rsp;
    frame.ss = saved.ss;
}
