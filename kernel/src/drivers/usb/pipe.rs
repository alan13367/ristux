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
const TRB_ISOCHRONOUS: u32 = 5;
const TRB_LINK: u32 = 6;
const CYCLE: u32 = 1 << 0;
const TOGGLE_CYCLE: u32 = 1 << 1;
const INTERRUPT_ON_SHORT: u32 = 1 << 2;
const INTERRUPT_ON_COMPLETION: u32 = 1 << 5;
/// The controller chooses the interval for an isochronous packet.
const AS_SOON_AS_POSSIBLE: u32 = 1 << 31;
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
    /// The addresses of its requests in the ring, and how much each has moved. The last one
    /// ends the transfer.
    requests: Vec<(u32, usize)>,
    buffer: Buffer,
}

/// A transfer that has ended, and how much each of its requests has moved.
type Moved = (Buffer, Vec<usize>);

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
    done: VecDeque<Result<Moved>>,
}

/// What runs in the thread for events after a transfer has ended. It must not sleep.
pub type Listener = Box<dyn Fn(&Pipe) + Send + Sync>;

pub struct Pipe {
    pub slot: u8,
    /// The number of the endpoint in the lists of the controller.
    pub index: u32,
    pub max_packet: usize,
    is_isochronous: bool,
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
            is_isochronous: false,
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

    /// Its data has a fixed time, and is lost rather than late.
    pub fn isochronous(self) -> Self {
        Self {
            is_isochronous: true,
            ..self
        }
    }

    /// Where the controller starts, with the first cycle state.
    pub fn start(&self) -> u32 {
        self.state.lock().ring.start()
    }

    pub fn is_halted(&self) -> bool {
        self.state.lock().condition == Condition::Halted
    }

    /// Each request comes with the number of its bytes that belong to the data.
    fn add(&self, buffer: Buffer, requests: &[(Trb, usize)]) -> Result<()> {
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
        let requests = requests
            .iter()
            .map(|(trb, len)| (state.ring.push(*trb), *len))
            .collect();
        state.queued.push_back(Transfer { requests, buffer });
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
        self.add(buffer, &[([address, 0, len as u32, kind], len)])
    }

    /// Queues packets for an isochronous pipe, one for each of the next intervals. Each has a
    /// place in the buffer and a length. The transfer ends with the last one.
    pub fn submit_packets(&self, buffer: Buffer, packets: &[(usize, usize)]) -> Result<()> {
        let address = buffer.physical();
        let is_input = self.index & 1 != 0;
        let request = |(index, (start, len)): (usize, &(usize, usize))| {
            // How many packets the last burst has, less one (4.11.2.3).
            let last = len.div_ceil(self.max_packet).saturating_sub(1) as u32;
            let mut kind = TRB_ISOCHRONOUS << 10 | AS_SOON_AS_POSSIBLE | last << 16;
            if is_input {
                kind |= INTERRUPT_ON_SHORT;
            }
            if index + 1 == packets.len() {
                kind |= INTERRUPT_ON_COMPLETION;
            }
            ([address + *start as u32, 0, *len as u32, kind], *len)
        };
        let requests: Vec<_> = packets.iter().enumerate().map(request).collect();
        self.add(buffer, &requests)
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
            (0, _) => {
                let last = [0, 0, 0, status | DIRECTION_IN];
                self.add(buffer, &[(first(0), 0), (last, 0)])
            }
            (_, true) => {
                let data = TRB_DATA << 10 | INTERRUPT_ON_SHORT | DIRECTION_IN;
                let data = [address, 0, len as u32, data];
                let last = [0, 0, 0, status];
                let first = first(SETUP_HAS_INPUT);
                self.add(buffer, &[(first, 0), (data, len), (last, 0)])
            }
            (_, false) => {
                let data = [address, 0, len as u32, TRB_DATA << 10];
                let last = [0, 0, 0, status | DIRECTION_IN];
                let first = first(SETUP_HAS_OUTPUT);
                self.add(buffer, &[(first, 0), (data, len), (last, 0)])
            }
        }
    }

    /// Takes a transfer that has ended: its buffer, and how much was transferred.
    pub fn take(&self) -> Option<Result<(Buffer, usize)>> {
        let result = self.take_packets()?;
        Some(result.map(|(buffer, moved)| (buffer, moved.iter().sum())))
    }

    /// The same, with how much each packet has.
    pub fn take_packets(&self) -> Option<Result<Moved>> {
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
        let is_success = matches!(code, CODE_SUCCESS | CODE_SHORT);
        let mut lost = VecDeque::new();
        {
            let mut state = self.state.lock();
            // An isochronous pipe goes on after an error, without that packet.
            if is_success || self.is_isochronous {
                let place = |transfer: &Transfer| {
                    let mut requests = transfer.requests.iter();
                    requests.position(|request| request.0 == address)
                };
                let mut transfers = state.queued.iter().enumerate();
                let found = transfers.find_map(|(index, it)| Some((index, place(it)?)));
                let Some((position, request)) = found else {
                    return;
                };
                let requests = &mut state.queued[position].requests;
                let moved = &mut requests[request].1;
                *moved = match is_success {
                    true => moved.saturating_sub(missing as usize),
                    false => 0,
                };
                if request + 1 < requests.len() {
                    return;
                }
                // The ones before it have ended, too.
                for _ in 0..=position {
                    if let Some(transfer) = state.queued.pop_front() {
                        let moved = transfer.requests.iter().map(|it| it.1).collect();
                        state.done.push_back(Ok((transfer.buffer, moved)));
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
