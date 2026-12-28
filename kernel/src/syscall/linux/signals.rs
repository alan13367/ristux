//! System calls for signals, and running the handlers of programs.

use alloc::sync::Arc;

use super::*;
use crate::{
    arch::x86_64::fpu::FpuState,
    fs::special::Special,
    process::{
        Action, Cause, ChildChange, Delivery, ExitReason, Pid, ProcessHandle, SignalFile,
        SignalStack, WaitStatus,
    },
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

pub(super) fn mask_for_program(mask: u64) -> u64 {
    mask >> 1
}

pub(super) fn read_mask(addr: usize, size: usize) -> Result<u64, i64> {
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

/// What is on the stack when a handler starts, as on Linux: the address that it returns
/// to, `ucontext_t`, and `siginfo_t`. All of it is made of 64-bit words. The state of the
/// FPU is above it.
const FRAME_WORDS: usize = INFO + SIGINFO_SIZE / 8;
const FRAME_SIZE: usize = FRAME_WORDS * 8;
const RETURN_ADDRESS: usize = 0;
const CONTEXT: usize = 1;
const STACK: usize = CONTEXT + 2;
const REGISTERS: usize = STACK + 3;
const RSP: usize = REGISTERS + 15;
const RIP: usize = REGISTERS + 16;
const RFLAGS: usize = REGISTERS + 17;
const SELECTORS: usize = REGISTERS + 18;
const FAULT_ADDRESS: usize = REGISTERS + 22;
const FPU_STATE: usize = REGISTERS + 23;
const MASK: usize = FPU_STATE + 9;
const INFO: usize = MASK + 1;

/// The registers without a fixed meaning, in the order of `ucontext_t`.
fn general_registers(frame: &mut TrapFrame) -> [&mut u64; 15] {
    [
        &mut frame.r8,
        &mut frame.r9,
        &mut frame.r10,
        &mut frame.r11,
        &mut frame.r12,
        &mut frame.r13,
        &mut frame.r14,
        &mut frame.r15,
        &mut frame.rdi,
        &mut frame.rsi,
        &mut frame.rbp,
        &mut frame.rbx,
        &mut frame.rdx,
        &mut frame.rax,
        &mut frame.rcx,
    ]
}

/// Continues with the registers of a frame. Values from a program cannot be trusted, so
/// only harmless ones are used.
fn restore_registers(words: &[u64; FRAME_WORDS], frame: &mut TrapFrame) -> Result<(), i64> {
    /// Results of calculations, single steps, direction, and alignment checks.
    const PROGRAM_FLAGS: u64 = 0x4_0dd5;
    let is_in_program = |addr: u64| usize::try_from(addr).is_ok_and(|addr| addr < USER_ADDRESS_TOP);
    if !is_in_program(words[RIP]) || !is_in_program(words[RSP]) {
        return Err(EFAULT);
    }
    *frame = TrapFrame::for_program(words[RIP], words[RSP]);
    frame.rflags |= words[RFLAGS] & PROGRAM_FLAGS;
    for (register, value) in general_registers(frame)
        .into_iter()
        .zip(&words[REGISTERS..])
    {
        *register = *value;
    }
    Ok(())
}

/// `siginfo_t`: what a program can learn about a signal.
pub(super) fn siginfo(signal: Signal, cause: Cause) -> [u8; SIGINFO_SIZE] {
    const SI_USER: i32 = 0;
    const SI_KERNEL: i32 = 0x80;
    const SI_TIMER: i32 = -2;
    const SYS_SECCOMP: i32 = 1;
    const SI_TKILL: i32 = -6;
    const CLD_EXITED: i32 = 1;
    const CLD_KILLED: i32 = 2;
    const CLD_TRAPPED: i32 = 4;
    const CLD_STOPPED: i32 = 5;
    const CLD_CONTINUED: i32 = 6;

    let (mut error, mut fourth) = (0, 0);
    let (code, first, second, third) = match cause {
        Cause::Timer {
            number,
            overrun,
            value,
        } => {
            fourth = (value >> 32) as u32;
            (SI_TIMER, number as u32, overrun as u32, value as u32)
        }
        Cause::Kernel => (SI_KERNEL, 0, 0, 0),
        Cause::Process { pid, uid } => (SI_USER, pid as u32, uid, 0),
        Cause::Thread { pid, uid } => (SI_TKILL, pid as u32, uid, 0),
        Cause::Error { code, addr } => (code, addr as u32, (addr >> 32) as u32, 0),
        Cause::Refused { number, addr, call } => {
            (error, fourth) = (number.into(), process::ARCHITECTURE);
            (SYS_SECCOMP, addr as u32, (addr >> 32) as u32, call)
        }
        Cause::Child(ChildChange {
            pid, uid, status, ..
        }) => {
            let (code, status) = match status {
                WaitStatus::Exited(status) => (CLD_EXITED, status as u32 & 0xff),
                WaitStatus::Signaled(signal) => (CLD_KILLED, signal.into()),
                WaitStatus::Stopped(signal) => (CLD_STOPPED, signal.into()),
                WaitStatus::Traced(status) => (CLD_TRAPPED, status),
                WaitStatus::Continued => (CLD_CONTINUED, Signal::Cont.number().into()),
            };
            (code, pid as u32, uid, status)
        }
    };
    let mut bytes = [0; SIGINFO_SIZE];
    let fields = [
        (0, signal.number().into()),
        (4, error),
        (8, code as u32),
        (16, first),
        (20, second),
        (24, third),
        (28, fourth),
    ];
    for (offset, value) in fields {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// `signalfd_siginfo`: the same for a file that reports signals.
pub fn signal_record(signal: Signal, cause: Cause) -> [u8; 128] {
    let info = siginfo(signal, cause);
    let mut record = [0; 128];
    let mut copy = |from: usize, to: usize, len: usize| {
        record[to..to + len].copy_from_slice(&info[from..from + len]);
    };
    // Number and code
    copy(0, 0, 4);
    copy(8, 8, 4);
    match cause {
        Cause::Kernel => {}
        Cause::Process { .. } | Cause::Thread { .. } => copy(16, 12, 8),
        Cause::Child(_) => {
            copy(16, 12, 8);
            copy(24, 40, 4);
        }
        Cause::Timer { .. } => {
            copy(16, 24, 4);
            copy(20, 32, 4);
            // The value, as a number and as an address
            copy(24, 44, 4);
            copy(24, 48, 8);
        }
        Cause::Error { .. } => copy(16, 72, 8),
        Cause::Refused { .. } => copy(4, 4, 4),
    }
    record
}

/// Makes a file that reports signals, or changes which ones.
pub(super) fn signalfd(fd: i32, mask: usize, size: usize, flags: i32) -> Result<u64, i64> {
    let signals = read_mask(mask, size)?;
    if flags & !((O_NONBLOCK | O_CLOEXEC) as i32) != 0 {
        return Err(EINVAL);
    }
    if fd == -1 {
        let file = SignalFile::new(signals);
        return files::add_special(Special::Signals(Arc::new(file)), flags);
    }
    let number = usize::try_from(fd).map_err(|_| EBADF)?;
    match files::file(number)?.special() {
        Some(Special::Signals(file)) => file.set_signals(signals),
        _ => return Err(EINVAL),
    }
    Ok(number as u64)
}

/// Does what the signals of the current thread ask for. `restart` is set if they
/// interrupted a system call.
pub fn handle_signals(frame: &mut TrapFrame, mut restart: Option<Restart>) {
    const SYSCALL_LEN: u64 = 2;
    loop {
        let mut delivery = process::next_delivery();
        if let Delivery::Traced(reason) = delivery {
            let mut restarts = restart.is_some();
            let next = process::stop_traced(frame, &mut restarts, reason);
            restart = restart.filter(|_| restarts);
            let Some(next) = next else {
                continue;
            };
            delivery = next;
        }
        match delivery {
            // The first thing that is asked for cannot be this again.
            Delivery::Traced(_) => {}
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
            Delivery::Handler(signal, action, cause) => {
                let is_asked = action.flags & process::SIGNAL_FLAG_RESTART != 0;
                match restart.take() {
                    Some(Restart::IfAsked) if is_asked => frame.rip -= SYSCALL_LEN,
                    Some(_) => frame.rax = EINTR as u64,
                    None => {}
                }
                if let Some(thread) = sched::current() {
                    thread.set_resume_deadline(None);
                }
                if call_handler(frame, signal, action, cause).is_err() {
                    process::exit_group(ExitReason::Signaled(Signal::Segv.number()));
                }
                return;
            }
            Delivery::Stop => process::wait_while_stopped(),
            Delivery::EndProgram(reason) => process::exit_group(reason),
            Delivery::Crash(signal, cause) => {
                process::remember_crash(frame, signal, cause);
                process::exit_group(ExitReason::Signaled(signal.number()));
            }
            Delivery::EndThread => process::exit_thread(0),
        }
    }
}

/// Lets the program continue in a handler, which returns to code that calls
/// `rt_sigreturn`.
fn call_handler(
    frame: &mut TrapFrame,
    signal: Signal,
    action: Action,
    cause: Cause,
) -> Result<(), i64> {
    const SS_ONSTACK: u64 = 1;
    const SS_DISABLE: u64 = 2;

    uaccess::check_execute(action.handler)?;
    let current_mask = process::signal_mask();
    let old_mask = process::take_old_mask().unwrap_or(current_mask);
    let stack = usize::try_from(frame.rsp).map_err(|_| EFAULT)?;
    let other_stack = process::signal_stack();
    let is_on_it = other_stack.is_some_and(|other| other.contains(stack));
    let wants_it = action.flags & process::SIGNAL_FLAG_ONSTACK != 0;
    let top = other_stack
        .filter(|_| wants_it && !is_on_it)
        .map_or(stack.saturating_sub(RED_ZONE), |other| other.top());
    let fpu = top.checked_sub(FpuState::SIZE).ok_or(EFAULT)? & !0x3f;
    // As after a call: a multiple of 16 was there before the return address.
    let start = (fpu.checked_sub(FRAME_SIZE + 8).ok_or(EFAULT)? & !0xf) + 8;

    let mut words = [0; FRAME_WORDS];
    words[RETURN_ADDRESS] = match action.flags & process::SIGNAL_FLAG_RESTORER {
        0 => process::SIGNAL_RESTORER as u64,
        _ => action.restorer as u64,
    };
    let (flags, other) = match other_stack {
        None => (SS_DISABLE, SignalStack { start: 0, len: 0 }),
        Some(other) => (u64::from(is_on_it) * SS_ONSTACK, other),
    };
    words[STACK..STACK + 3].copy_from_slice(&[other.start as u64, flags, other.len as u64]);
    for (word, register) in words[REGISTERS..].iter_mut().zip(general_registers(frame)) {
        *word = *register;
    }
    words[RSP] = frame.rsp;
    words[RIP] = frame.rip;
    // The handler does the next instruction, and what was interrupted goes on without steps.
    words[RFLAGS] = match process::is_stepping() {
        true => frame.rflags & !process::SINGLE_STEP,
        false => frame.rflags,
    };
    words[SELECTORS] = frame.cs | frame.ss << 48;
    if let Cause::Error { addr, .. } = cause {
        words[FAULT_ADDRESS] = addr;
    }
    words[FPU_STATE] = fpu as u64;
    words[MASK] = mask_for_program(old_mask);

    let mut bytes = [0; FRAME_SIZE];
    let (head, info) = bytes.split_at_mut(INFO * 8);
    for (place, word) in head.chunks_exact_mut(8).zip(words) {
        place.copy_from_slice(&word.to_le_bytes());
    }
    info.copy_from_slice(&siginfo(signal, cause));
    uaccess::write_bytes(fpu, FpuState::of_program().as_bytes())?;
    uaccess::write_bytes(start, &bytes)?;
    let is_deferred = action.flags & process::SIGNAL_FLAG_NODEFER == 0;
    let own_bit = u64::from(is_deferred) << signal.number();
    process::set_signal_mask(current_mask | action.mask | own_bit);
    frame.rip = action.handler as u64;
    frame.rsp = start as u64;
    frame.rdi = signal.number().into();
    frame.rsi = (start + INFO * 8) as u64;
    frame.rdx = (start + CONTEXT * 8) as u64;
    // The number of vector registers that a function with a variable number of
    // arguments gets.
    frame.rax = 0;
    Ok(())
}

/// Continues where a handler interrupted the program. The return address is gone from the
/// stack.
pub(super) fn rt_sigreturn(frame: &mut TrapFrame) -> Result<u64, i64> {
    if return_from_handler(frame).is_err() {
        process::exit_group(ExitReason::Signaled(Signal::Segv.number()));
    }
    // The dispatcher stores the result there.
    Ok(frame.rax)
}

fn return_from_handler(frame: &mut TrapFrame) -> Result<(), i64> {
    let start = usize::try_from(frame.rsp).map_err(|_| EFAULT)?;
    let bytes =
        uaccess::read_array::<{ FRAME_SIZE - SIGINFO_SIZE }>(start.checked_sub(8).ok_or(EFAULT)?)?;
    let mut words = [0; FRAME_WORDS];
    for (word, bytes) in words.iter_mut().zip(bytes.chunks_exact(8)) {
        *word = u64::from_le_bytes(bytes.try_into().map_err(|_| EFAULT)?);
    }
    let fpu = usize::try_from(words[FPU_STATE]).map_err(|_| EFAULT)?;
    let fpu = uaccess::read_array::<{ FpuState::SIZE }>(fpu)?;
    restore_registers(&words, frame)?;
    FpuState::from_program(&fpu).ok_or(EFAULT)?.load();
    process::set_signal_mask(mask_from_program(words[MASK]));
    Ok(())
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

/// Opens a file that stands for a process.
pub(super) fn pidfd_open(pid: i32, flags: i32) -> Result<u64, i64> {
    if pid <= 0 || flags & !(O_NONBLOCK as i32) != 0 {
        return Err(EINVAL);
    }
    let handle = ProcessHandle::new(pid as u64).ok_or(ESRCH)?;
    let flags = flags | O_CLOEXEC as i32;
    files::add_special(Special::Process(Arc::new(handle)), flags)
}

/// The process that a file stands for, unless it is gone.
pub(super) fn process_of(file: &File) -> Result<Option<process::Pid>, i64> {
    match file.special() {
        Some(Special::Process(handle)) => Ok(handle.pid()),
        _ => Err(EBADF),
    }
}

pub(super) fn pidfd_send_signal(
    fd: usize,
    signal: u64,
    info: usize,
    flags: u32,
) -> Result<u64, i64> {
    if flags != 0 {
        return Err(EINVAL);
    }
    if info != 0 {
        // As with `rt_sigqueueinfo`, the first number has to be the signal.
        let mut number = [0; 4];
        uaccess::read_bytes(info, &mut number)?;
        if u64::from(u32::from_ne_bytes(number)) != signal {
            return Err(EINVAL);
        }
    }
    let pid = process_of(&files::file(fd)?)?.ok_or(ESRCH)?;
    kill(pid as i64, signal)
}

pub(super) fn rt_sigaction(
    number: usize,
    new: usize,
    old: usize,
    mask_size: usize,
) -> Result<u64, i64> {
    /// Handler, flags, restorer, and mask.
    const WORDS: usize = 4;
    const SIZE: usize = WORDS * 8;
    const SUPPORTED: u32 = process::SIGNAL_FLAG_NOCLDSTOP
        | process::SIGNAL_FLAG_NOCLDWAIT
        | process::SIGNAL_FLAG_SIGINFO
        | process::SIGNAL_FLAG_RESTORER
        | process::SIGNAL_FLAG_RESTART
        | process::SIGNAL_FLAG_ONSTACK
        | process::SIGNAL_FLAG_NODEFER
        | process::SIGNAL_FLAG_RESETHAND;

    if number == 0 || number >= SIGNALS || mask_size != MASK_SIZE {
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
        let bytes = uaccess::read_array::<SIZE>(new)?;
        let mut words = [0; WORDS];
        for (word, bytes) in words.iter_mut().zip(bytes.chunks_exact(8)) {
            *word = u64::from_le_bytes(bytes.try_into().map_err(|_| EFAULT)?);
        }
        let [handler, flags, restorer, mask] = words;
        Some(Action {
            handler: handler as usize,
            // As on Linux, flags that do not exist are left out, and programs can see
            // that when they ask for the action.
            flags: flags as u32 & SUPPORTED,
            restorer: restorer as usize,
            mask: mask_from_program(mask),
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
        let words = [
            previous.handler as u64,
            previous.flags.into(),
            previous.restorer as u64,
            mask_for_program(previous.mask),
        ];
        let mut bytes = [0; SIZE];
        for (place, word) in bytes.chunks_exact_mut(8).zip(words) {
            place.copy_from_slice(&word.to_le_bytes());
        }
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
    let (signal, cause) = process::wait_for_signal(signals, deadline).map_err(|err| match err {
        WaitError::Interrupted => EINTR,
        WaitError::TimedOut => EAGAIN,
        WaitError::OutOfMemory => ENOMEM,
    })?;
    if info != 0 {
        uaccess::write_bytes(info, &siginfo(signal, cause))?;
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

pub(super) fn parse_signal(number: u64) -> Result<Option<Signal>, i64> {
    match u8::try_from(number).map_err(|_| EINVAL)? {
        0 => Ok(None),
        number => Ok(Some(Signal::from_number(number).ok_or(EINVAL)?)),
    }
}
