//! System calls about which threads run where and how long.

use super::*;
use crate::{
    process::{FoundThread, ThreadSelector},
    sched::{self, Parameters, Policy, ROUND_ROBIN_SLICE, SLICE},
    time::NANOS,
};

const SCHED_OTHER: i32 = 0;
const SCHED_FIFO: i32 = 1;
const SCHED_RR: i32 = 2;
const SCHED_BATCH: i32 = 3;
const SCHED_IDLE: i32 = 5;
const SCHED_RESET_ON_FORK: i32 = 0x4000_0000;

const PRIO_PROCESS: i32 = 0;
const PRIO_PGRP: i32 = 1;
const PRIO_USER: i32 = 2;

/// 0 stands for the caller.
fn thread(tid: i32) -> Result<FoundThread, i64> {
    let tid = u64::try_from(tid).map_err(|_| EINVAL)?;
    let tid = match tid {
        0 => process::current_tid().ok_or(ESRCH)?,
        tid => tid,
    };
    process::find_threads(ThreadSelector::Thread(tid))
        .ok_or(ENOMEM)?
        .pop()
        .ok_or(ESRCH)
}

fn threads(which: i32, who: i32) -> Result<Vec<FoundThread>, i64> {
    let who = match (which, who) {
        (PRIO_PROCESS, 0) => process::current_tid(),
        (PRIO_PGRP, 0) => process::current_group(),
        (PRIO_USER, 0) => Some(process::current_uid().into()),
        (_, who) => Some(u64::from(who as u32)),
    }
    .ok_or(ESRCH)?;
    let selector = match which {
        PRIO_PROCESS => ThreadSelector::Thread(who),
        PRIO_PGRP => ThreadSelector::ProcessGroup(who),
        PRIO_USER => ThreadSelector::User(who as u32),
        _ => return Err(EINVAL),
    };
    let found = process::find_threads(selector).ok_or(ENOMEM)?;
    if found.is_empty() {
        return Err(ESRCH);
    }
    Ok(found)
}

fn is_root() -> bool {
    files::user().may_administer()
}

/// Whether a thread may get a better nice value than it has.
fn may_have(thread: &FoundThread, nice: i8) -> bool {
    is_root() || (20 - i64::from(nice)) as u64 <= thread.best_nice
}

/// Returns the best nice value as 20 to -19 turned into 0 to 40, so that no result looks
/// like an error. The C library turns it back.
pub(super) fn getpriority(which: i32, who: i32) -> Result<u64, i64> {
    let nice = threads(which, who)?
        .iter()
        .map(|thread| sched::parameters(&thread.handle).nice)
        .min()
        .ok_or(ESRCH)?;
    Ok((20 - i64::from(nice)) as u64)
}

pub(super) fn setpriority(which: i32, who: i32, nice: i32) -> Result<u64, i64> {
    let nice = nice.clamp(-20, 19) as i8;
    let mut result = Ok(0);
    for thread in threads(which, who)? {
        let old = sched::parameters(&thread.handle);
        if !thread.is_own {
            result = Err(EPERM);
        } else if nice < old.nice && !may_have(&thread, nice) {
            result = Err(EACCES);
        } else {
            sched::set_parameters(&thread.handle, Parameters { nice, ..old });
        }
    }
    result
}

fn policy_number(parameters: Parameters) -> i32 {
    let number = match parameters.policy {
        Policy::Normal => SCHED_OTHER,
        Policy::Fifo => SCHED_FIFO,
        Policy::RoundRobin => SCHED_RR,
        Policy::Batch => SCHED_BATCH,
        Policy::Idle => SCHED_IDLE,
    };
    if parameters.resets_on_fork {
        number | SCHED_RESET_ON_FORK
    } else {
        number
    }
}

pub(super) fn sched_getscheduler(tid: i32) -> Result<u64, i64> {
    Ok(policy_number(sched::parameters(&thread(tid)?.handle)) as u64)
}

pub(super) fn sched_getparam(tid: i32, param: usize) -> Result<u64, i64> {
    let parameters = sched::parameters(&thread(tid)?.handle);
    uaccess::write_bytes(param, &i32::from(parameters.priority).to_le_bytes())?;
    Ok(0)
}

