//! Checks filters for system calls (`seccomp`), which programs such as browsers give themselves.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::{format, string::String, vec, vec::Vec};
use core::{
    arch::asm,
    ptr,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};
use ristux_userland::{
    checks::{Checks, sleep, spawn, wait},
    installer_support as inst, sys,
};

const ESRCH: isize = -3;
const ENOMEM: isize = -12;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOSYS: isize = -38;
const EOPNOTSUPP: isize = -95;

const GETPID: usize = 39;
const GETUID: usize = 102;
const GETPPID: usize = 110;
const PRCTL: usize = 157;
const SECCOMP: usize = 317;

const STRICT: usize = 0;
const FILTER: usize = 1;
const IS_AVAILABLE: usize = 2;
const FOR_ALL: usize = 1;

const KILL_PROCESS: u32 = 0x8000_0000;
const KILL_THREAD: u32 = 0;
const TRAP: u32 = 0x0003_0000;
const ERRNO: u32 = 0x0005_0000;
const NOTIFY: u32 = 0x7fc0_0000;
const TRACE: u32 = 0x7ff0_0000;
const LOG: u32 = 0x7ffc_0000;
const ALLOW: u32 = 0x7fff_0000;

const SIGSYS: i32 = 31;

/// Code, jump if true, jump if not, value
type Step = (u16, u8, u8, u32);

const LOAD: u16 = 0x20;
const IF_EQUAL: u16 = 0x15;
const ANSWER: u16 = 0x06;

#[repr(C)]
struct Instruction {
    code: u16,
    if_true: u8,
    if_false: u8,
    value: u32,
}

#[repr(C)]
struct Program {
    len: u16,
    steps: *const Instruction,
}

fn call(number: usize, args: [usize; 5]) -> isize {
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
            in("r9") 0usize,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }
    result
}

fn ask(number: usize) -> isize {
    call(number, [0; 5])
}

fn add_with(flags: usize, steps: &[Step]) -> isize {
    let steps: Vec<_> = steps
        .iter()
        .map(|&(code, if_true, if_false, value)| Instruction {
            code,
            if_true,
            if_false,
            value,
        })
        .collect();
    let program = Program {
        len: steps.len() as u16,
        steps: steps.as_ptr(),
    };
    let program = ptr::from_ref(&program) as usize;
    call(SECCOMP, [FILTER, flags, program, 0, 0])
}

fn add(steps: &[Step]) -> isize {
    add_with(0, steps)
}

/// Gives an answer for one call, and allows all others.
fn refuse(number: usize, answer: u32) -> isize {
    add(&[
        (LOAD, 0, 0, 0),
        (IF_EQUAL, 0, 1, number as u32),
        (ANSWER, 0, 0, answer),
        (ANSWER, 0, 0, ALLOW),
    ])
}

fn keep_rights() -> isize {
    call(PRCTL, [38, 1, 0, 0, 0])
}

/// The number of the signal that ended a child, or 100 and its status.
fn end_of(run: impl FnOnce() -> i32) -> isize {
    let (_, status) = wait(spawn(run), 0);
    match status & 0x7f {
        0 => 100 + (status >> 8 & 0xff) as isize,
        signal => signal as isize,
    }
}

