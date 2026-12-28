//! One TCP connection, as described in RFC 9293: what to do with a segment that
//! arrives, and what to send at a certain time. It knows neither the network nor the
//! clock, so that a test can be both.
//!
//! Congestion control is that of RFC 5681 and 6582 (NewReno), and the time to wait for
//! an answer comes from RFC 6298. All times are in milliseconds.

use alloc::{collections::VecDeque, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::segment::{MAX_SELECTED, Segment, Seq};
use crate::{SocketError, counters::TCP};

/// Most bytes that wait to be sent or acknowledged, and most that wait to be read. No more than this
/// can be under way, so connections that could be faster with more get it, see `Room`.
pub const CAPACITY: usize = 256 * 1024;
const LARGEST_CAPACITY: usize = 4 * 1024 * 1024;
/// How much all connections together may have beyond `CAPACITY`.
const MOST_EXTRA: usize = 64 * 1024 * 1024;
/// Shift for the windows that this end announces, so that `LARGEST_CAPACITY` fits.
const SCALE: u8 = 7;
/// What every host accepts, if it does not say more.
const DEFAULT_SIZE: usize = 536;

const FIRST_TIMEOUT: u64 = 1000;
const MIN_TIMEOUT: u64 = 200;
const MAX_TIMEOUT: u64 = 60_000;
/// How often to try again before the other end counts as gone: about two minutes for a
/// new connection, and about ten for one that has worked.
const OPEN_ATTEMPTS: u32 = 6;
const ATTEMPTS: u32 = 14;
/// How long an acknowledgment may wait for data to go with, and for how much data it may
/// not wait: the other end could hold back more until then.
const ACK_DELAY: u64 = 40;
const ACK_AMOUNT: usize = 2 * 1460;
/// How long a closed connection is remembered, in case that old segments still arrive.
const LINGER: u64 = 60_000;
/// Time between answers to segments that make no sense.
const COMPLAINT_PAUSE: u64 = 100;
/// So many acknowledgments of the same data mean that the next segment was lost.
const DUPLICATES: u32 = 3;
/// Most pieces to keep that arrived before what comes first: one for so many bytes of room.
const EARLY_SHARE: usize = 1024;

static EXTRA: AtomicUsize = AtomicUsize::new(0);

/// How many bytes may wait in one direction of a connection.
struct Room(usize);

impl Room {
    /// Doubles it, unless that is too much.
    fn grow(&mut self) {
        let more = self.0;
        let add = |extra: usize| Some(extra + more).filter(|extra| *extra <= MOST_EXTRA);
        let relaxed = Ordering::Relaxed;
        if 2 * more <= LARGEST_CAPACITY && EXTRA.try_update(relaxed, relaxed, add).is_ok() {
            self.0 += more;
        }
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        EXTRA.fetch_sub(self.0 - CAPACITY, Ordering::Relaxed);
    }
}

/// Gives memory back that was only needed once.
fn forget_space(bytes: &mut VecDeque<u8>) {
    if bytes.is_empty() && bytes.capacity() > 2 * CAPACITY {
        *bytes = VecDeque::new();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    SynSent,
    SynReceived,
    Established,
    /// This end has sent everything.
    FinWait1,
    /// And the other end knows it.
    FinWait2,
    /// The other end has sent everything.
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
    Closed,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::SynSent => "syn-sent",
            Self::SynReceived => "syn-received",
            Self::Established => "established",
            Self::FinWait1 => "fin-wait-1",
            Self::FinWait2 => "fin-wait-2",
            Self::CloseWait => "close-wait",
            Self::Closing => "closing",
            Self::LastAck => "last-ack",
            Self::TimeWait => "time-wait",
            Self::Closed => "closed",
        }
    }
}

pub struct Connection {
    state: State,
    local: u16,
    remote: u16,
    error: Option<SocketError>,
    /// No program has it any more.
    is_orphan: bool,
    was_open: bool,
    /// The other end gets no answer yet, because too many others wait for `accept`.
    is_held: bool,
    /// When to forget it.
    ends_at: Option<u64>,
    reset: Option<Segment>,

