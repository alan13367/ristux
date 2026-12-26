//! `ptrace`, and the calls that read and write the memory of other processes.

use alloc::sync::Arc;

use super::*;
use crate::{
    arch::x86_64::fpu::FpuState,
    memory::address_space::is_user_range,
    process::{Go, Memory, Registers, StopKind, TraceError, option},
};

/// `user_regs_struct`
const REGISTERS: usize = 27;
const REGISTERS_SIZE: usize = REGISTERS * 8;
const CALL: usize = 15;
const RIP: usize = 16;
const CS: usize = 17;
const FLAGS: usize = 18;
const RSP: usize = 19;
const SS: usize = 20;
const FS_BASE: usize = 21;
const GS_BASE: usize = 22;
/// `struct user`, which begins with the registers and ends with those for breakpoints.
const USER_SIZE: usize = 912;
const DEBUG_REGISTERS: usize = USER_SIZE - 8 * 8;
/// What `fxsave` writes.
const OLD_FPU_SIZE: usize = 512;
/// Memory of others is copied in parts.
const PART: usize = 64 * 1024;

fn errno(err: TraceError) -> i64 {
    match err {
        TraceError::NoSuchThread => ESRCH,
        TraceError::Forbidden => EPERM,
        TraceError::Invalid => EIO,
    }
}

fn to_words(registers: &Registers) -> [u64; REGISTERS] {
    let it = &registers.frame;
    [
        it.r15,
        it.r14,
        it.r13,
        it.r12,
        it.rbp,
        it.rbx,
        it.r11,
        it.r10,
        it.r9,
        it.r8,
        it.rax,
        it.rcx,
        it.rdx,
        it.rsi,
        it.rdi,
        registers.call,
        it.rip,
        it.cs,
        it.rflags,
        it.rsp,
        it.ss,
        registers.fs_base,
        registers.gs_base,
        0,
        0,
        0,
        0,
    ]
}

/// Takes what a program wants, without anything that would let the other one leave its place.
fn from_words(words: &[u64; REGISTERS], registers: &mut Registers) -> Result<(), i64> {
    /// Results of calculations, single steps, direction, and alignment checks.
    const PROGRAM_FLAGS: u64 = 0x4_0dd5;
    let is_in_program = |index: usize| is_user_range(words[index] as usize, 1);
    let is_base = |index: usize| words[index] == 0 || is_in_program(index);
    let old = to_words(registers);
    let is_fine = is_in_program(RIP)
        && (is_in_program(RSP) || words[RSP] == old[RSP])
        && is_base(FS_BASE)
        && is_base(GS_BASE)
        && [CS, SS].iter().all(|it| words[*it] == old[*it]);
    if !is_fine {
        return Err(EIO);
    }
    let it = &mut registers.frame;
    let places = [
        &mut it.r15,
        &mut it.r14,
        &mut it.r13,
        &mut it.r12,
        &mut it.rbp,
        &mut it.rbx,
        &mut it.r11,
        &mut it.r10,
        &mut it.r9,
        &mut it.r8,
        &mut it.rax,
        &mut it.rcx,
        &mut it.rdx,
        &mut it.rsi,
        &mut it.rdi,
        &mut registers.call,
        &mut it.rip,
    ];
    for (place, word) in places.into_iter().zip(words) {
        *place = *word;
    }
    it.rsp = words[RSP];
    it.rflags = it.rflags & !PROGRAM_FLAGS | words[FLAGS] & PROGRAM_FLAGS;
    registers.fs_base = words[FS_BASE];
    registers.gs_base = words[GS_BASE];
    Ok(())
}

