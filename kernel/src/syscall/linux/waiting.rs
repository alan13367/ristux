//! System calls that wait for files, sockets, other threads, or time.

use alloc::sync::Arc;

use super::*;
use crate::{
    fs::{special::Special, timer::Timer, watch::Watch},
    net::socket::SocketError,
    process::{AlarmTimes, CpuAlarm},
    sched::{self, Event, WaitError},
    signal::Signal,
    time::{NANOS, uptime_nanos},
    tty::ReadOutcome,
};

/// Most descriptors that one call can watch.
const SELECT_LIMIT: usize = 4096;

/// When a wait of this length ends. A call that starts again after a signal goes on
/// waiting until the old time.
fn deadline_after(nanos: u64) -> u64 {
    sched::current()
        .and_then(|thread| thread.take_resume_deadline())
        .unwrap_or_else(|| uptime_nanos().saturating_add(nanos))
}

/// Makes the call start again, unless a handler runs.
fn restart_until(deadline: Option<u64>) -> i64 {
    if let Some(thread) = sched::current() {
        thread.set_resume_deadline(deadline);
    }
    RESTART_WITHOUT_HANDLER
}

/// The result of a call whose wait has failed.
fn wait_errno(err: WaitError, deadline: Option<u64>, timed_out: i64) -> i64 {
    match err {
        WaitError::Interrupted if deadline.is_some() => restart_until(deadline),
        WaitError::Interrupted => RESTART,
        WaitError::TimedOut => timed_out,
        WaitError::OutOfMemory => ENOMEM,
    }
}

/// Repeats an operation on a file until it needs no more waiting.
pub(super) fn wait_for_file<T>(
    file: &File,
    mut operation: impl FnMut() -> fs::FsResult<T>,
) -> Result<fs::FsResult<T>, i64> {
    let mut events = Vec::new();
    file.add_events(&mut events);
    sched::wait_for(&events, None, || match operation() {
        Err(VfsError::WouldBlock) => None,
        result => Some(result),
    })
    .map_err(|err| wait_errno(err, None, EAGAIN))
}

/// Repeats an operation on sockets until it needs no more waiting.
pub(super) fn wait_for_sockets<T>(
    events: &[Event],
    timeout_ms: Option<u64>,
    mut operation: impl FnMut() -> Result<T, SocketError>,
) -> Result<Result<T, SocketError>, i64> {
    let deadline = timeout_ms.map(|millis| deadline_after(millis.saturating_mul(1_000_000)));
    sched::wait_for(events, deadline, || match operation() {
        Err(SocketError::WouldBlock) => None,
        result => Some(result),
    })
    .map_err(|err| wait_errno(err, deadline, EAGAIN))
}

/// Repeats taking a lock on a file until somebody gives it back.
pub(super) fn wait_for_lock<T>(
    mut operation: impl FnMut() -> fs::FsResult<T>,
) -> Result<fs::FsResult<T>, i64> {
    sched::wait_for(&[Event::FileLock], None, || match operation() {
        Err(VfsError::WouldBlock) => None,
        result => Some(result),
    })
    .map_err(|err| wait_errno(err, None, EAGAIN))
}

/// Reads what somebody typed.
pub(super) fn read_terminal(
    file: &File,
    is_nonblocking: bool,
    buf: usize,
    len: usize,
) -> Result<u64, i64> {
    let start = crate::time::uptime_millis();
    let mut events = Vec::new();
    file.add_events(&mut events);
    let mut waits = ReadOutcome::WouldBlock;
    loop {
        let deadline = match waits {
            ReadOutcome::WaitUntil(millis) => Some(millis.saturating_mul(1_000_000)),
            _ => None,
        };
        let result = sched::wait_for(&events, deadline, || {
            match file.read_terminal(len, start, is_nonblocking) {
                // Any key can start or move the time limit.
                Ok(outcome) if outcome == waits && !is_nonblocking => None,
                result => Some(result),
            }
        });
        match result {
            Ok(Ok(ReadOutcome::Ready(data))) => {
                uaccess::write_bytes(buf, &data)?;
                return Ok(data.len() as u64);
            }
            Ok(Ok(_)) if is_nonblocking => return Err(EAGAIN),
            Ok(Ok(outcome)) => waits = outcome,
            Ok(Err(err)) => return Err(files::errno(err)),
            // Now it returns what there is.
            Err(WaitError::TimedOut) => {}
            Err(err) => return Err(wait_errno(err, None, EAGAIN)),
        }
    }
}

/// When a call ends that may wait for the time at this address, or for ever if it is 0.
pub(super) fn read_deadline(timeout: usize, parts: u64) -> Result<Option<u64>, i64> {
    match timeout {
        0 => Ok(None),
        _ => Ok(Some(deadline_after(read_duration(timeout, parts)?))),
    }
}

/// Stores how much time was left.
fn write_time_left(timeout: usize, deadline: Option<u64>, parts: u64) -> Result<(), i64> {
    match deadline {
        Some(deadline) => write_duration(timeout, deadline.saturating_sub(uptime_nanos()), parts),
        None => Ok(()),
    }
}