    // Sending
    first: Seq,
    /// Up to here everything is acknowledged. `output` starts here.
    acknowledged: Seq,
    /// What to send next. Goes back when segments were lost.
    next: Seq,
    /// The end of what was ever sent.
    sent: Seq,
    output: VecDeque<u8>,
    output_room: Room,
    /// Nothing more comes after `output`.
    is_finished: bool,
    window: usize,
    largest_window: usize,
    /// The segment that brought `window`: older ones must not change it.
    window_from: (Seq, Seq),
    window_scale: u8,
    /// The largest payload for the other end, and for this one.
    max_size: usize,
    own_max_size: usize,
    is_prompt: bool,

    // Losses and congestion
    congestion: usize,
    threshold: usize,
    duplicates: u32,
    /// After a loss, until everything sent before is acknowledged.
    recovers_until: Option<Seq>,
    /// After an expired timer, until then: the segments that are sent again cause
    /// duplicates themselves.
    ignores_until: Option<Seq>,
    resends_first: bool,
    timeout: u64,
    /// Average time until an acknowledgment, and how much it varies.
    round_trip: Option<(u64, u64)>,
    /// A segment whose time is taken: its end, and when it was sent.
    timed: Option<(Seq, u64)>,
    timer: Option<u64>,
    attempts: u32,

    // Receiving
    expected: Seq,
    /// The other end may send up to here. Never goes back.
    allowed: Seq,
    scale: u8,
    input: VecDeque<u8>,
    input_room: Room,
    /// How much the program has read since `input_room` has its size.
    was_read: usize,
    /// Pieces that came too early, in order.
    early: Vec<(Seq, Vec<u8>)>,
    /// Where the last one of these starts.
    last_early: Seq,
    /// Whether the other end wants to know about these.
    selects: bool,
    input_end: Option<Seq>,
    has_input_end: bool,
    /// Up to here the other end knows what has arrived.
    reported: Seq,
    acks_now: bool,
    ack_by: Option<u64>,
    last_complaint: Option<u64>,
}

impl Connection {
    fn new(state: State, (local, remote): (u16, u16), first: Seq, max_size: usize) -> Self {
        Self {
            state,
            local,
            remote,
            error: None,
            is_orphan: false,
            was_open: false,
            is_held: false,
            ends_at: None,
            reset: None,
            first,
            acknowledged: first,
            next: first,
            sent: first,
            output: VecDeque::new(),
            output_room: Room(CAPACITY),
            is_finished: false,
            window: 0,
            largest_window: 0,
            window_from: (Seq(0), Seq(0)),
            window_scale: 0,
            max_size: DEFAULT_SIZE.min(max_size),
            own_max_size: max_size,
            is_prompt: false,
            congestion: 0,
            threshold: usize::MAX,
            duplicates: 0,
            recovers_until: None,
            ignores_until: None,
            resends_first: false,
            timeout: FIRST_TIMEOUT,
            round_trip: None,
            timed: None,
            timer: None,
            attempts: 0,
            expected: Seq(0),
            allowed: Seq(0),
            scale: SCALE,
            input: VecDeque::new(),
            input_room: Room(CAPACITY),
            was_read: 0,
            early: Vec::new(),
            last_early: Seq(0),
            selects: true,
            input_end: None,
            has_input_end: false,
            reported: Seq(0),
            acks_now: false,
            ack_by: None,
            last_complaint: None,
        }
    }

    /// Starts a connection. `first` has to be random, so that nobody can guess it.
    pub fn open(ports: (u16, u16), first: Seq, max_size: usize) -> Self {
        Self::new(State::SynSent, ports, first, max_size)
    }

    /// Answers a segment that asks for a connection.
    pub fn accept(request: &Segment, first: Seq, max_size: usize) -> Self {
        let ports = (request.destination, request.source);
        let mut connection = Self::new(State::SynReceived, ports, first, max_size);
        connection.agree(request);
        connection
    }

    /// Keeps a request without an answer until `release`, or until the other end has
    /// surely given up.
    pub fn hold(&mut self, now: u64) {
        self.is_held = true;
        self.ends_at = Some(now + LINGER);
    }

    pub fn release(&mut self) {
        if core::mem::take(&mut self.is_held) {
            self.ends_at = None;
        }
    }

    pub fn is_held(&self) -> bool {
        self.is_held
    }

