//! The record of what programs in a sandbox do: which they start, how these end, and whom they
//! talk to outside. Whoever made the sandbox reads it like a file. `docs/abi.md` has the format.

use alloc::{collections::VecDeque, string::String, sync::Arc, vec::Vec};

use super::{ExitReason, Holder, Pid, Process, Sandbox, SandboxError, sandbox, with_current};
use crate::{
    fs::{FsResult, PollReady, VfsError, special::new_id},
    net::SocketAddress,
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time,
};

/// How many bytes wait for the reader at most.
const MOST_BYTES: usize = 1 << 20;
/// Longer arguments are cut off.
const MOST_ARGUMENT_BYTES: usize = 8192;
const HEADER: usize = 24;
/// Programs often ask the same computer many times.
const REMEMBERED: usize = 32;

const TCP: u32 = 6;
const UDP: u32 = 17;
/// The sandbox did not let this through.
const REFUSED: u32 = 1 << 16;

#[derive(Clone, Copy)]
enum Kind {
    Start = 1,
    End = 2,
    Connection = 3,
    /// So many are missing here, because nobody has read them in time.
    Lost = 4,
}

#[derive(Default)]
struct Waiting {
    entries: VecDeque<Vec<u8>>,
    bytes: usize,
    lost: u32,
    connections: VecDeque<(Pid, u32, SocketAddress)>,
}

pub(super) struct Queue {
    id: usize,
    waiting: SpinLock<Waiting>,
}

/// What a program has open that reads a record.
pub struct Record {
    queue: Arc<Queue>,
    sandbox: Arc<Sandbox>,
}

fn entry(kind: Kind, pid: Pid, value: u32, data: &[u8]) -> Vec<u8> {
    let mut entry = Vec::with_capacity(HEADER + data.len().next_multiple_of(8));
    entry.extend(time::now_nanos().to_le_bytes());
    for word in [kind as u32, pid as u32, value, data.len() as u32] {
        entry.extend(word.to_le_bytes());
    }
    entry.extend(data);
    entry.resize(entry.len().next_multiple_of(8), 0);
    entry
}

impl Queue {
    fn new() -> Self {
        Self {
            id: new_id(),
            waiting: SpinLock::new(Waiting::default()),
        }
    }

    fn add(&self, entry: Vec<u8>) {
        {
            let mut waiting = self.waiting.lock();
            if waiting.bytes + entry.len() > MOST_BYTES {
                waiting.lost = waiting.lost.saturating_add(1);
                return;
            }
            waiting.bytes += entry.len();
            waiting.entries.push_back(entry);
        }
        self.notify();
    }

    /// Whether this is the first of these for a while.
    fn is_new(&self, connection: (Pid, u32, SocketAddress)) -> bool {
        let known = &mut self.waiting.lock().connections;
        if known.contains(&connection) {
            return false;
        }
        if known.len() == REMEMBERED {
            known.pop_front();
        }
        known.push_back(connection);
        true
    }

    /// Also when the last program has ended.
    pub(super) fn notify(&self) {
        sched::notify(Event::Special(self.id));
    }
}

impl Record {
    /// Starts to record. There can only be one for each sandbox.
    pub fn new(holder: &Holder) -> Result<Self, SandboxError> {
        holder.id()?;
        let sandbox = holder.sandbox();
        let queue = Arc::new(Queue::new());
        if !sandbox.set_record(&queue) {
            return Err(SandboxError::HasRecord);
        }
        Ok(Self { queue, sandbox })
    }