pub(super) fn poll(fds: usize, count: usize, timeout_ms: i32) -> Result<u64, i64> {
    let deadline = u64::try_from(timeout_ms)
        .ok()
        .map(|millis| deadline_after(millis * 1_000_000));
    poll_until(fds, count, deadline)
}

pub(super) fn ppoll(
    fds: usize,
    count: usize,
    timeout: usize,
    mask: usize,
    mask_size: usize,
) -> Result<u64, i64> {
    signals::with_mask(mask, mask_size, || {
        let deadline = read_deadline(timeout, NANOS)?;
        let result = poll_until(fds, count, deadline);
        write_time_left(timeout, deadline, NANOS)?;
        result
    })
}

fn poll_until(fds: usize, count: usize, deadline: Option<u64>) -> Result<u64, i64> {
    if count > SELECT_LIMIT {
        return Err(EINVAL);
    }
    let mut entries = PollEntries::new(count)?;
    let bytes = uaccess::read_vec(fds, count * PollEntry::SIZE)?;
    for bytes in bytes.chunks_exact(PollEntry::SIZE) {
        entries.add(PollEntry::from_bytes(bytes));
    }
    let ready = entries.wait(deadline)?;
    let mut bytes = bytes;
    for (bytes, entry) in bytes
        .chunks_exact_mut(PollEntry::SIZE)
        .zip(&entries.entries)
    {
        bytes[6..].copy_from_slice(&entry.ready.to_le_bytes());
    }
    uaccess::write_bytes(fds, &bytes)?;
    Ok(ready as u64)
}

/// A file that a program wants to watch.
struct PollEntry {
    fd: i32,
    wanted: i16,
    ready: i16,
}

impl PollEntry {
    const SIZE: usize = 8;

    fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            fd: i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            wanted: i16::from_le_bytes([bytes[4], bytes[5]]),
            ready: 0,
        }
    }
}

/// What a descriptor of a program means while a call watches it.
enum Watched {
    Nothing,
    Invalid,
    File(File),
}

impl Watched {
    fn new(fd: i32) -> Self {
        let Ok(fd) = usize::try_from(fd) else {
            return Self::Nothing;
        };
        process::file(fd).map_or(Self::Invalid, Self::File)
    }

    fn poll(&self, wanted: i16) -> i16 {
        let ready = match self {
            Self::Nothing => return 0,
            Self::Invalid => return POLLNVAL,
            Self::File(file) => file.poll(),
        };
        let Ok(ready) = ready else {
            return POLLNVAL;
        };
        [
            (ready.read, POLLIN & wanted),
            (ready.write, POLLOUT & wanted),
            (ready.error, POLLERR),
            (ready.hangup, POLLHUP),
        ]
        .into_iter()
        .filter(|(is_ready, _)| *is_ready)
        .fold(0, |bits, (_, bit)| bits | bit)
    }
}

/// Many sockets wait for the same event.
fn remove_repeated(events: &mut Vec<Event>) {
    let mut index = 0;
    while index < events.len() {
        if events[..index].contains(&events[index]) {
            events.swap_remove(index);
        } else {
            index += 1;
        }
    }
}

struct PollEntries {
    entries: Vec<PollEntry>,
    watched: Vec<Watched>,
}

impl PollEntries {
    fn new(count: usize) -> Result<Self, i64> {
        let mut entries = Vec::new();
        let mut watched = Vec::new();
        entries.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        watched.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        Ok(Self { entries, watched })
    }

    fn add(&mut self, entry: PollEntry) {
        self.watched.push(Watched::new(entry.fd));
        self.entries.push(entry);
    }

    /// Waits until something is ready, and returns how many are. At the deadline it
    /// is nothing.
    fn wait(&mut self, deadline: Option<u64>) -> Result<usize, i64> {
        let mut events = Vec::new();
        for watched in &self.watched {
            if let Watched::File(file) = watched {
                file.add_events(&mut events);
            }
        }
        remove_repeated(&mut events);
        let result = sched::wait_for(&events, deadline, || {
            let mut count = 0;
            for (entry, watched) in self.entries.iter_mut().zip(&self.watched) {
                entry.ready = watched.poll(entry.wanted);
                count += usize::from(entry.ready != 0);
            }
            (count > 0).then_some(count)
        });
        match result {
            Err(WaitError::Interrupted) => Err(restart_until(deadline)),
            Err(WaitError::TimedOut) => Ok(0),
            Err(WaitError::OutOfMemory) => Err(ENOMEM),
            Ok(count) => Ok(count),
        }
    }
}

/// The descriptors in the three sets of `select`.
struct SelectSets {
    pointers: [usize; 3],
    len: usize,
    bits: [[u8; SELECT_LIMIT / 8]; 3],
}

impl SelectSets {
    fn contains(&self, set: usize, fd: usize) -> bool {
        self.bits[set][fd / 8] & (1 << (fd % 8)) != 0
    }
}

pub(super) fn select(count: i32, pointers: [usize; 3], timeout: usize) -> Result<u64, i64> {
    select_with(count, pointers, timeout, 1_000_000)
}

