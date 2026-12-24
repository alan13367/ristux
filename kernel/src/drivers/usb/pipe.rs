//! Transfers to and from the endpoints of USB devices. Any thread can start them, and the
//! thread for events finishes them.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::{alloc::Layout, mem, ptr, slice};

use super::{
    Error, Result,
    xhci::{Controller, Trb},
};
use crate::{
    memory::paging::virt_to_phys,
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

const PAGE_WORDS: usize = 1024;

const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const CYCLE: u32 = 1 << 0;
const TOGGLE_CYCLE: u32 = 1 << 1;
const INTERRUPT_ON_SHORT: u32 = 1 << 2;
const INTERRUPT_ON_COMPLETION: u32 = 1 << 5;
const IMMEDIATE_DATA: u32 = 1 << 6;
const DIRECTION_IN: u32 = 1 << 16;
const SETUP_HAS_OUTPUT: u32 = 2 << 16;
const SETUP_HAS_INPUT: u32 = 3 << 16;

const CODE_SUCCESS: u32 = 1;
const CODE_STALL: u32 = 6;
const CODE_SHORT: u32 = 13;
/// These only say that a pipe had nothing to do.
const CODES_IDLE: [u32; 2] = [14, 15];
/// These come when a pipe is stopped on request.
const CODES_STOPPED: [u32; 3] = [26, 27, 28];

/// A page shared with the controller. Heap memory is physically contiguous and lies below
/// 4 GiB, which every controller can address.
#[repr(C, align(4096))]
struct Page([u32; PAGE_WORDS]);

pub struct SharedPage(Box<Page>);

impl SharedPage {
    pub const WORDS: usize = PAGE_WORDS;

    pub fn new() -> Self {
        // SAFETY: all fields are integers, for which zero is valid.
        Self(unsafe { Box::<Page>::new_zeroed().assume_init() })
    }

    pub fn physical(&self) -> u32 {
        virt_to_phys(&raw const *self.0 as usize) as u32
    }

    pub fn read(&self, word: usize) -> u32 {
        // SAFETY: a valid word that the controller may change at any time.
        unsafe { ptr::read_volatile(&raw const self.0.0[word]) }
    }

    pub fn write(&mut self, word: usize, value: u32) {
        // SAFETY: a valid word that the controller may read at any time.
        unsafe { ptr::write_volatile(&raw mut self.0.0[word], value) };
    }

    pub fn write_all(&mut self, word: usize, values: &[u32]) {
        for (index, value) in values.iter().enumerate() {
            self.write(word + index, *value);
        }
    }

    pub fn clear(&mut self) {
        for word in 0..PAGE_WORDS {
            self.write(word, 0);
        }
    }
}

/// Memory for the data of one transfer, which must not cross a boundary of 64 KiB. The
/// controller only uses it while it is in a pipe, and then nobody else has it.
pub struct Buffer {
    data: ptr::NonNull<u8>,
    layout: Layout,
}

// SAFETY: it owns its memory.
unsafe impl Send for Buffer {}

impl Buffer {
    /// The largest transfer.
    pub const MOST: usize = 64 * 1024;

    pub fn new(len: usize) -> Result<Self> {
        let size = len.clamp(1, Self::MOST).next_power_of_two();
        let layout = Layout::from_size_align(size, size.max(64)).map_err(|_| Error::Memory)?;
        // SAFETY: the size is not zero.
        let data = unsafe { alloc::alloc::alloc_zeroed(layout) };
        let data = ptr::NonNull::new(data).ok_or(Error::Memory)?;
        Ok(Self { data, layout })
    }

    fn physical(&self) -> u32 {
        virt_to_phys(self.data.as_ptr() as usize) as u32
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: it was allocated with this layout.
        unsafe { alloc::alloc::dealloc(self.data.as_ptr(), self.layout) };
    }
}

impl core::ops::Deref for Buffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the memory is initialized and has this size.
        unsafe { slice::from_raw_parts(self.data.as_ptr(), self.layout.size()) }
    }
}

impl core::ops::DerefMut for Buffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and nobody else has a reference.
        unsafe { slice::from_raw_parts_mut(self.data.as_ptr(), self.layout.size()) }
    }
}

/// A queue of requests to the controller (4.9.2).
pub struct Ring {
    page: SharedPage,
    next: usize,
    cycle: u32,
}

impl Ring {
    /// The last entry links back to the first.
    pub const ENTRIES: usize = PAGE_WORDS / 4 - 1;

    pub fn new() -> Self {
        Self {
            page: SharedPage::new(),
            next: 0,
            cycle: CYCLE,
        }
    }

