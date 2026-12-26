//! Checks `ptrace`, with which one program watches and changes another one, and the other ways to
//! its memory.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::{format, vec, vec::Vec};
use core::{
    arch::{asm, global_asm},
    ptr,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};
use ristux_userland::{
    checks::{Checks, exited, millis, sleep, spawn, wait},
    installer_support as inst, sys,
};

const EPERM: isize = -1;
const ESRCH: isize = -3;
const EIO: isize = -5;
const ECHILD: isize = -10;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOSYS: isize = -38;

const GETPID: usize = 39;
const VFORK: usize = 58;
const EXIT_GROUP: usize = 231;
const PTRACE: usize = 101;
const GETPPID: usize = 110;
const PROCESS_VM_READV: usize = 310;
const PROCESS_VM_WRITEV: usize = 311;

const TRACEME: usize = 0;
const PEEK: usize = 1;
const PEEK_USER: usize = 3;
const POKE: usize = 4;
const POKE_USER: usize = 6;
const CONT: usize = 7;
const KILL: usize = 8;
const STEP: usize = 9;
const GET_REGISTERS: usize = 12;
const SET_REGISTERS: usize = 13;
const GET_FPU: usize = 14;
const SET_FPU: usize = 15;
const ATTACH: usize = 16;
const DETACH: usize = 17;
const TO_CALL: usize = 24;
const SET_OPTIONS: usize = 0x4200;
const GET_MESSAGE: usize = 0x4201;
const GET_SIGNAL: usize = 0x4202;
const GET_SET: usize = 0x4204;
const SET_SET: usize = 0x4205;
const SEIZE: usize = 0x4206;
const INTERRUPT: usize = 0x4207;
const LISTEN: usize = 0x4208;
const GET_MASK: usize = 0x420a;
const SET_MASK: usize = 0x420b;
const GET_CALL: usize = 0x420e;

const MARK_CALLS: usize = 1;
const TELL_FORK: usize = 2;
const TELL_VFORK: usize = 4;
const TELL_CLONE: usize = 8;
const TELL_EXEC: usize = 16;
const TELL_VFORK_DONE: usize = 32;
const END_WITH_ME: usize = 1 << 20;

const SIGHUP: u8 = 1;
const SIGTRAP: u8 = 5;
const SIGKILL: u8 = 9;
const SIGUSR1: u8 = 10;
const SIGUSR2: u8 = 12;
const SIGCHLD: u8 = 17;
const SIGCONT: u8 = 18;
const SIGSTOP: u8 = 19;
const SIGURG: u8 = 23;

const WNOHANG: i32 = 1;
const WALL: i32 = 0x4000_0000;
/// Places in `user_regs_struct`
const RAX: usize = 10;
const RDI: usize = 14;
const CALL: usize = 15;
const RIP: usize = 16;
const RSP: usize = 19;

const USER: u32 = 1000;

static VALUE: AtomicU64 = AtomicU64::new(0x1122_3344_5566_7788);
static GOT: AtomicU32 = AtomicU32::new(0);

// Two instructions that a breakpoint can replace, and an end.
global_asm!(
    ".globl traced_code",
    "traced_code:",
    "mov eax, 7",
    "add eax, 1",
    "ret"
);
unsafe extern "C" {
    fn traced_code() -> i32;
}

fn call(number: usize, args: [usize; 6]) -> isize {
    let result;
    // SAFETY: the checks only pass addresses that are theirs, or that the kernel must refuse.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") number => result,
            in("rdi") args[0],
            in("rsi") args[1],
            in("rdx") args[2],
            in("r10") args[3],
            in("r8") args[4],
            in("r9") args[5],
            lateout("rcx") _,
            lateout("r11") _,
        );
    }
    result
}

fn trace(request: usize, pid: isize, addr: usize, data: usize) -> isize {
    call(PTRACE, [request, pid as usize, addr, data, 0, 0])
}

fn peek(pid: isize, addr: usize) -> Result<u64, isize> {
    let mut word = 0u64;
    match trace(PEEK, pid, addr, ptr::from_mut(&mut word) as usize) {
        0 => Ok(word),
        err => Err(err),
    }
}

fn registers(pid: isize) -> [u64; 27] {
    let mut all = [0; 27];
    let _ = trace(GET_REGISTERS, pid, 0, ptr::from_mut(&mut all) as usize);
    all
}

fn set_registers(pid: isize, all: &[u64; 27]) -> isize {
    trace(SET_REGISTERS, pid, 0, ptr::from_ref(all) as usize)
}

/// The status of the next stop or end.
fn next(pid: isize) -> i32 {
    match wait(pid, WALL) {
        (found, status) if found == pid => status,
        (err, _) => err as i32,
    }
}

fn goes_on(pid: isize, request: usize, signal: u8) -> i32 {
    match trace(request, pid, 0, signal.into()) {
        0 => next(pid),
        err => err as i32,
    }
}

