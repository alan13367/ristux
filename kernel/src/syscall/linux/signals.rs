//! System calls for signals, and running the handlers of programs.

use super::*;
use crate::{
    arch::x86_64::{fpu::FpuState, gdt},
    process::{Action, Delivery, ExitReason, Pid},
    sched,
    signal::Signal,
};

const SIGNALS: usize = 32;
const MASK_SIZE: usize = size_of::<u64>();
/// Programs may use this much memory below the stack pointer.
const RED_ZONE: usize = 128;

/// When a system call that a signal interrupted starts again.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Restart {
    /// Unless a handler runs that was installed without `SA_RESTART`.
    IfAsked,
    /// Only if no handler runs, for example after a stop.
    WithoutHandler,
}

/// Registers as programs see them on the stack of a handler.
#[repr(C)]
#[derive(Clone, Copy)]
struct SavedRegisters {
    general: [u64; 15],
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

const REGISTERS_SIZE: usize = size_of::<SavedRegisters>();
/// Registers, signal mask, and FPU state.
const FRAME_SIZE: usize = REGISTERS_SIZE + MASK_SIZE + FpuState::SIZE;

impl SavedRegisters {
    fn new(frame: &TrapFrame) -> Self {
        Self {
            general: [
                frame.rax, frame.rbx, frame.rcx, frame.rdx, frame.rsi, frame.rdi, frame.rbp,
                frame.r8, frame.r9, frame.r10, frame.r11, frame.r12, frame.r13, frame.r14,
                frame.r15,
            ],
            rip: frame.rip,
            cs: frame.cs,
            rflags: frame.rflags,
            rsp: frame.rsp,
            ss: frame.ss,
        }
    }