    fn reset(&mut self) {
        self.page.clear();
        self.next = 0;
        self.cycle = CYCLE;
    }

    /// Where the controller starts, with the first cycle state.
    pub fn start(&self) -> u32 {
        self.page.physical() | CYCLE
    }

    /// Adds a request and returns its physical address.
    pub fn push(&mut self, trb: Trb) -> u32 {
        let entry = self.next;
        self.put(entry, trb);
        self.next += 1;
        if self.next == Self::ENTRIES {
            let link = [self.page.physical(), 0, 0, TRB_LINK << 10 | TOGGLE_CYCLE];
            self.put(Self::ENTRIES, link);
            self.next = 0;
            self.cycle ^= CYCLE;
        }
        self.page.physical() + entry as u32 * 16
    }

    fn put(&mut self, entry: usize, trb: Trb) {
        // The cycle bit hands the entry over, so it comes last.
        self.page.write_all(entry * 4, &trb[..3]);
        self.page.write(entry * 4 + 3, trb[3] | self.cycle);
    }
}

/// What a device wants, for its control pipe: kind, request, value, and index.
pub type Setup = (u8, u8, u16, u16);

struct Transfer {
    /// The addresses of its requests in the ring. The last one ends it.
    requests: Vec<u32>,
    buffer: Buffer,
    len: usize,
    /// How much of it was not transferred.
    missing: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Condition {
    Ready,
    /// The device refused something, or did not answer. `Device::revive` ends this.
    Halted,
    /// The device was unplugged.
    Gone,
}

struct State {
    ring: Ring,
    condition: Condition,
    queued: VecDeque<Transfer>,
    done: VecDeque<Result<(Buffer, usize)>>,
}

/// What runs in the thread for events after a transfer has ended. It must not sleep.
pub type Listener = Box<dyn Fn(&Pipe) + Send + Sync>;

pub struct Pipe {
    pub slot: u8,
    /// The number of the endpoint in the lists of the controller.
    pub index: u32,
    pub max_packet: usize,
    doorbell: usize,
    event: Event,
    listener: Option<Listener>,
    state: SpinLock<State>,
}

impl Pipe {
    pub fn new(
        slot: u8,
        index: u32,
        max_packet: usize,
        doorbell: usize,
        listener: Option<Listener>,
    ) -> Self {
        Self {
            slot,
            index,
            max_packet,
            doorbell,
            event: Event::Special(crate::fs::special::new_id()),
            listener,
            state: SpinLock::new(State {
                ring: Ring::new(),
                condition: Condition::Ready,
                queued: VecDeque::new(),
                done: VecDeque::new(),
            }),
        }
    }

    /// Where the controller starts, with the first cycle state.
    pub fn start(&self) -> u32 {
        self.state.lock().ring.start()
    }

    pub fn is_halted(&self) -> bool {
        self.state.lock().condition == Condition::Halted
    }

    fn add(&self, buffer: Buffer, len: usize, requests: &[Trb]) -> Result<()> {
        let mut state = self.state.lock();
        match state.condition {
            Condition::Ready => {}
            Condition::Halted => return Err(Error::Halted),
            Condition::Gone => return Err(Error::Gone),
        }
        let used: usize = state.queued.iter().map(|other| other.requests.len()).sum();
        if used + requests.len() >= Ring::ENTRIES {
            return Err(Error::Busy);
        }
        let requests = requests.iter().map(|trb| state.ring.push(*trb)).collect();
        state.queued.push_back(Transfer {
            requests,
            buffer,
            len,
            missing: 0,
        });
        // SAFETY: the address belongs to the controller of this pipe, which stays mapped. The
        // lock keeps the order of those who queue something.
        unsafe { ptr::write_volatile(self.doorbell as *mut u32, self.index) };
        Ok(())
    }

    /// Queues a transfer of the first bytes of a buffer. The direction is that of the pipe.
    pub fn submit(&self, buffer: Buffer, len: usize) -> Result<()> {
        let len = len.min(buffer.len());
        let address = buffer.physical();
        let kind = TRB_NORMAL << 10 | INTERRUPT_ON_COMPLETION | INTERRUPT_ON_SHORT;
        self.add(buffer, len, &[[address, 0, len as u32, kind]])
    }

