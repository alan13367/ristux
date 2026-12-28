//! Checks processes, threads, signals, and waiting against what Linux does.
//!
//! `proc_check` runs all checks, `proc_check cpus` only those of the CPUs, and `proc_check
//! verbose` also shows those that pass. `proc_check speed` measures the scheduler.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use core::{
    arch::{asm, global_asm},
    ptr,
    sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering},
};
use ristux_userland::{
    checks::{
        Checks, close, duration, exited, free_memory, micros, millis, pipe, print, sleep, spawn,
        status_of, wait,
    },
    installer_support::cstr,
    sys,
};

const EPERM: isize = -1;
const ENOMEM: isize = -12;
const EINTR: isize = -4;
const EBADF: isize = -9;
const ECHILD: isize = -10;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EINVAL: isize = -22;
const ESRCH: isize = -3;
const EPIPE: isize = -32;
const ETIMEDOUT: isize = -110;

const SIGINT: u8 = 2;
const SIGTRAP: u8 = 5;
const SIGFPE: u8 = 8;
const SIGKILL: u8 = 9;
const SIGUSR1: u8 = 10;
const SIGSEGV: u8 = 11;
const SIGUSR2: u8 = 12;
const SIGPIPE: u8 = 13;
const SIGALRM: u8 = 14;
const SIGTERM: u8 = 15;
const SIGCHLD: u8 = 17;
const SIGCONT: u8 = 18;
const SIGSTOP: u8 = 19;

const DEFAULT: usize = 0;
const IGNORE: usize = 1;
/// Flag of an action: interrupted calls start again.
const RESTART: usize = 0x1000_0000;

const BLOCK: i32 = 0;
const UNBLOCK: i32 = 1;

const NO_HANG: i32 = 1;
const UNTRACED: i32 = 2;
const CONTINUED: i32 = 8;

const FUTEX_WAIT: i32 = 0x80;
const FUTEX_WAKE: i32 = 0x81;

const POLLIN: i16 = 1;
const POLLNVAL: i16 = 0x20;

const LOCK_EXCLUSIVE: i32 = 2;
const LOCK_NOW: i32 = 4;

const STACK: usize = 64 * 1024;

fn set_action(signal: u8, handler: usize, mask: u64, restarts: bool) -> isize {
    let flags = if restarts { RESTART } else { 0 };
    sys::rt_sigaction_with(signal.into(), handler, mask, flags)
}

/// In a set of signals.
const fn bit(signal: u8) -> u64 {
    1 << (signal - 1)
}

fn change_mask(how: i32, signal: u8) -> isize {
    let set = bit(signal);
    sys::rt_sigprocmask(how, &set, ptr::null_mut(), 8)
}

static HANDLED: AtomicU32 = AtomicU32::new(0);
static LAST_SIGNAL: AtomicU32 = AtomicU32::new(0);

extern "C" fn count_signal(signal: i32) {
    HANDLED.fetch_add(1, Ordering::SeqCst);
    LAST_SIGNAL.store(signal as u32, Ordering::SeqCst);
    fill_fpu(0xdead_beef);
}

extern "C" fn exit_with_signal(signal: i32) {
    sys::exit_group(signal)
}

fn handler(f: extern "C" fn(i32)) -> usize {
    f as *const () as usize
}

/// Whether the processor and the kernel let programs use the wide registers of AVX.
fn has_avx() -> bool {
    const XSAVE_IS_ON: u32 = 1 << 27;
    const AVX: u32 = 1 << 28;
    let features = core::arch::x86_64::__cpuid(1).ecx;
    features & XSAVE_IS_ON != 0 && features & AVX != 0
}

/// Puts a value into all vector registers. The compiler uses none of them.
fn fill_fpu(value: u64) {
    let words = [value, !value, value.rotate_left(7), value ^ 0x5555];
    // SAFETY: the pointer is valid, and nothing else uses the registers.
    unsafe {
        asm!(
            "movups xmm0, [{0}]", "movups xmm1, [{0}]", "movups xmm2, [{0}]",
            "movups xmm3, [{0}]", "movups xmm4, [{0}]", "movups xmm5, [{0}]",
            "movups xmm6, [{0}]", "movups xmm7, [{0}]", "movups xmm8, [{0}]",
            "movups xmm9, [{0}]", "movups xmm10, [{0}]", "movups xmm11, [{0}]",
            "movups xmm12, [{0}]", "movups xmm13, [{0}]", "movups xmm14, [{0}]",
            "movups xmm15, [{0}]",
            in(reg) words.as_ptr(),
            options(nostack)
        );
        if has_avx() {
            asm!(
                "vmovups ymm0, [{0}]", "vmovups ymm1, [{0}]", "vmovups ymm2, [{0}]",
                "vmovups ymm3, [{0}]", "vmovups ymm4, [{0}]", "vmovups ymm5, [{0}]",
                "vmovups ymm6, [{0}]", "vmovups ymm7, [{0}]", "vmovups ymm8, [{0}]",
                "vmovups ymm9, [{0}]", "vmovups ymm10, [{0}]", "vmovups ymm11, [{0}]",
                "vmovups ymm12, [{0}]", "vmovups ymm13, [{0}]", "vmovups ymm14, [{0}]",
                "vmovups ymm15, [{0}]",
                in(reg) words.as_ptr(),
                options(nostack)
            );
        }
    }
}

fn has_fpu(value: u64) -> bool {
    let words = [value, !value, value.rotate_left(7), value ^ 0x5555];
    let mut found = [words; 3];
    // SAFETY: the pointer is valid for three registers.
    unsafe {
        if has_avx() {
            asm!(
                "vmovups [{0}], ymm0", "vmovups [{0} + 32], ymm7", "vmovups [{0} + 64], ymm15",
                in(reg) found.as_mut_ptr(),
                options(nostack)
            );
        } else {
            asm!(
                "movups [{0}], xmm0", "movups [{0} + 32], xmm7", "movups [{0} + 64], xmm15",
                in(reg) found.as_mut_ptr(),
                options(nostack)
            );
        }
    }
    found.iter().all(|found| *found == words)
}

/// Writes nonsense where the FPU registers of the interrupted program are described.
extern "C" fn spoil_fpu_state(_signal: i32, _info: usize, context: usize) {
    const FPU_STATE: usize = 224;
    const MXCSR: usize = 24;
    const HEADER: usize = 512;
    HANDLED.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the kernel has put both there, and only this handler uses them.
    unsafe {
        let state = ((context + FPU_STATE) as *const *mut u8).read();
        state.add(MXCSR).write_bytes(0xff, 4);
        state.add(HEADER).write_bytes(0xff, 64);
    }
}

/// Where registers are in the third argument of a handler.
const CONTEXT_R11: usize = 40 + 3 * 8;
const CONTEXT_RCX: usize = 40 + 14 * 8;
const CONTEXT_RIP: usize = 40 + 16 * 8;

/// Changes the two registers that every call changes, so they can only come from here.
extern "C" fn set_registers_of_calls(_signal: i32, _info: usize, context: usize) {
    // SAFETY: the kernel has put them there, and only this handler uses them.
    unsafe {
        ((context + CONTEXT_R11) as *mut u64).write(77);
        ((context + CONTEXT_RCX) as *mut u64).write(78);
    }
}

/// The first address that is none, in both places where the kernel could take it from.
extern "C" fn return_to_nowhere(_signal: i32, _info: usize, context: usize) {
    // SAFETY: as above.
    unsafe {
        ((context + CONTEXT_RCX) as *mut u64).write(1 << 47);
        ((context + CONTEXT_RIP) as *mut u64).write(1 << 47);
    }
}

/// What both registers contain after a signal to the own process.
fn registers_after_signal() -> (u64, u64) {
    let (rcx, r11);
    // SAFETY: this only sends a signal.
    unsafe {
        asm!(
            "syscall",
            inout("rax") 62 => _,
            in("rdi") sys::getpid(),
            in("rsi") u64::from(SIGUSR1),
            out("rcx") rcx,
            out("r11") r11,
        );
    }
    (rcx, r11)
}

/// Whether a call keeps all registers but three, and tells those two what the processor does.
fn registers_survive_calls() -> bool {
    let (sum, place, flags): (u64, u64, u64);
    // SAFETY: asks for the number of the process, and puts back what it changes.
    unsafe {
        asm!(
            "push rbx",
            "push rbp",
            "mov ebx, 1",
            "mov ebp, 2",
            "mov edi, 4",
            "mov esi, 8",
            "mov edx, 16",
            "mov r8d, 32",
            "mov r9d, 64",
            "mov r10d, 128",
            "mov r12d, 256",
            "mov r13d, 512",
            "mov r14d, 1024",
            "mov r15d, 2048",
            "mov eax, 39",
            "stc",
            "syscall",
            "2:",
            // Moving does not change the flags, of which one was set.
            "mov eax, 0",
            "adc rax, 0",
            "shl eax, 12",
            "add rax, rbx",
            "add rax, rbp",
            "add rax, rdi",
            "add rax, rsi",
            "add rax, rdx",
            "add rax, r8",
            "add rax, r9",
            "add rax, r10",
            "add rax, r12",
            "add rax, r13",
            "add rax, r14",
            "add rax, r15",
            "lea rdx, [rip + 2b]",
            "sub rcx, rdx",
            "pop rbp",
            "pop rbx",
            out("rax") sum,
            out("rcx") place,
            out("r11") flags,
            out("rdx") _, out("rdi") _, out("rsi") _, out("r8") _, out("r9") _, out("r10") _,
            out("r12") _, out("r13") _, out("r14") _, out("r15") _,
        );
    }
    sum == 0x1fff && place == 0 && flags & 1 == 1
}

fn check_processes(checks: &mut Checks) {
    checks.is("exit status", status_of(|| 7) as isize, exited(7) as isize);
    checks.is(
        "only 8 bits of the status remain",
        status_of(|| 0x1ff) as isize,
        exited(0xff) as isize,
    );
    checks.is("wait without children", wait(-1, 0).0, ECHILD);
    checks.is("wait for a stranger", wait(1, 0).0, ECHILD);

    let ends = pipe();
    let child = spawn(|| {
        let mut byte = [0];
        let _ = sys::read(ends[0], &mut byte);
        i32::from(byte[0])
    });
    checks.is("wait without hanging", wait(child, NO_HANG).0, 0);
    let _ = sys::write(ends[1], &[42]);
    let (pid, status) = wait(-1, 0);
    checks.that("wait for any child", pid == child && status == exited(42));
    checks.is("a child is reported once", wait(child, 0).0, ECHILD);
    close(ends);

    // The grandchild belongs to init once its parent has ended.
    let ends = pipe();
    let child = spawn(|| {
        let _ = spawn(|| {
            let start = millis();
            while sys::getppid() != 1 && millis() < start + 2000 {
                let _ = sleep(1);
            }
            let _ = sys::write(ends[1], &[sys::getppid() as u8]);
            0
        });
        0
    });
    let _ = wait(child, 0);
    let mut byte = [0];
    let _ = sys::read(ends[0], &mut byte);
    checks.is("init adopts orphans", byte[0].into(), 1);
    close(ends);

    // One that has ended already, but whose parent has never asked
    let ends = pipe();
    let child = spawn(|| {
        let ended = spawn(|| 0);
        let _ = sleep(20);
        let _ = sys::write(ends[1], &(ended as i32).to_ne_bytes());
        0
    });
    let _ = wait(child, 0);
    let mut number = [0; 4];
    let _ = sys::read(ends[0], &mut number);
    let ended = i32::from_ne_bytes(number) as isize;
    let start = millis();
    while sys::kill(ended, 0) == 0 && millis() < start + 1000 {
        let _ = sleep(1);
    }
    checks.is("init asks for those as well", sys::kill(ended, 0), ESRCH);
    close(ends);

    let mut ok = true;
    for round in 0..150 {
        ok &= status_of(|| round) == exited(round);
    }
    checks.that("150 processes one after the other", ok);
    let children: Vec<isize> = (0..60)
        .map(|index| {
            spawn(move || {
                let _ = sleep(20);
                index
            })
        })
        .collect();
    let ok = children
        .iter()
        .enumerate()
        .all(|(index, child)| wait(*child, 0) == (*child, exited(index as i32)));
    checks.that("60 processes at the same time", ok);

    // Memory of parent and child is separate, though they share pages at first.
    let mut data = vec![1u8; 300_000];
    let child = spawn(|| {
        data.fill(2);
        i32::from(data.iter().any(|byte| *byte != 2))
    });
    data[5] = 3;
    let status = wait(child, 0).1;
    let intact = data
        .iter()
        .enumerate()
        .all(|(index, byte)| *byte == if index == 5 { 3 } else { 1 });
    checks.that("memory after a fork", status == 0 && intact);

    let _ = set_action(SIGCHLD, IGNORE, 0, false);
    let child = spawn(|| 0);
    checks.is("ignored children leave nothing", wait(child, 0).0, ECHILD);
    let _ = set_action(SIGCHLD, DEFAULT, 0, false);
}