    /// Values from a program cannot be trusted. Only harmless ones are used.
    fn restore(&self, frame: &mut TrapFrame) -> Result<(), i64> {
        /// Results of calculations, single steps, direction, and alignment checks.
        const PROGRAM_FLAGS: u64 = 0x4_0dd5;
        let is_code = usize::try_from(self.rip).is_ok_and(|rip| rip < USER_ADDRESS_TOP);
        let is_stack = usize::try_from(self.rsp).is_ok_and(|rsp| rsp < USER_ADDRESS_TOP);
        if self.cs != u64::from(gdt::user_code_selector())
            || self.ss != u64::from(gdt::user_data_selector())
            || !is_code
            || !is_stack
        {
            return Err(EINVAL);
        }
        let start = TrapFrame::for_program(self.rip, self.rsp);
        let [
            rax,
            rbx,
            rcx,
            rdx,
            rsi,
            rdi,
            rbp,
            r8,
            r9,
            r10,
            r11,
            r12,
            r13,
            r14,
            r15,
        ] = self.general;
        *frame = TrapFrame {
            rax,
            rbx,
            rcx,
            rdx,
            rsi,
            rdi,
            rbp,
            r8,
            r9,
            r10,
            r11,
            r12,
            r13,
            r14,
            r15,
            rflags: start.rflags | (self.rflags & PROGRAM_FLAGS),
            ..start
        };
        Ok(())
    }
}

/// Does what the signals of the current thread ask for. `restart` is set if they
/// interrupted a system call.
pub fn handle_signals(frame: &mut TrapFrame, mut restart: Option<Restart>) {
    const SYSCALL_LEN: u64 = 2;
    loop {
        match process::next_delivery() {
            Delivery::Nothing => {
                if restart.is_some() {
                    // The number of the call is still in its register.
                    frame.rip -= SYSCALL_LEN;
                }
                return;
            }
            Delivery::Handler(signal, action) => {
                let is_asked = action.flags & process::SIGNAL_FLAG_RESTART != 0;
                match restart.take() {
                    Some(Restart::IfAsked) if is_asked => frame.rip -= SYSCALL_LEN,
                    Some(_) => frame.rax = EINTR as u64,
                    None => {}
                }
                if let Some(thread) = sched::current() {
                    thread.set_resume_deadline(None);
                }
                if call_handler(frame, signal, action).is_err() {
                    process::exit_group(ExitReason::Signaled(Signal::Segv.number()));
                }
                return;
            }
            Delivery::Stop => process::wait_while_stopped(),
            Delivery::EndProgram(reason) => process::exit_group(reason),
            Delivery::EndThread => process::exit_thread(0),
        }
    }
}

/// Lets the program continue in a handler, which later calls `rt_sigreturn`.
fn call_handler(frame: &mut TrapFrame, signal: Signal, action: Action) -> Result<(), i64> {
    uaccess::check_execute(action.handler)?;
    let old_mask = process::signal_mask();
    let registers = SavedRegisters::new(frame);
    // SAFETY: the structure has only numbers and no padding.
    let registers =
        unsafe { core::slice::from_raw_parts((&raw const registers).cast::<u8>(), REGISTERS_SIZE) };
    let mut bytes = [0; FRAME_SIZE];
    let (head, fpu) = bytes.split_at_mut(REGISTERS_SIZE + MASK_SIZE);
    head[..REGISTERS_SIZE].copy_from_slice(registers);
    head[REGISTERS_SIZE..].copy_from_slice(&old_mask.to_le_bytes());
    fpu.copy_from_slice(FpuState::of_program().as_bytes());
    let stack = usize::try_from(frame.rsp).map_err(|_| EFAULT)?;
    let start = stack.checked_sub(RED_ZONE + FRAME_SIZE).ok_or(EFAULT)? & !0xf;
    uaccess::write_bytes(start, &bytes)?;
    process::set_signal_mask(old_mask | action.mask | 1 << signal.number());
    frame.rip = action.handler as u64;
    frame.rsp = start as u64;
    frame.rdi = signal.number().into();
    frame.rsi = start as u64;
    Ok(())
}

pub(super) fn rt_sigreturn(frame: &mut TrapFrame, saved: usize) -> Result<u64, i64> {
    let bytes = uaccess::read_array::<FRAME_SIZE>(saved)?;
    let (head, fpu) = bytes.split_at(REGISTERS_SIZE + MASK_SIZE);
    let (registers, mask) = head.split_at(REGISTERS_SIZE);
    // SAFETY: the length is right, and every value is valid for the structure.
    let registers = unsafe { registers.as_ptr().cast::<SavedRegisters>().read_unaligned() };
    registers.restore(frame)?;
    FpuState::from_program(fpu).ok_or(EFAULT)?.load();
    process::set_signal_mask(u64::from_le_bytes(mask.try_into().map_err(|_| EFAULT)?));
    // The dispatcher stores the result there.
    Ok(frame.rax)
}

/// Whom a signal was meant for, and whether it reached somebody.
#[derive(Default)]
struct KillResult {
    found: bool,
    permitted: bool,
}

impl KillResult {
    fn send(&mut self, target: Pid, signal: Option<Signal>) {
        self.found = true;
        if process::can_signal(target, signal) {
            self.permitted = true;
            if let Some(signal) = signal {
                process::send_signal(target, signal);
            }
        }
    }
}

pub(super) fn kill(pid: i64, signal: u64) -> Result<u64, i64> {
    let signal = match u8::try_from(signal).map_err(|_| EINVAL)? {
        0 => None,
        number => Some(Signal::from_number(number).ok_or(EINVAL)?),
    };
    let mut result = KillResult::default();
    let mut cursor = 0;
    match pid {
        -1 => {
            let caller = process::current_pid();
            while let Some(target) = process::next_process_after(cursor) {
                cursor = target;
                if target != process::INIT_PID && Some(target) != caller {
                    result.send(target, signal);
                }
            }
        }
        ..=0 => {
            let group = match pid {
                0 => process::current_pgrp().ok_or(ESRCH)?,
                _ => pid.unsigned_abs(),
            };
            while let Some(target) = process::next_in_group_after(group, cursor) {
                cursor = target;
                result.send(target, signal);
            }
        }
        _ => {
            let target = pid.unsigned_abs();
            if process::process_exists(target) {
                result.send(target, signal);
            }
        }
    }
    if !result.found {
        return Err(ESRCH);
    }
    if !result.permitted {
        return Err(EPERM);
    }
    Ok(0)
}

pub(super) fn rt_sigaction(number: usize, new: usize, old: usize) -> Result<u64, i64> {
    /// Handler, mask, flags, and padding.
    const SIZE: usize = 24;
    const SUPPORTED: u32 = process::SIGNAL_FLAG_NOCLDSTOP | process::SIGNAL_FLAG_RESTART;

    if number == 0 || number >= SIGNALS {
        return Err(EINVAL);
    }
    // Programs may ask for signals that this kernel never sends.
    let signal = Signal::from_number(number as u8);
    if new != 0 && matches!(signal, Some(Signal::Kill | Signal::Stop)) {
        return Err(EINVAL);
    }
    let new = if new == 0 {
        None
    } else {
        let words = uaccess::read_array::<SIZE>(new)?;
        let word = |index: usize| {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(&words[index * 8..][..8]);
            u64::from_le_bytes(bytes)
        };
        let flags = word(2) as u32;
        if flags & !SUPPORTED != 0 {
            return Err(EINVAL);
        }
        Some(Action {
            handler: word(0) as usize,
            mask: word(1),
            flags,
        })
    };
    if old != 0 {
        uaccess::check_write(old, SIZE)?;
    }
    let signal = signal.ok_or(EINVAL)?;
    let previous = match new {
        Some(action) => process::set_signal_action(signal, action),
        None => process::signal_action(signal),
    };
    if old != 0 {
        let mut bytes = [0; SIZE];
        bytes[..8].copy_from_slice(&previous.handler.to_le_bytes());
        bytes[8..16].copy_from_slice(&previous.mask.to_le_bytes());
        bytes[16..20].copy_from_slice(&previous.flags.to_le_bytes());
        uaccess::write_bytes(old, &bytes)?;
    }
    Ok(0)
}

pub(super) fn rt_sigprocmask(
    how: i32,
    set: usize,
    old_set: usize,
    size: usize,
) -> Result<u64, i64> {
    const SIG_BLOCK: i32 = 0;
    const SIG_UNBLOCK: i32 = 1;
    const SIG_SETMASK: i32 = 2;

    if size != MASK_SIZE {
        return Err(EINVAL);
    }
    let old = process::signal_mask();
    let new = if set == 0 {
        None
    } else {
        let set = u64::from_le_bytes(uaccess::read_array(set)?);
        Some(match how {
            SIG_BLOCK => old | set,
            SIG_UNBLOCK => old & !set,
            SIG_SETMASK => set,
            _ => return Err(EINVAL),
        })
    };
    if old_set != 0 {
        uaccess::write_bytes(old_set, &old.to_le_bytes())?;
    }
    if let Some(new) = new {
        process::set_signal_mask(new);
    }
    Ok(0)
}

pub(super) fn rt_sigpending(set: usize, size: usize) -> Result<u64, i64> {
    if size != MASK_SIZE {
        return Err(EINVAL);
    }
    uaccess::write_bytes(set, &process::pending_signals().to_le_bytes())?;
    Ok(0)
}
