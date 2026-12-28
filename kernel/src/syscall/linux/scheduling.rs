//! System calls about which threads run where and how long.

use super::*;
use crate::{
    process::{FoundThread, ThreadSelector},
    sched::{self, CpuTime, Parameters, Policy, ROUND_ROBIN_SLICE, SLICE},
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

/// How urgent the disk accesses of threads are. The value is only kept: the queues of the
/// disks have no order of their own.
pub(super) fn ioprio_set(which: i32, who: i32, value: i32) -> Result<u64, i64> {
    const REAL_TIME: i32 = 1;
    const IDLE: i32 = 3;

    let (class, level) = (value >> 13, value & 0x1fff);
    let is_right = match class {
        0 => level == 0,
        REAL_TIME | 2 => level < 8,
        IDLE => true,
        _ => false,
    };
    if !is_right {
        return Err(EINVAL);
    }
    let mut result = Ok(0);
    for thread in threads(which.wrapping_sub(1), who)? {
        if !thread.is_own || (class == REAL_TIME && !is_root()) {
            result = Err(EPERM);
            continue;
        }
        let old = sched::parameters(&thread.handle);
        let disk_priority = value as u16;
        sched::set_parameters(
            &thread.handle,
            Parameters {
                disk_priority,
                ..old
            },
        );
    }
    result
}

/// The most urgent one of the threads.
pub(super) fn ioprio_get(which: i32, who: i32) -> Result<u64, i64> {
    let values = threads(which.wrapping_sub(1), who)?;
    let values = values
        .iter()
        .map(|it| sched::parameters(&it.handle).disk_priority);
    // Those without a value come after all with one.
    let best = values.min_by_key(|value| if *value == 0 { u16::MAX } else { *value });
    Ok(best.unwrap_or(0).into())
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
    let new = Parameters {
        policy: policy_of(number & !SCHED_RESET_ON_FORK)?,
        priority: u8::try_from(priority).map_err(|_| EINVAL)?,
        resets_on_fork: number & SCHED_RESET_ON_FORK != 0,
        ..old
    };
    set(&thread, old, new)
}

fn policy_of(number: i32) -> Result<Policy, i64> {
    match number {
        SCHED_OTHER => Ok(Policy::Normal),
        SCHED_FIFO => Ok(Policy::Fifo),
        SCHED_RR => Ok(Policy::RoundRobin),
        SCHED_BATCH => Ok(Policy::Batch),
        SCHED_IDLE => Ok(Policy::Idle),
        _ => Err(EINVAL),
    }
}

/// Changes what a thread has, if it may have that.
fn set(thread: &FoundThread, old: Parameters, new: Parameters) -> Result<u64, i64> {
    let valid = if new.is_real_time() { 1..=99 } else { 0..=0 };
    if !valid.contains(&new.priority) {
        return Err(EINVAL);
    }
    let allowed = thread.best_priority;
    let gets_more = new.is_real_time()
        && (old.policy != new.policy && allowed == 0
            || new.priority > old.priority && u64::from(new.priority) > allowed)
        || old.policy == Policy::Idle && new.policy != Policy::Idle && !may_have(thread, old.nice)
        || new.nice < old.nice && !may_have(thread, new.nice)
        || old.resets_on_fork && !new.resets_on_fork;
    if !thread.is_own || gets_more && !is_root() {
        return Err(EPERM);
    }
    sched::set_parameters(&thread.handle, new);
    Ok(0)
}

/// What `sched_setattr` and `sched_getattr` give and take, in the second version of Linux.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Attributes {
    size: u32,
    policy: u32,
    flags: u64,
    nice: i32,
    priority: u32,
    runtime: u64,
    deadline: u64,
    period: u64,
    least_use: u32,
    most_use: u32,
}

const ATTRIBUTES_SIZE: usize = size_of::<Attributes>();
/// That of the first version, without the last two fields.
const FIRST_ATTRIBUTES_SIZE: usize = 48;
const FLAG_RESET_ON_FORK: u64 = 1;

impl Attributes {
    fn read(place: usize) -> Result<Self, i64> {
        let mut size = [0; 4];
        uaccess::read_bytes(place, &mut size)?;
        let size = match u32::from_le_bytes(size) as usize {
            0 => FIRST_ATTRIBUTES_SIZE,
            size => size,
        };
        let too_big = || {
            uaccess::write_bytes(place, &(ATTRIBUTES_SIZE as u32).to_le_bytes())?;
            Err(E2BIG)
        };
        if !(FIRST_ATTRIBUTES_SIZE..=FRAME_SIZE).contains(&size) {
            return too_big();
        }
        let mut bytes = [0; ATTRIBUTES_SIZE];
        let known = size.min(ATTRIBUTES_SIZE);
        uaccess::read_bytes(place, &mut bytes[..known])?;
        // A newer program may only ask for what is known here.
        for position in known..size {
            let mut byte = [0];
            uaccess::read_bytes(place + position, &mut byte)?;
            if byte != [0] {
                return too_big();
            }
        }
        // SAFETY: every pattern of bits is a value of this type, which has the same size.
        Ok(unsafe { core::mem::transmute::<[u8; ATTRIBUTES_SIZE], Self>(bytes) })
    }
}