const fn stopped(signal: u8) -> i32 {
    (signal as i32) << 8 | 0x7f
}

const fn event(number: i32, signal: u8) -> i32 {
    number << 16 | stopped(signal)
}

const AT_CALL: i32 = stopped(SIGTRAP | 0x80);

/// Number, error, code, and what follows
fn signal_of(pid: isize) -> [i32; 8] {
    let mut info = [0i32; 32];
    let _ = trace(GET_SIGNAL, pid, 0, ptr::from_mut(&mut info) as usize);
    [0, 1, 2, 3, 4, 5, 6, 7].map(|index| info[index])
}

fn message(pid: isize) -> isize {
    let mut message = 0u64;
    match trace(GET_MESSAGE, pid, 0, ptr::from_mut(&mut message) as usize) {
        0 => message as isize,
        err => err,
    }
}

/// A child that has stopped because it wants to be watched.
fn watched(run: impl FnOnce() -> i32) -> isize {
    let pid = spawn(|| {
        if trace(TRACEME, 0, 0, 0) != 0 {
            return 99;
        }
        let _ = sys::kill(sys::getpid(), SIGSTOP);
        run()
    });
    let _ = next(pid);
    pid
}

fn end(pid: isize) {
    let _ = sys::kill(pid, SIGKILL);
    while wait(pid, WALL).0 == pid {}
}

extern "C" fn note(signal: i32) {
    GOT.fetch_or(1 << signal, Ordering::SeqCst);
}

fn catch(signal: u8) {
    let _ = sys::rt_sigaction(signal.into(), note as *const () as usize);
}

fn got() -> i32 {
    GOT.swap(0, Ordering::SeqCst) as i32
}

fn check_errors(checks: &mut Checks) {
    checks.is("nobody", trace(ATTACH, 999_999, 0, 0), ESRCH);
    checks.is("a wrong number", trace(ATTACH, -1, 0, 0), ESRCH);
    checks.is("itself", trace(ATTACH, sys::getpid(), 0, 0), EPERM);
    checks.is("init", trace(ATTACH, 1, 0, 0), EPERM);
    let child = spawn(|| {
        let _ = sleep(5000);
        0
    });
    for (name, request) in [
        ("go on", CONT),
        ("registers", GET_REGISTERS),
        ("detach", DETACH),
    ] {
        checks.is(
            &format!("{name} without a stop"),
            trace(request, child, 0, 0),
            ESRCH,
        );
    }
    checks.is("a wrong option", trace(SEIZE, child, 0, 1 << 30), EINVAL);
    checks.is("a wrong address", trace(SEIZE, child, 1, 0), EIO);
    checks.is("seize", trace(SEIZE, child, 0, 0), 0);
    checks.is("again", trace(SEIZE, child, 0, 0), EPERM);
    checks.is("it runs", trace(CONT, child, 0, 0), ESRCH);
    checks.is("nothing to hear", wait(child, WALL | WNOHANG).0, 0);
    end(child);

    let child = watched(|| 0);
    checks.is("a wrong signal", trace(CONT, child, 0, 200), EIO);
    checks.is("a wrong request", trace(0x5000, child, 0, 0), EIO);
    checks.is(
        "wrong options",
        trace(SET_OPTIONS, child, 0, 1 << 30),
        EINVAL,
    );
    checks.is(
        "a place for registers",
        trace(GET_REGISTERS, child, 0, 8),
        EFAULT,
    );
    checks.is(
        "a wrong set",
        trace(GET_SET, child, 77, [0usize; 2].as_ptr() as usize),
        EINVAL,
    );
    checks.is(
        "an empty address",
        peek(child, 0x10).unwrap_or_else(|err| err as u64) as isize,
        EIO,
    );
    checks.is("to write there", trace(POKE, child, 0x10, 1), EIO);
    checks.is(
        "a mask of a wrong size",
        trace(GET_MASK, child, 4, 0),
        EINVAL,
    );
    checks.is("listen", trace(LISTEN, child, 0, 0), EIO);
    checks.is("interrupt", trace(INTERRUPT, child, 0, 0), EIO);
    let mut all = registers(child);
    for (name, index, value) in [
        ("an instruction", RIP, 0xffff_8000_0000_0000),
        ("a stack", RSP, 0x8000_0000_0000_0000),
        ("rights", 17, 8),
        ("memory of a thread", 21, 0xffff_ffff_8000_0000),
        ("other memory of a thread", 22, 0x1234_0000_0000_0000),
    ] {
        let old = core::mem::replace(&mut all[index], value);
        checks.is(
            &format!("{name} of the kernel"),
            set_registers(child, &all),
            EIO,
        );
        all[index] = old;
    }
    all[18] |= 0x3000 | 0x200;
    checks.is("flags", set_registers(child, &all), 0);
    checks.is(
        "only harmless ones",
        (registers(child)[18] & 0x3000) as isize,
        0,
    );
    checks.is(
        "it ends",
        goes_on(child, CONT, 0) as isize,
        exited(0) as isize,
    );
    checks.is("it is gone", wait(child, WALL).0, ECHILD);
}