fn to_bytes(words: &[u64; REGISTERS]) -> [u8; REGISTERS_SIZE] {
    let mut bytes = [0; REGISTERS_SIZE];
    for (place, word) in bytes.chunks_exact_mut(8).zip(words) {
        place.copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

fn registers(tid: u64) -> Result<[u8; REGISTERS_SIZE], i64> {
    process::with_registers(tid, |registers, _| to_bytes(&to_words(registers))).map_err(errno)
}

/// Changes the registers, of which `bytes` has the first ones.
fn set_registers(tid: u64, start: usize, bytes: &[u8]) -> Result<(), i64> {
    let mut all = registers(tid)?;
    let place = start
        .checked_add(bytes.len())
        .and_then(|end| all.get_mut(start..end));
    place.ok_or(EIO)?.copy_from_slice(bytes);
    let mut words = [0; REGISTERS];
    for (word, bytes) in words.iter_mut().zip(all.chunks_exact(8)) {
        *word = u64::from_le_bytes(bytes.try_into().unwrap_or_default());
    }
    process::with_registers(tid, |registers, _| from_words(&words, registers)).map_err(errno)?
}

/// The registers for floating point numbers, in the form of `xsave`.
fn fpu_registers(tid: u64) -> Result<Vec<u8>, i64> {
    let mut bytes = uaccess::zeroed(FpuState::SIZE)?;
    process::with_registers(tid, |registers, _| {
        bytes.copy_from_slice(registers.fpu.as_bytes());
    })
    .map_err(errno)?;
    // Debuggers look here for the parts that there are.
    const SAVED_PARTS: usize = 464;
    let parts = FpuState::parts().to_le_bytes();
    bytes[SAVED_PARTS..SAVED_PARTS + 8].copy_from_slice(&parts);
    Ok(bytes)
}

fn set_fpu_registers(tid: u64, new: &[u8]) -> Result<(), i64> {
    let mut bytes = fpu_registers(tid)?;
    bytes
        .get_mut(..new.len())
        .ok_or(EINVAL)?
        .copy_from_slice(new);
    if new.len() <= OLD_FPU_SIZE {
        // Otherwise parts that had not been used would keep their first values.
        bytes[OLD_FPU_SIZE] |= 0b11;
    }
    let state = FpuState::from_program(&bytes).ok_or(EINVAL)?;
    process::with_registers(tid, |registers, _| registers.fpu = state).map_err(errno)
}

/// Sets of registers, by the numbers that core files have for them. `data` is an `iovec`.
fn register_set(tid: u64, set: usize, data: usize, is_new: bool) -> Result<u64, i64> {
    const GENERAL: usize = 1;
    const OLD_FPU: usize = 2;
    const FPU: usize = 0x202;
    let part = uaccess::read_array::<16>(data)?;
    let word = |at: usize| usize::from_le_bytes(part[at..at + 8].try_into().unwrap_or_default());
    let (addr, len) = (word(0), word(8));
    let bytes = match set {
        GENERAL => registers(tid)?.to_vec(),
        OLD_FPU => fpu_registers(tid)?[..OLD_FPU_SIZE].to_vec(),
        FPU if FpuState::parts() != 0 => fpu_registers(tid)?,
        FPU => return Err(ENODEV),
        _ => return Err(EINVAL),
    };
    let len = len.min(bytes.len());
    if len % 8 != 0 {
        return Err(EINVAL);
    }
    if is_new {
        let new = uaccess::read_vec(addr, len)?;
        match set {
            GENERAL => set_registers(tid, 0, &new)?,
            // Only a part would mix two states.
            _ if len != bytes.len() => return Err(EINVAL),
            _ => set_fpu_registers(tid, &new)?,
        }
    } else {
        uaccess::write_bytes(addr, &bytes[..len])?;
    }
    uaccess::write_bytes(data + 8, &len.to_le_bytes())?;
    Ok(0)
}

/// `ptrace_syscall_info`: where a thread has stopped, and what its call is.
fn call_information(tid: u64, size: usize, data: usize) -> Result<u64, i64> {
    const MOST_ERRORS: i64 = 4095;
    let (words, kind) = process::with_registers(tid, |registers, kind| (to_words(registers), kind))
        .map_err(errno)?;
    let mut bytes = [0; 88];
    let mut put = |at: usize, value: u64| bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    let (kind, len) = match kind {
        StopKind::CallStart => {
            put(24, words[CALL]);
            // Where the arguments are: rdi, rsi, rdx, r10, r8, r9.
            for (index, register) in [14, 13, 12, 7, 9, 8].into_iter().enumerate() {
                put(32 + index * 8, words[register]);
            }
            (1, 80)
        }
        StopKind::CallEnd => {
            let result = words[10];
            put(24, result);
            bytes[32] = (-MOST_ERRORS..0).contains(&(result as i64)).into();
            (2, 33)
        }
        _ => (0, 24),
    };
    let mut put = |at: usize, value: u64| bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    put(0, kind | u64::from(process::ARCHITECTURE) << 32);
    put(8, words[RIP]);
    put(16, words[RSP]);
    uaccess::write_bytes(data, &bytes[..size.min(len)])?;
    Ok(len as u64)
}

fn go_on(tid: u64, go: Go, signal: usize, ends: bool) -> Result<u64, i64> {
    let signal = match signal {
        0 => None,
        number => {
            let number = u8::try_from(number).ok();
            Some(number.and_then(Signal::from_number).ok_or(EIO)?)
        }
    };
    process::go_on(tid, go, signal, ends).map_err(errno)?;
    Ok(0)
}

fn options(data: usize) -> Result<u32, i64> {
    let options = u32::try_from(data).map_err(|_| EINVAL)?;
    match options & !option::ALL {
        0 => Ok(options),
        _ => Err(EINVAL),
    }
}

pub(super) fn ptrace(request: i64, tid: i64, addr: usize, data: usize) -> Result<u64, i64> {
    const TRACEME: i64 = 0;
    const PEEK_TEXT: i64 = 1;
    const PEEK_DATA: i64 = 2;
    const PEEK_USER: i64 = 3;
    const POKE_TEXT: i64 = 4;
    const POKE_DATA: i64 = 5;
    const POKE_USER: i64 = 6;
    const CONT: i64 = 7;
    const KILL: i64 = 8;
    const SINGLE_STEP: i64 = 9;
    const GET_REGISTERS: i64 = 12;
    const SET_REGISTERS: i64 = 13;
    const GET_FPU: i64 = 14;
    const SET_FPU: i64 = 15;
    const ATTACH: i64 = 16;
    const DETACH: i64 = 17;
    const TO_CALL: i64 = 24;
    const SET_OPTIONS: i64 = 0x4200;
    const GET_MESSAGE: i64 = 0x4201;
    const GET_SIGNAL: i64 = 0x4202;
    const GET_REGISTER_SET: i64 = 0x4204;
    const SET_REGISTER_SET: i64 = 0x4205;
    const SEIZE: i64 = 0x4206;
    const INTERRUPT: i64 = 0x4207;
    const LISTEN: i64 = 0x4208;
    const GET_MASK: i64 = 0x420a;
    const SET_MASK: i64 = 0x420b;
    const GET_CALL: i64 = 0x420e;

    if request == TRACEME {
        return process::trace_me().map(|()| 0).map_err(errno);
    }
    let tid = u64::try_from(tid).map_err(|_| ESRCH)?;
    let done = |result: Result<(), TraceError>| result.map(|()| 0).map_err(errno);
    match request {
        PEEK_TEXT | PEEK_DATA => {
            let memory = process::traced_memory(tid).map_err(errno)?;
            let mut word = [0; 8];
            memory.read(addr, &mut word).map_err(|_| EIO)?;
            uaccess::write_bytes(data, &word)?;
            Ok(0)
        }
        POKE_TEXT | POKE_DATA => {
            let memory = process::traced_memory(tid).map_err(errno)?;
            memory
                .write_forced(addr, &data.to_le_bytes())
                .map_err(|_| EIO)?;
            Ok(0)
        }
        PEEK_USER => {
            let registers = registers(tid)?;
            if addr % 8 != 0 || addr >= USER_SIZE {
                return Err(EIO);
            }
            // There are no breakpoints of the processor, and nobody asks for the rest here.
            let word = registers.get(addr..addr + 8).unwrap_or(&[0; 8]);
            uaccess::write_bytes(data, word)?;
            Ok(0)
        }
        POKE_USER => {
            registers(tid)?;
            if (DEBUG_REGISTERS..USER_SIZE).contains(&addr) && addr % 8 == 0 && data == 0 {
                return Ok(0);
            }
            if addr % 8 != 0 {
                return Err(EIO);
            }
            set_registers(tid, addr, &data.to_le_bytes())?;
            Ok(0)
        }
        CONT => go_on(tid, Go::On, data, false),
        TO_CALL => go_on(tid, Go::ToCall, data, false),
        SINGLE_STEP => go_on(tid, Go::OneStep, data, false),
        DETACH => go_on(tid, Go::On, data, true),
        KILL => go_on(tid, Go::On, Signal::Kill.number().into(), false),
        GET_REGISTERS => {
            uaccess::write_bytes(data, &registers(tid)?)?;
            Ok(0)
        }
        SET_REGISTERS => {
            registers(tid)?;
            set_registers(tid, 0, &uaccess::read_array::<REGISTERS_SIZE>(data)?)?;
            Ok(0)
        }
        GET_FPU => {
            uaccess::write_bytes(data, &fpu_registers(tid)?[..OLD_FPU_SIZE])?;
            Ok(0)
        }
        SET_FPU => {
            registers(tid)?;
            set_fpu_registers(tid, &uaccess::read_vec(data, OLD_FPU_SIZE)?)?;
            Ok(0)
        }
        GET_REGISTER_SET => register_set(tid, addr, data, false),
        SET_REGISTER_SET => register_set(tid, addr, data, true),
        ATTACH => done(process::attach(tid, None)),
        SEIZE if addr != 0 => Err(EIO),
        SEIZE => done(process::attach(tid, Some(options(data)?))),
        INTERRUPT => done(process::ask_to_stop(tid)),
        LISTEN => done(process::listen(tid)),
        SET_OPTIONS => done(process::set_trace_options(tid, options(data)?)),
        GET_MESSAGE => {
            let message = process::trace_message(tid).map_err(errno)?;
            uaccess::write_bytes(data, &message.to_le_bytes())?;
            Ok(0)
        }
        GET_SIGNAL => {
            let found = process::trace_signal(tid);
            let (signal, cause) = found.map_err(|err| match err {
                TraceError::Invalid => EINVAL,
                err => errno(err),
            })?;
            uaccess::write_bytes(data, &signals::siginfo(signal, cause))?;
            Ok(0)
        }
        GET_MASK | SET_MASK => {
            if addr != 8 {
                return Err(EINVAL);
            }
            let new = match request {
                SET_MASK => Some(signals::read_mask(data, addr)?),
                _ => None,
            };
            let old = process::trace_mask(tid, new).map_err(errno)?;
            if new.is_none() {
                uaccess::write_bytes(data, &signals::mask_for_program(old).to_le_bytes())?;
            }
            Ok(0)
        }
        GET_CALL => call_information(tid, addr, data),
        _ => {
            registers(tid)?;
            Err(EIO)
        }
    }
}

/// Copies between the buffers of the caller and those of another process.
pub(super) fn copy_memory(
    pid: i64,
    (own, own_count): (usize, usize),
    (other, other_count): (usize, usize),
    flags: u64,
    is_write: bool,
) -> Result<u64, i64> {
    if flags != 0 {
        return Err(EINVAL);
    }
    let own = files::read_iovecs(own, own_count)?;
    let other = files::read_iovecs(other, other_count)?;
    let pid = u64::try_from(pid).map_err(|_| ESRCH)?;
    let memory = process::memory_of(pid).map_err(errno)?;
    let mut done = 0;
    let mut own = own.into_iter();
    let (mut place, mut room) = (0, 0);
    for (mut addr, mut left) in other {
        while left > 0 {
            while room == 0 {
                let Some(next) = own.next() else {
                    return Ok(done);
                };
                (place, room) = next;
            }
            let len = left.min(room);
            let count = match copy_part(&memory, place, addr, len, is_write) {
                Ok(count) => count,
                Err(err) if done == 0 => return Err(err),
                Err(_) => return Ok(done),
            };
            done += count as u64;
            if count < len {
                return Ok(done);
            }
            (addr, left) = (addr + len, left - len);
            (place, room) = (place + len, room - len);
        }
    }
    Ok(done)
}

/// Returns how much could be copied, or an error if that is nothing.
fn copy_part(
    memory: &Arc<Memory>,
    own: usize,
    other: usize,
    len: usize,
    is_write: bool,
) -> Result<usize, i64> {
    let mut buffer = uaccess::zeroed(len.min(PART))?;
    let mut done = 0;
    while done < len {
        // Up to the end of a page, so that all before one that is missing gets copied.
        let count = memory.whole_part(other.wrapping_add(done), buffer.len().min(len - done));
        let part = &mut buffer[..count];
        let (own, other) = (own.wrapping_add(done), other.wrapping_add(done));
        let result = if is_write {
            uaccess::read_bytes(own, part)
                .map_err(i64::from)
                .and_then(|()| memory.write(other, part).map_err(|_| EFAULT))
        } else {
            memory
                .read(other, part)
                .map_err(|_| EFAULT)
                .and_then(|()| uaccess::write_bytes(own, part).map_err(i64::from))
        };
        match result {
            Ok(()) => done += count,
            Err(err) if done == 0 => return Err(err),
            Err(_) => return Ok(done),
        }
    }
    Ok(done)
}

/// Runs a call of a program that another one watches: that one hears of its begin and its end.
pub(super) fn watched_call(
    frame: &mut TrapFrame,
    run: impl FnOnce(&mut TrapFrame) -> Option<signals::Restart>,
) -> Option<signals::Restart> {
    let mut call = frame.rax;
    let restart = match process::stop_before_call(frame, &mut call) {
        process::CallStart::Do => run(frame),
        process::CallStart::Skip => None,
    };
    stop_at_end(frame, call, restart)
}

/// The same for a call that has begun before anybody watched.
pub(super) fn stop_at_end(
    frame: &mut TrapFrame,
    call: u64,
    restart: Option<signals::Restart>,
) -> Option<signals::Restart> {
    if !process::stops_at_calls() {
        return restart;
    }
    let restarts = process::stop_after_call(frame, call, restart.is_some());
    restart.filter(|_| restarts)
}