    /// Takes over what the other end says about itself in its first segment.
    fn agree(&mut self, segment: &Segment) {
        let size = segment.max_size.map_or(DEFAULT_SIZE, usize::from);
        self.max_size = size.clamp(64, self.own_max_size);
        match segment.scale {
            Some(scale) => self.window_scale = scale,
            None => self.scale = 0,
        }
        self.selects = segment.can_select;
        self.congestion = 10 * self.max_size;
        self.expected = segment.seq.after(1);
        self.reported = self.expected;
        self.allowed = self.expected;
        // Windows in the first segments are never shifted.
        self.set_window(segment, usize::from(segment.window));
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn is_open(&self) -> bool {
        self.state != State::Closed && !self.is_opening()
    }

    pub fn was_open(&self) -> bool {
        self.was_open
    }

    pub fn is_opening(&self) -> bool {
        matches!(self.state, State::SynSent | State::SynReceived)
    }

    /// What programs can notice. After a change they have to be told.
    pub fn progress(&self) -> impl PartialEq + use<> {
        (
            self.state,
            self.expected,
            self.error.is_some(),
            self.is_writable(),
        )
    }

    /// Whether nobody needs it any more.
    pub fn is_over(&self) -> bool {
        self.is_orphan && self.state == State::Closed && self.reset.is_none()
    }

    /// Whether a new connection between the same ports can replace this one.
    pub fn yields_to(&self, request: &Segment) -> bool {
        self.state == State::TimeWait
            && request.is_syn
            && request.ack.is_none()
            && request.seq.is_after(self.expected)
    }

    pub fn take_error(&mut self) -> Option<SocketError> {
        self.error.take()
    }

    pub fn has_error(&self) -> bool {
        self.error.is_some()
    }

    /// Sends small pieces at once instead of collecting them.
    pub fn set_prompt(&mut self, is_prompt: bool) {
        self.is_prompt = is_prompt;
    }

    // What programs do

    fn can_send(&self) -> bool {
        matches!(self.state, State::Established | State::CloseWait)
    }

    /// Takes data to send, as much as there is room for.
    pub fn write(&mut self, data: &[u8]) -> Result<usize, SocketError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if self.is_opening() {
            return Err(SocketError::WouldBlock);
        }
        if !self.can_send() {
            return Err(SocketError::Broken);
        }
        let count = data.len().min(self.room());
        if count == 0 && !data.is_empty() {
            return Err(SocketError::WouldBlock);
        }
        self.output
            .try_reserve(count)
            .map_err(|_| SocketError::OutOfMemory)?;
        self.output.extend(&data[..count]);
        Ok(count)
    }

    fn room(&self) -> usize {
        self.output_room.0.saturating_sub(self.output.len())
    }

    /// Whether writing is worth it. Not for each byte that becomes free.
    pub fn is_writable(&self) -> bool {
        self.state == State::Closed || self.can_send() && self.room() >= self.output_room.0 / 4
    }

    pub fn readable_bytes(&self) -> usize {
        self.input.len()
    }

    pub fn is_readable(&self) -> bool {
        !self.input.is_empty() || self.has_input_end || self.state == State::Closed
    }

    /// Whether neither end sends any more.
    pub fn has_ended(&self) -> bool {
        self.state == State::Closed || self.has_input_end && self.is_finished
    }

    /// Reads what has arrived, or only looks at it. 0 means that nothing more comes.
    pub fn read(&mut self, output: &mut [u8], peeks: bool) -> Result<usize, SocketError> {
        if self.input.is_empty() {
            if let Some(error) = self.error.take() {
                return Err(error);
            }
            if output.is_empty() || self.has_input_end || self.state == State::Closed {
                return Ok(0);
            }
            return Err(SocketError::WouldBlock);
        }
        let count = output.len().min(self.input.len());
        copy(&self.input, 0, &mut output[..count]);
        if !peeks {
            self.input.drain(..count);
            forget_space(&mut self.input);
            // A program that reads so much, and as fast as it arrives, may only be waiting for the
            // way through the network.
            self.was_read = self.was_read.saturating_add(count);
            if self.scale > 0 && self.input.is_empty() && self.was_read >= 2 * self.input_room.0 {
                self.was_read = 0;
                self.input_room.grow();
            }
            // The other end stops at a small window, and only this tells it to go on.
            let window = self.allowed.since(self.expected);
            let free = self.input_room.0.saturating_sub(self.input.len());
            if window <= self.input_room.0 / 2 && free >= 2 * window + self.own_max_size {
                self.acks_now = true;
            }
        }
        Ok(count)
    }