fn check_signals(checks: &mut Checks) {
    let pause = || {
        let _ = sleep(10_000);
        0
    };
    for signal in [SIGTERM, SIGKILL, SIGINT, SIGUSR1] {
        let child = spawn(pause);
        let _ = sleep(5);
        checks.is("kill", sys::kill(child, signal), 0);
        checks.is(
            "a signal ends a process that sleeps",
            wait(child, 0).1 as isize,
            signal.into(),
        );
    }
    let child = spawn(|| {
        loop {
            core::hint::spin_loop();
        }
    });
    let _ = sleep(5);
    let _ = sys::kill(child, SIGTERM);
    checks.is(
        "a signal ends a busy process",
        wait(child, 0).1 as isize,
        SIGTERM.into(),
    );
    checks.is("kill after the end", sys::kill(child, SIGTERM), ESRCH);

    // Handlers
    let handled = || HANDLED.swap(0, Ordering::SeqCst);
    let _ = set_action(SIGUSR1, handler(count_signal), 0, false);
    let _ = handled();
    let pid = sys::getpid();
    fill_fpu(0x1234_5678_9abc);
    let sent = sys::kill(pid, SIGUSR1);
    let kept = has_fpu(0x1234_5678_9abc);
    checks.that("the handler runs before kill returns", handled() == 1);
    checks.is("the result of kill survives the handler", sent, 0);
    checks.that("a handler does not change FPU registers", kept);
    let spoil = spoil_fpu_state as *const () as usize;
    let _ = set_action(SIGUSR1, spoil, 4, false);
    fill_fpu(0x1234_5678_9abc);
    let _ = sys::kill(pid, SIGUSR1);
    let kept = has_fpu(0x1234_5678_9abc);
    checks.that(
        "nonsense in the FPU state of a handler",
        handled() == 1 && kept,
    );
    checks.that("a call keeps the registers", registers_survive_calls());
    let change = set_registers_of_calls as *const () as usize;
    let _ = set_action(SIGUSR1, change, 0, false);
    checks.that(
        "a handler can change all registers",
        registers_after_signal() == (78, 77),
    );
    let status = status_of(|| {
        let _ = set_action(SIGUSR1, return_to_nowhere as *const () as usize, 0, false);
        let _ = registers_after_signal();
        0
    });
    checks.is(
        "going on where no address is",
        status as isize,
        SIGSEGV.into(),
    );
    let _ = set_action(SIGUSR1, handler(count_signal), 0, false);
    checks.that(
        "a handler does not change the red zone",
        red_zone_survives(),
    );
    let _ = handled();

    // Blocked signals wait, and only one of each kind.
    let _ = change_mask(BLOCK, SIGUSR1);
    let _ = sys::kill(pid, SIGUSR1);
    let _ = sys::kill(pid, SIGUSR1);
    checks.is("a blocked signal waits", handled() as isize, 0);
    let _ = change_mask(UNBLOCK, SIGUSR1);
    checks.is("and arrives once afterwards", handled() as isize, 1);

    // A handler ends a sleep early.
    let interrupt = |after: u64, signal: u8| {
        spawn(move || {
            let _ = sleep(after);
            let _ = sys::kill(pid, signal);
            0
        })
    };
    let child = interrupt(50, SIGUSR1);
    let start = millis();
    let mut left = sys::Timespec::default();
    let request = duration(400);
    checks.is(
        "a handler interrupts a sleep",
        sys::nanosleep_with_rest(&request, &mut left),
        EINTR,
    );
    checks.takes("until the interruption", millis() - start, 50);
    let left = left.tv_nsec as u64 / 1_000_000;
    checks.that(
        &format!("the rest of the sleep ({left} ms)"),
        (280..=350).contains(&left),
    );
    let _ = wait(child, 0);

    // Whether a read starts again depends on the handler.
    for (restarts, expected) in [(false, EINTR), (true, 1)] {
        let _ = set_action(SIGUSR1, handler(count_signal), 0, restarts);
        let ends = pipe();
        let first = interrupt(30, SIGUSR1);
        let second = spawn(|| {
            let _ = sleep(80);
            sys::write(ends[1], b"x") as i32
        });
        let mut byte = [0];
        checks.is(
            "read with a handler",
            sys::read(ends[0], &mut byte),
            expected,
        );
        let _ = wait(first, 0);
        let _ = wait(second, 0);
        close(ends);
    }
    let _ = handled();

    // Errors of the program itself
    for (name, signal, cause) in [
        ("bad address", SIGSEGV, read_null as fn()),
        ("division by zero", SIGFPE, divide_by_zero),
        ("breakpoint", SIGTRAP, breakpoint),
        ("privileged instruction", SIGSEGV, halt),
    ] {
        let status = status_of(|| {
            cause();
            0
        });
        checks.is(name, status as isize, signal.into());
        let status = status_of(|| {
            let _ = set_action(signal, handler(exit_with_signal), 0, false);
            cause();
            0
        });
        checks.is(name, status as isize, exited(signal.into()) as isize);
    }
    let status = status_of(|| {
        // Such an error cannot be ignored.
        let _ = set_action(SIGSEGV, IGNORE, 0, false);
        read_null();
        0
    });
    checks.is("an ignored error", status as isize, SIGSEGV.into());

    let status = status_of(|| {
        let ends = pipe();
        let _ = sys::close(ends[0]);
        let _ = sys::write(ends[1], b"x");
        0
    });
    checks.is("a broken pipe", status as isize, SIGPIPE.into());
    let _ = set_action(SIGPIPE, IGNORE, 0, false);
    let ends = pipe();
    let _ = sys::close(ends[0]);
    checks.is("an ignored broken pipe", sys::write(ends[1], b"x"), EPIPE);
    let _ = sys::close(ends[1]);
    let _ = set_action(SIGPIPE, DEFAULT, 0, false);

    // The frame of a handler could contain anything.
    let status = status_of(|| {
        let frame = [u64::MAX; 100];
        // SAFETY: none, this is meant to fail.
        unsafe {
            asm!(
                "mov rsp, {}",
                "mov eax, 15",
                "syscall",
                in(reg) frame.as_ptr(),
                options(noreturn)
            )
        }
    });
    checks.is("a wrong signal frame", status as isize, SIGSEGV.into());
    checks.is(
        "a handler for SIGKILL",
        set_action(SIGKILL, handler(count_signal), 0, false),
        EINVAL,
    );
    let _ = set_action(SIGUSR1, DEFAULT, 0, false);
}

/// What the last handler of `note_cause` was told.
static CAUSE: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];

/// Notes parts of `siginfo_t`, and leaves an instruction that causes errors out.
extern "C" fn note_cause(signal: i32, info: *const i32, context: *mut u64) {
    // SAFETY: the kernel gives pointers to structures that are longer than this.
    let (info, context) = unsafe {
        (
            core::slice::from_raw_parts(info, 8),
            core::slice::from_raw_parts_mut(context, 37),
        )
    };
    let values = [
        info[0] as usize,
        info[2] as usize,
        info[4] as u32 as usize | (info[5] as usize) << 32,
        info[6] as usize,
        context[27] as usize,
    ];
    for (place, value) in CAUSE.iter().zip(values) {
        place.store(value, Ordering::SeqCst);
    }
    if signal == SIGSEGV.into() {
        // `read_null` uses an instruction with this length.
        context[21] += 4;
    }
}

/// Handlers can ask why a signal came.
fn check_causes(checks: &mut Checks) {
    const SIGINFO: usize = 4;
    const NO_CHILD_WAIT: usize = 2;
    let pid = sys::getpid();
    let user = sys::getuid() as usize;
    let cause = || {
        CAUSE
            .each_ref()
            .map(|value| value.swap(0, Ordering::SeqCst))
    };
    let note = note_cause as *const () as usize;
    let act = |signal: u8| sys::rt_sigaction_with(signal.into(), note, 0, SIGINFO | RESTART);

    let _ = act(SIGUSR1);
    let child = spawn(move || sys::kill(pid, SIGUSR1) as i32);
    let _ = wait(child, 0);
    let sender = child as usize | user << 32;
    let [signal, code, from, ..] = cause();
    checks.that(
        "who sent a signal",
        (signal, code, from) == (SIGUSR1.into(), 0, sender),
    );
    let _ = sys::tgkill(pid, sys::gettid(), SIGUSR1);
    let [_, code, from, ..] = cause();
    let own = pid as usize | user << 32;
    checks.that("a signal for a thread", (code as i32, from) == (-6, own));

    let _ = act(SIGCHLD);
    let child = spawn(|| 42);
    let _ = wait(child, 0);
    let [_, code, from, status, _] = cause();
    checks.that(
        "a child that ended",
        (code, from, status) == (1, child as usize | user << 32, 42),
    );
    let child = spawn(|| {
        let _ = sys::pause();
        0
    });
    let _ = sys::kill(child, SIGKILL);
    let _ = wait(child, 0);
    let [_, code, _, status, _] = cause();
    checks.that("a child that was killed", (code, status) == (2, 9));
    let _ = sys::rt_sigaction_with(SIGCHLD.into(), DEFAULT, 0, NO_CHILD_WAIT);
    let child = spawn(|| 0);
    checks.is("children that nobody wants", wait(child, 0).0, ECHILD);
    let _ = set_action(SIGCHLD, DEFAULT, 0, false);

    let _ = act(SIGSEGV);
    read_null();
    let [signal, code, address, _, fault] = cause();
    checks.that(
        "the address of an error",
        (signal, code, address, fault) == (SIGSEGV.into(), 1, 16, 16),
    );
    let _ = set_action(SIGSEGV, DEFAULT, 0, false);
    let _ = set_action(SIGUSR1, DEFAULT, 0, false);
}

fn read_null() {
    // `mov rax, [rax]`, but always with 4 bytes, for `note_cause`.
    // SAFETY: none, this is meant to fail.
    unsafe { asm!(".byte 0x48, 0x8b, 0x40, 0", inout("rax") 16usize => _) };
}

fn divide_by_zero() {
    // SAFETY: none, this is meant to fail.
    unsafe { asm!("div {0:e}", in(reg) 0, inout("eax") 1 => _, inout("edx") 0 => _) };
}

fn breakpoint() {
    // SAFETY: the instruction changes nothing.
    unsafe { asm!("int3") };
}

fn halt() {
    // SAFETY: none, this is meant to fail.
    unsafe { asm!("hlt") };
}

/// Sends SIGUSR1 to itself while there is data below the stack pointer.
fn red_zone_survives() -> bool {
    let result: u64;
    // SAFETY: programs may use 128 bytes below the stack pointer.
    unsafe {
        asm!(
            "mov qword ptr [rsp - 8], 77",
            "mov qword ptr [rsp - 128], 78",
            "mov eax, 62",
            "syscall",
            "mov rax, [rsp - 8]",
            "add rax, [rsp - 128]",
            in("rdi") sys::getpid(),
            in("rsi") u64::from(SIGUSR1),
            out("rax") result,
            out("rcx") _,
            out("r11") _,
        );
    }
    result == 77 + 78
}

static ALTERNATE_STACK: AtomicUsize = AtomicUsize::new(0);

fn is_on_alternate_stack() -> bool {
    let here = 0;
    let start = ALTERNATE_STACK.load(Ordering::SeqCst);
    (start..start + STACK).contains(&(&raw const here as usize))
}

/// Tells whether it runs on the alternate stack.
extern "C" fn note_stack(_signal: i32) {
    let value = if is_on_alternate_stack() { 100 } else { 1 };
    HANDLED.fetch_add(value, Ordering::SeqCst);
}