fn check_memory(checks: &mut Checks) {
    let value = VALUE.as_ptr() as usize;
    let code = traced_code as *const () as usize;
    let child = watched(|| {
        // SAFETY: this only adds two numbers.
        let sum = unsafe { traced_code() };
        sum + i32::from(VALUE.load(Ordering::SeqCst) == 5) * 100
    });
    let info = signal_of(child);
    checks.is("a stop is a signal", info[0] as isize, SIGSTOP as isize);
    checks.is("from itself", info[4] as isize, child);
    checks.that("read", peek(child, value) == Ok(0x1122_3344_5566_7788));
    checks.is("write", trace(POKE, child, value, 5), 0);
    checks.that("it has changed", peek(child, value) == Ok(5));
    checks.is(
        "but not here",
        (VALUE.load(Ordering::SeqCst) & 0xffff) as isize,
        0x7788,
    );

    let old = peek(child, code).unwrap_or(0);
    checks.is(
        "a breakpoint",
        trace(POKE, child, code, (old & !0xff | 0xcc) as usize),
        0,
    );
    // SAFETY: as above.
    checks.is("not in this program", unsafe { traced_code() } as isize, 8);
    checks.is(
        "it gets there",
        goes_on(child, CONT, 0) as isize,
        stopped(SIGTRAP) as isize,
    );
    let info = signal_of(child);
    checks.that("by the instruction", info[..3] == [SIGTRAP.into(), 0, 0x80]);
    let mut all = registers(child);
    checks.is("behind it", all[RIP] as isize - code as isize, 1);
    let _ = trace(POKE, child, code, old as usize);
    all[RIP] = code as u64;
    checks.is("back", set_registers(child, &all), 0);
    checks.is(
        "one step",
        goes_on(child, STEP, 0) as isize,
        stopped(SIGTRAP) as isize,
    );
    checks.is("its reason", signal_of(child)[2] as isize, 2);
    let mut all = registers(child);
    checks.is("the next instruction", all[RIP] as isize - code as isize, 5);
    checks.is("what it did", all[RAX] as isize, 7);
    all[RAX] = 40;
    let _ = set_registers(child, &all);
    checks.is(
        "another step",
        goes_on(child, STEP, 0) as isize,
        stopped(SIGTRAP) as isize,
    );
    let mut word = 0u64;
    let place = ptr::from_mut(&mut word) as usize;
    checks.is("one register", trace(PEEK_USER, child, RAX * 8, place), 0);
    checks.is("its value", word as isize, 41);
    checks.is("another value", trace(POKE_USER, child, RAX * 8, 42), 0);
    checks.is("a wrong place", trace(PEEK_USER, child, 3, place), EIO);
    checks.is("a far one", trace(PEEK_USER, child, 4096, place), EIO);
    let all_done = goes_on(child, CONT, 0);
    checks.is(
        "the program has noticed",
        all_done as isize,
        exited(142) as isize,
    );

    let child = watched(|| {
        let _ = sleep(1);
        0
    });
    let mut bytes = [0u8; 8];
    let path = inst::cstr(format!("/proc/{child}/mem").as_bytes());
    let file = sys::open(path.as_ptr(), 2, 0) as i32;
    checks.is(
        "a file with the memory",
        sys::pread64(file, &mut bytes, value as i64),
        8,
    );
    checks.that(
        "its contents",
        u64::from_le_bytes(bytes) == 0x1122_3344_5566_7788,
    );
    checks.is("write there", sys::pwrite64(file, &[1], value as i64), 1);
    checks.that("a byte", peek(child, value) == Ok(0x1122_3344_5566_7701));
    checks.is("also code", sys::pwrite64(file, &[0x90], code as i64), 1);
    checks.is("nothing there", sys::pread64(file, &mut bytes, 16), EIO);
    let status = inst::read_file(format!("/proc/{child}/status").as_bytes()).unwrap_or_default();
    let line = format!("\nTracerPid:\t{}\n", sys::getpid());
    let has_line = status
        .windows(line.len())
        .any(|part| part == line.as_bytes());
    checks.that("who watches", has_line);
    end(child);
    checks.is(
        "the memory of nobody",
        sys::pread64(file, &mut bytes, value as i64),
        -2,
    );
    let _ = sys::close(file);
}