    /// Ends this direction after everything that was written.
    pub fn finish(&mut self) {
        self.is_finished = true;
        self.state = match self.state {
            State::Established => State::FinWait1,
            State::CloseWait => State::LastAck,
            State::SynSent => State::Closed,
            state => state,
        };
    }

    /// The program closes it. The rest happens without the program.
    pub fn close(&mut self, now: u64) {
        self.is_orphan = true;
        // The other end must learn that nobody has read all of its data.
        if !self.input.is_empty() || self.state == State::SynReceived {
            self.abort();
            return;
        }
        self.finish();
        if self.state == State::FinWait2 {
            self.ends_at = Some(now + LINGER);
        }
    }

    /// Ends the connection at once, and tells the other end.
    pub fn abort(&mut self) {
        if !matches!(self.state, State::Closed | State::SynSent | State::TimeWait) {
            let mut reset = Segment::new(self.local, self.remote, self.sent);
            reset.is_reset = true;
            reset.ack = Some(self.expected);
            self.reset = Some(reset);
        }
        self.end(None);
    }

    pub fn end(&mut self, error: Option<SocketError>) {
        if error.is_some() && self.is_opening() {
            TCP.failed.note();
        }
        self.state = State::Closed;
        self.error = error.or(self.error);
        self.output = VecDeque::new();
        self.early = Vec::new();
        self.timer = None;
        self.ack_by = None;
        self.ends_at = None;
    }

    // What arrives

    pub fn receive(&mut self, segment: &Segment, now: u64) {
        match self.state {
            State::Closed => self.reset = segment.refusal(),
            State::SynSent => self.receive_answer(segment, now),
            _ => self.receive_next(segment, now),
        }
    }

    fn receive_answer(&mut self, segment: &Segment, now: u64) {
        let is_for_this = segment.ack == Some(self.first.after(1));
        if segment.ack.is_some() && !is_for_this {
            // The other end may still have a connection from before a restart. This ends
            // it, and the next attempt gets through.
            self.reset = segment.refusal();
            return;
        }
        if segment.is_reset {
            if is_for_this {
                self.end(Some(SocketError::Refused));
            }
            return;
        }
        if !segment.is_syn {
            return;
        }
        self.agree(segment);
        if is_for_this {
            self.open_with(segment, now);
            self.acks_now = true;
        } else {
            // Both ends have asked at the same time.
            self.state = State::SynReceived;
            self.next = self.first;
        }
    }

    fn open_with(&mut self, segment: &Segment, now: u64) {
        self.state = State::Established;
        self.was_open = true;
        // After a repetition nobody knows which attempt was answered.
        if let Some((_, time)) = self.timed.take()
            && self.attempts == 0
        {
            self.measure(now.saturating_sub(time));
        }
        self.acknowledged = self.first.after(1);
        self.next = self.acknowledged;
        self.sent = self.acknowledged;
        self.timer = None;
        self.attempts = 0;
        self.timeout = self.usual_timeout();
        self.window_from = (segment.seq, self.acknowledged);
    }

    fn receive_next(&mut self, segment: &Segment, now: u64) {
        let end = segment.seq.after(segment.len());
        // Both ends may have asked at the same time.
        if self.state == State::SynReceived
            && segment.is_syn
            && !segment.is_reset
            && segment.ack == Some(self.first.after(1))
        {
            self.open_with(segment, now);
            self.acks_now = true;
            return;
        }
        let is_old = self.expected.is_after(end) || self.expected == end && segment.len() > 0;
        if is_old || segment.seq.is_after(self.allowed.later(self.expected)) {
            // Not an answer to an answer, or two ends could go on like this for ever.
            let repeats_request =
                self.state == State::SynReceived && segment.is_syn && segment.ack.is_none();
            if repeats_request {
                self.next = self.first;
            } else if self.state == State::TimeWait && segment.is_fin {
                self.ends_at = Some(now + LINGER);
                self.acks_now = true;
            } else if !segment.is_reset {
                self.complain(segment.len() > 0, now);
            }
            return;
        }
        if segment.is_reset {
            // Anybody can guess a number in the window, but not the exact one.
            if segment.seq == self.expected {
                let error = if self.state == State::TimeWait {
                    None
                } else {
                    Some(SocketError::ConnectionReset)
                };
                if matches!(self.state, State::Established | State::CloseWait) {
                    TCP.reset.note();
                }
                // What came before can still be read, and then the program gets the error.
                self.end(error);
            } else {
                self.complain(false, now);
            }
            return;
        }
        if segment.is_syn {
            if self.state == State::SynReceived {
                self.next = self.first;
            } else {
                self.complain(false, now);
            }
            return;
        }
        let Some(ack) = segment.ack else {
            return;
        };
        if self.state == State::SynReceived {
            if ack != self.first.after(1) {
                self.reset = segment.refusal();
                return;
            }
            self.open_with(segment, now);
            self.set_window(segment, usize::from(segment.window) << self.window_scale);
            if self.is_finished {
                self.finish();
            }
        } else if ack.is_after(self.sent) {
            self.complain(false, now);
            return;
        } else {
            self.receive_ack(segment, ack, now);
        }
        if self.state != State::Closed {
            self.receive_data(segment, now);
        }
    }