/// `mask` is the address of a pointer to the mask and of its size.
pub(super) fn pselect6(
    count: i32,
    pointers: [usize; 3],
    timeout: usize,
    mask: usize,
) -> Result<u64, i64> {
    let (mask, size) = if mask == 0 {
        (0, 0)
    } else {
        let bytes = uaccess::read_array::<16>(mask)?;
        let word = |index: usize| {
            let mut word = [0; 8];
            word.copy_from_slice(&bytes[index * 8..][..8]);
            usize::from_le_bytes(word)
        };
        (word(0), word(1))
    };
    signals::with_mask(mask, size, || select_with(count, pointers, timeout, NANOS))
}

/// `parts` says what the time consists of besides seconds.
fn select_with(count: i32, pointers: [usize; 3], timeout: usize, parts: u64) -> Result<u64, i64> {
    let count = usize::try_from(count).map_err(|_| EINVAL)?;
    if count > SELECT_LIMIT {
        return Err(EINVAL);
    }
    let mut sets = SelectSets {
        pointers,
        len: count.div_ceil(8),
        bits: [[0; SELECT_LIMIT / 8]; 3],
    };
    for (pointer, bits) in pointers.into_iter().zip(&mut sets.bits) {
        if pointer != 0 {
            uaccess::read_bytes(pointer, &mut bits[..sets.len])?;
        }
    }
    let deadline = read_deadline(timeout, parts)?;
    let is_wanted = |fd: usize| (0..3).any(|set| sets.contains(set, fd));
    let mut entries = PollEntries::new((0..count).filter(|fd| is_wanted(*fd)).count())?;
    for fd in (0..count).filter(|fd| is_wanted(*fd)) {
        let read = if sets.contains(0, fd) { POLLIN } else { 0 };
        let write = if sets.contains(1, fd) { POLLOUT } else { 0 };
        entries.add(PollEntry {
            fd: fd as i32,
            wanted: read | write,
            ready: 0,
        });
    }
    let result = entries.wait(deadline);
    write_time_left(timeout, deadline, parts)?;
    result?;
    let mut ready_bits = [[0; SELECT_LIMIT / 8]; 3];
    let mut total = 0;
    for entry in &entries.entries {
        if entry.ready & POLLNVAL != 0 {
            return Err(EBADF);
        }
        let failed = entry.ready & (POLLERR | POLLHUP) != 0;
        let ready = [
            failed || entry.ready & POLLIN != 0,
            failed || entry.ready & POLLOUT != 0,
            failed,
        ];
        let fd = entry.fd as usize;
        for (set, is_ready) in ready.into_iter().enumerate() {
            if is_ready && sets.contains(set, fd) {
                ready_bits[set][fd / 8] |= 1 << (fd % 8);
                total += 1;
            }
        }
    }
    for (pointer, bits) in sets.pointers.into_iter().zip(&ready_bits) {
        if pointer != 0 {
            uaccess::write_bytes(pointer, &bits[..sets.len])?;
        }
    }
    Ok(total)
}

/// Reads seconds and a rest, of which `parts` make a second.
pub(super) fn read_duration(addr: usize, parts: u64) -> Result<u64, i64> {
    let bytes = uaccess::read_array::<16>(addr)?;
    let (seconds, rest) = bytes.split_at(8);
    let number = |bytes: &[u8]| {
        let value = i64::from_le_bytes(bytes.try_into().map_err(|_| EFAULT)?);
        u64::try_from(value).map_err(|_| EINVAL)
    };
    let (seconds, rest) = (number(seconds)?, number(rest)?);
    if rest >= parts {
        return Err(EINVAL);
    }
    Ok(seconds
        .saturating_mul(NANOS)
        .saturating_add(rest * (NANOS / parts)))
}

pub(super) fn write_duration(addr: usize, nanos: u64, parts: u64) -> Result<(), i64> {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(nanos / NANOS).to_le_bytes());
    bytes[8..].copy_from_slice(&(nanos % NANOS / (NANOS / parts)).to_le_bytes());
    uaccess::write_bytes(addr, &bytes)?;
    Ok(())
}

pub(super) fn nanosleep(request: usize, remaining: usize) -> Result<u64, i64> {
    let deadline = deadline_after(read_duration(request, NANOS)?);
    sleep(deadline, remaining)
}

pub(super) fn clock_nanosleep(
    clock: i32,
    flags: i32,
    request: usize,
    remaining: usize,
) -> Result<u64, i64> {
    const TIMER_ABSTIME: i32 = 1;
    let clock = linux_clock_kind(clock).ok_or(EINVAL)?;
    if matches!(clock, LinuxClockKind::Process | LinuxClockKind::Thread) {
        return Err(EINVAL);
    }
    if flags & TIMER_ABSTIME == 0 {
        return nanosleep(request, remaining);
    }
    // The end is the same if the call starts again.
    let end = read_duration(request, NANOS)?;
    match clock {
        LinuxClockKind::Realtime => sleep_until_wall_time(end),
        _ => sleep(end, 0),
    }
}