extern "C" fn exit_from_alternate_stack(_signal: i32) {
    sys::exit_group(if is_on_alternate_stack() { 5 } else { 6 })
}

/// Uses the stack until it is full.
#[allow(unconditional_recursion)]
fn overflow(depth: usize) -> usize {
    let data = [depth; 512];
    let data = core::hint::black_box(&data);
    overflow(depth + 1) + data[depth % 512]
}

fn send_later(pid: isize, after: u64, signal: u8) -> isize {
    spawn(move || {
        let _ = sleep(after);
        let _ = sys::kill(pid, signal);
        0
    })
}

fn check_signal_waiting(checks: &mut Checks) {
    check_causes(checks);
    const ONSTACK: usize = 0x0800_0000;
    const NODEFER: usize = 0x4000_0000;
    const RESETHAND: usize = 0x8000_0000;
    let act = |signal: u8, handler: usize, flags: usize| {
        sys::rt_sigaction_with(signal.into(), handler, 0, flags)
    };
    let handled = || HANDLED.swap(0, Ordering::SeqCst);
    let pid = sys::getpid();
    let _ = handled();

    // A program that blocks a signal, checks something, and then waits for it.
    let _ = act(SIGUSR1, handler(count_signal), 0);
    let _ = change_mask(BLOCK, SIGUSR1);
    let _ = sys::kill(pid, SIGUSR1);
    checks.is("blocked before sigsuspend", handled() as isize, 0);
    checks.is(
        "sigsuspend takes a signal that waits",
        sys::rt_sigsuspend(&0),
        EINTR,
    );
    checks.is("its handler ran", handled() as isize, 1);
    let mut mask = 0;
    let _ = sys::rt_sigprocmask(BLOCK, ptr::null(), &mut mask, 8);
    checks.that("the old mask is back", mask == bit(SIGUSR1));
    let child = send_later(pid, 30, SIGUSR1);
    let start = millis();
    checks.is("sigsuspend waits", sys::rt_sigsuspend(&0), EINTR);
    checks.takes("until the signal", millis() - start, 30);
    let _ = wait(child, 0);

    let _ = handled();
    let time = duration(1000);
    let child = send_later(pid, 20, SIGUSR1);
    let mut none = [];
    checks.is(
        "ppoll with another mask",
        sys::ppoll(&mut none, Some(&time), Some(&0)),
        EINTR,
    );
    checks.is("runs the handler", handled() as isize, 1);
    let _ = wait(child, 0);
    let _ = sys::kill(pid, SIGUSR1);
    let time = duration(20);
    checks.is(
        "ppoll with the normal mask",
        sys::ppoll(&mut none, Some(&time), None),
        0,
    );
    checks.is("keeps the signal", handled() as isize, 0);

    // Without a handler
    let set = bit(SIGUSR1);
    checks.is(
        "sigtimedwait",
        sys::rt_sigtimedwait(&set, Some(&time)),
        SIGUSR1.into(),
    );
    checks.is(
        "nothing left",
        sys::rt_sigtimedwait(&set, Some(&time)),
        EAGAIN,
    );
    let child = send_later(pid, 20, SIGUSR1);
    checks.is(
        "sigtimedwait waits",
        sys::rt_sigtimedwait(&set, None),
        SIGUSR1.into(),
    );
    checks.is("no handler ran", handled() as isize, 0);
    let _ = wait(child, 0);

    // Two processes wake each other, so that a signal can arrive at any point of the wait.
    let second = duration(1000);
    let answer = move |other: isize, end: u64| {
        let mut count = 0;
        while millis() < end {
            let result = sys::rt_sigtimedwait(&set, Some(&second));
            if result != SIGUSR1.into() {
                return result;
            }
            let _ = sys::kill(other, SIGUSR1);
            count += 1;
        }
        count
    };
    let child = spawn(|| answer(pid, u64::MAX) as i32);
    let _ = sys::kill(child, SIGUSR1);
    let count = answer(child, millis() + 1500);
    checks.that("signals back and forth", count > 100);
    if count < 0 {
        checks.is("the reason", count, SIGUSR1.into());
    }
    let _ = sys::kill(child, SIGKILL);
    let _ = wait(child, 0);
    let _ = sys::rt_sigtimedwait(&set, Some(&duration(0)));
    let _ = change_mask(UNBLOCK, SIGUSR1);

    let child = spawn(|| {
        let _ = sys::pause();
        7
    });
    let _ = sleep(20);
    checks.is("pause waits", wait(child, NO_HANG).0, 0);
    let _ = sys::kill(child, SIGTERM);
    checks.is("until a signal", wait(child, 0).1 as isize, SIGTERM.into());

    // Flags of handlers
    let _ = act(SIGUSR1, handler(count_signal), RESETHAND);
    let status = status_of(|| {
        let _ = sys::kill(sys::getpid(), SIGUSR1);
        let _ = sys::kill(sys::getpid(), SIGUSR1);
        0
    });
    checks.is("a handler for one time", status as isize, SIGUSR1.into());
    static DEPTH: AtomicU32 = AtomicU32::new(0);
    extern "C" fn nested(signal: i32) {
        if DEPTH.fetch_add(1, Ordering::SeqCst) < 2 {
            let _ = sys::kill(sys::getpid(), signal as u8);
            HANDLED.store(DEPTH.load(Ordering::SeqCst), Ordering::SeqCst);
        }
    }
    let _ = act(SIGUSR1, handler(nested), NODEFER);
    let _ = sys::kill(pid, SIGUSR1);
    checks.is("a handler inside itself", handled() as isize, 3);

    // Another stack
    let stack = sys::mmap(0, STACK, 3, 0x22, -1, 0) as usize;
    ALTERNATE_STACK.store(stack, Ordering::SeqCst);
    checks.is(
        "a small stack",
        sys::sigaltstack(Some((stack, 0, 100)), None),
        ENOMEM,
    );
    checks.is(
        "sigaltstack",
        sys::sigaltstack(Some((stack, 0, STACK)), None),
        0,
    );
    let mut found = (0, 0, 0);
    let _ = sys::sigaltstack(None, Some(&mut found));
    checks.that("what sigaltstack has set", found == (stack, 0, STACK));
    let _ = act(SIGUSR1, handler(note_stack), ONSTACK);
    let _ = sys::kill(pid, SIGUSR1);
    checks.is("a handler on the other stack", handled() as isize, 100);
    let _ = act(SIGUSR1, handler(note_stack), 0);
    let _ = sys::kill(pid, SIGUSR1);
    checks.is("a handler on the normal stack", handled() as isize, 1);
    let status = status_of(|| {
        let _ = act(SIGSEGV, handler(exit_from_alternate_stack), ONSTACK);
        overflow(0) as i32
    });
    checks.is(
        "a handler for a full stack",
        status as isize,
        exited(5) as isize,
    );
    checks.is(
        "without the stack",
        sys::sigaltstack(Some((0, 2, 0)), None),
        0,
    );

    // Signals for one thread
    let _ = act(SIGUSR1, handler(count_signal), 0);
    WORD.store(0, Ordering::SeqCst);
    let thread = Thread::new(
        |_| {
            let _ = change_mask(BLOCK, SIGUSR1);
            WORD.store(1, Ordering::SeqCst);
            let mine = sys::rt_sigtimedwait(&bit(SIGUSR1), Some(&duration(1000)));
            i32::from(mine != SIGUSR1.into())
        },
        0,
    );
    while WORD.load(Ordering::SeqCst) == 0 {
        let _ = sleep(1);
    }
    checks.is("tgkill", sys::tgkill(pid, thread.id(), SIGUSR1), 0);
    checks.is("reaches the thread", thread.join() as isize, 0);
    checks.is("and nobody else", handled() as isize, 0);
    WORD.store(0, Ordering::SeqCst);
    checks.is(
        "tgkill in another process",
        sys::tgkill(1, pid, SIGUSR1),
        ESRCH,
    );
    checks.is(
        "tgkill after the end",
        sys::tgkill(pid, 99_999, SIGUSR1),
        ESRCH,
    );
    let _ = act(SIGUSR1, DEFAULT, 0);
}

/// Timers that `timer_create` makes.
fn check_program_timers(checks: &mut Checks) {
    const SIGINFO: usize = 4;
    const SI_TIMER: isize = -2;
    let off = duration(0);
    let handled = || HANDLED.swap(0, Ordering::SeqCst);
    let event = |signal: u8, kind| sys::SignalEvent {
        value: 0x1234_5678_9abc,
        signal: signal.into(),
        kind,
        rest: [0; 6],
    };
    let alarm = sys::timer_create(1, None) as i32;
    checks.is("the first timer", alarm as isize, 0);
    let _ = handled();
    let start = millis();
    checks.is(
        "start it",
        sys::timer_settime(alarm, 0, &[off, duration(30)], None),
        0,
    );
    checks.is("pause until it is over", sys::pause(), EINTR);
    checks.takes("the timer", millis() - start, 30);
    checks.is("sends SIGALRM", handled() as isize, 1);
    let mut left = [duration(1); 2];
    checks.is("ask it", sys::timer_gettime(alarm, &mut left), 0);
    checks.that(
        "it is off",
        left.iter()
            .all(|time| time.tv_sec == 0 && time.tv_nsec == 0),
    );

    let user = sys::timer_create(0, Some(&event(SIGUSR1, 0))) as i32;
    checks.is("a second one", user as isize, 1);
    CAUSE
        .iter()
        .for_each(|value| value.store(0, Ordering::SeqCst));
    let note = note_cause as *const () as usize;
    let _ = sys::rt_sigaction_with(SIGUSR1.into(), note, 0, SIGINFO);
    let mut now = duration(0);
    let _ = sys::clock_gettime(0, &mut now);
    let soon = now.tv_nsec + 30_000_000;
    now.tv_sec += soon / 1_000_000_000;
    now.tv_nsec = soon % 1_000_000_000;
    let start = millis();
    checks.is(
        "until a time",
        sys::timer_settime(user, 1, &[off, now], None),
        0,
    );
    let _ = sys::pause();
    checks.takes("until then", millis() - start, 30);
    let [signal, code, number, value, _] =
        CAUSE.each_ref().map(|value| value.load(Ordering::SeqCst));
    checks.that(
        "the cause",
        (signal, code as isize, number, value) == (SIGUSR1.into(), SI_TIMER, 1, 0x5678_9abc),
    );

    let mut old = [off; 2];
    let _ = change_mask(BLOCK, SIGUSR1);
    let _ = sys::timer_settime(user, 0, &[duration(10), duration(10)], None);
    let _ = sleep(65);
    let _ = sys::timer_settime(alarm, 0, &[off, off], Some(&mut old));
    let missed = sys::timer_getoverrun(user);
    checks.that(&format!("{missed} missed"), (4..30).contains(&missed));
    let _ = sys::timer_settime(user, 0, &[off, off], Some(&mut old));
    checks.that(
        "the old times",
        old[0].tv_nsec == 10_000_000 && (1..=10_000_000).contains(&old[1].tv_nsec),
    );
    let _ = sys::rt_sigtimedwait(&bit(SIGUSR1), Some(&duration(0)));
    let _ = change_mask(UNBLOCK, SIGUSR1);
    let quiet = sys::timer_create(1, Some(&event(0, 1))) as i32;
    let _ = sys::timer_settime(quiet, 0, &[off, duration(5000)], None);
    let _ = sys::timer_gettime(quiet, &mut left);
    checks.that("one without a signal", (1..=5).contains(&left[1].tv_sec));
    let status = status_of(|| (sys::timer_gettime(quiet, &mut [off; 2]) != EINVAL).into());
    checks.is("a child has none", status as isize, 0);

    let _ = handled();
    let _ = sys::timer_settime(alarm, 0, &[off, duration(20)], None);
    checks.is("delete", sys::timer_delete(alarm), 0);
    let _ = sleep(50);
    checks.is("it is gone", handled() as isize, 0);
    checks.is("delete again", sys::timer_delete(alarm), EINVAL);
    checks.is(
        "start it then",
        sys::timer_settime(alarm, 0, &[off, off], None),
        EINVAL,
    );
    checks.is("overrun then", sys::timer_getoverrun(alarm), EINVAL);
    checks.is(
        "its number is free",
        sys::timer_create(1, None),
        alarm as isize,
    );
    checks.is("another clock", sys::timer_create(77, None), EINVAL);
    checks.is(
        "another way",
        sys::timer_create(1, Some(&event(SIGUSR1, 2))),
        EINVAL,
    );
    checks.is(
        "no such signal",
        sys::timer_create(1, Some(&event(99, 0))),
        EINVAL,
    );
    for timer in [alarm, user, quiet] {
        let _ = sys::timer_delete(timer);
    }
    let _ = set_action(SIGUSR1, DEFAULT, 0, false);
}