    /// Tells the other end what this one expects.
    fn complain(&mut self, is_urgent: bool, now: u64) {
        // Two ends that disagree would otherwise never stop.
        let is_quiet = self
            .last_complaint
            .is_none_or(|last| now >= last + COMPLAINT_PAUSE);
        if is_urgent || is_quiet {
            self.last_complaint = Some(now);
            self.acks_now = true;
        }
    }

    fn set_window(&mut self, segment: &Segment, window: usize) {
        if self.window == 0 && window > 0 {
            // The probes were answered.
            self.timer = None;
            self.attempts = 0;
            self.timeout = self.usual_timeout();
        }
        self.window = window;
        self.largest_window = self.largest_window.max(window);
        self.window_from = (segment.seq, segment.ack.unwrap_or(self.first));
    }

    fn receive_ack(&mut self, segment: &Segment, ack: Seq, now: u64) {
        let window = usize::from(segment.window) << self.window_scale;
        let count = ack.since(self.acknowledged);
        if count > 0 {
            if let Some((end, time)) = self.timed
                && !end.is_after(ack)
            {
                // Another CPU can have looked at the clock a little later.
                self.measure(now.saturating_sub(time));
                self.timed = None;
            }
            // The program writes more than fits, and all of it is under way.
            let is_full = 4 * self.output.len() >= 3 * self.output_room.0;
            if is_full && self.sent.since(self.acknowledged) >= self.output.len() {
                self.output_room.grow();
            }
            let data = count.min(self.output.len());
            self.output.drain(..data);
            forget_space(&mut self.output);
            self.acknowledged = ack;
            self.next = self.next.later(ack);
            self.attempts = 0;
            self.timeout = self.usual_timeout();
            self.timer = None;
            if self.ignores_until.is_some_and(|until| !until.is_after(ack)) {
                self.ignores_until = None;
            }
            self.widen(count, ack);
            // The end takes one position after the data.
            if self.is_finished && count > data {
                self.finish_is_known(now);
            }
        } else if segment.len() == 0
            && window == self.window
            && ack == self.acknowledged
            && self.sent.is_after(ack)
        {
            self.receive_duplicate();
        }
        let (seq, old_ack) = self.window_from;
        let is_newer = segment.seq.is_after(seq) || segment.seq == seq && !old_ack.is_after(ack);
        if is_newer {
            self.set_window(segment, window);
            // A program that does not read may take its time, if somebody waits for it.
            if window == 0 && !self.is_orphan {
                self.attempts = 0;
            }
        }
    }

    fn finish_is_known(&mut self, now: u64) {
        match self.state {
            State::FinWait1 => {
                self.state = State::FinWait2;
                // Without a program that reads, there is no point in waiting for ever.
                if self.is_orphan {
                    self.ends_at = Some(now + LINGER);
                }
            }
            State::Closing => self.start_time_wait(now),
            State::LastAck => self.end(None),
            _ => {}
        }
    }

    fn start_time_wait(&mut self, now: u64) {
        self.state = State::TimeWait;
        self.ends_at = Some(now + LINGER);
        self.output = VecDeque::new();
        self.early = Vec::new();
    }

