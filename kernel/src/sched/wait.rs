//! Waiting until something happens.
//!
//! A thread that waits says for which events, and then checks its condition. Whoever
//! changes the condition announces the event afterwards. In this order no change is
//! missed. An event only means that it is worth checking again.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use super::{Thread, schedule, wake};
use crate::{process::Pid, sync::spinlock::SpinLock};

const BUCKETS: usize = 64;

/// What threads wait for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    /// Data or room in a pipe, or a closed end.
    Pipe(usize),
    /// The same for a pseudoterminal.
    Pty(usize),
    /// Input from the keyboard or the serial port.
    Terminal,
    /// Something that has a number of its own, from `fs::special::new_id`.
    Special(usize),
    /// A lock on a file was released.
    FileLock,
    /// A child or a thread of this process ended, stopped, or continued.
    Child(Pid),
    /// This process has ended.
    Ended(Pid),
    /// This process may go on after a stop.
    Continue(Pid),
    /// The child of a `vfork` no longer uses the memory of its parent.
    Memory(Pid),
    /// An address of a program, in the page tables at `root`.
    Futex {
        root: usize,
        addr: usize,
    },
    /// The next alarm of a program is a different one.
    Alarm,
    /// Somebody has set the wall clock.
    Clock,
    /// A disk has answered.
    Disk,
    /// Something for the thread that saves files, and what it has done.
    Saving,
    Saved,
    /// Something for the thread that reads files ahead, and what it has done.
    ReadAhead,
    HasReadAhead,
    /// Something for the network thread: from the card, or a time that is due earlier.
    Network,
    /// The same for the threads that repeat keys, handle events of USB, and set up what is
    /// plugged in there.
    Input,
    Usb,
    UsbPorts,
    /// Something for the thread for sound: from a card, or from a program.
    Sound,
    /// Something for the thread for networks without a cable: from the chip, or from a program.
    Wireless,
    /// A program has written to the console.
    Screen,
    /// A mutex, by its address, was given back.
    Mutex(usize),
    #[allow(dead_code)]
    Test(usize),
}

impl Event {
    fn bucket(self) -> usize {
        let (kind, value) = match self {
            Self::Pipe(index) => (0, index),
            Self::Pty(index) => (1, index),
            Self::Terminal => (2, 0),
            Self::FileLock => (4, 0),
            Self::Child(pid) => (5, pid as usize),
            Self::Continue(pid) => (6, pid as usize),
            Self::Futex { root, addr } => (7, addr / 4 + root / 4096),
            Self::Test(index) => (8, index),
            Self::Mutex(addr) => (9, addr),
            Self::Alarm => (10, 0),
            Self::Clock => (13, 0),
            Self::Disk => (14, 0),
            Self::Network => (14, 1),
            Self::Input => (14, 2),
            Self::Usb => (14, 3),
            Self::UsbPorts => (14, 4),
            Self::Sound => (14, 5),
            Self::Screen => (14, 6),
            Self::Saving => (14, 7),
            Self::Saved => (14, 8),
            Self::ReadAhead => (14, 9),
            Self::HasReadAhead => (14, 10),
            Self::Wireless => (14, 11),
            Self::Special(id) => (11, id),
            Self::Memory(pid) => (12, pid as usize),
            Self::Ended(pid) => (3, pid as usize),
        };
        let hash = (value * 16 + kind).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        hash >> (usize::BITS - BUCKETS.ilog2())
    }

    fn waiters(self) -> &'static SpinLock<Vec<Waiter>> {
        &WAITERS[self.bucket()]
    }
}

struct Waiter {
    event: Event,
    thread: Arc<Thread>,
    /// Since the thread last checked its condition.
    was_notified: bool,
    /// By `notify_some`, which chooses each thread once.
    was_chosen: bool,
}

/// How often `notify` was called for each bucket.
static CHANGES: [AtomicU64; BUCKETS] = [const { AtomicU64::new(0) }; BUCKETS];