/// Starting programs that are open, and those below an open directory.
fn check_starting_open_files(checks: &mut Checks) {
    const EMPTY_PATH: i32 = 0x1000;
    const NO_FOLLOW: i32 = 0x100;
    const ENOENT: isize = -2;
    const EACCES: isize = -13;
    const ELOOP: isize = -40;
    const WRONG: i32 = 99;
    let start = |directory: i32, path: &str, args: &[&str], flags: i32| {
        let args: Vec<_> = args.iter().map(|text| cstr(text.as_bytes())).collect();
        let end = [ptr::null()];
        let args: Vec<_> = args.iter().map(|text| text.as_ptr()).chain(end).collect();
        let path = cstr(path.as_bytes());
        let status = status_of(|| {
            let env = [ptr::null()];
            let result =
                sys::execveat(directory, path.as_ptr(), args.as_ptr(), env.as_ptr(), flags);
            // Only errors come back, which fit into a status.
            if result < 0 {
                100 - result as i32
            } else {
                WRONG
            }
        });
        match status >> 8 {
            code if code > 100 => 100 - code as isize,
            code => code as isize,
        }
    };
    let open = |path: &str| sys::open(cstr(path.as_bytes()).as_ptr(), 0, 0) as i32;
    let write = |path: &str, text: &[u8], mode: u32| {
        let fd = sys::open(cstr(path.as_bytes()).as_ptr(), 0o1102, mode) as i32;
        let _ = sys::write(fd, text);
        let _ = sys::close(fd);
    };
    let args = ["sh", "-c", "exit 7"];
    let shell = open("/bin/sh");
    let directory = open("/bin");
    checks.is("an open program", start(shell, "", &args, EMPTY_PATH), 7);
    checks.is("without the flag", start(shell, "", &args, 0), ENOENT);
    checks.is("below a directory", start(directory, "sh", &args, 0), 7);
    checks.is("a full path", start(-1, "/bin/sh", &args, 0), 7);
    checks.is("unknown flags", start(shell, "", &args, 1), EINVAL);
    let link = format!("/proc/self/fd/{shell}");
    checks.is("its link in /proc", start(-100, &link, &args, 0), 7);

    let place = "/tmp/open_script";
    write(
        place,
        b"#!/bin/sh\ncase $0 in /dev/fd/*) exit 8;; esac\n",
        0o755,
    );
    let script = open(place);
    checks.is("an open script", start(script, "", &["x"], EMPTY_PATH), 8);
    let _ = sys::close(script);
    let _ = sys::unlink(cstr(place.as_bytes()).as_ptr());
    write(place, b"#!/bin/sh\n", 0o644);
    let plain = open(place);
    checks.is(
        "one that may not run",
        start(plain, "", &["x"], EMPTY_PATH),
        EACCES,
    );
    let _ = sys::close(plain);
    let _ = sys::unlink(cstr(place.as_bytes()).as_ptr());
    let _ = sys::symlink(c"/bin/sh".as_ptr().cast(), cstr(place.as_bytes()).as_ptr());
    checks.is("through a link", start(-100, place, &args, 0), 7);
    checks.is(
        "not through a link",
        start(-100, place, &args, NO_FOLLOW),
        ELOOP,
    );
    let _ = sys::unlink(cstr(place.as_bytes()).as_ptr());
    let _ = sys::close(shell);
    let _ = sys::close(directory);
}

/// Alarms and clocks that count the time on a CPU.
fn check_cpu_alarms(checks: &mut Checks) {
    const VIRTUAL: i32 = 1;
    const PROFILE: i32 = 2;
    let millisecond = 1000;
    let spend = |time: u64| {
        let start = process_time();
        while process_time() - start < time {
            core::hint::spin_loop();
        }
    };
    for (which, signal, name) in [(VIRTUAL, 26, "SIGVTALRM"), (PROFILE, 27, "SIGPROF")] {
        let _ = HANDLED.swap(0, Ordering::SeqCst);
        let _ = set_action(signal, handler(count_signal), 0, false);
        checks.is(name, sys::set_timer(which, 0, 30 * millisecond), 0);
        let _ = sleep(60);
        checks.is(
            "does not come during sleep",
            HANDLED.load(Ordering::SeqCst) as isize,
            0,
        );
        let (interval, left) = sys::timer_left(which);
        checks.that(
            &format!("what is left ({left} us)"),
            interval == 0 && (1..=30 * millisecond).contains(&left),
        );
        spend(60 * millisecond);
        let count = HANDLED.swap(0, Ordering::SeqCst);
        checks.is("comes after work", count as isize, 1);
        checks.that("and is over", sys::timer_left(which) == (0, 0));
        let _ = sys::set_timer(which, 10 * millisecond, 10 * millisecond);
        spend(100 * millisecond);
        let _ = sys::set_timer(which, 0, 0);
        let count = HANDLED.swap(0, Ordering::SeqCst);
        checks.that(&format!("comes again ({count})"), (4..=11).contains(&count));
        let _ = set_action(signal, DEFAULT, 0, false);
    }
    checks.is("no fourth timer", sys::set_timer(3, 0, 5), EINVAL);

    let clock = |number: isize, kind: i32| {
        let mut time = duration(0);
        let result = sys::clock_gettime(!(number as i32) << 3 | kind, &mut time);
        (result, time)
    };
    let own = sys::gettid();
    checks.is("the clock of a thread", clock(own, 6).0, 0);
    checks.is("the clock of a process", clock(sys::getpid(), 2).0, 0);
    let child = spawn(|| {
        spend(20 * millisecond);
        let _ = sys::pause();
        0
    });
    let _ = sleep(100);
    let (result, time) = clock(child, 2);
    checks.that(
        "that of another process",
        result == 0 && time.tv_sec == 0 && time.tv_nsec >= 20_000_000,
    );
    checks.is("not of its threads", clock(child, 6).0, EINVAL);
    let _ = sys::kill(child, 9);
    let _ = wait(child, 0);
    checks.is("nor of nobody", clock(child, 2).0, EINVAL);
}

/// Time on a CPU in microseconds.
fn process_time() -> u64 {
    let mut time = duration(0);
    let _ = sys::clock_gettime(2, &mut time);
    time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1000
}

fn check_timers(checks: &mut Checks) {
    let handled = || HANDLED.swap(0, Ordering::SeqCst);
    let _ = handled();
    let _ = set_action(SIGALRM, handler(count_signal), 0, false);
    let millisecond = 1000;
    checks.is("no alarm yet", sys::alarm(100), 0);
    checks.is("alarm returns what is left", sys::alarm(0), 100);
    let start = millis();
    checks.is("setitimer", sys::setitimer(0, 30 * millisecond), 0);
    checks.is("pause until the alarm", sys::pause(), EINTR);
    checks.takes("alarm", millis() - start, 30);
    checks.is("its handler ran", handled() as isize, 1);

    let start = millis();
    let _ = sys::setitimer(20 * millisecond, 20 * millisecond);
    for _ in 0..5 {
        let _ = sys::pause();
    }
    checks.takes("an alarm that repeats", millis() - start, 100);
    let (interval, left) = sys::getitimer();
    checks.that(
        &format!("getitimer ({interval} and {left} us)"),
        interval == 20 * millisecond && (1..=interval).contains(&left),
    );
    let status = status_of(|| (sys::getitimer() != (0, 0)).into());
    checks.is("a child has no alarm", status as isize, 0);
    let _ = sys::setitimer(0, 0);
    let _ = handled();
    let _ = sleep(50);
    checks.is("no alarm after the end", handled() as isize, 0);
    let status = status_of(|| {
        let _ = set_action(SIGALRM, DEFAULT, 0, false);
        let _ = sys::setitimer(0, 20 * millisecond);
        loop {
            core::hint::spin_loop();
        }
    });
    checks.is("an alarm ends a program", status as isize, SIGALRM.into());
    check_cpu_alarms(checks);
    check_program_timers(checks);
    let _ = set_action(SIGALRM, DEFAULT, 0, false);

    let start = millis();
    checks.is(
        "relative sleep",
        sys::clock_nanosleep(1, 0, &duration(30)),
        0,
    );
    checks.takes("relative sleep", millis() - start, 30);
    checks.is(
        "sleep until",
        sys::clock_nanosleep(1, 1, &duration(start + 80)),
        0,
    );
    checks.takes("sleep until", millis() - start, 80);
    checks.is(
        "until a past time",
        sys::clock_nanosleep(1, 1, &duration(1)),
        0,
    );
    checks.is(
        "with a wrong clock",
        sys::clock_nanosleep(77, 0, &duration(1)),
        EINVAL,
    );
}

/// Kind of the change, process, and status.
fn waitid(kind: i32, id: isize, options: i32) -> (isize, [i32; 3]) {
    let mut info = [0; 32];
    let result = sys::waitid(kind, id as i32, &mut info, options);
    (result, [info[2], info[4], info[6]])
}

/// Files that stand for a process.
fn check_handles(checks: &mut Checks) {
    const HANDLE: i32 = 3;
    const EXITED: i32 = 4;
    const NONBLOCK: u32 = 0o4000;
    const EAGAIN: isize = -11;
    const EBADF: isize = -9;
    let is_ready = |fd: isize, timeout| {
        let mut files = [sys::PollFd {
            fd: fd as i32,
            events: 1,
            revents: 0,
        }];
        sys::poll(files.as_mut_ptr(), 1, timeout) == 1 && files[0].revents == 1
    };
    let child = spawn(|| {
        let _ = sleep(100);
        7
    });
    let file = sys::pidfd_open(child, 0);
    checks.that("a file for a process", file >= 0 && !is_ready(file, 0));
    checks.is("reading it", sys::read(file as i32, &mut [0; 8]), EINVAL);
    checks.is(
        "a signal that does nothing",
        sys::pidfd_send_signal(file, 0, ptr::null(), 0),
        0,
    );
    let start = micros();
    checks.that("it tells when the process ends", is_ready(file, 5000));
    checks.that("and not later", micros() - start < 1_000_000);
    checks.that(
        "waiting with it",
        waitid(HANDLE, file, EXITED) == (0, [1, child as i32, 7]),
    );
    checks.that("still ready afterwards", is_ready(file, 0));
    checks.is(
        "no signal afterwards",
        sys::pidfd_send_signal(file, 0, ptr::null(), 0),
        ESRCH,
    );
    checks.is("waiting again", waitid(HANDLE, file, EXITED).0, ECHILD);
    let _ = sys::close(file as i32);

    let child = spawn(|| {
        let _ = sleep(10_000);
        0
    });
    let file = sys::pidfd_open(child, NONBLOCK);
    checks.is("not waiting", waitid(HANDLE, file, EXITED).0, EAGAIN);
    let mut info = [0; 32];
    checks.is(
        "another signal",
        sys::pidfd_send_signal(file, SIGKILL, &info, 0),
        EINVAL,
    );
    checks.is(
        "wrong flags",
        sys::pidfd_send_signal(file, SIGKILL, ptr::null(), 1),
        EINVAL,
    );
    info[0] = SIGKILL.into();
    checks.is(
        "a signal",
        sys::pidfd_send_signal(file, SIGKILL, &info, 0),
        0,
    );
    checks.that(
        "ended by it",
        is_ready(file, 5000)
            && waitid(HANDLE, file, EXITED) == (0, [2, child as i32, SIGKILL.into()]),
    );
    let _ = sys::close(file as i32);
    checks.is("no such process", sys::pidfd_open(99_999, 0), ESRCH);
    checks.is("no number of a process", sys::pidfd_open(0, 0), EINVAL);
    checks.is("unknown flags", sys::pidfd_open(1, 1), EINVAL);
    checks.is(
        "another file",
        sys::pidfd_send_signal(1, 0, ptr::null(), 0),
        EBADF,
    );
    checks.is(
        "waiting with another file",
        waitid(HANDLE, 1, EXITED).0,
        EBADF,
    );
}

