//! What one program plays or records: its format, and what waits between it and the card.

use alloc::{collections::VecDeque, vec::Vec};

use super::resample::Frame;
use crate::{
    fs::{FsResult, PollReady, VfsError, special::new_id},
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time::uptime_millis,
};

/// Room for this long, unless the program chooses it.
const USUAL_MS: usize = 200;
const USUAL_PARTS: usize = 8;
const LEAST_PART: usize = 64;
const MOST_ROOM: usize = 1024 * 1024;

pub const LOWEST_RATE: u32 = 4_000;
pub const HIGHEST_RATE: u32 = 192_000;

/// How numbers are written, with the numbers of OSS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Encoding {
    U8 = 0x8,
    S16Le = 0x10,
    S16Be = 0x20,
    S8 = 0x40,
    U16Le = 0x80,
    S24Le = 0x8000,
    S32Le = 0x1000,
    /// Three bytes for each number.
    S24Packed = 0x4_0000,
}

impl Encoding {
    const ALL: [Self; 8] = [
        Self::U8,
        Self::S16Le,
        Self::S16Be,
        Self::S8,
        Self::U16Le,
        Self::S24Le,
        Self::S32Le,
        Self::S24Packed,
    ];

    pub fn from_number(number: u32) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|encoding| *encoding as u32 == number)
    }

    pub fn all_numbers() -> u32 {
        Self::ALL
            .iter()
            .fold(0, |sum, encoding| sum | *encoding as u32)
    }

    pub fn size(self) -> usize {
        match self {
            Self::U8 | Self::S8 => 1,
            Self::S16Le | Self::S16Be | Self::U16Le => 2,
            Self::S24Packed => 3,
            Self::S24Le | Self::S32Le => 4,
        }
    }

    fn decode(self, bytes: &[u8]) -> i16 {
        match (self, bytes) {
            (Self::U8, [a]) => i16::from(a ^ 0x80) << 8,
            (Self::S8, [a]) => i16::from(*a) << 8,
            (Self::S16Le, [a, b]) => i16::from_le_bytes([*a, *b]),
            (Self::S16Be, [a, b]) => i16::from_be_bytes([*a, *b]),
            (Self::U16Le, [a, b]) => i16::from_le_bytes([*a, *b ^ 0x80]),
            // The upper byte is not part of the number.
            (Self::S24Le, [_, b, c, _]) | (Self::S24Packed, [_, b, c]) => {
                i16::from_le_bytes([*b, *c])
            }
            (Self::S32Le, [_, _, c, d]) => i16::from_le_bytes([*c, *d]),
            _ => 0,
        }
    }

    fn encode(self, value: i16, output: &mut VecDeque<u8>) {
        let [low, high] = value.to_le_bytes();
        match self {
            Self::U8 => output.push_back(high ^ 0x80),
            Self::S8 => output.push_back(high),
            Self::S16Le => output.extend([low, high]),
            Self::S16Be => output.extend([high, low]),
            Self::U16Le => output.extend([low, high ^ 0x80]),
            Self::S24Le => {
                let sign = if value < 0 { 0xff } else { 0 };
                output.extend([0, low, high, sign]);
            }
            Self::S24Packed => output.extend([0, low, high]),
            Self::S32Le => output.extend([0, 0, low, high]),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Format {
    pub encoding: Encoding,
    pub channels: usize,
    pub rate: u32,
}

impl Format {
    /// What OSS gives a program that does not say anything.
    pub const USUAL: Self = Self {
        encoding: Encoding::U8,
        channels: 1,
        rate: 8_000,
    };

    pub fn frame_size(self) -> usize {
        self.encoding.size() * self.channels
    }

    fn bytes_for(self, millis: usize) -> usize {
        self.rate as usize * self.frame_size() * millis / 1000
    }
}

/// The room for data, which is divided into parts.
#[derive(Clone, Copy)]
pub struct Room {
    pub part: usize,
    pub count: usize,
}

impl Room {
    fn usual(format: Format) -> Self {
        let part = (format.bytes_for(USUAL_MS) / USUAL_PARTS)
            .max(LEAST_PART)
            .next_power_of_two();
        Self {
            part,
            count: USUAL_PARTS,
        }
    }

    fn len(self) -> usize {
        self.part * self.count
    }
}

pub struct Stream {
    pub id: usize,
    state: SpinLock<State>,
}

struct State {
    format: Format,
    room: Room,
    has_chosen_room: bool,
    data: VecDeque<u8>,
    /// Whether the card takes data. Playing starts when a good part has been written.
    is_running: bool,
    /// Whether the program has stopped it. Then it only goes on when the program says so.
    is_held: bool,
    /// Whether the program has said that nothing more comes for now.
    is_ending: bool,
    /// When the last of it can be heard, if nothing is left here.
    silent_at: Option<u64>,
    /// All bytes that went to or came from the card.
    moved: u64,
    /// How long it takes from here to the ear, in milliseconds.
    delay_ms: u64,
    is_gone: bool,
    /// The card does not go on.
    has_failed: bool,
}

impl State {
    fn check(&self) -> FsResult<()> {
        match (self.is_gone, self.has_failed) {
            (true, _) => Err(VfsError::Gone),
            (_, true) => Err(VfsError::Io),
            _ => Ok(()),
        }
    }
}

impl Stream {
    pub fn new() -> Self {
        Self {
            id: new_id(),
            state: SpinLock::new(State {
                format: Format::USUAL,
                room: Room::usual(Format::USUAL),
                has_chosen_room: false,
                data: VecDeque::new(),
                is_running: false,
                is_held: false,
                is_ending: false,
                silent_at: None,
                moved: 0,
                delay_ms: 0,
                is_gone: false,
                has_failed: false,
            }),
        }
    }

    pub fn event(&self) -> Event {
        Event::Special(self.id)
    }

    pub fn format(&self) -> Format {
        self.state.lock().format
    }

    /// Changes the format. What is waiting would sound wrong, and gets lost.
    pub fn set_format(&self, format: Format) {
        let mut state = self.state.lock();
        if state.format == format {
            return;
        }
        state.format = format;
        state.data.clear();
        if !state.has_chosen_room {
            state.room = Room::usual(format);
        }
    }

    pub fn room(&self) -> Room {
        self.state.lock().room
    }

    pub fn set_room(&self, part: usize, count: usize) {
        let mut state = self.state.lock();
        let part = part.clamp(LEAST_PART, MOST_ROOM / 2).next_power_of_two();
        state.room = Room {
            part,
            count: count.clamp(2, MOST_ROOM / part),
        };
        state.has_chosen_room = true;
    }

    /// How many bytes wait here.
    pub fn waiting(&self) -> usize {
        self.state.lock().data.len()
    }

    /// Bytes that can be written without waiting.
    pub fn space(&self) -> usize {
        let state = self.state.lock();
        state.room.len().saturating_sub(state.data.len())
    }

    /// All bytes that were played or recorded since the start.
    pub fn moved(&self) -> u64 {
        self.state.lock().moved
    }

    /// Bytes that were written and cannot be heard yet.
    pub fn delay(&self) -> usize {
        let state = self.state.lock();
        let format = state.format;
        let in_card = if state.is_running { state.delay_ms } else { 0 };
        state.data.len() + format.bytes_for(in_card as usize)
    }

    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        let mut state = self.state.lock();
        state.check()?;
        let space = state.room.len().saturating_sub(state.data.len());
        if space == 0 && !input.is_empty() {
            return Err(VfsError::WouldBlock);
        }
        let count = input.len().min(space);
        state.data.extend(&input[..count]);
        state.is_ending = false;
        state.silent_at = None;
        let is_enough = state.data.len() >= state.room.len() / 2;
        if !state.is_running && !state.is_held && is_enough {
            state.is_running = true;
            drop(state);
            super::wake();
        }
        Ok(count)
    }

    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        let mut state = self.state.lock();
        state.check()?;
        if !state.is_running && !state.is_held {
            state.is_running = true;
            sched::notify(Event::Sound);
        }
        let size = state.format.frame_size();
        let count = output.len().min(state.data.len()) / size * size;
        if output.len() < size {
            return Err(VfsError::Invalid);
        }
        if count == 0 {
            return Err(VfsError::WouldBlock);
        }
        for (place, byte) in output.iter_mut().zip(state.data.drain(..count)) {
            *place = byte;
        }
        Ok(count)
    }

    pub fn poll(&self, is_playing: bool) -> PollReady {
        let state = self.state.lock();
        let space = state.room.len().saturating_sub(state.data.len());
        let has_error = state.check().is_err();
        PollReady {
            read: !is_playing && (has_error || state.data.len() >= state.room.part),
            write: is_playing && (has_error || space >= state.room.part),
            error: has_error,
            hangup: state.is_gone,
        }
    }

    /// Starts before enough has been written, or before the first `read`, or after `hold`.
    pub fn run(&self) {
        let mut state = self.state.lock();
        state.is_held = false;
        state.is_running = true;
        drop(state);
        super::wake();
    }

    /// Stops at once, and keeps what waits here for `run`.
    pub fn hold(&self) {
        let mut state = self.state.lock();
        state.is_held = true;
        state.is_running = false;
        state.silent_at = None;
        drop(state);
        super::wake();
    }

    pub fn is_held(&self) -> bool {
        self.state.lock().is_held
    }

    /// Plays what there is, even if it is little.
    pub fn end(&self) {
        let mut state = self.state.lock();
        state.is_ending = true;
        state.is_held = false;
        if !state.data.is_empty() {
            state.is_running = true;
        }
        drop(state);
        super::wake();
    }

    /// Whether everything that was written has been heard.
    pub fn has_ended(&self) -> bool {
        let state = self.state.lock();
        state.check().is_err()
            || state.data.is_empty()
                && (!state.is_running || state.silent_at.is_some_and(|at| uptime_millis() >= at))
    }

    /// Forgets everything that waits.
    pub fn reset(&self) {
        let mut state = self.state.lock();
        state.data.clear();
        state.is_running = false;
        state.is_held = false;
        state.is_ending = false;
        state.silent_at = None;
        state.moved = 0;
        state.has_failed = false;
        drop(state);
        sched::notify(self.event());
    }

    /// The card does not go on. Only `reset` makes the stream usable again.
    pub fn fail(&self) {
        let mut state = self.state.lock();
        if !state.is_running {
            return;
        }
        state.has_failed = true;
        state.is_running = false;
        state.data.clear();
        drop(state);
        sched::notify(self.event());
    }

    /// The card was unplugged.
    pub fn leave(&self) {
        let mut state = self.state.lock();
        state.is_gone = true;
        state.data.clear();
        drop(state);
        sched::notify(self.event());
    }

    // For the thread for sound

    pub fn is_running(&self) -> bool {
        self.state.lock().is_running
    }

    /// Takes up to so many frames to play them `delay_ms` later. Returns nothing if the stream
    /// does not play.
    pub fn take(&self, count: usize, delay_ms: u64) -> Option<Vec<Frame>> {
        let mut state = self.state.lock();
        if !state.is_running {
            return None;
        }
        let format = state.format;
        let size = format.frame_size();
        let encoded = format.encoding.size();
        let had = state.data.len();
        let count = count.min(had / size);
        let mut frames = Vec::with_capacity(count);
        let mut frame = [0; 32];
        for _ in 0..count {
            for (place, byte) in frame.iter_mut().zip(state.data.drain(..size)) {
                *place = byte;
            }
            let sample = |channel: usize| {
                let start = channel * encoded;
                format.encoding.decode(&frame[start..start + encoded])
            };
            let left = sample(0);
            // The channels after the first two are for speakers that nobody has here.
            let right = if format.channels > 1 { sample(1) } else { left };
            frames.push([left, right]);
        }
        state.moved += (count * size) as u64;
        state.delay_ms = delay_ms;
        if state.data.len() < size {
            if state.is_ending {
                // An incomplete frame at the end cannot be played.
                state.data.clear();
            }
            if state.silent_at.is_none() {
                state.silent_at = Some(uptime_millis() + delay_ms);
            } else if state.is_ending && state.silent_at.is_some_and(|at| uptime_millis() > at) {
                state.is_running = false;
            }
        }
        let has_changed = count > 0 || !state.is_running;
        drop(state);
        if has_changed {
            sched::notify(self.event());
        }
        Some(frames)
    }

    /// Adds what was recorded. If the program does not read, the oldest is lost.
    pub fn add(&self, frames: &[Frame]) {
        let mut state = self.state.lock();
        if !state.is_running {
            return;
        }
        let format = state.format;
        for [left, right] in frames {
            if format.channels == 1 {
                let middle = (i32::from(*left) + i32::from(*right)) / 2;
                format.encoding.encode(middle as i16, &mut state.data);
                continue;
            }
            for channel in 0..format.channels {
                let value = [*left, *right].get(channel).copied().unwrap_or(0);
                format.encoding.encode(value, &mut state.data);
            }
        }
        state.moved += (frames.len() * format.frame_size()) as u64;
        let size = format.frame_size();
        let lost = state.data.len().saturating_sub(state.room.len());
        let lost = lost.next_multiple_of(size).min(state.data.len());
        state.data.drain(..lost);
        drop(state);
        sched::notify(self.event());
    }
}

pub fn self_test() -> bool {
    Encoding::ALL.into_iter().all(|encoding| {
        [0i16, 256, -256, 0x7f00, i16::MIN]
            .into_iter()
            .all(|value| {
                let mut bytes = VecDeque::new();
                encoding.encode(value, &mut bytes);
                let bytes: Vec<u8> = bytes.into();
                bytes.len() == encoding.size() && encoding.decode(&bytes) == value
            })
    })
}