    /// Reads as many entries as fit. Gives nothing once all programs have ended.
    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        // Asked first, because the last ones could be added in between.
        let is_over = self.sandbox.is_over();
        let mut waiting = self.queue.waiting.lock();
        if waiting.lost > 0 && waiting.entries.is_empty() {
            let lost = core::mem::take(&mut waiting.lost);
            let entry = entry(Kind::Lost, 0, lost, &[]);
            waiting.bytes += entry.len();
            waiting.entries.push_back(entry);
        }
        let mut len = 0;
        while let Some(entry) = waiting.entries.front() {
            let Some(place) = output.get_mut(len..len + entry.len()) else {
                break;
            };
            place.copy_from_slice(entry);
            len += entry.len();
            waiting.bytes -= entry.len();
            waiting.entries.pop_front();
        }
        match (len, waiting.entries.is_empty()) {
            (0, false) => Err(VfsError::Invalid),
            (0, true) if !is_over => Err(VfsError::WouldBlock),
            _ => Ok(len),
        }
    }

    pub fn poll(&self) -> PollReady {
        let is_over = self.sandbox.is_over();
        let waiting = self.queue.waiting.lock();
        PollReady {
            read: !waiting.entries.is_empty() || waiting.lost > 0 || is_over,
            hangup: waiting.entries.is_empty() && is_over,
            ..PollReady::default()
        }
    }

    pub fn event(&self) -> Event {
        Event::Special(self.queue.id)
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        self.sandbox.end_record();
    }
}

/// The path and the arguments of a program, if somebody records what this process starts.
pub(super) fn describe_start(path: &str, args: &[String]) -> Option<Vec<u8>> {
    let sandbox = with_current(|process| process.sandbox.clone()).flatten()?;
    if !sandbox.is_recorded() {
        return None;
    }
    let mut data = Vec::from(path.as_bytes());
    for arg in args {
        data.push(0);
        data.extend(arg.as_bytes());
        if data.len() > MOST_ARGUMENT_BYTES {
            data.truncate(MOST_ARGUMENT_BYTES);
            break;
        }
    }
    Some(data)
}

/// The current process has started this program.
pub(super) fn add_start(data: &[u8]) {
    let current = with_current(|process| {
        let parent = process.parent.unwrap_or(0);
        Some((process.sandbox.clone()?, process.pid, parent))
    });
    if let Some((sandbox, pid, parent)) = current.flatten() {
        for queue in sandbox.records() {
            queue.add(entry(Kind::Start, pid, parent as u32, data));
        }
    }
}

/// A process has ended. Can be called with the lock of the process table.
pub(super) fn add_end(sandbox: &Sandbox, process: &Process) {
    let status = match process.ending.unwrap_or(ExitReason::Exited(0)) {
        ExitReason::Exited(status) => (status as u32 & 0xff) << 8,
        ExitReason::Signaled(signal) => signal.into(),
    };
    for queue in sandbox.records() {
        queue.add(entry(Kind::End, process.pid, status, &[]));
    }
}

/// The current process has tried to reach another computer.
pub fn add_connection(to: SocketAddress, is_stream: bool, is_refused: bool) {
    let current = with_current(|process| Some((process.sandbox.clone()?, process.pid)));
    let Some((sandbox, pid)) = current.flatten() else {
        return;
    };
    let value = if is_stream { TCP } else { UDP } | if is_refused { REFUSED } else { 0 };
    for queue in sandbox.records() {
        if queue.is_new((pid, value, to)) {
            let text = alloc::format!("{to}");
            queue.add(entry(Kind::Connection, pid, value, text.as_bytes()));
        }
    }
}

/// What a sandbox has for this.
pub(super) type Slot = SpinLock<Option<Arc<Queue>>>;

impl Sandbox {
    fn set_record(&self, queue: &Arc<Queue>) -> bool {
        let mut slot = self.record.lock();
        let is_free = slot.is_none();
        if is_free {
            *slot = Some(Arc::clone(queue));
        }
        is_free
    }

    fn end_record(&self) {
        let queue = self.record.lock().take();
        drop(queue);
    }

    /// Who reads the record must notice the end.
    pub(super) fn notify_record(&self) {
        if let Some(queue) = &*self.record.lock() {
            queue.notify();
        }
    }

    fn is_recorded(&self) -> bool {
        self.chain().any(|level| level.record.lock().is_some())
    }

    /// Those of this sandbox and of all around it.
    fn records(&self) -> impl Iterator<Item = Arc<Queue>> {
        self.chain().filter_map(|level| level.record.lock().clone())
    }

    fn is_over(&self) -> bool {
        sandbox::has_ended(self)
    }
}
