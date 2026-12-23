//! System calls that wait for files, sockets, other threads, or time.

use super::*;
use crate::{
    fs::PollReady,
    net::socket::{SocketError, SocketTable, with_sockets},
    process::AlarmTimes,
    sched::{self, Event, WaitError},
    signal::Signal,
    time::{NANOS, uptime_nanos},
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
    let event = file.event();
    sched::wait_for(event.as_slice(), None, || match operation() {
        Err(VfsError::WouldBlock) => None,
        result => Some(result),
    })
    .map_err(|err| wait_errno(err, None, EAGAIN))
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

pub(super) fn read_console(nonblocking: bool, buf: usize, len: usize) -> Result<u64, i64> {
    let mut has_expired = false;
    loop {
        let deadline = match tty::try_read(len, has_expired) {
            tty::ReadOutcome::Ready(data) => {
                uaccess::write_bytes(buf, &data)?;
                return Ok(data.len() as u64);
            }
            tty::ReadOutcome::WouldBlock => None,
            tty::ReadOutcome::WaitUntil(millis) => Some(millis.saturating_mul(1_000_000)),
        };
        if nonblocking {
            return Err(EAGAIN);
        }
        let result = sched::wait_for(&[Event::Terminal], deadline, || {
            // The first byte can start a time limit for the next ones.
            let has_limit = deadline.is_none() && tty::has_incomplete_input();
            (tty::has_data() || has_limit).then_some(())
        });
        has_expired = result == Err(WaitError::TimedOut);
        if let Err(err) = result
            && !has_expired
        {
            return Err(wait_errno(err, None, EAGAIN));
        }
    }
}

/// Repeats an operation on a socket until it needs no more waiting.
pub(super) fn wait_for_socket<T>(
    timeout_ms: Option<u64>,
    mut operation: impl FnMut(&mut SocketTable) -> Result<T, SocketError>,
) -> Result<T, i64> {
    let deadline = timeout_ms.map(|millis| deadline_after(millis.saturating_mul(1_000_000)));
    sched::wait_for(&[Event::Network], deadline, || {
        match with_sockets(&mut operation) {
            Err(SocketError::WouldBlock) => None,
            result => Some(result),
        }
    })
    .map_err(|err| wait_errno(err, deadline, EAGAIN))?
    .map_err(map_socket_error)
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

/// A file or socket that a program wants to watch.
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
    Socket(usize),
}

impl Watched {
    fn new(fd: i32) -> Self {
        let Ok(fd) = usize::try_from(fd) else {
            return Self::Nothing;
        };
        if fd < SOCKET_FD_BASE {
            process::file(fd).map_or(Self::Invalid, Self::File)
        } else {
            socket_handle(fd).map_or(Self::Invalid, Self::Socket)
        }
    }

    fn event(&self) -> Option<Event> {
        match self {
            Self::Nothing | Self::Invalid => None,
            Self::File(file) => file.event(),
            Self::Socket(_) => Some(Event::Network),
        }
    }

    fn poll(&self, wanted: i16) -> i16 {
        let ready = match self {
            Self::Nothing => return 0,
            Self::Invalid => return POLLNVAL,
            Self::File(file) => file.poll().ok(),
            Self::Socket(handle) => {
                with_sockets(|table| table.poll(*handle))
                    .ok()
                    .map(|ready| PollReady {
                        read: ready.read,
                        write: ready.write,
                        error: ready.error,
                        hangup: ready.hangup,
                    })
            }
        };
        let Some(ready) = ready else {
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
        events
            .try_reserve_exact(self.watched.len())
            .map_err(|_| ENOMEM)?;
        for event in self.watched.iter().filter_map(Watched::event) {
            if !events.contains(&event) {
                events.push(event);
            }
        }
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
fn read_duration(addr: usize, parts: u64) -> Result<u64, i64> {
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

fn write_duration(addr: usize, nanos: u64, parts: u64) -> Result<(), i64> {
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
    let now = match linux_clock_kind(clock) {
        Some(LinuxClockKind::Realtime) => crate::time::now_nanos(),
        Some(LinuxClockKind::Monotonic) => uptime_nanos(),
        _ => return Err(EINVAL),
    };
    if flags & TIMER_ABSTIME == 0 {
        return nanosleep(request, remaining);
    }
    let left = read_duration(request, NANOS)?.saturating_sub(now);
    // The end is the same if the call starts again.
    sleep(uptime_nanos().saturating_add(left), 0)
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

pub(super) fn futex(addr: usize, op: i32, value: i32, timeout: usize) -> Result<u64, i64> {
    const FUTEX_WAIT: i32 = 0;
    const FUTEX_WAKE: i32 = 1;
    /// Memory that several programs share has no futexes yet, so it changes nothing.
    const FUTEX_PRIVATE_FLAG: i32 = 0x80;

    if addr % 4 != 0 {
        return Err(EINVAL);
    }
    let read = || uaccess::read_array(addr).map(i32::from_le_bytes);
    let memory = sched::current()
        .and_then(|thread| thread.memory())
        .ok_or(EFAULT)?;
    let event = Event::Futex {
        root: memory.root(),
        addr,
    };
    match op & !FUTEX_PRIVATE_FLAG {
        FUTEX_WAKE => {
            let limit = usize::try_from(value).map_err(|_| EINVAL)?;
            read()?;
            Ok(sched::notify_some(event, limit) as u64)
        }
        FUTEX_WAIT => {
            let deadline = read_deadline(timeout, NANOS)?;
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
    if options & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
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
    const WNOHANG: i32 = 1;
    const WSTOPPED: i32 = 2;
    const WEXITED: i32 = 4;
    const WCONTINUED: i32 = 8;
    const WNOWAIT: i32 = 0x0100_0000;
    const CHANGES: i32 = WSTOPPED | WEXITED | WCONTINUED;

    if options & !(CHANGES | WNOHANG | WNOWAIT) != 0 || options & CHANGES == 0 {
        return Err(EINVAL);
    }
    let selector = match (kind, id) {
        (P_ALL, _) => process::WaitSelector::Any,
        (P_PID, 1..) => process::WaitSelector::Pid(id as u64),
        (P_PGID, 0) => process::WaitSelector::ProcessGroup(process::current_pgrp().ok_or(ESRCH)?),
        (P_PGID, 1..) => process::WaitSelector::ProcessGroup(id as u64),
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
    let child = wait_for_child(selector, wanted, options & WNOHANG != 0)?;
    if info != 0 {
        uaccess::write_bytes(info, &child.as_ref().map_or([0; SIGINFO_SIZE], child_info))?;
    }
    if let Some(child) = child.filter(|_| rusage != 0) {
        uaccess::write_bytes(rusage, &scheduling::usage(child.runtime))?;
    }
    Ok(0)
}

/// `siginfo_t` for a child that changed.
fn child_info(child: &process::ChildChange) -> [u8; SIGINFO_SIZE] {
    const CLD_EXITED: i32 = 1;
    const CLD_KILLED: i32 = 2;
    const CLD_STOPPED: i32 = 5;
    const CLD_CONTINUED: i32 = 6;
    let (code, status) = match child.status {
        process::WaitStatus::Exited(status) => (CLD_EXITED, status & 0xff),
        process::WaitStatus::Signaled(signal) => (CLD_KILLED, signal.into()),
        process::WaitStatus::Stopped(signal) => (CLD_STOPPED, signal.into()),
        process::WaitStatus::Continued => (CLD_CONTINUED, Signal::Cont.number().into()),
    };
    let mut bytes = [0; SIGINFO_SIZE];
    let fields = [
        (0, Signal::Child.number().into()),
        (8, code),
        (16, child.pid as i32),
        (20, child.uid as i32),
        (24, status),
    ];
    for (offset, value) in fields {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes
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
    check_timer(which)?;
    write_alarm(value, process::alarm())?;
    Ok(0)
}

pub(super) fn setitimer(which: i32, new: usize, old: usize) -> Result<u64, i64> {
    check_timer(which)?;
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
    let previous = process::set_alarm(new);
    if old != 0 {
        write_alarm(old, previous)?;
    }
    Ok(0)
}

/// Only the timer that measures real time exists.
fn check_timer(which: i32) -> Result<(), i64> {
    const ITIMER_REAL: i32 = 0;
    if which == ITIMER_REAL {
        Ok(())
    } else {
        Err(EINVAL)
    }
}

fn write_alarm(addr: usize, times: AlarmTimes) -> Result<(), i64> {
    write_duration(addr, times.interval, MICROS)?;
    write_duration(addr + ITIMER_SIZE / 2, times.left, MICROS)
}