fn check_other_memory(checks: &mut Checks) {
    let page = 4096;
    let area = sys::mmap(0, 4 * page, 3, 0x22, -1, 0) as usize;
    // SAFETY: the area is new and belongs to this function.
    let own = unsafe { core::slice::from_raw_parts_mut(area as *mut u8, 4 * page) };
    for (index, byte) in own.iter_mut().enumerate() {
        *byte = index as u8;
    }
    let child = spawn(|| {
        let _ = sys::munmap(area + 2 * page, page);
        let _ = sleep(10_000);
        0
    });
    let _ = sleep(100);
    let copy =
        |number: usize, pid: isize, own: &[(usize, usize)], other: &[(usize, usize)], flags| {
            call(
                number,
                [
                    pid as usize,
                    own.as_ptr() as usize,
                    own.len(),
                    other.as_ptr() as usize,
                    other.len(),
                    flags,
                ],
            )
        };
    let mut result = vec![0u8; 3 * page];
    let at = result.as_mut_ptr() as usize;
    let read = |own: &[(usize, usize)], other: &[(usize, usize)]| {
        copy(PROCESS_VM_READV, child, own, other, 0)
    };
    let parts = [(at, 10), (at + 100, 0), (at + 10, 5000)];
    checks.is(
        "several parts",
        read(&parts, &[(area + 1, 3), (area + 4, 4000)]),
        4003,
    );
    checks.that(
        "in order",
        (0..4003).all(|index| result[index] == (index + 1) as u8),
    );
    checks.is(
        "up to a gap",
        read(&[(at, 3 * page)], &[(area + 100, 3 * page)]),
        8092,
    );
    checks.is(
        "only a gap",
        read(&[(at, 8)], &[(area + 2 * page, 8)]),
        EFAULT,
    );
    checks.is("no room", read(&[(8, 8)], &[(area, 8)]), EFAULT);
    checks.is("nothing", read(&[], &[(area, 8)]), 0);
    let write = |pid, flags| copy(PROCESS_VM_WRITEV, pid, &[(at, 4)], &[(area + 4, 4)], flags);
    result[..4].copy_from_slice(b"new!");
    checks.is("write", write(child, 0), 4);
    checks.is("read it", read(&[(at + 50, 4)], &[(area + 4, 4)]), 4);
    checks.that("it is new", &result[50..54] == b"new!");
    checks.is("not here", own[4] as isize, 4);
    let code = traced_code as *const () as usize;
    let to_code = copy(PROCESS_VM_WRITEV, child, &[(at, 1)], &[(code, 1)], 0);
    checks.is("not code", to_code, EFAULT);
    checks.is("wrong flags", write(child, 1), EINVAL);
    checks.is("nobody", write(999_999, 0), ESRCH);
    end(child);
    let _ = sys::munmap(area, 4 * page);
}

fn check_calls(checks: &mut Checks) {
    let pid = watched(|| {
        let first = call(GETPID, [1, 2, 3, 4, 5, 6]) == sys::getppid();
        let second = call(GETPID, [0; 6]) == 1234;
        let third = call(GETPID, [0; 6]) == 77;
        i32::from(first) + i32::from(second) * 2 + i32::from(third) * 4
    });
    let information = |pid| {
        let mut words = [0u64; 11];
        let place = ptr::from_mut(&mut words) as usize;
        let len = trace(GET_CALL, pid, 88, place);
        (len, words)
    };
    checks.is("no call", information(pid).0, 24);
    checks.is("options", trace(SET_OPTIONS, pid, 0, MARK_CALLS), 0);
    checks.is(
        "a call",
        goes_on(pid, TO_CALL, 0) as isize,
        AT_CALL as isize,
    );
    let (len, words) = information(pid);
    checks.that("its begin", len == 80 && words[0] == 0xc000_003e_0000_0001);
    checks.that(
        "what it is",
        words[3..10] == [GETPID as u64, 1, 2, 3, 4, 5, 6],
    );
    let mut all = registers(pid);
    checks.that("where", words[1..3] == [all[RIP], all[RSP]]);
    checks.is("no result yet", all[RAX] as isize, ENOSYS);
    checks.is("its number", all[CALL] as isize, GETPID as isize);
    all[CALL] = GETPPID as u64;
    checks.is("another one", set_registers(pid, &all), 0);
    checks.is(
        "the end",
        goes_on(pid, TO_CALL, 0) as isize,
        AT_CALL as isize,
    );
    let (len, words) = information(pid);
    checks.that(
        "said so",
        len == 33 && words[0] as u8 == 2 && words[4] as u8 == 0,
    );
    checks.is("the result", words[3] as isize, sys::getpid());
    checks.is("the reason", signal_of(pid)[2] as isize, 0x85);

    // The child asks for its parent.
    let _ = (goes_on(pid, TO_CALL, 0), goes_on(pid, TO_CALL, 0));
    let _ = (goes_on(pid, TO_CALL, 0), goes_on(pid, TO_CALL, 0));
    let mut all = registers(pid);
    checks.is("the second", all[RAX] as isize, pid);
    all[RAX] = 1234;
    let _ = set_registers(pid, &all);
    let _ = goes_on(pid, TO_CALL, 0);
    let mut all = registers(pid);
    all[CALL] = u64::MAX;
    let _ = set_registers(pid, &all);
    let _ = goes_on(pid, TO_CALL, 0);
    let mut all = registers(pid);
    checks.is("one that is not done", all[RAX] as isize, ENOSYS);
    all[RAX] = 77;
    let _ = set_registers(pid, &all);
    let _ = goes_on(pid, TO_CALL, 0);
    let all = registers(pid);
    checks.that(
        "the last one",
        [all[CALL], all[RDI]] == [EXIT_GROUP as u64, 7],
    );
    checks.is(
        "all were changed",
        goes_on(pid, CONT, 0) as isize,
        exited(7) as isize,
    );

    let pid = watched(|| {
        let start = millis();
        let is_done = sleep(300) == 0;
        i32::from(is_done && millis() - start >= 300)
    });
    let _ = (goes_on(pid, TO_CALL, 0), goes_on(pid, TO_CALL, 0));
    let _ = goes_on(pid, TO_CALL, 0);
    let _ = trace(TO_CALL, pid, 0, 0);
    let _ = sleep(50);
    let _ = sys::kill(pid, SIGURG);
    checks.is(
        "a call is interrupted",
        next(pid) as isize,
        stopped(SIGTRAP) as isize,
    );
    checks.that("and says so", (registers(pid)[RAX] as i64) < -511);
    let is_signal = goes_on(pid, TO_CALL, 0);
    checks.is("by a signal", is_signal as isize, stopped(SIGURG) as isize);
    checks.is(
        "it begins again",
        goes_on(pid, TO_CALL, 0) as isize,
        stopped(SIGTRAP) as isize,
    );
    checks.is(
        "and takes no longer",
        goes_on(pid, CONT, 0) as isize,
        exited(1) as isize,
    );
}

