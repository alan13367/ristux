//! Remembers why programs crashed, as text in `/proc/crashes`. The command `crashes` adds the
//! names of the functions.

use alloc::{collections::VecDeque, format, string::String, sync::Arc, vec::Vec};
use core::fmt::Write;

use super::{Cause, current_credentials, memory, with_current};
use crate::{
    arch::x86_64::idt::TrapFrame,
    memory::{address_space::Mapping, uaccess},
    security::sandbox::SandboxId,
    signal::Signal,
    sync::spinlock::SpinLock,
    time,
};

/// How many crashes are remembered.
const MOST: usize = 16;
const MOST_ADDRESSES: usize = 48;
/// How much of the stack is searched for them.
const STACK_BYTES: usize = 32 << 10;
/// The longest instruction that calls a function.
const LONGEST_CALL: usize = 7;

struct Crash {
    /// Who may read it, besides root.
    uid: u32,
    sandbox: Option<SandboxId>,
    text: String,
}

static CRASHES: SpinLock<VecDeque<Crash>> = SpinLock::new(VecDeque::new());

/// Writes down where the current thread is, and how it came there. No lock may be held.
pub fn remember_crash(frame: &TrapFrame, signal: Signal, cause: Cause) {
    let Ok(memory) = memory::current() else {
        return;
    };
    let mappings = memory.mappings();
    let credentials = current_credentials();
    let about = with_current(|process| (process.pid, Arc::clone(&process.program.path)));
    let Some((pid, program)) = about else {
        return;
    };
    let mut text = format!(
        "crash: {program}\npid: {pid}\nuser: {}\ntime: {}\nsignal: {}\n",
        credentials.uid,
        time::now_nanos() / 1_000_000_000,
        signal.name(),
    );
    if let Cause::Error { addr, .. } = cause {
        let _ = writeln!(text, "address: {addr:#x}");
    }
    if let Cause::Refused { call, .. } = cause {
        let _ = writeln!(text, "call: {call}");
    }
    let registers = [
        ("rip", frame.rip),
        ("rsp", frame.rsp),
        ("rbp", frame.rbp),
        ("rax", frame.rax),
        ("rbx", frame.rbx),
        ("rcx", frame.rcx),
        ("rdx", frame.rdx),
        ("rsi", frame.rsi),
        ("rdi", frame.rdi),
        ("r8", frame.r8),
        ("r9", frame.r9),
        ("r10", frame.r10),
        ("r11", frame.r11),
        ("r12", frame.r12),
        ("r13", frame.r13),
        ("r14", frame.r14),
        ("r15", frame.r15),
        ("rflags", frame.rflags),
    ];
    for (name, value) in registers {
        let _ = writeln!(text, "{name}: {value:#x}");
    }
    let _ = writeln!(text, "at: {}", place(&mappings, frame.rip as usize));
    for address in callers(&mappings, frame.rsp as usize) {
        let _ = writeln!(text, "from: {}", place(&mappings, address));
    }
    text.push('\n');
    // A program with more rights than its user can know what the user must not.
    let is_plain = credentials.uid == credentials.euid
        && credentials.uid == credentials.suid
        && credentials.gid == credentials.egid
        && credentials.gid == credentials.sgid;
    let crash = Crash {
        uid: if is_plain { credentials.uid } else { 0 },
        sandbox: credentials.sandbox,
        text,
    };
    let old = {
        let mut crashes = CRASHES.lock();
        let old = (crashes.len() == MOST).then(|| crashes.pop_front());
        crashes.push_back(crash);
        old
    };
    drop(old);
}

fn code_at(mappings: &[Mapping], addr: usize) -> Option<&Mapping> {
    let is_here =
        |mapping: &&Mapping| mapping.range.contains(&addr) && mapping.protection.allows_execute();
    mappings.iter().find(is_here)
}

/// An address with the file that it is from.
fn place(mappings: &[Mapping], addr: usize) -> String {
    let file = code_at(mappings, addr).and_then(|mapping| mapping.file.as_ref());
    match file.and_then(|file| file.path().ok()) {
        Some(path) => format!("{addr:#x} {path}"),
        None => format!("{addr:#x}"),
    }
}

/// Addresses on the stack that follow a call. Some can be left from calls that have ended,
/// because programs do not say where the frames of their functions are.
fn callers(mappings: &[Mapping], stack: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let Some(region) = mappings
        .iter()
        .find(|mapping| mapping.range.contains(&stack))
    else {
        return found;
    };
    let start = stack.next_multiple_of(8);
    let end = region.range.end.min(start.saturating_add(STACK_BYTES));
    for at in (start..end).step_by(8) {
        let Ok(bytes) = uaccess::read_array::<8>(at) else {
            break;
        };
        let addr = usize::from_le_bytes(bytes);
        if code_at(mappings, addr).is_some() && follows_call(addr) {
            found.push(addr);
            if found.len() == MOST_ADDRESSES {
                break;
            }
        }
    }
    found
}

fn follows_call(addr: usize) -> bool {
    let Some(start) = addr.checked_sub(LONGEST_CALL) else {
        return false;
    };
    let Ok(code) = uaccess::read_array::<LONGEST_CALL>(start) else {
        return false;
    };
    // `call` with a distance, or with a register or a place in memory (FF /2).
    code[2] == 0xe8
        || (2..=LONGEST_CALL).any(|len| {
            let at = LONGEST_CALL - len;
            code[at] == 0xff && code[at + 1] >> 3 & 7 == 2
        })
}

/// Those that the reader may see: root all, others their own, and nobody in a sandbox those of
/// programs outside.
pub fn crashes() -> String {
    let reader = current_credentials();
    let is_visible = |crash: &&Crash| {
        let is_inside = match (reader.sandbox, crash.sandbox) {
            (None, _) => true,
            // Its number is not used again, but it can be gone.
            (Some(own), Some(other)) => own == other || other.is_within(own),
            (Some(_), None) => false,
        };
        is_inside && (reader.euid == 0 || reader.euid == crash.uid)
    };
    CRASHES
        .lock()
        .iter()
        .filter(is_visible)
        .map(|crash| crash.text.as_str())
        .collect()
}