/// Somebody can set the clock meanwhile.
fn sleep_until_wall_time(end: u64) -> Result<u64, i64> {
    loop {
        let changes = crate::time::wall_clock_changes();
        let left = end.saturating_sub(crate::time::now_nanos());
        let deadline = uptime_nanos().saturating_add(left);
        let has_changed = || (crate::time::wall_clock_changes() != changes).then_some(());
        match sched::wait_for(&[Event::Clock], Some(deadline), has_changed) {
            Ok(()) => {}
            // The clock can have become slower meanwhile.
            Err(WaitError::TimedOut) if crate::time::now_nanos() < end => {}
            Err(WaitError::TimedOut) => return Ok(0),
            Err(err) => return Err(wait_errno(err, Some(deadline), EAGAIN)),
        }
    }
}

fn sleep(deadline: u64, remaining: usize) -> Result<u64, i64> {
    let result = sched::sleep_until(deadline);
    if result == Err(WaitError::Interrupted) && remaining != 0 {
        let left = deadline.saturating_sub(uptime_nanos());
        write_duration(remaining, left, NANOS)?;
    }
    result
        .map(|()| 0)
        .map_err(|err| wait_errno(err, Some(deadline), EAGAIN))
}

/// The number of the thread that has a lock, in the futex of a lock that knows its owner
const FUTEX_OWNER: u32 = 0x3fff_ffff;
/// Somebody waits for the lock, so its owner has to tell the kernel when it is free.
const FUTEX_WAITERS: u32 = 1 << 31;

/// Takes a lock that knows its owner, or says in it that somebody waits, and returns nothing then.
/// Whoever has waited cannot know whether others still do, and says so.
fn take_owned(addr: usize, has_waited: bool) -> Result<Option<()>, i64> {
    let own = process::current_tid().ok_or(ESRCH)? as u32;
    let mut word = u32::from_le_bytes(uaccess::read_array(addr)?);
    loop {
        let owner = word & FUTEX_OWNER;
        if owner == own {
            return Err(EDEADLK);
        }
        let is_free = owner == 0;
        if !is_free && process::process_of_thread(owner.into()).is_none() {
            // It can have given the lock back meanwhile, and ended afterwards.
            match u32::from_le_bytes(uaccess::read_array(addr)?) {
                found if found == word => return Err(ESRCH),
                found => word = found,
            }
            continue;
        }
        let new = match (is_free, has_waited) {
            (true, false) => word & !FUTEX_OWNER | own,
            (true, true) => word & !FUTEX_OWNER | own | FUTEX_WAITERS,
            (false, _) => word | FUTEX_WAITERS,
        };
        match uaccess::exchange(addr, word, new)? {
            found if found == word => return Ok(is_free.then_some(())),
            found => word = found,
        }
    }
}

/// `timeout` is a number for the calls that wake threads, and `other` and `extra` are only for some.
pub(super) fn futex(
    addr: usize,
    op: i32,
    value: i32,
    timeout: usize,
    other: usize,
    extra: u32,
) -> Result<u64, i64> {
    const FUTEX_WAIT: i32 = 0;
    const FUTEX_WAKE: i32 = 1;
    const FUTEX_REQUEUE: i32 = 3;
    const FUTEX_CMP_REQUEUE: i32 = 4;
    const FUTEX_LOCK_PI: i32 = 6;
    const FUTEX_UNLOCK_PI: i32 = 7;
    const FUTEX_TRYLOCK_PI: i32 = 8;
    const FUTEX_WAIT_BITSET: i32 = 9;
    const FUTEX_WAKE_BITSET: i32 = 10;
    const FUTEX_LOCK_PI2: i32 = 13;
    /// The kernel finds out itself whether other programs have the same memory.
    const FUTEX_PRIVATE_FLAG: i32 = 0x80;
    const FUTEX_CLOCK_REALTIME: i32 = 0x100;

    if addr % 4 != 0 {
        return Err(EINVAL);
    }
    let read = || uaccess::read_array(addr).map(i32::from_le_bytes);
    let memory = sched::current()
        .and_then(|thread| thread.memory())
        .ok_or(EFAULT)?;
    // This also makes sure that the page exists.
    read()?;
    let event = memory.futex(addr);
    let command = op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
    let is_realtime = op & FUTEX_CLOCK_REALTIME != 0;
    if is_realtime && !matches!(command, FUTEX_WAIT | FUTEX_WAIT_BITSET | FUTEX_LOCK_PI2) {
        return Err(ENOSYS);
    }
    let has_bits = matches!(command, FUTEX_WAIT_BITSET | FUTEX_WAKE_BITSET);
    if has_bits && extra == 0 {
        return Err(EINVAL);
    }
    let count = |number: i32| usize::try_from(number).map_err(|_| EINVAL);
    // The time when it ends, and not how long it takes.
    let read_end = |is_realtime: bool| -> Result<Option<u64>, i64> {
        if timeout == 0 {
            return Ok(None);
        }
        let end = read_duration(timeout, NANOS)?;
        Ok(Some(if is_realtime {
            deadline_after(end.saturating_sub(crate::time::now_nanos()))
        } else {
            end
        }))
    };
    match command {
        FUTEX_LOCK_PI | FUTEX_LOCK_PI2 => {
            let deadline = read_end(is_realtime || command == FUTEX_LOCK_PI)?;
            let mut has_waited = false;
            let take = || {
                let result = take_owned(addr, has_waited).transpose();
                has_waited = true;
                result
            };
            sched::wait_for(&[event], deadline, take)
                .map_err(|err| wait_errno(err, deadline, ETIMEDOUT))?
                .map(|()| 0)
        }
        FUTEX_TRYLOCK_PI => take_owned(addr, false)?.map(|()| 0).ok_or(EAGAIN),
        FUTEX_UNLOCK_PI => {
            let own = process::current_tid().ok_or(ESRCH)? as u32;
            let mut word = read()? as u32;
            loop {
                if word & FUTEX_OWNER != own {
                    return Err(EPERM);
                }
                match uaccess::exchange(addr, word, 0)? {
                    found if found == word => break,
                    found => word = found,
                }
            }
            // Only one of them gets it, but the others have to say again that they wait. `notify_some`
            // would pass over those that it has woken before.
            sched::notify(event);
            Ok(0)
        }
        FUTEX_WAKE => Ok(sched::notify_some(event, count(value)?) as u64),
        // Nobody keeps the bits of those who wait. Waking one too many is always allowed, because
        // everybody has to look at the value again, but one too few is not.
        FUTEX_WAKE_BITSET => {
            let limit = match extra {
                u32::MAX => count(value)?,
                _ => usize::MAX,
            };
            Ok(sched::notify_some(event, limit) as u64)
        }
        // For the same reason, those who should wait at another address from now on can as well
        // wake up, and go there themselves.
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            let limit = count(value)?.saturating_add(count(timeout as i32)?);
            if other % 4 != 0 {
                return Err(EINVAL);
            }
            uaccess::check_read(other, 4)?;
            if command == FUTEX_CMP_REQUEUE && read()? != extra as i32 {
                return Err(EAGAIN);
            }
            Ok(sched::notify_some(event, limit) as u64)
        }
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let deadline = match command {
                FUTEX_WAIT => read_deadline(timeout, NANOS)?,
                _ => read_end(is_realtime)?,
            };
            let result = sched::wait_to_be_chosen(event, deadline, || match read() {
                Ok(current) if current == value => None,
                Ok(_) => Some(EAGAIN),
                Err(err) => Some(err.into()),
            });
            match result {
                Ok(None) => Ok(0),
                Ok(Some(errno)) => Err(errno),
                Err(err) => Err(wait_errno(err, deadline, ETIMEDOUT)),
            }
        }
        _ => Err(ENOSYS),
    }
}