fn check_signals(checks: &mut Checks) {
    let pid = watched(|| {
        catch(SIGUSR1);
        catch(SIGUSR2);
        let me = sys::getpid();
        let mut sum = 0;
        for (index, expected) in [0, 1 << SIGUSR1, 1 << SIGUSR2].into_iter().enumerate() {
            let _ = sys::kill(me, SIGUSR1);
            sum += i32::from(got() == expected) << index;
        }
        // It would do nothing with this one.
        let _ = sys::kill(me, SIGURG);
        let mask = 1u64 << (SIGHUP - 1);
        let mut old = 0;
        let _ = sys::kill(me, SIGURG);
        let _ = sys::rt_sigprocmask(2, ptr::null(), &mut old, 8);
        sum + (i32::from(old == mask) << 3)
    });
    checks.is(
        "a signal",
        goes_on(pid, CONT, 0) as isize,
        stopped(SIGUSR1) as isize,
    );
    checks.is("from whom", signal_of(pid)[4] as isize, pid);
    checks.is(
        "kept away",
        goes_on(pid, CONT, 0) as isize,
        stopped(SIGUSR1) as isize,
    );
    checks.is(
        "passed on",
        goes_on(pid, CONT, SIGUSR1) as isize,
        stopped(SIGUSR1) as isize,
    );
    checks.is(
        "another",
        goes_on(pid, CONT, SIGUSR2) as isize,
        stopped(SIGURG) as isize,
    );
    checks.is(
        "an ignored one",
        goes_on(pid, CONT, SIGURG) as isize,
        stopped(SIGURG) as isize,
    );
    let mut mask = 1u64 << (SIGHUP - 1);
    let place = ptr::from_mut(&mut mask) as usize;
    checks.is("block one", trace(SET_MASK, pid, 8, place), 0);
    mask = 0;
    checks.is("which ones", trace(GET_MASK, pid, 8, place), 0);
    checks.is("that one", mask as isize, 1);
    checks.is(
        "the program knows",
        goes_on(pid, CONT, 0) as isize,
        exited(15) as isize,
    );

    let pid = watched(|| 0);
    let ended = goes_on(pid, CONT, SIGHUP);
    checks.is("a deadly one", ended as isize, SIGHUP as isize);
    let pid = watched(|| 0);
    let _ = sys::kill(pid, SIGKILL);
    checks.is(
        "nobody stops this one",
        next(pid) as isize,
        SIGKILL as isize,
    );
    let pid = watched(|| 0);
    checks.is(
        "the old way",
        goes_on(pid, KILL, 0) as isize,
        SIGKILL as isize,
    );
}

