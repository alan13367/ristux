//! `seccomp`: calls that a program gives up.

use alloc::vec::Vec;

use super::*;
use crate::process::{
    ACTIONS, Cause, ExitReason, FilterError, Instruction, MOST_INSTRUCTIONS, Verdict,
};

const MODE_STRICT: u64 = 1;
const MODE_FILTER: u64 = 2;

pub(super) fn seccomp(what: u32, flags: u32, argp: usize) -> Result<u64, i64> {
    const SET_MODE_STRICT: u32 = 0;
    const SET_MODE_FILTER: u32 = 1;
    const GET_ACTION_AVAIL: u32 = 2;
    /// For all threads
    const TSYNC: u32 = 1;
    /// To write into a log what was refused, and to keep the caches of the processor as they are.
    /// Neither changes anything here.
    const HINTS: u32 = 2 | 4;
    /// If another thread has other filters, to say `ESRCH` instead of its number
    const TSYNC_ESRCH: u32 = 16;

    match what {
        SET_MODE_STRICT if flags == 0 && argp == 0 => be_strict(),
        SET_MODE_FILTER if flags & !(TSYNC | HINTS | TSYNC_ESRCH) == 0 => {
            match add_filter(argp, flags & TSYNC != 0)? {
                Some(_) if flags & TSYNC_ESRCH != 0 => Err(ESRCH),
                other => Ok(other.unwrap_or(0)),
            }
        }
        GET_ACTION_AVAIL if flags == 0 => {
            let action = u32::from_le_bytes(uaccess::read_array(argp)?);
            match ACTIONS.contains(&action) {
                true => Ok(0),
                false => Err(EOPNOTSUPP),
            }
        }
        _ => Err(EINVAL),
    }
}

/// `PR_SET_SECCOMP`
pub(super) fn set_mode(mode: u64, argp: usize) -> Result<u64, i64> {
    match mode {
        MODE_STRICT => be_strict(),
        MODE_FILTER => add_filter(argp, false).map(|_| 0),
        _ => Err(EINVAL),
    }
}

/// `PR_GET_SECCOMP`. Whoever is strict cannot ask.
pub(super) fn mode() -> u64 {
    match process::has_filters() {
        true => MODE_FILTER,
        false => 0,
    }
}

/// Leaves only `read`, `write`, `exit`, and `rt_sigreturn`.
fn be_strict() -> Result<u64, i64> {
    if process::has_filters() {
        return Err(EINVAL);
    }
    // Loads the number, compares it with each, and allows the call or ends the thread.
    let calls = [NR_read, NR_write, NR_exit, NR_rt_sigreturn];
    let mut program = Vec::new();
    let mut add = |code: u8, if_true: u8, value: u32| {
        let [a, b, c, d] = value.to_le_bytes();
        program.push(Instruction::new([code, 0, if_true, 0, a, b, c, d]));
    };
    add(0x20, 0, 0);
    for (index, call) in calls.into_iter().enumerate() {
        add(0x15, (calls.len() - index) as u8, call as u32);
    }
    add(0x06, 0, 0);
    add(0x06, 0, 0x7fff_0000);
    process::be_strict(program).map_err(|_| EINVAL)?;
    Ok(0)
}

/// Returns the number of a thread that has other filters, if all threads should get this one.
fn add_filter(argp: usize, is_for_all: bool) -> Result<Option<u64>, i64> {
    // The number of instructions, and after a gap where they are.
    let count = usize::from(u16::from_le_bytes(uaccess::read_array(argp)?));
    let place = u64::from_le_bytes(uaccess::read_array(argp.saturating_add(8))?) as usize;
    if count == 0 || count > MOST_INSTRUCTIONS {
        return Err(EINVAL);
    }
    // Otherwise, a filter could confuse a program that has the rights of another user. This comes
    // after the errors above, because programs find out with a missing address what there is.
    let user = files::user();
    if !user.keeps_rights && !user.may_administer() {
        return Err(EACCES);
    }
    let mut bytes = Vec::new();
    let len = count * Instruction::SIZE;
    bytes.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    bytes.resize(len, 0);
    uaccess::read_bytes(place, &mut bytes)?;
    let (instructions, _) = bytes.as_chunks();
    let program = instructions.iter().copied().map(Instruction::new).collect();
    match process::add_filter(program, is_for_all) {
        Ok(()) => Ok(None),
        Err(FilterError::Invalid) => Err(EINVAL),
        Err(FilterError::TooMany) => Err(ENOMEM),
        Err(FilterError::Different(thread)) => Ok(Some(thread)),
    }
}

/// Does what a filter wants instead of a call.
pub(super) fn refuse(frame: &mut TrapFrame, verdict: Verdict) {
    match verdict {
        Verdict::Allow => {}
        Verdict::Fail(number) => frame.rax = -i64::from(number) as u64,
        Verdict::Missing => frame.rax = ENOSYS as u64,
        // The handler finds the registers as they were, and can put a result there.
        Verdict::Trap(number) => process::raise_refused(number, frame.rip, frame.rax as u32),
        Verdict::Kill => process::end_thread(Signal::Kill),
        Verdict::EndThread | Verdict::EndProcess => {
            let (addr, call) = (frame.rip, frame.rax as u32);
            let cause = Cause::Refused {
                number: 0,
                addr,
                call,
            };
            process::remember_crash(frame, Signal::Sys, cause);
            if verdict == Verdict::EndThread {
                process::end_thread(Signal::Sys);
            }
            process::exit_group(ExitReason::Signaled(Signal::Sys.number()))
        }
    }
}