pub(super) fn wait4(
    pid: i64,
    status_ptr: usize,
    options: i32,
    rusage_ptr: usize,
) -> Result<u64, i64> {
    const WNOHANG: i32 = 1;
    const WUNTRACED: i32 = 2;
    const WCONTINUED: i32 = 8;
    // All threads of this process have the same children, and all children count.
    const WNOTHREAD: i32 = 0x2000_0000;
    const WALL: i32 = 0x4000_0000;
    if options & !(WNOHANG | WUNTRACED | WCONTINUED | WNOTHREAD | WALL) != 0 {
        return Err(EINVAL);
    }
    let selector = match pid {
        -1 => process::WaitSelector::Any,
        0 => process::WaitSelector::ProcessGroup(process::current_pgrp().ok_or(ESRCH)?),
        ..-1 => process::WaitSelector::ProcessGroup(pid.unsigned_abs()),
        _ => process::WaitSelector::Pid(pid.unsigned_abs()),
    };
    // Afterwards it is too late to notice that the result cannot be stored.
    for (addr, len) in [(status_ptr, 4), (rusage_ptr, RUSAGE_SIZE)] {
        if addr != 0 {
            uaccess::check_write(addr, len)?;
        }
    }
    let wanted = process::WaitOptions {
        ended: true,
        stopped: options & WUNTRACED != 0,
        continued: options & WCONTINUED != 0,
        keep: false,
    };
    let Some(child) = wait_for_child(selector, wanted, options & WNOHANG != 0)? else {
        return Ok(0);
    };
    if status_ptr != 0 {
        let status = match child.status {
            process::WaitStatus::Exited(status) => (status & 0xff) << 8,
            process::WaitStatus::Signaled(signal) => signal.into(),
            process::WaitStatus::Stopped(signal) => i32::from(signal) << 8 | 0x7f,
            process::WaitStatus::Continued => 0xffff,
            process::WaitStatus::Traced(status) => (status << 8 | 0x7f) as i32,
        };
        uaccess::write_bytes(status_ptr, &status.to_le_bytes())?;
    }
    if rusage_ptr != 0 {
        uaccess::write_bytes(rusage_ptr, &scheduling::usage(child.runtime))?;
    }
    Ok(child.pid)
}

fn wait_for_child(
    selector: process::WaitSelector,
    wanted: process::WaitOptions,
    is_impatient: bool,
) -> Result<Option<process::ChildChange>, i64> {
    let caller = process::current_pid().ok_or(ESRCH)?;
    sched::wait_for(
        &[Event::Child(caller)],
        None,
        || match process::take_change(selector, wanted) {
            process::WaitOutcome::Found(child) => Some(Ok(Some(child))),
            process::WaitOutcome::NoChildren => Some(Err(ECHILD)),
            process::WaitOutcome::NothingYet if is_impatient => Some(Ok(None)),
            process::WaitOutcome::NothingYet => None,
        },
    )
    .map_err(|err| wait_errno(err, None, EAGAIN))?
}