static WAITERS: [SpinLock<Vec<Waiter>>; BUCKETS] = [const { SpinLock::new(Vec::new()) }; BUCKETS];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitError {
    /// The thread got a signal.
    Interrupted,
    TimedOut,
    OutOfMemory,
}

/// Wakes everybody who waits for an event. May be called with a lock held, and by
/// interrupts.
pub fn notify(event: Event) {
    CHANGES[event.bucket()].fetch_add(1, Ordering::SeqCst);
    for waiter in event.waiters().lock().iter_mut() {
        if waiter.event == event {
            waiter.was_notified = true;
            wake(&waiter.thread);
        }
    }
}

/// A number that grows at least whenever the event is announced to everybody.
pub fn changes(event: Event) -> u64 {
    CHANGES[event.bucket()].load(Ordering::SeqCst)
}

/// Shows who waits for what, to find out why something does not go on.
pub fn report() {
    for bucket in &WAITERS {
        for waiter in bucket.lock().iter() {
            crate::println!(
                "  waits for {:?}{}: {}",
                waiter.event,
                if waiter.was_notified {
                    " (notified)"
                } else {
                    ""
                },
                waiter.thread
            );
        }
    }
}

/// Wakes the thread that waits longest and does not yet know about the event.
pub fn notify_one(event: Event) {
    let mut waiters = event.waiters().lock();
    let waiter = waiters
        .iter_mut()
        .find(|waiter| waiter.event == event && !waiter.was_notified);
    if let Some(waiter) = waiter {
        waiter.was_notified = true;
        wake(&waiter.thread);
    }
}

/// Wakes up to `limit` threads that nobody has chosen yet, those that wait longest
/// first, and returns how many.
pub fn notify_some(event: Event, limit: usize) -> usize {
    let mut waiters = event.waiters().lock();
    let chosen = waiters
        .iter_mut()
        .filter(|waiter| waiter.event == event && !waiter.was_chosen)
        .take(limit);
    let mut count = 0;
    for waiter in chosen {
        waiter.was_notified = true;
        waiter.was_chosen = true;
        wake(&waiter.thread);
        count += 1;
    }
    count
}

/// The current thread in the lists of those who wait.
struct Registration<'a> {
    thread: &'a Arc<Thread>,
    events: &'a [Event],
}

impl<'a> Registration<'a> {
    fn new(events: &'a [Event], thread: &'a Arc<Thread>) -> Result<Self, WaitError> {
        // Dropping it removes what was added so far.
        let mut registration = Self {
            thread,
            events: &[],
        };
        for (index, event) in events.iter().enumerate() {
            let mut waiters = event.waiters().lock();
            waiters.try_reserve(1).map_err(|_| WaitError::OutOfMemory)?;
            waiters.push(Waiter {
                event: *event,
                thread: Arc::clone(thread),
                was_notified: false,
                was_chosen: false,
            });
            registration.events = &events[..index + 1];
        }
        Ok(registration)
    }

    fn any(&self, mut f: impl FnMut(&mut Waiter) -> bool) -> bool {
        let mut result = false;
        for event in self.events {
            for waiter in event.waiters().lock().iter_mut() {
                if waiter.event == *event && Arc::ptr_eq(&waiter.thread, self.thread) {
                    result |= f(waiter);
                }
            }
        }
        result
    }

    fn take_notified(&self) -> bool {
        self.any(|waiter| core::mem::take(&mut waiter.was_notified))
    }

    fn was_chosen(&self) -> bool {
        self.any(|waiter| waiter.was_chosen)
    }