fn check_errors(checks: &mut Checks) {
    checks.is("nothing at first", call(PRCTL, [21, 0, 0, 0, 0]), 0);
    checks.is("an unknown request", call(SECCOMP, [9, 0, 0, 0, 0]), EINVAL);
    checks.is(
        "an unknown flag",
        call(SECCOMP, [FILTER, 1 << 20, 0, 0, 0]),
        EINVAL,
    );
    checks.is(
        "somebody who decides",
        call(SECCOMP, [FILTER, 8, 0, 0, 0]),
        EINVAL,
    );
    checks.is("no address", call(SECCOMP, [FILTER, 0, 0, 0, 0]), EFAULT);
    checks.is("an unknown mode", call(PRCTL, [22, 3, 0, 0, 0]), EINVAL);
    checks.is(
        "strict with flags",
        call(SECCOMP, [STRICT, 1, 0, 0, 0]),
        EINVAL,
    );
    let program = Program {
        len: 1,
        steps: ptr::without_provenance(8),
    };
    let program = ptr::from_ref(&program) as usize;
    checks.is(
        "no instructions there",
        call(SECCOMP, [FILTER, 0, program, 0, 0]),
        EFAULT,
    );

    let end = (ANSWER, 0, 0, ALLOW);
    let load = (LOAD, 0, 0, 0);
    let wrong: [(&str, Vec<Step>); 14] = [
        ("nothing", vec![]),
        ("no end", vec![load]),
        ("too long", vec![end; 4097]),
        ("an unknown instruction", vec![(0x28, 0, 0, 0), end]),
        ("a remainder", vec![(0x94, 0, 0, 3), end]),
        ("data that is not there", vec![(LOAD, 0, 0, 64), end]),
        ("a part of a word", vec![(LOAD, 0, 0, 2), end]),
        ("a jump too far", vec![(0x05, 0, 0, 1), end]),
        ("a huge jump", vec![(0x05, 0, 0, u32::MAX), end]),
        ("a comparison", vec![(IF_EQUAL, 0, 1, 0), end]),
        ("division by zero", vec![(0x34, 0, 0, 0), end]),
        ("a long shift", vec![(0x64, 0, 0, 32), end]),
        ("memory without a value", vec![(0x60, 0, 0, 1), end]),
        ("a place that is not there", vec![(0x02, 0, 0, 16), end]),
    ];
    for (name, steps) in wrong {
        checks.is(name, add(&steps), EINVAL);
    }
    // Only one of two ways stores something.
    let sometimes = [
        load,
        (IF_EQUAL, 0, 1, 1),
        (0x02, 0, 0, 3),
        (0x60, 0, 0, 3),
        end,
    ];
    checks.is("a value on one way only", add(&sometimes), EINVAL);

    for (action, expected) in [
        (KILL_PROCESS, 0),
        (KILL_THREAD, 0),
        (TRAP, 0),
        (ERRNO, 0),
        (LOG, 0),
        (ALLOW, 0),
        (NOTIFY, EOPNOTSUPP),
        (TRACE, EOPNOTSUPP),
        (ALLOW + 1, EOPNOTSUPP),
    ] {
        let action = ptr::from_ref(&action) as usize;
        let found = call(SECCOMP, [IS_AVAILABLE, 0, action, 0, 0]);
        checks.is("whether an action exists", found, expected);
    }
    checks.is(
        "without an address",
        call(SECCOMP, [IS_AVAILABLE, 0, 0, 0, 0]),
        EFAULT,
    );
    checks.is("still nothing", call(PRCTL, [21, 0, 0, 0, 0]), 0);

    checks.in_child("a user", |checks| {
        let _ = sys::setuid(1000);
        // This is how browsers find out whether there are filters.
        checks.is("asks", call(PRCTL, [22, 2, 0, 0, 0]), EFAULT);
        let all = call(SECCOMP, [FILTER, FOR_ALL, 0, 0, 0]);
        checks.is("asks for all threads", all, EFAULT);
        checks.is("could keep rights", refuse(GETPPID, ERRNO | 7), EACCES);
        checks.is("gives them up", keep_rights(), 0);
        checks.is("and may", refuse(GETPPID, ERRNO | 7), 0);
        checks.is("which works", ask(GETPPID), -7);
    });
}

fn status_line(name: &str) -> String {
    let status = inst::read_file(b"/proc/self/status").unwrap_or_default();
    let status = String::from_utf8(status).unwrap_or_default();
    let line = status.lines().find_map(|line| line.strip_prefix(name));
    line.unwrap_or_default().trim().into()
}