/// Keeps the policy if there is no new one.
pub(super) fn sched_setscheduler(tid: i32, policy: Option<i32>, param: usize) -> Result<u64, i64> {
    let mut bytes = [0; 4];
    uaccess::read_bytes(param, &mut bytes)?;
    let priority = i32::from_le_bytes(bytes);
    let thread = thread(tid)?;
    let old = sched::parameters(&thread.handle);
    let number = policy.unwrap_or(policy_number(old));
    let policy = match number & !SCHED_RESET_ON_FORK {
        SCHED_OTHER => Policy::Normal,
        SCHED_FIFO => Policy::Fifo,
        SCHED_RR => Policy::RoundRobin,
        SCHED_BATCH => Policy::Batch,
        SCHED_IDLE => Policy::Idle,
        _ => return Err(EINVAL),
    };
    let new = Parameters {
        policy,
        priority: u8::try_from(priority).map_err(|_| EINVAL)?,
        resets_on_fork: number & SCHED_RESET_ON_FORK != 0,
        ..old
    };
    let valid = if new.is_real_time() { 1..=99 } else { 0..=0 };
    if !valid.contains(&priority) {
        return Err(EINVAL);
    }
    let allowed = thread.best_priority;
    let gets_more = new.is_real_time()
        && (old.policy != new.policy && allowed == 0
            || new.priority > old.priority && u64::from(new.priority) > allowed)
        || old.policy == Policy::Idle && new.policy != Policy::Idle && !may_have(&thread, old.nice)
        || old.resets_on_fork && !new.resets_on_fork;
    if !thread.is_own || gets_more && !is_root() {
        return Err(EPERM);
    }
    sched::set_parameters(&thread.handle, new);
    Ok(0)
}

pub(super) fn priority_limit(policy: i32, is_max: bool) -> Result<u64, i64> {
    match policy {
        SCHED_FIFO | SCHED_RR => Ok(if is_max { 99 } else { 1 }),
        SCHED_OTHER | SCHED_BATCH | SCHED_IDLE => Ok(0),
        _ => Err(EINVAL),
    }
}

pub(super) fn sched_rr_get_interval(tid: i32, interval: usize) -> Result<u64, i64> {
    let nanos = match sched::parameters(&thread(tid)?.handle).policy {
        Policy::Fifo => 0,
        Policy::RoundRobin => ROUND_ROBIN_SLICE,
        Policy::Normal | Policy::Batch | Policy::Idle => SLICE,
    };
    write_seconds_and_rest(interval, nanos / NANOS, nanos % NANOS)?;
    Ok(0)
}

const MASK_SIZE: usize = size_of::<u64>();

/// The calls for this look for impossible numbers like for any others, as on Linux.
fn thread_with_cpus(tid: i32) -> Result<FoundThread, i64> {
    if tid < 0 {
        return Err(ESRCH);
    }
    thread(tid)
}

pub(super) fn sched_getaffinity(tid: i32, len: usize, mask: usize) -> Result<u64, i64> {
    if len < MASK_SIZE || !len.is_multiple_of(MASK_SIZE) {
        return Err(EINVAL);
    }
    let cpus = sched::allowed_cpus(&thread_with_cpus(tid)?.handle) & sched::online_cpus();
    uaccess::write_bytes(mask, &cpus.to_le_bytes())?;
    Ok(MASK_SIZE as u64)
}

pub(super) fn sched_setaffinity(tid: i32, len: usize, mask: usize) -> Result<u64, i64> {
    let mut bytes = [0; MASK_SIZE];
    uaccess::read_bytes(mask, &mut bytes[..len.min(MASK_SIZE)])?;
    let cpus = u64::from_le_bytes(bytes) & sched::online_cpus();
    let thread = thread_with_cpus(tid)?;
    if !thread.is_own {
        return Err(EPERM);
    }
    if cpus == 0 {
        return Err(EINVAL);
    }
    sched::set_allowed_cpus(&thread.handle, cpus);
    Ok(0)
}

pub(super) fn getrusage(who: i32, addr: usize) -> Result<u64, i64> {
    const RUSAGE_CHILDREN: i32 = -1;
    const RUSAGE_SELF: i32 = 0;
    const RUSAGE_THREAD: i32 = 1;

    let nanos = match who {
        RUSAGE_SELF => process::cpu_times().own,
        RUSAGE_CHILDREN => process::cpu_times().children,
        RUSAGE_THREAD => sched::current().map_or(0, sched::runtime),
        _ => return Err(EINVAL),
    };
    uaccess::write_bytes(addr, &usage(nanos))?;
    Ok(0)
}

/// `struct rusage` for this time on a CPU.
pub(super) fn usage(nanos: u64) -> [u8; RUSAGE_SIZE] {
    let mut out = [0; RUSAGE_SIZE];
    out[..8].copy_from_slice(&(nanos / NANOS).to_le_bytes());
    out[8..16].copy_from_slice(&(nanos % NANOS / 1000).to_le_bytes());
    out
}

pub(super) fn times(buffer: usize) -> Result<u64, i64> {
    /// What programs expect, whatever the kernel uses itself.
    const TICKS_PER_SECOND: u64 = 100;
    let ticks = |nanos: u64| nanos / (NANOS / TICKS_PER_SECOND);
    if buffer != 0 {
        let times = process::cpu_times();
        let mut out = [0; 32];
        out[..8].copy_from_slice(&ticks(times.own).to_le_bytes());
        out[16..24].copy_from_slice(&ticks(times.children).to_le_bytes());
        uaccess::write_bytes(buffer, &out)?;
    }
    Ok(ticks(crate::time::uptime_nanos()))
}