/// The registers of vectors, before and after the other program changes them.
fn check_vectors(checks: &mut Checks) {
    let pid = watched(|| {
        let (mut low, mut high): (u64, u64) = (0x1111, 0x2222);
        // SAFETY: this only uses registers.
        unsafe {
            asm!(
                "movq xmm3, {low}",
                "movq xmm4, {high}",
                "int3",
                "movq {low}, xmm3",
                "movq {high}, xmm4",
                low = inout(reg) low,
                high = inout(reg) high,
                out("xmm3") _,
                out("xmm4") _,
            );
        }
        i32::from(low == 0x3333) + i32::from(high == 0x4444) * 2
    });
    let _ = goes_on(pid, CONT, 0);
    /// Where the registers of SSE begin, and which ones are used here.
    const THIRD: usize = 160 + 3 * 16;
    const FOURTH: usize = THIRD + 16;
    let mut old = [0u8; 512];
    checks.is(
        "old form",
        trace(GET_FPU, pid, 0, old.as_mut_ptr() as usize),
        0,
    );
    checks.that("a register", old[THIRD..THIRD + 3] == [0x11, 0x11, 0]);
    old[THIRD..THIRD + 2].fill(0x33);
    checks.is(
        "change it",
        trace(SET_FPU, pid, 0, old.as_ptr() as usize),
        0,
    );
    let mut new = [0u8; 4096];
    let mut part = [new.as_mut_ptr() as usize, new.len()];
    let place = part.as_mut_ptr() as usize;
    checks.is("new form", trace(GET_SET, pid, 0x202, place), 0);
    checks.that("its size", (512 + 64..=4096).contains(&part[1]));
    checks.that("both", new[THIRD] == 0x33 && new[FOURTH] == 0x22);
    checks.that("what there is", new[464] & 3 == 3);
    new[FOURTH..FOURTH + 2].fill(0x44);
    checks.is("change that", trace(SET_SET, pid, 0x202, place), 0);
    let mut general = [0u64; 27];
    let mut part = [general.as_mut_ptr() as usize, 216];
    let place = part.as_mut_ptr() as usize;
    checks.is("the others as a set", trace(GET_SET, pid, 1, place), 0);
    checks.that("are the same", general == registers(pid) && part[1] == 216);
    checks.is("set them", trace(SET_SET, pid, 1, place), 0);
    checks.is(
        "the program has both",
        goes_on(pid, CONT, 0) as isize,
        exited(3) as isize,
    );
}

fn check_new_ones(checks: &mut Checks) {
    let run = || {
        let first = sys::fork();
        if first == 0 {
            return 3;
        }
        let _ = wait(first, 0);
        let program = b"/bin/true\0";
        let args = [program.as_ptr(), ptr::null()];
        // SAFETY: the child only starts a program, or ends.
        let second = unsafe {
            let pid: isize;
            asm!(
                "syscall",
                "test rax, rax",
                "jnz 2f",
                "mov eax, 59",
                "syscall",
                "mov edi, 9",
                "mov eax, 231",
                "syscall",
                "2:",
                inlateout("rax") VFORK => pid,
                in("rdi") program.as_ptr(),
                in("rsi") args.as_ptr(),
                in("rdx") args.as_ptr().add(1),
                lateout("rcx") _,
                lateout("r11") _,
            );
            pid
        };
        wait(second, 0).1
    };
    let options = TELL_FORK | TELL_VFORK | TELL_VFORK_DONE | TELL_EXEC | TELL_CLONE;
    for is_seized in [false, true] {
        checks.place = if is_seized { "seized" } else { "asked" };
        let pid = if is_seized {
            let pid = spawn(|| {
                let _ = sleep(100);
                run()
            });
            checks.is("seize", trace(SEIZE, pid, 0, options), 0);
            pid
        } else {
            let pid = watched(run);
            let _ = trace(SET_OPTIONS, pid, 0, options);
            let _ = trace(CONT, pid, 0, 0);
            pid
        };
        let first_stop = match is_seized {
            true => event(128, SIGTRAP),
            false => stopped(SIGSTOP),
        };
        checks.is("fork", next(pid) as isize, event(1, SIGTRAP) as isize);
        let child = message(pid);
        checks.that("its number", child > pid);
        checks.is("the child stops", next(child) as isize, first_stop as isize);
        checks.is("at its begin", registers(child)[RAX] as isize, 0);
        checks.is("it runs", trace(CONT, child, 0, 0), 0);
        let _ = trace(CONT, pid, 0, 0);
        checks.is("it ends", next(child) as isize, exited(3) as isize);
        checks.is(
            "the parent hears it",
            next(pid) as isize,
            stopped(SIGCHLD) as isize,
        );
        let vfork = goes_on(pid, CONT, 0);
        checks.is("vfork", vfork as isize, event(2, SIGTRAP) as isize);
        let child = message(pid);
        checks.is(
            "that child stops",
            next(child) as isize,
            first_stop as isize,
        );
        let _ = trace(CONT, pid, 0, 0);
        checks.is(
            "exec",
            goes_on(child, CONT, 0) as isize,
            event(4, SIGTRAP) as isize,
        );
        checks.is("the number before", message(child), child);
        checks.is(
            "the parent goes on",
            next(pid) as isize,
            event(5, SIGTRAP) as isize,
        );
        checks.is("after which one", message(pid), child);
        let _ = trace(CONT, pid, 0, 0);
        checks.is(
            "the end of it",
            goes_on(child, CONT, 0) as isize,
            exited(0) as isize,
        );
        checks.is(
            "another signal",
            next(pid) as isize,
            stopped(SIGCHLD) as isize,
        );
        checks.is(
            "the end",
            goes_on(pid, CONT, 0) as isize,
            exited(0) as isize,
        );
    }
    checks.place = "";
    let program = b"/bin/false\0";
    let child = watched(|| {
        let args = [program.as_ptr(), ptr::null()];
        sys::execve(program.as_ptr(), args.as_ptr(), args[1..].as_ptr()) as i32
    });
    checks.is(
        "without options",
        goes_on(child, CONT, 0) as isize,
        stopped(SIGTRAP) as isize,
    );
    checks.is(
        "it runs",
        goes_on(child, CONT, 0) as isize,
        exited(1) as isize,
    );
}