    /// Lets more be under way after an acknowledgment.
    fn widen(&mut self, count: usize, ack: Seq) {
        self.duplicates = 0;
        let size = self.max_size;
        match self.recovers_until {
            Some(until) if until.is_after(ack) => {
                // Only a part has arrived, so that the next segment is missing too.
                self.resends_first = true;
                self.congestion = self.congestion.saturating_sub(count).max(size) + size;
            }
            Some(_) => {
                self.recovers_until = None;
                self.congestion = self.threshold.max(size);
            }
            None if self.congestion < self.threshold => {
                self.congestion += count.min(2 * size);
            }
            None => self.congestion += (size * size / self.congestion).max(1),
        }
        // More would never be used, but would make a sudden flood possible.
        self.congestion = self.congestion.min(2 * self.output_room.0);
    }

    fn receive_duplicate(&mut self) {
        self.duplicates += 1;
        if self.recovers_until.is_some() {
            // Another segment has left the network.
            self.congestion += self.max_size;
        } else if self.duplicates == DUPLICATES && self.ignores_until.is_none() {
            self.slow_down();
            self.congestion = self.threshold + DUPLICATES as usize * self.max_size;
            self.recovers_until = Some(self.sent);
            self.resends_first = true;
        }
    }

    /// Sends at half the speed after a loss.
    fn slow_down(&mut self) {
        let under_way = self.sent.since(self.acknowledged);
        self.threshold = (under_way / 2).max(2 * self.max_size);
        self.timed = None;
    }

    /// Larger segments do not arrive. What is under way is sent again in smaller ones.
    pub fn narrow(&mut self, size: usize) {
        if size >= self.max_size {
            return;
        }
        self.max_size = size.max(64);
        if self.sent.is_after(self.acknowledged) && !self.is_opening() {
            self.next = self.acknowledged;
            self.ignores_until = Some(self.sent);
            self.timed = None;
        }
    }

    fn measure(&mut self, time: u64) {
        self.round_trip = Some(match self.round_trip {
            None => (time, time / 2),
            Some((average, variance)) => (
                (7 * average + time) / 8,
                (3 * variance + average.abs_diff(time)) / 4,
            ),
        });
    }

    fn usual_timeout(&self) -> u64 {
        self.round_trip
            .map_or(FIRST_TIMEOUT, |(average, variance)| {
                (average + 4 * variance).clamp(MIN_TIMEOUT, MAX_TIMEOUT)
            })
    }

    fn receive_data(&mut self, segment: &Segment, now: u64) {
        if self.has_input_end {
            return;
        }
        let known = self.expected.since(segment.seq).min(segment.payload.len());
        let start = segment.seq.after(known);
        let room = self.allowed.since(start);
        let data = &segment.payload[known..];
        let is_cut = data.len() > room;
        let data = &data[..data.len().min(room)];
        if segment.is_fin && !is_cut {
            self.input_end = Some(start.after(data.len()));
        }
        if !data.is_empty() {
            if self.is_orphan {
                // Nobody will ever read it.
                self.abort();
                return;
            }
            if start == self.expected {
                let fills_gap = !self.early.is_empty();
                self.add_input(data);
                self.add_early();
                // At least every second segment gets an answer, and those in a gap at once.
                let is_much = self.expected.since(self.reported) >= ACK_AMOUNT;
                if self.ack_by.is_some() || fills_gap || is_much {
                    self.acks_now = true;
                } else {
                    self.ack_by = Some(now + ACK_DELAY);
                }
            } else {
                self.keep_early(start, data);
                self.acks_now = true;
            }
        } else if is_cut {
            self.acks_now = true;
        }
        if self.input_end == Some(self.expected) {
            self.has_input_end = true;
            self.expected = self.expected.after(1);
            self.acks_now = true;
            match self.state {
                State::Established => self.state = State::CloseWait,
                State::FinWait1 => self.state = State::Closing,
                State::FinWait2 => self.start_time_wait(now),
                _ => {}
            }
        } else if segment.is_fin {
            self.acks_now = true;
        }
    }

    fn add_input(&mut self, data: &[u8]) {
        // Without memory it counts as lost, and comes again.
        if self.input.try_reserve(data.len()).is_ok() {
            self.input.extend(data);
            self.expected = self.expected.after(data.len());
        }
    }

    fn keep_early(&mut self, start: Seq, data: &[u8]) {
        self.last_early = start;
        let place = self
            .early
            .partition_point(|(other, _)| !other.is_after(start));
        // Usually it continues the piece before.
        if let Some((other, known)) = self.early[..place].last_mut() {
            let end = other.after(known.len());
            let is_known = !start.after(data.len()).is_after(end);
            if is_known || start == end {
                if !is_known && known.try_reserve(data.len()).is_ok() {
                    known.extend_from_slice(data);
                }
                return;
            }
        }
        let has_room = self.early.len() < self.input_room.0 / EARLY_SHARE;
        if has_room && self.early.try_reserve(1).is_ok() {
            self.early.insert(place, (start, Vec::from(data)));
        }
    }