    /// Leaves the lists. Returns whether `notify_some` had chosen this thread.
    fn end(&mut self) -> bool {
        let mut was_chosen = false;
        for event in core::mem::take(&mut self.events) {
            let removed = {
                let mut waiters = event.waiters().lock();
                let position = waiters.iter().position(|waiter| {
                    waiter.event == *event && Arc::ptr_eq(&waiter.thread, self.thread)
                });
                position.map(|index| waiters.remove(index))
            };
            was_chosen |= removed.is_some_and(|waiter| waiter.was_chosen);
        }
        was_chosen
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

fn current_thread() -> Arc<Thread> {
    super::current_arc().expect("waiting before the scheduler runs")
}

/// Sleeps until `check` returns something, a signal arrives, or the time is over.
/// `deadline` is in nanoseconds since the start of the computer.
pub fn wait_for<T>(
    events: &[Event],
    deadline: Option<u64>,
    check: impl FnMut() -> Option<T>,
) -> Result<T, WaitError> {
    let thread = current_thread();
    let registration = Registration::new(events, &thread)?;
    wait(&registration, deadline, true, check)
}

/// Like `wait_for`, but signals do not end it.
pub fn wait_without_signals<T>(
    events: &[Event],
    deadline: Option<u64>,
    check: impl FnMut() -> Option<T>,
) -> Result<T, WaitError> {
    let thread = current_thread();
    let registration = Registration::new(events, &thread)?;
    wait(&registration, deadline, false, check)
}

/// Sleeps until `notify_some` chooses this thread. `check` runs once before that, and
/// can prevent the sleep.
pub fn wait_to_be_chosen<T>(
    event: Event,
    deadline: Option<u64>,
    check: impl FnOnce() -> Option<T>,
) -> Result<Option<T>, WaitError> {
    let thread = current_thread();
    let events = [event];
    let mut registration = Registration::new(&events, &thread)?;
    let result = match check() {
        Some(value) => Ok(Some(value)),
        None => wait(&registration, deadline, true, || {
            registration.was_chosen().then_some(None)
        }),
    };
    // Whoever chose this thread at the last moment must not have done so in vain.
    if registration.end() { Ok(None) } else { result }
}

/// Sleeps for a while. Returns early if a signal arrives.
pub fn sleep_until(deadline: u64) -> Result<(), WaitError> {
    match wait_for(&[], Some(deadline), || None::<()>) {
        Err(WaitError::TimedOut) => Ok(()),
        Err(err) => Err(err),
        Ok(()) => Ok(()),
    }
}

/// Sleeps for a time in nanoseconds, also when a signal arrives.
pub fn pause(nanos: u64) {
    let thread = current_thread();
    let deadline = crate::time::uptime_nanos().saturating_add(nanos);
    let registration = Registration {
        thread: &thread,
        events: &[],
    };
    let _ = wait(&registration, Some(deadline), false, || None::<()>);
}

/// `check` may itself wait for something else.
fn wait<T>(
    registration: &Registration<'_>,
    deadline: Option<u64>,
    stops_for_signals: bool,
    mut check: impl FnMut() -> Option<T>,
) -> Result<T, WaitError> {
    let thread = registration.thread;
    let _timer = deadline.map(|deadline| super::timer::start(thread, deadline));
    let is_interrupted = || stops_for_signals && thread.is_interrupted();
    let is_late = || {
        deadline.is_some_and(|deadline| {
            thread.is_late.load(Ordering::SeqCst) || crate::time::uptime_nanos() >= deadline
        })
    };
    loop {
        registration.take_notified();
        if let Some(value) = check() {
            return Ok(value);
        }
        if is_interrupted() {
            return Err(WaitError::Interrupted);
        }
        if is_late() {
            return Err(WaitError::TimedOut);
        }
        if thread.is_idle() {
            // It starts the kernel, and can meet a lock then. It never sleeps: whoever woke it up
            // would put it into a queue, and a second CPU could run on its stack.
            schedule();
            core::hint::spin_loop();
            continue;
        }
        thread.prepare_to_sleep();
        if registration.take_notified() || is_interrupted() || is_late() {
            thread.stay_awake();
        } else {
            schedule();
        }
    }
}