pub(super) fn waitid(
    kind: i32,
    id: i32,
    info: usize,
    options: i32,
    rusage: usize,
) -> Result<u64, i64> {
    const P_ALL: i32 = 0;
    const P_PID: i32 = 1;
    const P_PGID: i32 = 2;
    const P_PIDFD: i32 = 3;
    const WNOHANG: i32 = 1;
    const WSTOPPED: i32 = 2;
    const WEXITED: i32 = 4;
    const WCONTINUED: i32 = 8;
    const WNOWAIT: i32 = 0x0100_0000;
    const CHANGES: i32 = WSTOPPED | WEXITED | WCONTINUED;

    const WNOTHREAD: i32 = 0x2000_0000;
    const WALL: i32 = 0x4000_0000;
    if options & !(CHANGES | WNOHANG | WNOWAIT | WNOTHREAD | WALL) != 0 || options & CHANGES == 0 {
        return Err(EINVAL);
    }
    let mut is_impatient = false;
    let selector = match (kind, id) {
        (P_ALL, _) => process::WaitSelector::Any,
        (P_PID, 1..) => process::WaitSelector::Pid(id as u64),
        (P_PGID, 0) => process::WaitSelector::ProcessGroup(process::current_pgrp().ok_or(ESRCH)?),
        (P_PGID, 1..) => process::WaitSelector::ProcessGroup(id as u64),
        (P_PIDFD, 0..) => {
            let file = files::file(id as usize)?;
            is_impatient = file.status_flags() & O_NONBLOCK != 0;
            process::WaitSelector::Pid(signals::process_of(&file)?.ok_or(ECHILD)?)
        }
        _ => return Err(EINVAL),
    };
    for (addr, len) in [(info, SIGINFO_SIZE), (rusage, RUSAGE_SIZE)] {
        if addr != 0 {
            uaccess::check_write(addr, len)?;
        }
    }
    let wanted = process::WaitOptions {
        ended: options & WEXITED != 0,
        stopped: options & WSTOPPED != 0,
        continued: options & WCONTINUED != 0,
        keep: options & WNOWAIT != 0,
    };
    let has_time = options & WNOHANG == 0;
    let child = wait_for_child(selector, wanted, is_impatient || !has_time)?;
    if child.is_none() && has_time {
        return Err(EAGAIN);
    }
    if info != 0 {
        uaccess::write_bytes(
            info,
            &child.map_or([0; SIGINFO_SIZE], |child| {
                signals::siginfo(Signal::Child, process::Cause::Child(child))
            }),
        )?;
    }
    if let Some(child) = child.filter(|_| rusage != 0) {
        uaccess::write_bytes(rusage, &scheduling::usage(child.runtime))?;
    }
    Ok(0)
}

/// Seconds after which `SIGALRM` comes. Returns how many were left of the old ones.
pub(super) fn alarm(seconds: u32) -> Result<u64, i64> {
    let old = process::set_alarm(AlarmTimes {
        left: u64::from(seconds) * NANOS,
        interval: 0,
    });
    Ok(old.left.div_ceil(NANOS))
}

/// Interval and rest, each in seconds and microseconds.
const ITIMER_SIZE: usize = 32;
const MICROS: u64 = 1_000_000;

pub(super) fn getitimer(which: i32, value: usize) -> Result<u64, i64> {
    let times = match cpu_timer(which)? {
        Some(kind) => process::cpu_alarm(kind),
        None => process::alarm(),
    };
    write_alarm(value, times)?;
    Ok(0)
}

pub(super) fn setitimer(which: i32, new: usize, old: usize) -> Result<u64, i64> {
    let kind = cpu_timer(which)?;
    if old != 0 {
        uaccess::check_write(old, ITIMER_SIZE)?;
    }
    let new = match new {
        0 => AlarmTimes::default(),
        _ => AlarmTimes {
            interval: read_duration(new, MICROS)?,
            left: read_duration(new + ITIMER_SIZE / 2, MICROS)?,
        },
    };
    let previous = match kind {
        Some(kind) => process::set_cpu_alarm(kind, new),
        None => process::set_alarm(new),
    };
    if old != 0 {
        write_alarm(old, previous)?;
    }
    Ok(0)
}

/// Which time on a CPU a timer counts, or nothing if it counts real time.
fn cpu_timer(which: i32) -> Result<Option<CpuAlarm>, i64> {
    const ITIMER_REAL: i32 = 0;
    const ITIMER_VIRTUAL: i32 = 1;
    const ITIMER_PROF: i32 = 2;
    match which {
        ITIMER_REAL => Ok(None),
        ITIMER_VIRTUAL => Ok(Some(CpuAlarm::Virtual)),
        ITIMER_PROF => Ok(Some(CpuAlarm::Profile)),
        _ => Err(EINVAL),
    }
}