fn check_answers(checks: &mut Checks) {
    checks.in_child("a filter", |checks| {
        checks.is("add it", refuse(GETPPID, ERRNO | 77), 0);
        checks.is("it refuses", ask(GETPPID), -77);
        checks.that("and only this", ask(GETPID) > 0);
        checks.is("the mode", call(PRCTL, [21, 0, 0, 0, 0]), 2);
        checks.that("in /proc", status_line("Seccomp:") == "2");
        checks.that("and one", status_line("Seccomp_filters:") == "1");
        checks.is("a child has it", end_of(|| -ask(GETPPID) as i32), 177);
        let found = end_of(|| {
            let args = [
                c"filter_check".as_ptr().cast(),
                c"ask".as_ptr().cast(),
                ptr::null(),
            ];
            let env = [ptr::null()];
            let path = c"/bin/filter_check".as_ptr().cast();
            sys::execve(path, args.as_ptr(), env.as_ptr()) as i32
        });
        checks.is("another program, too", found, 177);

        // The strictest one counts, and of equal ones the newest.
        checks.is("one that allows it", refuse(GETPPID, ALLOW), 0);
        checks.is("changes nothing", ask(GETPPID), -77);
        checks.is("a newer number", refuse(GETPPID, ERRNO | 78), 0);
        checks.is("counts", ask(GETPPID), -78);
        checks.that("three now", status_line("Seccomp_filters:") == "3");
        checks.is("a success", refuse(GETUID, ERRNO), 0);
        checks.is("is one", ask(GETUID), 0);
        checks.is("a huge number", refuse(GETUID, ERRNO | 0xffff), 0);
        checks.is("is smaller", ask(GETUID), -4095);
        checks.is(
            "strict is too late",
            call(SECCOMP, [STRICT, 0, 0, 0, 0]),
            EINVAL,
        );
        checks.is("a log", refuse(GETPID, LOG), 0);
        checks.that("allows", ask(GETPID) > 0);
        checks.is("a debugger", refuse(GETPID, TRACE), 0);
        checks.is("is not there", ask(GETPID), ENOSYS);
    });
    checks.in_child("arguments", |checks| {
        // The second one, both halves
        let steps = [
            (LOAD, 0, 0, 0),
            (IF_EQUAL, 0, 5, GETPPID as u32),
            (LOAD, 0, 0, 24),
            (IF_EQUAL, 0, 3, 5),
            (LOAD, 0, 0, 28),
            (IF_EQUAL, 0, 1, 9),
            (ANSWER, 0, 0, ERRNO | 55),
            (ANSWER, 0, 0, ALLOW),
        ];
        checks.is("add it", add(&steps), 0);
        let with = |value| call(GETPPID, [0, value, 0, 0, 0]);
        checks.is("the right ones", with(9 << 32 | 5), -55);
        checks.that("one half", with(5) > 0);
        checks.that("the other half", with(9 << 32) > 0);
        // Architecture, and where the call was made
        let steps = [
            (LOAD, 0, 0, 4),
            (IF_EQUAL, 0, 3, 0xc000_003e),
            (LOAD, 0, 0, 0),
            (IF_EQUAL, 0, 2, GETUID as u32),
            (LOAD, 0, 0, 8),
            (0x16, 0, 0, 0),
            (ANSWER, 0, 0, ALLOW),
        ];
        checks.is("the architecture", add(&steps), 0);
        checks.that("is known", ask(GETPID) > 0);
    });
    checks.in_child("calculations", |checks| {
        // 6 * 7 + 100 - 2, some bits, and a place in memory: the result is the error.
        let steps = [
            (LOAD, 0, 0, 0),
            (IF_EQUAL, 1, 0, GETPPID as u32),
            (ANSWER, 0, 0, ALLOW),
            (0x01, 0, 0, 7),
            (0x00, 0, 0, 6),
            (0x2c, 0, 0, 0),
            (0x04, 0, 0, 100),
            (0x14, 0, 0, 2),
            (0x02, 0, 0, 15),
            (0x00, 0, 0, 0),
            (0x84, 0, 0, 0),
            (0x61, 0, 0, 15),
            (0x0c, 0, 0, 0),
            (0xa4, 0, 0, 1),
            (0x64, 0, 0, 2),
            (0x74, 0, 0, 1),
            (0x34, 0, 0, 2),
            (0x54, 0, 0, 0xfff),
            (0x44, 0, 0, ERRNO),
            (0x16, 0, 0, 0),
        ];
        checks.is("add it", add(&steps), 0);
        checks.is("the result", ask(GETPPID), -141);
    });
}