fn check_waitid(checks: &mut Checks) {
    const PID: i32 = 1;
    const STOPPED: i32 = 2;
    const EXITED: i32 = 4;
    const KEEP: i32 = 0x0100_0000;
    let child = spawn(|| 42);
    let expected = (0, [1, child as i32, 42]);
    checks.that(
        "waitid can keep the child",
        waitid(PID, child, EXITED | KEEP) == expected,
    );
    checks.that("waitid", waitid(PID, child, EXITED) == expected);
    checks.is("waitid afterwards", waitid(PID, child, EXITED).0, ECHILD);
    checks.is("waitid for nothing", waitid(PID, child, 0).0, EINVAL);
    let child = spawn(|| {
        loop {
            let _ = sleep(1000);
        }
    });
    let nothing = (0, [0, 0, 0]);
    checks.that(
        "nothing yet",
        waitid(PID, child, EXITED | NO_HANG) == nothing,
    );
    let _ = sys::kill(child, SIGSTOP);
    let expected = (0, [5, child as i32, SIGSTOP.into()]);
    checks.that("waitid for a stop", waitid(PID, child, STOPPED) == expected);
    let _ = sys::kill(child, SIGKILL);
    let expected = (0, [2, child as i32, SIGKILL.into()]);
    checks.that("waitid for a kill", waitid(PID, child, EXITED) == expected);

    let group = sys::getpgid(0);
    checks.that(
        "getpgid",
        group > 0 && group == sys::getpgid(sys::getpid() as i32),
    );
    checks.that("getsid", sys::getsid(0) > 0);
    checks.is("getpgid of nobody", sys::getpgid(99_999), ESRCH);
    if sys::getuid() == 0 {
        let status = status_of(|| {
            let first = sys::setreuid(-1, 1000) == 0 && sys::geteuid() == 1000;
            let back = sys::setreuid(-1, 0) == 0 && sys::geteuid() == 0;
            let last = sys::setreuid(1000, 1000) == 0;
            let refused = sys::setreuid(0, -1) == EPERM && sys::setreuid(-1, 0) == EPERM;
            i32::from(!(first && back && last && refused))
        });
        checks.is("setreuid", status as isize, 0);
    }
}

fn check_stops(checks: &mut Checks) {
    const STOPPED: i32 = (SIGSTOP as i32) << 8 | 0x7f;
    let start = millis();
    let child = spawn(|| {
        let _ = sleep(300);
        3
    });
    let _ = sleep(20);
    let _ = sys::kill(child, SIGSTOP);
    checks.that("stop", wait(child, UNTRACED) == (child, STOPPED));
    checks.is("reported once", wait(child, UNTRACED | NO_HANG).0, 0);
    let _ = sys::kill(child, SIGUSR2);
    let _ = sleep(30);
    checks.is(
        "a stopped process does not see signals",
        wait(child, NO_HANG).0,
        0,
    );
    let _ = sys::kill(child, SIGCONT);
    checks.that(
        "a signal from before arrives when it continues",
        wait(child, 0) == (child, SIGUSR2.into()),
    );

    let child = spawn(|| {
        let _ = sleep(200);
        3
    });
    let _ = sleep(20);
    let _ = sys::kill(child, SIGSTOP);
    let _ = wait(child, UNTRACED);
    let _ = sys::kill(child, SIGCONT);
    checks.that("continue", wait(child, CONTINUED) == (child, 0xffff));
    let restarted = millis();
    checks.that(
        "a sleep goes on after a stop",
        wait(child, 0) == (child, exited(3)) && millis() - restarted < 220,
    );

    let child = spawn(|| {
        loop {
            core::hint::spin_loop();
        }
    });
    let _ = sys::kill(child, SIGSTOP);
    let _ = wait(child, UNTRACED);
    let _ = sys::kill(child, SIGKILL);
    checks.that(
        "SIGKILL ends a stopped process",
        wait(child, 0) == (child, SIGKILL.into()),
    );
    checks.that("stops do not wait for anything", millis() - start < 1500);
}

// Threads

global_asm!(
    r#"
.global proc_check_thread_start
proc_check_thread_start:
    call proc_check_run_thread
    ud2
"#
);

unsafe extern "C" {
    fn proc_check_thread_start();
}

struct Start {
    run: fn(usize) -> i32,
    argument: usize,
    status: AtomicI32,
}

struct Thread {
    tid: isize,
    start: &'static Start,
    is_alive: &'static AtomicU32,
}

#[unsafe(no_mangle)]
extern "C" fn proc_check_run_thread(start: &Start) -> ! {
    start
        .status
        .store((start.run)(start.argument), Ordering::SeqCst);
    sys::exit(0)
}

impl Thread {
    /// Nothing is freed, because the thread could still use it.
    fn new(run: fn(usize) -> i32, argument: usize) -> Self {
        let stack = vec![0u8; STACK].leak();
        let top = (stack.as_ptr() as usize + STACK) & !0xf;
        let start = alloc::boxed::Box::leak(alloc::boxed::Box::new(Start {
            run,
            argument,
            status: AtomicI32::new(-1),
        }));
        let is_alive = alloc::boxed::Box::leak(alloc::boxed::Box::new(AtomicU32::new(1)));
        let tid = sys::ristux_thread_create(
            proc_check_thread_start as *const () as usize,
            ptr::from_ref(start) as usize,
            top,
            0,
            is_alive.as_ptr(),
        );
        Self {
            tid,
            start,
            is_alive,
        }
    }

    /// Waits until the kernel tells that the thread has ended.
    fn id(&self) -> isize {
        self.tid
    }

    fn join(&self) -> i32 {
        loop {
            let tid = self.is_alive.load(Ordering::SeqCst);
            if tid == 0 {
                break;
            }
            let _ = futex_wait(self.is_alive, tid, None);
        }
        self.start.status.load(Ordering::SeqCst)
    }
}

/// The address of a piece of code that the kernel gives to every program.
const fn stub(number: usize) -> usize {
    0x4000_0000 + 0x20 * number
}

/// What the libraries for compilers without an assembler use.
fn check_stubs(checks: &mut Checks) {
    const ARCH_PRCTL: usize = 158;
    const SET_FS: usize = 0x1002;
    const GET_FS: usize = 0x1003;
    const GET_GS: usize = 0x1004;
    const LEN: usize = 64 * 1024;

    extern "C" fn vanish(stack: usize) -> ! {
        // SAFETY: nothing on the stack is used after this, and nobody else has it.
        let unmap_and_exit: extern "C" fn(usize, usize) -> ! =
            unsafe { core::mem::transmute(stub(8)) };
        unmap_and_exit(stack, LEN)
    }

    // SAFETY: the kernel puts functions of these types there.
    let (syscall, thread_data) = unsafe {
        (
            core::mem::transmute::<usize, extern "C" fn(usize, usize, usize) -> isize>(stub(2)),
            core::mem::transmute::<usize, extern "C" fn() -> usize>(stub(7)),
        )
    };
    checks.is("no thread data at the start", thread_data() as isize, 0);
    let mut block = [0usize; 2];
    let address = block.as_mut_ptr() as usize;
    block[0] = address;
    let block = core::hint::black_box(&block);
    let old = 0x4000_0000 + 2048;
    checks.is("set FS", syscall(ARCH_PRCTL, SET_FS, address), 0);
    checks.is("thread data", thread_data() as isize, block[0] as isize);
    let mut found = [0usize, usize::MAX];
    let place = found.as_mut_ptr() as usize;
    checks.is("get FS", syscall(ARCH_PRCTL, GET_FS, place), 0);
    checks.is("get GS", syscall(ARCH_PRCTL, GET_GS, place + 8), 0);
    // SAFETY: the kernel has written to it.
    let found = unsafe { (&raw const found).read_volatile() };
    checks.that("their values", found == [address, 0]);
    let status = status_of(|| i32::from(thread_data() != address));
    checks.is("a child has it too", status as isize, 0);
    let _ = syscall(ARCH_PRCTL, SET_FS, old);

    let mut is_gone = true;
    for _ in 0..50 {
        let is_alive = AtomicU32::new(1);
        let stack = sys::mmap(0, LEN, 3, 0x22, -1, 0);
        // As after a call: the return address is on the stack.
        let top = stack as usize + LEN - 8;
        let entry = vanish as extern "C" fn(usize) -> ! as usize;
        let tid = sys::ristux_thread_create(entry, stack as usize, top, 0, is_alive.as_ptr());
        if stack <= 0 || tid <= 0 {
            is_gone = false;
            break;
        }
        while is_alive.load(Ordering::SeqCst) != 0 {
            let _ = futex_wait(&is_alive, tid as u32, Some(1000));
        }
        is_gone &= sys::msync(stack as usize, LEN, 4) == ENOMEM;
    }
    checks.that("a thread that removes its stack", is_gone);
}

fn futex_wait(word: &AtomicU32, value: u32, millis: Option<u64>) -> isize {
    let timeout = millis.map(duration);
    let timeout = timeout.as_ref().map_or(ptr::null(), ptr::from_ref);
    sys::futex(word.as_ptr(), FUTEX_WAIT, value as i32, timeout)
}

fn futex_wake(word: &AtomicU32, count: i32) -> isize {
    sys::futex(word.as_ptr(), FUTEX_WAKE, count, ptr::null())
}

static WORD: AtomicU32 = AtomicU32::new(0);
static COUNTER: AtomicU64 = AtomicU64::new(0);
static SEEN: AtomicUsize = AtomicUsize::new(0);

/// A lock as programs build it with futexes.
struct Lock(AtomicU32);

static LOCK: Lock = Lock(AtomicU32::new(0));

impl Lock {
    fn take(&self) {
        if self
            .0
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
        while self.0.swap(2, Ordering::Acquire) != 0 {
            let _ = futex_wait(&self.0, 2, None);
        }
    }

    fn release(&self) {
        if self.0.swap(0, Ordering::Release) == 2 {
            let _ = futex_wake(&self.0, 1);
        }
    }
}

/// Starts a child that has the memory of this process, and runs `child` in it. Returns
/// when the child has ended or runs another program.
fn start_borrowing(call: usize, flags: usize, child: extern "C" fn(usize) -> !) -> isize {
    let pid;
    // SAFETY: the child uses the stack below that of the parent, which waits meanwhile
    // and then gets its registers back from the kernel.
    unsafe {
        asm!(
            "xor esi, esi",
            "xor edx, edx",
            "xor r10d, r10d",
            "xor r8d, r8d",
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "and rsp, -16",
            "call r12",
            "2:",
            in("r12") child,
            inout("rax") call as isize => pid,
            in("rdi") flags,
            clobber_abi("C"),
        );
    }
    pid
}