fn write_alarm(addr: usize, times: AlarmTimes) -> Result<(), i64> {
    write_duration(addr, times.interval, MICROS)?;
    write_duration(addr + ITIMER_SIZE / 2, times.left, MICROS)
}

// Timers of a program

/// What a timer tells the program when it runs out, from a `sigevent`: a value of 8 bytes,
/// the number of a signal, and what to do.
fn timer_event(addr: usize) -> Result<(Option<Signal>, Option<u64>), i64> {
    const SIGEV_SIGNAL: i32 = 0;
    const SIGEV_NONE: i32 = 1;
    if addr == 0 {
        return Ok((Some(Signal::Alarm), None));
    }
    let bytes = uaccess::read_array::<16>(addr)?;
    let (value, rest) = bytes.split_at(8);
    let value = u64::from_le_bytes(value.try_into().map_err(|_| EFAULT)?);
    let (number, kind) = rest.split_at(4);
    let number = i32::from_le_bytes(number.try_into().map_err(|_| EFAULT)?);
    match i32::from_le_bytes(kind.try_into().map_err(|_| EFAULT)?) {
        SIGEV_NONE => Ok((None, None)),
        SIGEV_SIGNAL => {
            let signal = u8::try_from(number).ok().and_then(Signal::from_number);
            Ok((Some(signal.ok_or(EINVAL)?), Some(value)))
        }
        _ => Err(EINVAL),
    }
}

pub(super) fn timer_create(clock: i32, event: usize, result: usize) -> Result<u64, i64> {
    if !matches!(
        linux_clock_kind(clock),
        Some(LinuxClockKind::Realtime | LinuxClockKind::Monotonic)
    ) {
        return Err(EINVAL);
    }
    let (signal, value) = timer_event(event)?;
    uaccess::check_write(result, 4)?;
    let is_realtime = matches!(linux_clock_kind(clock), Some(LinuxClockKind::Realtime));
    let number = process::create_timer(signal, value, is_realtime).ok_or(EAGAIN)?;
    uaccess::write_bytes(result, &(number as i32).to_le_bytes())?;
    Ok(0)
}

/// The nanoseconds from now to a time in seconds and nanoseconds, or 0 for none.
fn timer_delay(time: u64, is_absolute: bool, is_realtime: bool) -> u64 {
    let now = match is_realtime {
        true => crate::time::now_nanos(),
        false => uptime_nanos(),
    };
    match time {
        0 => 0,
        _ if is_absolute => time.saturating_sub(now).max(1),
        _ => time,
    }
}

pub(super) fn timer_settime(number: i32, flags: i32, new: usize, old: usize) -> Result<u64, i64> {
    const TIMER_ABSTIME: i32 = 1;
    if old != 0 {
        uaccess::check_write(old, ITIMER_SIZE)?;
    }
    let interval = read_duration(new, NANOS)?;
    let first = read_duration(new + ITIMER_SIZE / 2, NANOS)?;
    let number = number as usize;
    let is_realtime = process::is_timer_realtime(number).ok_or(EINVAL)?;
    let times = AlarmTimes {
        left: timer_delay(first, flags & TIMER_ABSTIME != 0, is_realtime),
        interval,
    };
    let is_at_wall_time = is_realtime && flags & TIMER_ABSTIME != 0;
    let previous = process::set_timer(number, times, is_at_wall_time).ok_or(EINVAL)?;
    if old != 0 {
        write_timer(old, (previous.left, previous.interval))?;
    }
    Ok(0)
}

pub(super) fn timer_gettime(number: i32, value: usize) -> Result<u64, i64> {
    let times = process::timer(number as usize).ok_or(EINVAL)?;
    write_timer(value, (times.left, times.interval))?;
    Ok(0)
}

pub(super) fn timer_getoverrun(number: i32) -> Result<u64, i64> {
    process::timer_overrun(number as usize)
        .map(|count| count as u64)
        .ok_or(EINVAL)
}

pub(super) fn timer_delete(number: i32) -> Result<u64, i64> {
    match process::delete_timer(number as usize) {
        true => Ok(0),
        false => Err(EINVAL),
    }
}

// Files that report events

fn epoll(fd: usize) -> Result<Arc<Watch>, i64> {
    match files::file(fd)?.special() {
        Some(Special::Watch(watch)) => Ok(Arc::clone(watch)),
        _ => Err(EINVAL),
    }
}

pub(super) fn epoll_create(flags: i32) -> Result<u64, i64> {
    if flags & !(O_CLOEXEC as i32) != 0 {
        return Err(EINVAL);
    }
    files::add_special(Special::Watch(Arc::new(Watch::new())), flags)
}

/// Size of `epoll_event`: 4 bytes of bits, and 8 of data right after them.
const EPOLL_EVENT_SIZE: usize = 12;