fn check_ends(checks: &mut Checks) {
    let with = |answer| {
        end_of(|| {
            let _ = refuse(GETPPID, answer);
            let _ = ask(GETPPID);
            3
        })
    };
    checks.is("end the program", with(KILL_PROCESS), SIGSYS as isize);
    checks.is("end the thread", with(KILL_THREAD), SIGSYS as isize);
    checks.is("an unknown action", with(0x0001_0000), SIGSYS as isize);
    checks.is("a signal without a handler", with(TRAP), SIGSYS as isize);
    checks.is("it goes on", with(ALLOW), 103);
    let strict = |mode: [usize; 2], number| {
        end_of(|| {
            let _ = call(mode[0], [mode[1], usize::from(mode[0] == PRCTL), 0, 0, 0]);
            let _ = sys::write(1, b"");
            let _ = ask(number);
            // `exit` of the thread, because the other one is not allowed.
            call(60, [4, 0, 0, 0, 0]) as i32
        })
    };
    checks.is("strict", strict([SECCOMP, STRICT], GETPID), 9);
    checks.is("strict with prctl", strict([PRCTL, 22], GETPID), 9);
    checks.is("strict, but right", strict([PRCTL, 22], 1), 104);
}

static SEEN: [AtomicUsize; 6] = [const { AtomicUsize::new(0) }; 6];

/// Notes what it learns, and gives the call a result.
extern "C" fn answer(signal: i32, info: *const i32, context: *mut u64) {
    // SAFETY: the kernel passes both, and the register is at this place.
    unsafe {
        let address = info.add(4).cast::<usize>().read();
        let found = [
            signal as usize,
            *info.add(1) as usize,
            *info.add(2) as usize,
            address,
            *info.add(6) as usize,
            *info.add(7) as u32 as usize,
        ];
        for (place, value) in SEEN.iter().zip(found) {
            place.store(value, Ordering::SeqCst);
        }
        // RIP and RAX are the registers 16 and 13 after five words.
        let is_after = context.add(5 + 16).read() == address as u64;
        let number = context.add(5 + 13).read();
        let is_number = number == GETPPID as u64;
        context
            .add(5 + 13)
            .write(if is_after && is_number { 1234 } else { 1 });
    }
}

fn check_signals(checks: &mut Checks) {
    const SIGINFO: usize = 4;
    checks.in_child("a handler", |checks| {
        let answer = answer as extern "C" fn(i32, *const i32, *mut u64) as usize;
        let _ = sys::rt_sigaction_with(SIGSYS as usize, answer, 0, SIGINFO);
        checks.is("add it", refuse(GETPPID, TRAP | 21), 0);
        checks.is("its result", ask(GETPPID), 1234);
        let seen = SEEN.each_ref().map(|place| place.load(Ordering::SeqCst));
        checks.is("the signal", seen[0] as isize, 31);
        checks.is("the number", seen[1] as isize, 21);
        checks.is("the code", seen[2] as isize, 1);
        checks.that("the address", seen[3] != 0);
        checks.is("the call", seen[4] as isize, GETPPID as isize);
        checks.is("the architecture", seen[5] as isize, 0xc000_003e);
        checks.is("and again", ask(GETPPID), 1234);
    });
    let ended = end_of(|| {
        let answer = answer as extern "C" fn(i32, *const i32, *mut u64) as usize;
        let _ = sys::rt_sigaction_with(SIGSYS as usize, answer, 0, SIGINFO);
        let blocked = 1u64 << (SIGSYS - 1);
        let _ = sys::rt_sigprocmask(0, &blocked, ptr::null_mut(), 8);
        let _ = refuse(GETPPID, TRAP);
        let _ = ask(GETPPID);
        3
    });
    checks.is("a blocked signal", ended, SIGSYS as isize);
    let ended = end_of(|| {
        let _ = sys::rt_sigaction(SIGSYS as usize, 1);
        let _ = refuse(GETPPID, TRAP);
        let _ = ask(GETPPID);
        3
    });
    checks.is("an ignored one", ended, SIGSYS as isize);
}

/// What a thread should do next, and what it has found.
static STEP: AtomicU32 = AtomicU32::new(0);
static FOUND: AtomicUsize = AtomicUsize::new(0);

fn go_to(step: u32) {
    STEP.store(step, Ordering::SeqCst);
}

fn wait_for(step: u32) -> bool {
    for _ in 0..500 {
        if STEP.load(Ordering::SeqCst) == step {
            return true;
        }
        let _ = sleep(2);
    }
    false
}