fn check_borrowed_memory(checks: &mut Checks) {
    const VFORK: usize = 58;
    const CLONE: usize = 56;
    const SHARE: usize = 0x100;
    const WAIT: usize = 0x4000;
    const SIGCHLD: usize = 17;
    static SEEN: AtomicU32 = AtomicU32::new(0);

    extern "C" fn write_and_exit(_: usize) -> ! {
        let _ = sleep(50);
        SEEN.fetch_add(1, Ordering::SeqCst);
        sys::exit_group(7)
    }
    extern "C" fn run_program(_: usize) -> ! {
        let _ = sleep(50);
        SEEN.fetch_add(1, Ordering::SeqCst);
        let args = [b"sleep\0".as_ptr(), b"1\0".as_ptr(), ptr::null()];
        let _ = sys::execve(
            b"/bin/sleep\0".as_ptr(),
            args.as_ptr(),
            [ptr::null()].as_ptr(),
        );
        sys::exit_group(127)
    }
    extern "C" fn sleep_long(_: usize) -> ! {
        let _ = sleep(1000);
        sys::exit_group(0)
    }

    for (name, call, flags) in [
        ("vfork", VFORK, 0),
        ("clone that lends", CLONE, SHARE | WAIT | SIGCHLD),
    ] {
        let _ = SEEN.swap(0, Ordering::SeqCst);
        let start = millis();
        let pid = start_borrowing(call, flags, write_and_exit);
        checks.takes(name, millis() - start, 50);
        checks.is(
            "the memory is the same",
            SEEN.load(Ordering::SeqCst) as isize,
            1,
        );
        checks.that("its child ends", wait(pid, 0) == (pid, exited(7)));
    }
    let start = millis();
    let pid = start_borrowing(VFORK, 0, run_program);
    checks.takes("until the child runs a program", millis() - start, 50);
    checks.is("which still runs", wait(pid, NO_HANG).0, 0);
    checks.is(
        "the memory is intact",
        SEEN.load(Ordering::SeqCst) as isize,
        2,
    );
    checks.that("the program ends", wait(pid, 0) == (pid, exited(0)));

    let _ = SEEN.swap(0, Ordering::SeqCst);
    let pid = start_borrowing(CLONE, WAIT | SIGCHLD, write_and_exit);
    checks.is("waiting alone", SEEN.load(Ordering::SeqCst) as isize, 0);
    let _ = wait(pid, 0);
    checks.is(
        "sharing without waiting",
        start_borrowing(CLONE, SHARE | SIGCHLD, write_and_exit),
        -22,
    );

    // A parent that waits can still be killed, and the child goes on.
    let parent = spawn(|| {
        let _ = start_borrowing(VFORK, 0, sleep_long);
        0
    });
    let _ = sleep(50);
    let start = millis();
    let _ = sys::kill(parent, SIGKILL);
    checks.is(
        "kill a waiting parent",
        wait(parent, 0).1 as isize,
        SIGKILL.into(),
    );
    checks.that("at once", millis() - start < 500);
}

fn text(path: &str) -> String {
    let fd = sys::open(cstr(path.as_bytes()).as_ptr(), 0, 0) as i32;
    let mut data = vec![0; 4096];
    let len = sys::read(fd, &mut data).max(0) as usize;
    let _ = sys::close(fd);
    String::from_utf8_lossy(&data[..len]).into_owned()
}

fn check_threads(checks: &mut Checks) {
    check_stubs(checks);
    let pid = sys::getpid();
    checks.is("tid of the first thread", sys::gettid(), pid);
    let thread = Thread::new(
        |_| {
            SEEN.store(sys::getpid() as usize, Ordering::SeqCst);
            sys::gettid() as i32
        },
        0,
    );
    let status = thread.join();
    checks.is(
        "threads have the same pid",
        SEEN.load(Ordering::SeqCst) as isize,
        pid,
    );
    checks.is("a thread knows its tid", status as isize, thread.tid);
    checks.is("nobody waits for threads", wait(thread.tid, 0).0, ECHILD);

    // Each has a name and a directory of its own.
    static IS_NAMED: AtomicUsize = AtomicUsize::new(0);
    let own = sys::getpid();
    let thread = Thread::new(
        |_| {
            let _ = sys::prctl(15, [c"worker".as_ptr() as usize, 0, 0, 0]);
            IS_NAMED.store(1, Ordering::SeqCst);
            while IS_NAMED.load(Ordering::SeqCst) == 1 {
                let _ = sleep(1);
            }
            0
        },
        0,
    );
    while IS_NAMED.load(Ordering::SeqCst) == 0 {
        let _ = sleep(1);
    }
    let of = |tid: isize, file: &str| text(&format!("/proc/{own}/task/{tid}/{file}"));
    checks.that("its name", of(thread.tid, "comm") == "worker\n");
    checks.that("not that of others", of(own, "comm") == "proc_check\n");
    let numbers = format!("Tgid:\t{own}\nNgid:\t0\nPid:\t{}\n", thread.tid);
    checks.that("its numbers", of(thread.tid, "status").contains(&numbers));
    let start = format!("{} (worker) ", thread.tid);
    checks.that("its times", of(thread.tid, "stat").starts_with(&start));
    checks.that("a thread of others", {
        text(&format!("/proc/1/task/{}/comm", thread.tid)).is_empty()
    });
    IS_NAMED.store(2, Ordering::SeqCst);
    let _ = thread.join();
    checks.that("it goes with it", of(thread.tid, "comm").is_empty());
    checks.is("threads are no children", wait(-1, NO_HANG).0, ECHILD);

    // Files and the directory belong to all threads.
    let thread = Thread::new(
        |_| {
            let _ = sys::chdir(cstr(b"/tmp").as_ptr());
            pipe()[1]
        },
        0,
    );
    let fd = thread.join();
    checks.is("a file that a thread opened", sys::write(fd, b"abc"), 3);
    let mut path = [0; 16];
    let _ = sys::getcwd(path.as_mut_ptr(), path.len());
    checks.that(
        "a directory that a thread chose",
        path.starts_with(b"/tmp\0"),
    );
    close([fd - 1, fd]);
    let _ = sys::chdir(cstr(b"/").as_ptr());

    let threads: Vec<Thread> = (0..8)
        .map(|_| {
            Thread::new(
                |_| {
                    for _ in 0..2000 {
                        LOCK.take();
                        let value = COUNTER.load(Ordering::Relaxed);
                        if value % 64 == 0 {
                            let _ = sys::sched_yield();
                        }
                        COUNTER.store(value + 1, Ordering::Relaxed);
                        LOCK.release();
                    }
                    0
                },
                0,
            )
        })
        .collect();
    let ok = threads.iter().all(|thread| thread.join() == 0);
    let count = COUNTER.load(Ordering::SeqCst);
    checks.that(
        &format!("8 threads with a lock count to 16000 ({count})"),
        ok && count == 16_000,
    );

    // Futexes
    checks.is(
        "futex with another value",
        futex_wait(&WORD, 1, None),
        EAGAIN,
    );
    let start = millis();
    checks.is("futex timeout", futex_wait(&WORD, 0, Some(50)), ETIMEDOUT);
    checks.takes("futex timeout", millis() - start, 50);
    checks.is("futex without waiters", futex_wake(&WORD, 1), 0);
    let threads: Vec<Thread> = (0..5)
        .map(|_| Thread::new(|_| futex_wait(&WORD, 0, None) as i32, 0))
        .collect();
    let _ = sleep(30);
    checks.is("futex wakes as many as asked", futex_wake(&WORD, 2), 2);
    checks.is("futex wakes the others", futex_wake(&WORD, 100), 3);
    checks.that(
        "futex waiters return 0",
        threads.iter().all(|thread| thread.join() == 0),
    );

    // Signals block per thread.
    let _ = change_mask(BLOCK, SIGUSR1);
    let _ = set_action(SIGUSR1, handler(count_signal), 0, false);
    HANDLED.store(0, Ordering::SeqCst);
    let thread = Thread::new(
        |_| {
            let _ = change_mask(UNBLOCK, SIGUSR1);
            i32::from(sleep(2000) == EINTR)
        },
        0,
    );
    let _ = sleep(20);
    let _ = sys::kill(pid, SIGUSR1);
    checks.is(
        "a signal goes to a thread that wants it",
        thread.join() as isize,
        1,
    );
    checks.is("only once", HANDLED.load(Ordering::SeqCst) as isize, 1);
    let _ = change_mask(UNBLOCK, SIGUSR1);
    let _ = set_action(SIGUSR1, DEFAULT, 0, false);

    // The end of a program ends all threads.
    let wait_forever = |_| futex_wait(&WORD, 0, None) as i32;
    let status = status_of(|| {
        let _ = Thread::new(wait_forever, 0);
        let _ = Thread::new(
            |_| {
                let _ = sleep(20);
                sys::exit_group(5)
            },
            0,
        );
        let _ = futex_wait(&WORD, 0, None);
        1
    });
    checks.is(
        "a thread ends the program",
        status as isize,
        exited(5) as isize,
    );
    let status = status_of(|| {
        let _ = Thread::new(
            |_| loop {
                core::hint::spin_loop();
            },
            0,
        );
        let _ = Thread::new(wait_forever, 0);
        let _ = sleep(20);
        6
    });
    checks.is(
        "the program ends busy threads",
        status as isize,
        exited(6) as isize,
    );
    let child = spawn(|| {
        for _ in 0..4 {
            let _ = Thread::new(wait_forever, 0);
        }
        wait_forever(0)
    });
    let _ = sleep(20);
    let _ = sys::kill(child, SIGSTOP);
    let _ = wait(child, UNTRACED);
    let _ = sys::kill(child, SIGTERM);
    let _ = sys::kill(child, SIGCONT);
    checks.is(
        "a signal ends all threads",
        wait(child, 0).1 as isize,
        SIGTERM.into(),
    );

    // Another program replaces all threads and keeps the number of the process.
    let child = spawn(|| {
        let _ = Thread::new(
            |_| {
                let _ = sleep(20);
                let path = cstr(b"/bin/proc_check");
                let mode = cstr(b"pid");
                let args = [path.as_ptr(), mode.as_ptr(), ptr::null()];
                let _ = sys::execve(path.as_ptr(), args.as_ptr(), [ptr::null()].as_ptr());
                sys::exit_group(98)
            },
            0,
        );
        wait_forever(0)
    });
    checks.is(
        "a thread starts another program",
        wait(child, 0).1 as isize,
        exited((child & 0x7f) as i32) as isize,
    );

    let mut ok = true;
    for _ in 0..200 {
        ok &= Thread::new(|value| value as i32, 9).join() == 9;
    }
    checks.that("200 threads one after the other", ok);
}

fn check_waiting(checks: &mut Checks) {
    for time in [1, 10, 35, 100] {
        let start = millis();
        checks.is("sleep", sleep(time), 0);
        checks.takes("sleep", millis() - start, time);
    }
    let wrong = sys::Timespec {
        tv_sec: 0,
        tv_nsec: 1_000_000_000,
    };
    checks.is("a wrong duration", sys::nanosleep(&wrong), EINVAL);

    // Poll with more descriptors than there were once allowed.
    let pipes: Vec<[i32; 2]> = (0..80).map(|_| pipe()).collect();
    let mut fds: Vec<sys::PollFd> = pipes
        .iter()
        .map(|ends| sys::PollFd {
            fd: ends[0],
            events: POLLIN,
            revents: 0,
        })
        .collect();
    let mut poll = |timeout: i32| {
        let ready = sys::poll(fds.as_mut_ptr(), fds.len(), timeout);
        let first = fds.iter().position(|fd| fd.revents & POLLIN != 0);
        (ready, first)
    };
    checks.that("poll returns at once", poll(0) == (0, None));
    let start = millis();
    checks.that("poll without events", poll(50) == (0, None));
    checks.takes("poll timeout", millis() - start, 50);
    let child = spawn(|| {
        let _ = sleep(30);
        sys::write(pipes[70][1], b"x") as i32
    });
    let start = millis();
    checks.that("poll finds the right pipe", poll(5000) == (1, Some(70)));
    checks.takes("poll wakes up", millis() - start, 30);
    let _ = wait(child, 0);
    for ends in pipes {
        close(ends);
    }
    let mut closed = sys::PollFd {
        fd: 200,
        events: POLLIN,
        revents: 0,
    };
    let ready = sys::poll(&mut closed, 1, -1);
    checks.that(
        "poll with a closed descriptor",
        ready == 1 && closed.revents == POLLNVAL,
    );
    checks.is(
        "read from a closed descriptor",
        sys::read(200, &mut [0]),
        EBADF,
    );

    // A full pipe
    let ends = pipe();
    let child = spawn(|| {
        let _ = sys::close(ends[1]);
        let mut buffer = vec![0; 10_000];
        let mut sum = 0u32;
        loop {
            match sys::read(ends[0], &mut buffer) {
                1.. => {}
                _ => break,
            }
            sum += 1;
            if sum % 8 == 0 {
                let _ = sleep(1);
            }
        }
        i32::from(sum < 100)
    });
    let _ = sys::close(ends[0]);
    let data = vec![7u8; 1024 * 1024];
    checks.is(
        "a large write waits for the reader",
        sys::write(ends[1], &data),
        data.len() as isize,
    );
    let parts = [&data[..100_000], &data[..200_000]].map(|part| sys::Iovec {
        base: part.as_ptr().cast_mut(),
        len: part.len(),
    });
    checks.is(
        "a large write from several buffers waits too",
        sys::writev(ends[1], &parts),
        300_000,
    );
    let _ = sys::close(ends[1]);
    checks.is("the reader got everything", wait(child, 0).1 as isize, 0);

    // Locks on files
    let path = cstr(b"/tmp/proc_check_lock");
    let open = || sys::open(path.as_ptr(), 0o102, 0o600) as i32;
    let fd = open();
    let _ = sys::flock(fd, LOCK_EXCLUSIVE);
    let child = spawn(|| {
        // Otherwise the lock stays for as long as this process.
        let _ = sys::close(fd);
        let fd = open();
        let is_taken = sys::flock(fd, LOCK_EXCLUSIVE | LOCK_NOW) == EAGAIN;
        i32::from(!is_taken || sys::flock(fd, LOCK_EXCLUSIVE) != 0)
    });
    let _ = sleep(30);
    checks.is("a lock is held", wait(child, NO_HANG).0, 0);
    let _ = sys::close(fd);
    checks.is("closing the file releases it", wait(child, 0).1 as isize, 0);
    let _ = sys::unlink(path.as_ptr());
}