    /// What has arrived too early, so that the other end sends only the rest again. The part with
    /// the last segment comes first.
    fn selected(&self) -> Vec<(Seq, Seq)> {
        let mut parts: Vec<(Seq, Seq)> = Vec::new();
        if !self.selects {
            return parts;
        }
        for (start, data) in &self.early {
            let end = start.after(data.len());
            match parts.last_mut() {
                Some(last) if !start.is_after(last.1) => last.1 = last.1.later(end),
                _ => parts.push((*start, end)),
            }
        }
        let has_last = |(start, end): &(Seq, Seq)| {
            !start.is_after(self.last_early) && end.is_after(self.last_early)
        };
        if let Some(place) = parts.iter().position(has_last) {
            parts[..=place].rotate_right(1);
        }
        parts.truncate(MAX_SELECTED);
        parts
    }

    /// Adds the pieces that no longer are too early.
    fn add_early(&mut self) {
        let mut count = 0;
        while let Some((start, data)) = self.early.get_mut(count)
            && !start.is_after(self.expected)
        {
            let known = self.expected.since(*start);
            let data = core::mem::take(data);
            if known < data.len() {
                self.add_input(&data[known..]);
            }
            count += 1;
        }
        self.early.drain(..count);
    }

    // What to send

    /// When to call `transmit` again, even if nothing arrives.
    pub fn deadline(&self) -> Option<u64> {
        [self.timer, self.ack_by, self.ends_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// Sends everything that may be sent now.
    pub fn transmit(&mut self, now: u64, mut send: impl FnMut(Segment)) {
        if self.ends_at.is_some_and(|end| now >= end) {
            self.end(None);
        }
        let is_probe = self.timer.is_some_and(|timer| now >= timer) && self.expire();
        if let Some(reset) = self.reset.take() {
            send(reset);
        }
        match self.state {
            State::Closed => return,
            State::SynSent | State::SynReceived => {
                if self.next == self.first && !self.is_held {
                    self.next = self.first.after(1);
                    self.sent = self.next;
                    match self.attempts {
                        0 => self.timed = Some((self.next, now)),
                        _ => TCP.resent.note(),
                    }
                    send(self.first_segment());
                    self.timer.get_or_insert(now + self.timeout);
                }
                return;
            }
            _ => {}
        }
        if core::mem::take(&mut self.resends_first)
            && let Some(segment) = self.build(self.acknowledged, now)
        {
            send(segment);
        }
        let mut has_sent = false;
        while let Some(segment) = self.next_segment(is_probe && !has_sent, now) {
            has_sent = true;
            send(segment);
        }
        if is_probe && !has_sent {
            // An old position makes the other end tell its window.
            send(self.segment(self.acknowledged.before(1)));
        } else if self.acks_now || self.ack_by.is_some_and(|time| now >= time) {
            let mut answer = self.segment(self.sent);
            answer.selected = self.selected();
            send(answer);
        }
        let is_under_way = self.sent.is_after(self.acknowledged);
        if !is_under_way && self.output.is_empty() {
            self.timer = None;
        } else if self.timer.is_none() {
            self.timer = Some(now + self.timeout);
        }
    }

    /// Handles that there was no answer in time. Returns whether to ask for the window.
    fn expire(&mut self) -> bool {
        self.timer = None;
        self.attempts += 1;
        self.timeout = (self.timeout * 2).min(MAX_TIMEOUT);
        let is_opening = self.is_opening();
        let is_under_way = self.sent.is_after(self.acknowledged);
        let limit = if is_opening { OPEN_ATTEMPTS } else { ATTEMPTS };
        if self.attempts > limit {
            self.end(Some(SocketError::TimedOut));
            return false;
        }
        if is_opening {
            self.next = self.first;
            return false;
        }
        if !is_under_way || self.window == 0 {
            return true;
        }
        self.slow_down();
        self.ignores_until = Some(self.sent);
        self.congestion = self.max_size;
        self.recovers_until = None;
        self.duplicates = 0;
        self.next = self.acknowledged;
        false
    }

    fn first_segment(&mut self) -> Segment {
        let is_answer = self.state == State::SynReceived;
        let mut segment = Segment::new(self.local, self.remote, self.first);
        segment.is_syn = true;
        segment.max_size = Some(self.own_max_size as u16);
        // An answer may only have it if the request had it.
        segment.scale = (self.scale > 0).then_some(self.scale);
        segment.can_select = self.selects;
        segment.window = u16::MAX;
        if is_answer {
            segment.ack = Some(self.expected);
            let allowed = self.expected.after(usize::from(u16::MAX));
            self.allowed = self.allowed.later(allowed);
        }
        segment
    }

    /// Whether the other end still has to learn that nothing more comes.
    fn owes_end(&self) -> bool {
        matches!(
            self.state,
            State::FinWait1 | State::Closing | State::LastAck
        )
    }

    /// The next segment that the windows allow, if it is worth sending.
    fn next_segment(&mut self, is_forced: bool, now: u64) -> Option<Segment> {
        let under_way = self.next.since(self.acknowledged);
        let unsent = self.output.len().checked_sub(under_way)?;
        let limit = self.window.min(self.congestion);
        let len = unsent
            .min(self.max_size)
            .min(limit.saturating_sub(under_way));
        let is_rest = len == unsent;
        let has_end = self.owes_end() && is_rest;
        // Many small segments would only cost time.
        let is_worth_it = len == self.max_size
            || is_rest && (self.is_prompt || under_way == 0)
            || 2 * len >= self.largest_window
            || is_forced;
        if !has_end && (len == 0 || !is_worth_it) {
            return None;
        }
        self.build(self.next, now)
    }

    /// Builds the segment that starts at a position after `acknowledged`.
    fn build(&mut self, start: Seq, now: u64) -> Option<Segment> {
        let offset = start.since(self.acknowledged);
        let unsent = self.output.len().checked_sub(offset)?;
        // What was sent before was within the window then.
        let is_resent = self.sent.is_after(start);
        let limit = if is_resent {
            self.window.min(self.congestion.max(self.max_size))
        } else {
            self.window.min(self.congestion)
        };
        let len = unsent.min(self.max_size).min(limit.saturating_sub(offset));
        let is_fin = self.owes_end() && len == unsent;
        if len == 0 && !is_fin {
            return None;
        }
        if is_resent {
            TCP.resent.note();
        }
        let mut segment = self.segment(start);
        segment.is_fin = is_fin;
        segment.is_push = len == unsent && len > 0;
        segment.payload = alloc::vec![0; len];
        copy(&self.output, offset, &mut segment.payload);
        let end = start.after(segment.len());
        self.next = self.next.later(end);
        if end.is_after(self.sent) {
            if !is_resent && self.timed.is_none() {
                self.timed = Some((end, now));
            }
            self.sent = end;
        }
        Some(segment)
    }

    /// A segment without data. Like every segment, it says what has arrived.
    fn segment(&mut self, seq: Seq) -> Segment {
        self.acks_now = false;
        self.ack_by = None;
        self.reported = self.expected;
        let mut segment = Segment::new(self.local, self.remote, seq);
        segment.ack = Some(self.expected);
        segment.window = self.announce();
        segment
    }

    /// The window to tell the other end. It grows only by steps that are worth it.
    fn announce(&mut self) -> u16 {
        let window = self.allowed.since(self.expected);
        let free = self.input_room.0.saturating_sub(self.input.len());
        let step = 1 << self.scale;
        let units = if free >= window + self.own_max_size.min(self.input_room.0 / 2) {
            free / step
        } else if window.next_multiple_of(step) <= free {
            window.div_ceil(step)
        } else {
            window / step
        };
        let units = units.min(usize::from(u16::MAX));
        self.allowed = self.allowed.later(self.expected.after(units * step));
        units as u16
    }
}

/// Copies the bytes after the first `start`.
fn copy(from: &VecDeque<u8>, start: usize, to: &mut [u8]) {
    let (first, second) = from.as_slices();
    let count = first.len().saturating_sub(start).min(to.len());
    if count > 0 {
        to[..count].copy_from_slice(&first[start..start + count]);
    }
    let rest = &mut to[count..];
    let start = (start + count) - first.len().min(start + count);
    rest.copy_from_slice(&second[start..start + rest.len()]);
}