extern "C" fn ask_later() {
    let _ = wait_for(1);
    FOUND.store(ask(GETPPID) as usize, Ordering::SeqCst);
    go_to(2);
    let _ = wait_for(3);
    // Its own filter, which the others do not have
    let _ = refuse(GETUID, KILL_THREAD);
    go_to(4);
    let _ = wait_for(5);
    let _ = ask(GETUID);
    go_to(6);
}

fn start_thread(stack: &mut [usize]) -> isize {
    const FLAGS: usize = 0x5_0f00;
    let [.., function] = stack else {
        return EINVAL;
    };
    *function = ask_later as extern "C" fn() as usize;
    let result;
    // SAFETY: the new thread only uses the stack that it gets, and never leaves this code.
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "pop rax",
            "and rsp, -16",
            "call rax",
            "xor edi, edi",
            "mov eax, 60",
            "syscall",
            "2:",
            inlateout("rax") 56usize => result,
            in("rdi") FLAGS,
            in("rsi") ptr::from_mut(function),
            in("rdx") 0usize,
            in("r10") 0usize,
            in("r8") 0usize,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }
    result
}

fn check_threads(checks: &mut Checks) {
    checks.in_child("threads", |checks| {
        let mut stack = vec![0usize; 8192];
        let tid = start_thread(&mut stack);
        checks.that("start one", tid > 0);
        let steps = |answer| {
            [
                (LOAD, 0, 0, 0),
                (IF_EQUAL, 0, 1, GETPPID as u32),
                (ANSWER, 0, 0, answer),
                (ANSWER, 0, 0, ALLOW),
            ]
        };
        checks.is("for all", add_with(FOR_ALL, &steps(ERRNO | 9)), 0);
        go_to(1);
        checks.that("the other one asks", wait_for(2));
        let found = FOUND.load(Ordering::SeqCst) as isize;
        checks.is("it has the filter", found, -9);
        go_to(3);
        checks.that("it adds one", wait_for(4));
        checks.is(
            "for all is not possible",
            add_with(FOR_ALL, &steps(ERRNO | 8)),
            tid,
        );
        let flags = FOR_ALL | 16;
        checks.is("with an error", add_with(flags, &steps(ERRNO | 8)), ESRCH);
        checks.is("nothing has changed", ask(GETPPID), -9);
        go_to(5);
        let _ = sleep(50);
        checks.is("it has ended", STEP.load(Ordering::SeqCst) as isize, 5);
        checks.is("as a thread", sys::tgkill(sys::getpid(), tid, 0), ESRCH);
        checks.that("but not this one", ask(GETUID) >= 0);
        checks.is("for all again", add_with(FOR_ALL, &steps(ERRNO | 8)), 0);
        checks.is("which works", ask(GETPPID), -8);
    });
}

fn check_amounts(checks: &mut Checks) {
    checks.in_child("long filters", |checks| {
        let long = vec![(ANSWER, 0, 0, ALLOW); 4096];
        let count = (0..10).take_while(|_| add(&long) == 0).count();
        checks.is("a few", count as isize, 7);
        checks.is("then no more", add(&long), ENOMEM);
        checks.is("but a short one", refuse(GETPPID, ERRNO | 5), 0);
        checks.is("which works", ask(GETPPID), -5);
    });
    let ended = end_of(|| {
        // Each has one instruction, and counts as five.
        let is_full = (0..6553).all(|_| add(&[(ANSWER, 0, 0, ALLOW)]) == 0);
        i32::from(is_full && add(&[(ANSWER, 0, 0, ALLOW)]) == ENOMEM)
    });
    checks.is("thousands", ended, 101);
}

fn main(args: &[&[u8]]) -> i32 {
    if args.get(1) == Some(&&b"ask"[..]) {
        return -ask(GETPPID) as i32;
    }
    let is_verbose = args.get(1) == Some(&&b"verbose"[..]);
    let mut checks = Checks::new("filter_check", is_verbose);
    check_errors(&mut checks);
    check_answers(&mut checks);
    check_ends(&mut checks);
    check_signals(&mut checks);
    check_threads(&mut checks);
    check_amounts(&mut checks);
    let count = format!("{}", ask(GETPID));
    checks.that("the first program has none", !count.starts_with('-'));
    checks.finish()
}

ristux_userland::program_main!(main);