fn check_stops(checks: &mut Checks) {
    let run = || {
        let start = millis();
        let _ = sleep(400);
        i32::from(millis() - start >= 400)
    };
    let pid = spawn(run);
    let _ = sleep(50);
    let _ = trace(SEIZE, pid, 0, 0);
    checks.is("interrupt", trace(INTERRUPT, pid, 0, 0), 0);
    checks.is("it stops", next(pid) as isize, event(128, SIGTRAP) as isize);
    checks.is("it goes on", trace(CONT, pid, 0, 0), 0);
    let _ = sys::kill(pid, SIGSTOP);
    checks.is("a signal", next(pid) as isize, stopped(SIGSTOP) as isize);
    let group = goes_on(pid, CONT, SIGSTOP);
    checks.is(
        "the whole process",
        group as isize,
        event(128, SIGSTOP) as isize,
    );
    checks.is(
        "no information",
        trace(GET_SIGNAL, pid, 0, [0u8; 128].as_ptr() as usize),
        EINVAL,
    );
    checks.is("listen", trace(LISTEN, pid, 0, 0), 0);
    checks.is("it stays", wait(pid, WALL | WNOHANG).0, 0);
    checks.is("no registers now", trace(PEEK_USER, pid, 0, 0), ESRCH);
    let _ = sys::kill(pid, SIGCONT);
    checks.is("news", next(pid) as isize, event(128, SIGTRAP) as isize);
    checks.is(
        "the reason",
        goes_on(pid, CONT, 0) as isize,
        stopped(SIGCONT) as isize,
    );
    checks.is(
        "its sleep was long enough",
        goes_on(pid, CONT, 0) as isize,
        exited(1) as isize,
    );

    let pid = spawn(run);
    let _ = sleep(50);
    checks.is("attach", trace(ATTACH, pid, 0, 0), 0);
    checks.is(
        "with a signal",
        next(pid) as isize,
        stopped(SIGSTOP) as isize,
    );
    checks.is("detach", trace(DETACH, pid, 0, 0), 0);
    checks.is("nobody watches", trace(CONT, pid, 0, 0), ESRCH);
    checks.is("attach again", trace(ATTACH, pid, 0, 0), 0);
    let _ = next(pid);
    let _ = trace(DETACH, pid, 0, 0);
    checks.is("it is as before", next(pid) as isize, exited(1) as isize);

    // Another process watches a child of this one.
    let pid = spawn(run);
    let end = |options| {
        spawn(move || {
            let _ = trace(SEIZE, pid, 0, options);
            let _ = trace(INTERRUPT, pid, 0, 0);
            i32::from(next(pid) == event(128, SIGTRAP))
        })
    };
    let other = end(0);
    checks.is("it has stopped", next(other) as isize, exited(1) as isize);
    checks.is("it goes on without", next(pid) as isize, exited(1) as isize);
    let pid = spawn(run);
    let other = spawn(move || {
        let _ = trace(SEIZE, pid, 0, END_WITH_ME);
        0
    });
    let _ = next(other);
    checks.is("it ends with it", next(pid) as isize, SIGKILL as isize);
    let pid = spawn(run);
    let other = spawn(move || {
        let _ = trace(SEIZE, pid, 0, 0);
        i32::from(next(pid) == exited(1))
    });
    checks.is(
        "both hear of the end",
        next(pid) as isize,
        exited(1) as isize,
    );
    checks.is("the other, too", next(other) as isize, exited(1) as isize);

    let pid = watched(|| 0);
    let mut info = [0i32; 32];
    let _ = trace(TO_CALL, pid, 0, 0);
    const P_PID: usize = 1;
    const WAITID: usize = 247;
    const WSTOPPED_AND_EXITED: usize = 6;
    let place = info.as_mut_ptr() as usize;
    let found = call(
        WAITID,
        [P_PID, pid as usize, place, WSTOPPED_AND_EXITED, 0, 0],
    );
    checks.is("the other call to wait", found, 0);
    checks.that("what it says", [info[2], info[6]] == [4, SIGTRAP.into()]);
    let _ = goes_on(pid, CONT, 0);
}