pub(super) fn sched_setattr(tid: i32, place: usize, flags: u32) -> Result<u64, i64> {
    const KEEP_POLICY: u64 = 8;
    const KEEP_PARAMETERS: u64 = 0x10;
    const LIMIT_USE: u64 = 0x60;
    /// What a thread can want at a time.
    const SLICES: core::ops::RangeInclusive<u64> = 100_000..=100_000_000;

    if place == 0 || tid < 0 || flags != 0 {
        return Err(EINVAL);
    }
    let wanted = Attributes::read(place)?;
    if wanted.flags & LIMIT_USE != 0 {
        return Err(EOPNOTSUPP);
    }
    if wanted.flags & !(FLAG_RESET_ON_FORK | KEEP_POLICY | KEEP_PARAMETERS) != 0 {
        return Err(EINVAL);
    }
    let thread = thread(tid)?;
    let old = sched::parameters(&thread.handle);
    let mut new = Parameters {
        resets_on_fork: wanted.flags & FLAG_RESET_ON_FORK != 0,
        ..old
    };
    if wanted.flags & KEEP_POLICY == 0 {
        new.policy = policy_of(i32::try_from(wanted.policy).map_err(|_| EINVAL)?)?;
    }
    if wanted.flags & KEEP_PARAMETERS == 0 {
        new.priority = u8::try_from(wanted.priority).map_err(|_| EINVAL)?;
        if !new.is_real_time() {
            new.nice = wanted.nice.clamp(-20, 19) as i8;
            new.slice = match wanted.runtime {
                0 => SLICE,
                nanos => nanos.clamp(*SLICES.start(), *SLICES.end()),
            };
        }
    }
    set(&thread, old, new)
}

pub(super) fn sched_getattr(tid: i32, place: usize, size: usize, flags: u32) -> Result<u64, i64> {
    let is_size = (FIRST_ATTRIBUTES_SIZE..=FRAME_SIZE).contains(&size);
    if place == 0 || tid < 0 || flags != 0 || !is_size {
        return Err(EINVAL);
    }
    let parameters = sched::parameters(&thread(tid)?.handle);
    let size = size.min(ATTRIBUTES_SIZE);
    let mut found = Attributes {
        size: size as u32,
        policy: parameters.policy.number() as u32,
        priority: parameters.priority.into(),
        most_use: 1024,
        ..Attributes::default()
    };
    if parameters.resets_on_fork {
        found.flags = FLAG_RESET_ON_FORK;
    }
    if !parameters.is_real_time() {
        found.nice = parameters.nice.into();
        found.runtime = parameters.slice;
    }
    // SAFETY: the type has no gaps, and `size` is at most its own.
    let bytes = unsafe { core::slice::from_raw_parts((&raw const found).cast(), size) };
    uaccess::write_bytes(place, bytes)?;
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
    let parameters = sched::parameters(&thread(tid)?.handle);
    let nanos = match parameters.policy {
        Policy::Fifo => 0,
        Policy::RoundRobin => ROUND_ROBIN_SLICE,
        Policy::Normal | Policy::Batch | Policy::Idle => parameters.slice,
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
    let cpus = cpus & process::sandbox_cpus(thread.handle.process());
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

    let time = match who {
        RUSAGE_SELF => process::cpu_times().own,
        RUSAGE_CHILDREN => process::cpu_times().children,
        RUSAGE_THREAD => sched::current().map(sched::time_of).unwrap_or_default(),
        _ => return Err(EINVAL),
    };
    uaccess::write_bytes(addr, &usage(time))?;
    Ok(0)
}

/// `struct rusage` for this time on a CPU.
pub(super) fn usage(time: CpuTime) -> [u8; RUSAGE_SIZE] {
    let mut out = [0; RUSAGE_SIZE];
    for (place, nanos) in [(0, time.user()), (16, time.system)] {
        out[place..place + 8].copy_from_slice(&(nanos / NANOS).to_le_bytes());
        out[place + 8..place + 16].copy_from_slice(&(nanos % NANOS / 1000).to_le_bytes());
    }
    out
}

pub(super) fn times(buffer: usize) -> Result<u64, i64> {
    /// What programs expect, whatever the kernel uses itself.
    const TICKS_PER_SECOND: u64 = 100;
    let ticks = |nanos: u64| nanos / (NANOS / TICKS_PER_SECOND);
    if buffer != 0 {
        let times = process::cpu_times();
        let mut out = [0; 32];
        let numbers = [
            times.own.user(),
            times.own.system,
            times.children.user(),
            times.children.system,
        ];
        for (place, nanos) in out.chunks_exact_mut(8).zip(numbers) {
            place.copy_from_slice(&ticks(nanos).to_le_bytes());
        }
        uaccess::write_bytes(buffer, &out)?;
    }
    Ok(ticks(crate::time::uptime_nanos()))
}