    /// Queues a request to the control endpoint, with data in one of the directions.
    pub fn submit_control(&self, setup: Setup, buffer: Buffer, len: usize) -> Result<()> {
        let (request_type, request, value, index) = setup;
        let is_input = request_type & 0x80 != 0;
        let address = buffer.physical();
        let setup = [
            u32::from(request_type) | u32::from(request) << 8 | u32::from(value) << 16,
            u32::from(index) | (len as u32) << 16,
            8,
        ];
        let kind = TRB_SETUP << 10 | IMMEDIATE_DATA;
        let status = TRB_STATUS << 10 | INTERRUPT_ON_COMPLETION;
        let first = |data| [setup[0], setup[1], setup[2], kind | data];
        match (len, is_input) {
            (0, _) => self.add(buffer, 0, &[first(0), [0, 0, 0, status | DIRECTION_IN]]),
            (_, true) => {
                let data = TRB_DATA << 10 | INTERRUPT_ON_SHORT | DIRECTION_IN;
                let data = [address, 0, len as u32, data];
                let last = [0, 0, 0, status];
                self.add(buffer, len, &[first(SETUP_HAS_INPUT), data, last])
            }
            (_, false) => {
                let data = [address, 0, len as u32, TRB_DATA << 10];
                let last = [0, 0, 0, status | DIRECTION_IN];
                self.add(buffer, len, &[first(SETUP_HAS_OUTPUT), data, last])
            }
        }
    }

    /// Takes a transfer that has ended: its buffer, and how much was transferred.
    pub fn take(&self) -> Option<Result<(Buffer, usize)>> {
        self.state.lock().done.pop_front()
    }

    /// Whether there is something to take.
    pub fn has_ended(&self) -> bool {
        !self.state.lock().done.is_empty()
    }

    /// Waits for the end of a transfer. Before threads run, this looks for events itself.
    pub fn wait(&self, controller: &Controller, limit_ms: u64) -> Result<(Buffer, usize)> {
        let result = controller.wait(self.event, limit_ms, || self.take());
        result.unwrap_or(Err(Error::TimedOut))
    }

    /// Handles an event of the controller about this pipe.
    pub fn handle(&self, event: &Trb) {
        let (address, missing, code) = (event[0], event[2] & 0x00ff_ffff, event[2] >> 24);
        if CODES_IDLE.contains(&code) || CODES_STOPPED.contains(&code) {
            return;
        }
        let mut lost = VecDeque::new();
        {
            let mut state = self.state.lock();
            if matches!(code, CODE_SUCCESS | CODE_SHORT) {
                let found = state
                    .queued
                    .iter()
                    .position(|transfer| transfer.requests.contains(&address));
                let Some(position) = found else {
                    return;
                };
                let transfer = &mut state.queued[position];
                transfer.missing += missing as usize;
                if transfer.requests.last() != Some(&address) {
                    return;
                }
                // The ones before it have ended, too.
                for _ in 0..=position {
                    if let Some(transfer) = state.queued.pop_front() {
                        let len = transfer.len.saturating_sub(transfer.missing);
                        state.done.push_back(Ok((transfer.buffer, len)));
                    }
                }
            } else {
                if state.condition != Condition::Ready {
                    return;
                }
                state.condition = Condition::Halted;
                let error = match code {
                    CODE_STALL => Error::Refused,
                    _ => Error::Transfer,
                };
                // The controller does not go on until the pipe starts again.
                mem::swap(&mut lost, &mut state.queued);
                for _ in &lost {
                    state.done.push_back(Err(error));
                }
            }
        }
        drop(lost);
        self.tell();
    }

    fn tell(&self) {
        sched::notify(self.event);
        if let Some(listener) = &self.listener {
            listener(self);
        }
    }

    /// Empties the ring after the controller has stopped using it. Returns where it goes on.
    pub fn restart(&self) -> u32 {
        let mut state = self.state.lock();
        state.ring.reset();
        let old = mem::take(&mut state.queued);
        state.done.clear();
        if state.condition == Condition::Halted {
            state.condition = Condition::Ready;
        }
        let start = state.ring.start();
        drop(state);
        drop(old);
        start
    }

    /// No transfer can start from now on.
    pub fn close(&self) {
        self.state.lock().condition = Condition::Gone;
    }

    /// Ends all transfers of a closed pipe. `is_stopped` says that the controller does not use
    /// their memory any more. Otherwise it is lost.
    pub fn end(&self, is_stopped: bool) {
        let old = {
            let mut state = self.state.lock();
            let old = mem::take(&mut state.queued);
            for _ in 0..old.len().max(1) {
                state.done.push_back(Err(Error::Gone));
            }
            old
        };
        if !is_stopped {
            mem::forget(old);
        }
        self.tell();
    }
}

/// Pipes that are open, by slot and number.
pub type Pipes = Vec<Arc<Pipe>>;