fn cpus() -> u64 {
    let mut mask = [0; 8];
    let _ = sys::sched_getaffinity(0, &mut mask);
    u64::from_le_bytes(mask)
}

fn current_cpu() -> u32 {
    let mut cpu = u32::MAX;
    let _ = sys::getcpu(&mut cpu, ptr::null_mut());
    cpu
}

fn cpu_millis() -> u64 {
    let mut time = sys::Timespec::default();
    let _ = sys::clock_gettime(2, &mut time);
    (time.tv_sec * 1000 + time.tv_nsec / 1_000_000) as u64
}

/// Starts programs that want a CPU for the same second, after `prepare`, and returns how
/// many milliseconds of it each one got.
fn compete(prepare: &[&dyn Fn()]) -> Vec<u64> {
    let ends = pipe();
    let begin = millis() + 40;
    let children: Vec<isize> = prepare
        .iter()
        .enumerate()
        .map(|(index, prepare)| {
            spawn(|| {
                prepare();
                let _ = sleep(begin.saturating_sub(millis()));
                let used = cpu_millis();
                while millis() < begin + 1000 {
                    core::hint::spin_loop();
                }
                let result = [index as u64, cpu_millis() - used].map(u64::to_le_bytes);
                let _ = sys::write(ends[1], result.as_flattened());
                0
            })
        })
        .collect();
    let used = results(ends, prepare.len());
    for child in children {
        let _ = wait(child, 0);
    }
    close(ends);
    used
}