fn check_rights(checks: &mut Checks) {
    let sleeper = |user: u32, is_private: bool| {
        let pid = spawn(move || {
            if user != 0 {
                let _ = (sys::setgid(user), sys::setuid(user));
                let _ = sys::prctl(4, [usize::from(!is_private), 0, 0, 0]);
            }
            let _ = sleep(10_000);
            0
        });
        let _ = sleep(50);
        pid
    };
    let (root, own) = (sleeper(0, false), sleeper(USER, false));
    let (other, private) = (sleeper(USER + 1, false), sleeper(USER, true));
    checks.is("root may watch all", trace(SEIZE, private, 0, 0), 0);
    let results = spawn(move || {
        let _ = (sys::setgid(USER), sys::setuid(USER));
        let is_refused = |pid| {
            let mut byte = 0u8;
            let own = [ptr::from_mut(&mut byte) as usize, 1];
            let there = [VALUE.as_ptr() as usize, 1];
            let args = [
                pid as usize,
                own.as_ptr() as usize,
                1,
                there.as_ptr() as usize,
                1,
                0,
            ];
            let path = inst::cstr(format!("/proc/{pid}/mem").as_bytes());
            let file = sys::open(path.as_ptr(), 0, 0);
            let has_file =
                file >= 0 && sys::pread64(file as i32, &mut [0], VALUE.as_ptr() as i64) == 1;
            let refused = [
                trace(SEIZE, pid, 0, 0) == EPERM,
                trace(ATTACH, pid, 0, 0) == EPERM,
                call(PROCESS_VM_READV, args) == EPERM,
                call(PROCESS_VM_WRITEV, args) == EPERM,
                !has_file,
            ];
            refused.iter().all(|it| *it)
        };
        let is_open = trace(SEIZE, own, 0, 0) == 0;
        i32::from(is_open)
            + i32::from(is_refused(root)) * 2
            + i32::from(is_refused(other)) * 4
            + i32::from(is_refused(private)) * 8
    });
    checks.is(
        "a user only their own",
        next(results) as isize,
        exited(15) as isize,
    );
    checks.is(
        "a new user is private",
        {
            let pid = spawn(|| {
                let before = sys::prctl(3, [0; 4]);
                let _ = sys::setuid(USER);
                (before * 2 + sys::prctl(3, [0; 4])) as i32
            });
            next(pid) as isize
        },
        exited(2) as isize,
    );
    checks.is("a wrong value", sys::prctl(4, [2, 0, 0, 0]), EINVAL);
    for pid in [root, own, other, private] {
        end(pid);
    }

    // A program whose rights come from its owner does not get them with somebody watching.
    let program = b"/tmp/trace_check_program\0";
    let path = &program[..program.len() - 1];
    let contents = inst::read_file(b"/bin/trace_check").unwrap_or_default();
    let _ = inst::write_file(path, &contents, 0o755);
    let _ = inst::chmod(path, 0o4755);
    let start = || {
        let args: Vec<_> = [program.as_ptr(), c"who".as_ptr().cast(), ptr::null()].into();
        sys::execve(program.as_ptr(), args.as_ptr(), args[2..].as_ptr()) as i32
    };
    let as_user = move || {
        let _ = (sys::setgid(USER), sys::setuid(USER));
        start()
    };
    checks.is(
        "the rights of a program",
        next(spawn(as_user)) as isize,
        exited(1) as isize,
    );
    let watched_by_user = spawn(move || {
        let _ = (sys::setgid(USER), sys::setuid(USER));
        let pid = watched(start);
        let _ = goes_on(pid, CONT, 0);
        i32::from(goes_on(pid, CONT, 0) == exited(0))
    });
    checks.is(
        "not when watched",
        next(watched_by_user) as isize,
        exited(1) as isize,
    );
    let _ = sys::unlink(program.as_ptr());
}

fn main(args: &[&[u8]]) -> i32 {
    if args.get(1) == Some(&&b"who"[..]) {
        return i32::from(sys::geteuid() == 0);
    }
    let is_verbose = args.get(1) == Some(&&b"verbose"[..]);
    let mut checks = Checks::new("trace_check", is_verbose);
    check_errors(&mut checks);
    check_memory(&mut checks);
    check_other_memory(&mut checks);
    check_calls(&mut checks);
    check_signals(&mut checks);
    check_vectors(&mut checks);
    check_new_ones(&mut checks);
    check_stops(&mut checks);
    check_rights(&mut checks);
    checks.finish()
}

ristux_userland::program_main!(main);