pub(super) fn epoll_ctl(epfd: usize, operation: i32, fd: usize, event: usize) -> Result<u64, i64> {
    const EPOLL_CTL_ADD: i32 = 1;
    const EPOLL_CTL_DEL: i32 = 2;
    const EPOLL_CTL_MOD: i32 = 3;
    let watch = epoll(epfd)?;
    let file = files::file(fd)?;
    let number = fd as i32;
    if operation == EPOLL_CTL_DEL {
        watch.remove(number, &file).map_err(files::errno)?;
        return Ok(0);
    }
    let bytes = uaccess::read_array::<EPOLL_EVENT_SIZE>(event)?;
    let (wanted, data) = bytes.split_at(4);
    let wanted = u32::from_le_bytes(wanted.try_into().map_err(|_| EFAULT)?);
    let data = u64::from_le_bytes(data.try_into().map_err(|_| EFAULT)?);
    // Files on a disk are always ready, and Linux refuses them as well.
    if file.is_seekable() {
        return Err(EPERM);
    }
    match operation {
        EPOLL_CTL_ADD => watch.add(number, &file, wanted, data),
        EPOLL_CTL_MOD => watch.change(number, &file, wanted, data),
        _ => return Err(EINVAL),
    }
    .map(|()| 0)
    .map_err(files::errno)
}

pub(super) fn epoll_wait(
    epfd: usize,
    output: usize,
    limit: i32,
    timeout_ms: i32,
) -> Result<u64, i64> {
    let watch = epoll(epfd)?;
    let limit = usize::try_from(limit).unwrap_or(0).min(SELECT_LIMIT);
    if limit == 0 {
        return Err(EINVAL);
    }
    uaccess::check_write(output, limit * EPOLL_EVENT_SIZE)?;
    let deadline = u64::try_from(timeout_ms)
        .ok()
        .map(|millis| deadline_after(millis * 1_000_000));
    let reports = loop {
        // Other files may be added meanwhile, and then their events count, too.
        let changes = sched::changes(watch.event());
        let mut events = Vec::new();
        watch.add_events(&mut events);
        remove_repeated(&mut events);
        let result = sched::wait_for(&events, deadline, || match watch.take_ready(limit) {
            Ok(reports) if !reports.is_empty() => Some(Ok(reports)),
            Err(err) => Some(Err(files::errno(err))),
            Ok(none) => (sched::changes(watch.event()) != changes).then_some(Ok(none)),
        });
        match result {
            Ok(Ok(reports)) if reports.is_empty() => {}
            Ok(result) => break result?,
            Err(WaitError::Interrupted) => return Err(EINTR),
            Err(WaitError::TimedOut) => return Ok(0),
            Err(WaitError::OutOfMemory) => return Err(ENOMEM),
        }
    };
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(reports.len() * EPOLL_EVENT_SIZE)
        .map_err(|_| ENOMEM)?;
    for (ready, data) in &reports {
        bytes.extend_from_slice(&ready.to_le_bytes());
        bytes.extend_from_slice(&data.to_le_bytes());
    }
    uaccess::write_bytes(output, &bytes)?;
    Ok(reports.len() as u64)
}

fn timer(fd: usize) -> Result<Arc<Timer>, i64> {
    match files::file(fd)?.special() {
        Some(Special::Timer(timer)) => Ok(Arc::clone(timer)),
        _ => Err(EINVAL),
    }
}

pub(super) fn timerfd_create(clock: i32, flags: i32) -> Result<u64, i64> {
    let is_realtime = match linux_clock_kind(clock) {
        Some(LinuxClockKind::Realtime) => true,
        Some(LinuxClockKind::Monotonic) => false,
        _ => return Err(EINVAL),
    };
    let timer = Timer::new(is_realtime).map_err(files::errno)?;
    files::add_special(Special::Timer(timer), flags)
}

pub(super) fn timerfd_settime(fd: usize, flags: i32, new: usize, old: usize) -> Result<u64, i64> {
    const TFD_TIMER_ABSTIME: i32 = 1;
    const TFD_TIMER_CANCEL_ON_SET: i32 = 2;
    let timer = timer(fd)?;
    if flags & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
        return Err(EINVAL);
    }
    if old != 0 {
        uaccess::check_write(old, ITIMER_SIZE)?;
    }
    let interval = read_duration(new, NANOS)?;
    let first = read_duration(new + ITIMER_SIZE / 2, NANOS)?;
    let now = uptime_nanos();
    let next = match first {
        0 => 0,
        _ if flags & TFD_TIMER_ABSTIME == 0 => now.saturating_add(first),
        _ if timer.is_realtime => {
            now.saturating_add(first.saturating_sub(crate::time::now_nanos()))
        }
        _ => first,
    };
    let is_at_wall_time = timer.is_realtime && flags & TFD_TIMER_ABSTIME != 0;
    // As on Linux, others have no use for it, and do not get an error.
    let minds_changes = is_at_wall_time && flags & TFD_TIMER_CANCEL_ON_SET != 0;
    let previous = timer.set(next, interval, is_at_wall_time, minds_changes);
    if old != 0 {
        write_timer(old, previous)?;
    }
    Ok(0)
}

pub(super) fn timerfd_gettime(fd: usize, value: usize) -> Result<u64, i64> {
    write_timer(value, timer(fd)?.get())?;
    Ok(0)
}

fn write_timer(addr: usize, (left, interval): (u64, u64)) -> Result<(), i64> {
    write_duration(addr, interval, NANOS)?;
    write_duration(addr + ITIMER_SIZE / 2, left, NANOS)
}