fn nanos() -> u64 {
    let mut time = sys::Timespec::default();
    let _ = sys::clock_gettime(1, &mut time);
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

/// How many milliseconds too late a program wakes up at most, when it sleeps for 20 ms
/// again and again.
fn latest_wake_up(rounds: usize) -> u64 {
    (0..rounds)
        .map(|_| {
            let start = millis();
            let _ = sleep(20);
            (millis() - start).saturating_sub(20)
        })
        .max()
        .unwrap_or(0)
}

/// Runs these at the same time, and returns how long each one used a CPU.
fn race(programs: &[&dyn Fn()]) -> Vec<u64> {
    let ends = pipe();
    let children: Vec<isize> = programs
        .iter()
        .enumerate()
        .map(|(index, program)| {
            spawn(|| {
                program();
                let result = [index as u64, cpu_millis()].map(u64::to_le_bytes);
                let _ = sys::write(ends[1], result.as_flattened());
                0
            })
        })
        .collect();
    let used = results(ends, programs.len());
    for child in children {
        let _ = wait(child, 0);
    }
    close(ends);
    used
}

fn results(ends: [i32; 2], count: usize) -> Vec<u64> {
    let mut used = vec![0; count];
    for _ in 0..count {
        let mut result = [0; 16];
        let _ = sys::read(ends[0], &mut result);
        used[usize::from(result[0])] = u64::from_le_bytes(result[8..].try_into().unwrap_or([0; 8]));
    }
    used
}

fn check_scheduling(checks: &mut Checks) {
    // The timer switches between these while they use the FPU.
    let children: Vec<isize> = (1..=8u64)
        .map(|value| {
            spawn(move || {
                let end = millis() + 300;
                while millis() < end {
                    fill_fpu(value);
                    for _ in 0..20_000 {
                        core::hint::spin_loop();
                    }
                    if !has_fpu(value) {
                        return 1;
                    }
                }
                0
            })
        })
        .collect();
    let ok = children.iter().all(|child| wait(*child, 0).1 == 0);
    checks.that("each program has its own FPU registers", ok);

    // On one CPU
    let all = cpus();
    let one = 1u64 << all.trailing_zeros();
    let pin = || {
        let _ = sys::sched_setaffinity(0, one);
    };
    let used = compete(&[&pin, &pin, &pin]);
    checks.that(
        &format!("equal programs share a CPU ({used:?} ms)"),
        used.iter().all(|used| used.abs_diff(333) <= 17),
    );
    let nice = |nice| {
        move || {
            pin();
            let _ = sys::setpriority(0, 0, nice);
        }
    };
    let used = compete(&[&nice(0), &nice(5)]);
    checks.that(
        &format!("nice 5 gets a third of nice 0 ({used:?} ms)"),
        used[1].abs_diff(1000 * 335 / (1024 + 335)) <= 25,
    );
    let sleepy = || {
        pin();
        // Stays ahead of its share as much as it can, and then sleeps shortly.
        let end = millis() + 900;
        while millis() < end {
            let start = nanos();
            while nanos() - start < 3_000_000 {
                core::hint::spin_loop();
            }
            let _ = sys::nanosleep(&sys::Timespec {
                tv_sec: 0,
                tv_nsec: 200_000,
            });
        }
    };
    let steady = || {
        pin();
        let end = millis() + 900;
        while millis() < end {
            core::hint::spin_loop();
        }
    };
    let used = race(&[&steady, &sleepy]);
    checks.that(
        &format!("short sleeps are no advantage ({used:?} ms)"),
        used[1] <= used[0] + 40,
    );
    let idle = || {
        pin();
        let _ = sys::sched_setscheduler(0, 5, 0);
    };
    let used = compete(&[&pin, &idle]);
    checks.that(
        &format!("an idle program does not disturb ({used:?} ms)"),
        used[1] <= 25,
    );
    if sys::getuid() == 0 {
        let urgent = || {
            pin();
            let _ = sys::sched_setscheduler(0, 1, 10);
        };
        let used = compete(&[&pin, &urgent]);
        checks.that(
            &format!("a real-time program goes first, but not for ever ({used:?} ms)"),
            used[1] >= 850 && used[0] >= 10,
        );
    }

    // On all
    let count = all.count_ones() as usize;
    let nothing = || {};
    let busy: Vec<&dyn Fn()> = (0..count).map(|_| &nothing as &dyn Fn()).collect();
    let used = compete(&busy);
    checks.that(
        &format!("one busy program for each CPU ({used:?} ms)"),
        used.iter().all(|used| *used >= 900),
    );
    let busy: Vec<&dyn Fn()> = (0..count * 2).map(|_| &nothing as &dyn Fn()).collect();
    // Meanwhile others still get their turn soon. An idle system shows how late the timer itself
    // is: up to 10 ms in QEMU on macOS, which delays it to save power.
    let idle = latest_wake_up(40);
    checks.that(
        &format!("the timer is in time ({idle} ms late)"),
        idle <= 15,
    );
    let child = spawn(|| latest_wake_up(40) as i32);
    let used = compete(&busy);
    checks.that(
        &format!("two busy programs for each CPU ({used:?} ms)"),
        used.iter().all(|used| used.abs_diff(500) <= 40),
    );
    let latest = (wait(child, 0).1 >> 8) as u64;
    checks.that(
        &format!("a sleeper wakes up in time ({latest} ms late)"),
        latest <= idle + 6,
    );

    // The same while all CPUs are busy inside the kernel.
    let children: Vec<isize> = (0..count * 2)
        .map(|index| {
            spawn(move || {
                let path = format!("/tmp/proc_check_{index}");
                let path = cstr(path.as_bytes());
                let data = vec![5; 4_000_000];
                let end = millis() + 1000;
                let mut ok = true;
                while millis() < end {
                    let fd = sys::open(path.as_ptr(), 0o1102, 0o600) as i32;
                    ok &= sys::write(fd, &data) == data.len() as isize;
                    let _ = sys::close(fd);
                }
                let _ = sys::unlink(path.as_ptr());
                i32::from(!ok)
            })
        })
        .collect();
    let latest = latest_wake_up(40);
    let ok = children.iter().all(|child| wait(*child, 0).1 == 0);
    checks.that("large files at the same time", ok);
    checks.that(
        &format!("a sleeper interrupts the kernel ({latest} ms late)"),
        latest <= idle + 6,
    );

    let mut times: Vec<u64> = (0..21)
        .map(|_| {
            let start = nanos();
            let _ = sys::nanosleep(&sys::Timespec {
                tv_sec: 0,
                tv_nsec: 1_000_000,
            });
            nanos() - start
        })
        .collect();
    times.sort_unstable();
    let micros = times[10] / 1000;
    checks.that(
        &format!("1 ms of sleep takes {micros} us"),
        (1000..2000).contains(&micros),
    );
}

fn ioprio_set(which: usize, who: usize, value: usize) -> isize {
    // SAFETY: the call takes only numbers.
    unsafe { sys::syscall6(251, which, who, value, 0, 0, 0) }
}

fn ioprio_get(which: usize, who: usize) -> isize {
    // SAFETY: as above.
    unsafe { sys::syscall6(252, which, who, 0, 0, 0, 0) }
}

/// Size, policy, flags, nice value, priority, and times, as numbers of 32 bits.
fn attributes() -> [u32; 14] {
    let mut found = [0; 14];
    // SAFETY: the array has the size that is given.
    let _ = unsafe { sys::syscall6(315, 0, found.as_mut_ptr() as usize, 56, 0, 0, 0) };
    found
}

fn set_attributes(values: &mut [u32; 14]) -> isize {
    // SAFETY: the kernel reads the array, and writes the first number if it is wrong.
    unsafe { sys::syscall6(314, 0, values.as_mut_ptr() as usize, 0, 0, 0, 0) }
}

/// A thread may choose any CPU, and children inherit its choice.
fn check_cpus(checks: &mut Checks) {
    let all = cpus();
    checks.that("there is a CPU", all != 0);
    let mut ok = true;
    for cpu in (0..64).filter(|cpu| all & 1 << cpu != 0) {
        ok &= sys::sched_setaffinity(0, 1 << cpu) == 0;
        ok &= current_cpu() == cpu && cpus() == 1 << cpu;
    }
    checks.that("a thread moves to the CPU that it wants", ok);
    let inherited = status_of(|| cpus().count_ones() as i32);
    checks.is(
        "a child stays there too",
        inherited as isize,
        exited(1) as isize,
    );
    let _ = sys::sched_setaffinity(0, all);
    checks.is("no CPU at all", sys::sched_setaffinity(0, 0), EINVAL);
    checks.is(
        "a thread that does not exist",
        sys::sched_setaffinity(99_999, 1),
        ESRCH,
    );
}

fn check_settings(checks: &mut Checks) {
    check_cpus(checks);

    checks.is("nice value", sys::getpriority(0, 0), 20);
    let status = status_of(|| {
        let _ = sys::setpriority(0, 0, 100);
        let highest = sys::getpriority(0, 0);
        let inherited = status_of(|| sys::getpriority(0, 0) as i32);
        i32::from(highest != 1 || inherited != exited(1))
    });
    checks.is(
        "the nice value has a limit and is inherited",
        status as isize,
        0,
    );
    checks.is("wrong kind of priority", sys::getpriority(3, 0), EINVAL);
    checks.is("no priority for disks yet", ioprio_get(1, 0), 0);
    const SLOW: usize = 2 << 13 | 6;
    let status = status_of(|| {
        let is_set = ioprio_set(1, 0, SLOW) == 0 && ioprio_get(1, 0) == SLOW as isize;
        let inherited = status_of(|| i32::from(ioprio_get(1, 0) != SLOW as isize));
        // The most urgent one of the whole group counts.
        let _ = sys::setpgid(0, 0);
        let of_group = ioprio_get(2, 0) == SLOW as isize;
        i32::from(!(is_set && of_group && inherited == 0))
    });
    checks.is("a priority for disks", status as isize, 0);
    let status = status_of(|| {
        let mut own = attributes();
        let is_usual = own[0] == 56 && own[1] == 0 && own[6] == 3_000_000;
        (own[1], own[4], own[6]) = (3, 7, 5_000_000);
        let is_set = set_attributes(&mut own) == 0 && attributes() == own;
        let is_seen = sys::sched_getscheduler(0) == 3 && sys::getpriority(0, 0) == 13;
        // 0x18 keeps both the policy and the rest.
        (own[1], own[2], own[4]) = (1, 0x18, 9);
        let is_kept = set_attributes(&mut own) == 0 && sys::getpriority(0, 0) == 13;
        i32::from(!(is_usual && is_set && is_seen && is_kept))
    });
    checks.is("all settings at once", status as isize, 0);
    let mut wrong = attributes();
    wrong[1] = 6;
    checks.is("an unknown policy", set_attributes(&mut wrong), EINVAL);
    wrong[0] = 40;
    checks.is(
        "settings that are too short",
        set_attributes(&mut wrong),
        -7,
    );
    checks.is("the size that is known", wrong[0] as isize, 56);
    checks.is("a wrong class", ioprio_set(1, 0, 4 << 13), EINVAL);
    checks.is("a wrong level", ioprio_set(1, 0, 2 << 13 | 8), EINVAL);
    checks.is("a wrong kind of thread", ioprio_get(0, 0), EINVAL);
    checks.is(
        "a thread that is not there",
        ioprio_set(1, 99_999, SLOW),
        ESRCH,
    );
    checks.is("policy", sys::sched_getscheduler(0), 0);
    checks.is("wrong policy", sys::sched_setscheduler(0, 9, 0), EINVAL);
    checks.is("wrong priority", sys::sched_setscheduler(0, 0, 1), EINVAL);
    if sys::getuid() == 0 {
        let status = status_of(|| {
            let user = sys::setuid(1000) == 0;
            let real_time = sys::sched_setscheduler(0, 2, 1) == EPERM;
            let faster = sys::setpriority(0, 0, -1) == EACCES;
            let slower = sys::setpriority(0, 0, 3) == 0;
            let others = sys::setpriority(0, 1, 5) == EPERM;
            let disk = ioprio_set(1, 0, 1 << 13) == EPERM && ioprio_set(1, 1, SLOW) == EPERM;
            i32::from(!(user && real_time && faster && slower && others && disk))
        });
        checks.is("what normal users may change", status as isize, 0);
    }
}

static SHARED: AtomicUsize = AtomicUsize::new(0);

/// Threads on all CPUs use memory while another one takes it away and gives back new
/// memory. Nobody may see a page that already belongs to somebody else.
fn check_shared_memory(checks: &mut Checks) {
    const PAGE: usize = 4096;
    const PAGES: usize = 16;
    let status = status_of(|| {
        let area = sys::mmap(0, PAGES * PAGE, 3, 0x22, -1, 0);
        if area < 0 {
            return 1;
        }
        SHARED.store(area as usize, Ordering::SeqCst);
        let threads: Vec<Thread> = (0..4)
            .map(|index| {
                Thread::new(
                    |index| {
                        let area = SHARED.load(Ordering::SeqCst);
                        let mut wrong = 0;
                        while WORD.load(Ordering::SeqCst) == 0 {
                            for page in 0..PAGES {
                                let place = (area + page * PAGE + index * 8) as *mut u64;
                                // SAFETY: always mapped, though the page changes.
                                let value = unsafe {
                                    let value = place.read_volatile();
                                    place.write_volatile(index as u64 + 1);
                                    value
                                };
                                wrong |= i32::from(value != 0 && value != index as u64 + 1);
                            }
                        }
                        wrong
                    },
                    index,
                )
            })
            .collect();
        let end = millis() + 700;
        let mut failed = false;
        while millis() < end {
            // Other programs would get the freed pages, and fill them.
            for page in 0..PAGES {
                let addr = area as usize + page * PAGE;
                failed |= sys::mmap(addr, PAGE, 3, 0x32, -1, 0) != addr as isize;
            }
            let _ = status_of(|| {
                let data = vec![0xffu8; 200_000];
                i32::from(data[1000] != 0xff)
            });
        }
        WORD.store(1, Ordering::SeqCst);
        let ok = threads.iter().all(|thread| thread.join() == 0);
        i32::from(failed || !ok)
    });
    checks.is("memory that changes under threads", status as isize, 0);
}

/// Does things of all kinds until `end`. Returns 0, or the number of what failed.
fn work(index: i32, end: u64) -> i32 {
    const KINDS: i32 = 9;
    let mut round = index;
    while millis() < end {
        round += 1;
        let ok = match round % KINDS {
            0 => status_of(move || round & 0x7f) == exited(round & 0x7f),
            1 => work_with_signals(),
            2 => work_with_pipe(),
            3 => {
                let threads: Vec<Thread> = (0..3)
                    .map(|value| Thread::new(|value| value as i32, value))
                    .collect();
                let results = threads.iter().map(Thread::join);
                results.zip(0..).all(|(found, value)| found == value)
            }
            4 => work_with_file(index),
            5 => {
                let status = status_of(|| {
                    let args = [c"true".as_ptr().cast(), ptr::null()];
                    let _ = sys::execve(c"/bin/true".as_ptr().cast(), args.as_ptr(), &ptr::null());
                    1
                });
                status == 0
            }
            6 => work_with_memory(),
            7 => {
                let all = cpus();
                let one = 1 << (round as u32 % all.count_ones());
                let ok = sys::sched_setaffinity(0, one) == 0 && cpus() == one;
                ok && sys::sched_setaffinity(0, all) == 0
            }
            _ => {
                let start = millis();
                let _ = sleep(3);
                millis() >= start + 3
            }
        };
        if !ok {
            return 1 + round % KINDS;
        }
    }
    0
}

fn work_with_signals() -> bool {
    let child = spawn(|| {
        loop {
            core::hint::spin_loop();
        }
    });
    let _ = sys::kill(child, SIGSTOP);
    let _ = sys::kill(child, SIGCONT);
    let _ = sys::kill(child, SIGKILL);
    wait(child, 0) == (child, SIGKILL.into())
}

fn work_with_pipe() -> bool {
    const LEN: usize = 5000;
    let ends = pipe();
    let child = spawn(|| sys::write(ends[1], &[7; LEN]) as i32 / 100);
    let mut data = [0; LEN];
    let mut len = 0;
    while len < LEN {
        match sys::read(ends[0], &mut data[len..]) {
            count @ 1.. => len += count as usize,
            _ => break,
        }
    }
    close(ends);
    wait(child, 0).1 == exited(50) && data == [7; LEN]
}

fn work_with_file(index: i32) -> bool {
    const LEN: usize = 9000;
    let path = format!("/root/proc_check_{index}");
    let path = cstr(path.as_bytes());
    let mut data = [0; LEN];
    let value = index as u8 + 1;
    let fd = sys::open(path.as_ptr(), 0o1102, 0o600) as i32;
    let ok = sys::write(fd, &[value; LEN]) == LEN as isize
        && sys::lseek(fd, 0, 0) == 0
        && sys::read(fd, &mut data) == LEN as isize
        && data == [value; LEN];
    let _ = sys::close(fd);
    ok && sys::unlink(path.as_ptr()) == 0
}

/// A child and its parent write to the same pages, which each of them then copies.
fn work_with_memory() -> bool {
    const LEN: usize = 64 * 4096;
    let area = sys::mmap(0, LEN, 3, 0x22, -1, 0);
    if area < 0 {
        return false;
    }
    let fill = |value: u8| {
        for place in (area as usize..area as usize + LEN).step_by(512) {
            // SAFETY: just mapped, and used only here.
            unsafe { (place as *mut u8).write_volatile(value) };
        }
    };
    let has_only = |value: u8| {
        (area as usize..area as usize + LEN)
            .step_by(512)
            // SAFETY: as above.
            .all(|place| unsafe { (place as *const u8).read_volatile() } == value)
    };
    fill(1);
    let child = spawn(|| {
        fill(2);
        i32::from(!has_only(2))
    });
    fill(3);
    let ok = has_only(3) && wait(child, 0).1 == 0;
    sys::munmap(area as usize, LEN) == 0 && ok
}

/// Everything at once, on all CPUs.
fn check_stress(checks: &mut Checks) {
    let end = millis() + 1500;
    let children: Vec<isize> = (0..6)
        .map(|index| spawn(move || work(index, end)))
        .collect();
    for child in children {
        let status = wait(child, 0).1 as isize;
        checks.is("everything at once", status, 0);
    }
}

/// The same for a long time. New programs start every ten seconds, and what the system
/// has lost since the first ones is shown.
fn stress(seconds: u64) -> i32 {
    let count = cpus().count_ones() as i32 * 3;
    let start = millis();
    let mut first = None;
    let mut latest = 0;
    while millis() < start + seconds * 1000 {
        let end = millis() + 10_000;
        let children: Vec<isize> = (0..count)
            .map(|index| spawn(move || work(index, end)))
            .collect();
        latest = latest.max(latest_wake_up(400));
        for child in children {
            let status = wait(child, 0).1;
            if status != 0 {
                print(&format!("proc_check: stress FAILED: status {status:#x}\n"));
                return 1;
            }
        }
        let free = free_memory();
        let first = *first.get_or_insert(free);
        print(&format!(
            "proc_check: {} s, {} KiB lost, {latest} ms late at most\n",
            (millis() - start) / 1000,
            first as i64 - free as i64,
        ));
    }
    print("proc_check: stress passed\n");
    0
}

fn run_cpus() -> i32 {
    let mut checks = Checks::new("proc_check", false);
    check_cpus(&mut checks);
    checks.finish()
}

fn run_all(is_verbose: bool) -> i32 {
    let mut checks = Checks::new("proc_check", is_verbose);
    for check in [
        check_processes,
        check_signals,
        check_signal_waiting,
        check_timers,
        check_starting_open_files,
        check_waitid,
        check_handles,
        check_stops,
        check_threads,
        check_borrowed_memory,
        check_waiting,
        check_settings,
        check_shared_memory,
        check_stress,
        check_scheduling,
    ] {
        check(&mut checks);
    }
    checks.finish()
}

fn measure() -> i32 {
    const ROUNDS: u64 = 20_000;
    let rate = |start: u64, rounds: u64| (micros() - start) * 1000 / rounds;

    let start = micros();
    for _ in 0..ROUNDS {
        let _ = sys::getppid();
    }
    print(&format!(
        "proc_check: system call {} ns\n",
        rate(start, ROUNDS)
    ));

    let (there, back) = (pipe(), pipe());
    let child = spawn(|| {
        let mut byte = [0];
        for _ in 0..ROUNDS {
            let _ = sys::read(there[0], &mut byte);
            let _ = sys::write(back[1], &byte);
        }
        0
    });
    let start = micros();
    let mut byte = [0];
    for _ in 0..ROUNDS {
        let _ = sys::write(there[1], &byte);
        let _ = sys::read(back[0], &mut byte);
    }
    print(&format!(
        "proc_check: message to another process and back {} ns\n",
        rate(start, ROUNDS)
    ));
    let _ = wait(child, 0);

    let start = micros();
    for _ in 0..300 {
        let _ = status_of(|| 0);
    }
    print(&format!(
        "proc_check: fork, exit, and wait {} ns\n",
        rate(start, 300)
    ));
    let start = micros();
    for _ in 0..1000 {
        let _ = Thread::new(|_| 0, 0).join();
    }
    print(&format!("proc_check: thread {} ns\n", rate(start, 1000)));
    0
}

fn main(args: &[&[u8]]) -> i32 {
    match args.get(1).copied() {
        None => run_all(false),
        Some(b"verbose") => run_all(true),
        Some(b"cpus") => run_cpus(),
        Some(b"speed") => measure(),
        Some(b"stress") => {
            let seconds = args.get(2).and_then(|text| str::from_utf8(text).ok());
            stress(seconds.and_then(|text| text.parse().ok()).unwrap_or(60))
        }
        // Used by the checks themselves.
        Some(b"pid") => (sys::getpid() & 0x7f) as i32,
        Some(_) => {
            print("usage: proc_check [cpus|speed|verbose|stress [seconds]]\n");
            2
        }
    }
}

ristux_userland::program_main!(main);
