//! System calls for signals, and running the handlers of programs.

use super::*;
use crate::{
    arch::x86_64::{fpu::FpuState, gdt},
    process::{Action, Delivery, ExitReason, Pid, SignalStack},
    sched::{self, WaitError},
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

/// In programs, the first signal has the lowest bit. In the kernel its bit is 1.
fn mask_from_program(mask: u64) -> u64 {
    mask << 1
}

fn mask_for_program(mask: u64) -> u64 {
    mask >> 1
}

fn read_mask(addr: usize, size: usize) -> Result<u64, i64> {
    if size != MASK_SIZE {
        return Err(EINVAL);
    }
    let mask = u64::from_le_bytes(uaccess::read_array(addr)?);
    Ok(mask_from_program(mask))
}

/// Runs a call that waits with another signal mask, unless `mask` is 0.
pub(super) fn with_mask(
    mask: usize,
    size: usize,
    call: impl FnOnce() -> Result<u64, i64>,
) -> Result<u64, i64> {
    if mask == 0 {
        return call();
    }
    process::set_temporary_mask(read_mask(mask, size)?);
    let result = call();
    // Otherwise the signals that ended the wait come first.
    if !matches!(result, Err(RESTART | RESTART_WITHOUT_HANDLER)) {
        process::restore_signal_mask();
    }
    result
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
                // With the old mask there can be something to do after all.
                if process::restore_signal_mask() {
                    continue;
                }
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
    let current_mask = process::signal_mask();
    let old_mask = process::take_old_mask().unwrap_or(current_mask);
    let registers = SavedRegisters::new(frame);
    // SAFETY: the structure has only numbers and no padding.
    let registers =
        unsafe { core::slice::from_raw_parts((&raw const registers).cast::<u8>(), REGISTERS_SIZE) };
    let mut bytes = [0; FRAME_SIZE];
    let (head, fpu) = bytes.split_at_mut(REGISTERS_SIZE + MASK_SIZE);
    head[..REGISTERS_SIZE].copy_from_slice(registers);
    head[REGISTERS_SIZE..].copy_from_slice(&mask_for_program(old_mask).to_le_bytes());
    fpu.copy_from_slice(FpuState::of_program().as_bytes());
    let stack = usize::try_from(frame.rsp).map_err(|_| EFAULT)?;
    let own_stack = process::signal_stack()
        .filter(|_| action.flags & process::SIGNAL_FLAG_ONSTACK != 0)
        .filter(|own_stack| !own_stack.contains(stack));
    let top = own_stack.map_or(stack.saturating_sub(RED_ZONE), |own_stack| own_stack.top());
    let start = top.checked_sub(FRAME_SIZE).ok_or(EFAULT)? & !0xf;
    uaccess::write_bytes(start, &bytes)?;
    let is_deferred = action.flags & process::SIGNAL_FLAG_NODEFER == 0;
    let own_bit = u64::from(is_deferred) << signal.number();
    process::set_signal_mask(current_mask | action.mask | own_bit);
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
    let mask = u64::from_le_bytes(mask.try_into().map_err(|_| EFAULT)?);
    process::set_signal_mask(mask_from_program(mask));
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
    let signal = parse_signal(signal)?;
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
    const SUPPORTED: u32 = process::SIGNAL_FLAG_NOCLDSTOP
        | process::SIGNAL_FLAG_RESTART
        | process::SIGNAL_FLAG_ONSTACK
        | process::SIGNAL_FLAG_NODEFER
        | process::SIGNAL_FLAG_RESETHAND;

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
            mask: mask_from_program(word(1)),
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
        bytes[8..16].copy_from_slice(&mask_for_program(previous.mask).to_le_bytes());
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
        let set = read_mask(set, size)?;
        Some(match how {
            SIG_BLOCK => old | set,
            SIG_UNBLOCK => old & !set,
            SIG_SETMASK => set,
            _ => return Err(EINVAL),
        })
    };
    if old_set != 0 {
        uaccess::write_bytes(old_set, &mask_for_program(old).to_le_bytes())?;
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
    let pending = mask_for_program(process::pending_signals());
    uaccess::write_bytes(set, &pending.to_le_bytes())?;
    Ok(0)
}

/// Waits for a signal that runs a handler or ends the program.
pub(super) fn pause() -> Result<u64, i64> {
    match sched::wait_for(&[], None, || None::<u64>) {
        Err(WaitError::Interrupted) => Err(RESTART_WITHOUT_HANDLER),
        Err(_) => Err(ENOMEM),
        Ok(value) => Ok(value),
    }
}

/// The same with another mask, without a moment between the change and the wait.
pub(super) fn rt_sigsuspend(mask: usize, size: usize) -> Result<u64, i64> {
    if mask == 0 {
        return Err(EFAULT);
    }
    with_mask(mask, size, pause)
}

/// Takes a signal that is blocked, or waits for it.
pub(super) fn rt_sigtimedwait(
    set: usize,
    info: usize,
    timeout: usize,
    size: usize,
) -> Result<u64, i64> {
    let signals = read_mask(set, size)?;
    if info != 0 {
        uaccess::check_write(info, SIGINFO_SIZE)?;
    }
    let deadline = waiting::read_deadline(timeout, NANOS)?;
    let signal = process::wait_for_signal(signals, deadline).map_err(|err| match err {
        WaitError::Interrupted => EINTR,
        WaitError::TimedOut => EAGAIN,
        WaitError::OutOfMemory => ENOMEM,
    })?;
    if info != 0 {
        let mut bytes = [0; SIGINFO_SIZE];
        bytes[..4].copy_from_slice(&i32::from(signal.number()).to_le_bytes());
        uaccess::write_bytes(info, &bytes)?;
    }
    Ok(signal.number().into())
}

pub(super) fn sigaltstack(frame: &TrapFrame, new: usize, old: usize) -> Result<u64, i64> {
    /// Address, flags, and length.
    const SIZE: usize = 24;
    const SMALLEST: usize = 2048;
    const SS_ONSTACK: u32 = 1;
    const SS_DISABLE: u32 = 2;

    let current = process::signal_stack();
    let is_in_use = current.is_some_and(|stack| stack.contains(frame.rsp as usize));
    let new = match new {
        0 => None,
        new => Some(uaccess::read_array::<SIZE>(new)?),
    };
    if old != 0 {
        let flags = match current {
            None => SS_DISABLE,
            Some(_) if is_in_use => SS_ONSTACK,
            Some(_) => 0,
        };
        let stack = current.unwrap_or(SignalStack { start: 0, len: 0 });
        let mut bytes = [0; SIZE];
        bytes[..8].copy_from_slice(&stack.start.to_le_bytes());
        bytes[8..12].copy_from_slice(&flags.to_le_bytes());
        bytes[16..].copy_from_slice(&stack.len.to_le_bytes());
        uaccess::write_bytes(old, &bytes)?;
    }
    let Some(new) = new else {
        return Ok(0);
    };
    if is_in_use {
        return Err(EPERM);
    }
    let word = |index: usize| {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&new[index * 8..][..8]);
        usize::from_le_bytes(bytes)
    };
    let (start, flags, len) = (word(0), word(1) as u32, word(2));
    let stack = match flags {
        SS_DISABLE => None,
        0 | SS_ONSTACK if len < SMALLEST => return Err(ENOMEM),
        0 | SS_ONSTACK
            if start
                .checked_add(len)
                .is_none_or(|end| end > USER_ADDRESS_TOP) =>
        {
            return Err(EFAULT);
        }
        0 | SS_ONSTACK => Some(SignalStack { start, len }),
        _ => return Err(EINVAL),
    };
    process::set_signal_stack(stack);
    Ok(0)
}

/// Gives a signal to one thread, which must belong to `pid` if that is given.
pub(super) fn tgkill(pid: Option<i32>, tid: i32, signal: u64) -> Result<u64, i64> {
    let positive = |id: i32| Pid::try_from(id).ok().filter(|id| *id > 0).ok_or(EINVAL);
    let signal = parse_signal(signal)?;
    let tid = positive(tid)?;
    let owner = process::process_of_thread(tid).ok_or(ESRCH)?;
    if let Some(pid) = pid
        && positive(pid)? != owner
    {
        return Err(ESRCH);
    }
    if !process::can_signal(owner, signal) {
        return Err(EPERM);
    }
    if let Some(signal) = signal
        && !process::send_signal_to_thread(owner, tid, signal)
    {
        return Err(ESRCH);
    }
    Ok(0)
}

fn parse_signal(number: u64) -> Result<Option<Signal>, i64> {
    match u8::try_from(number).map_err(|_| EINVAL)? {
        0 => Ok(None),
        number => Ok(Some(Signal::from_number(number).ok_or(EINVAL)?)),
    }
}
