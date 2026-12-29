//! Intel HD Audio, after its specification 1.0a, to which the numbers of sections refer.
//!
//! A controller moves samples between memory and codecs, the chips with the converters. A codec
//! describes itself as a graph of widgets: converters, mixers, selectors, and pins, which are
//! jacks or speakers. This finds the ways through it, so no list of products is needed.

mod monitor;
mod stand_in;

use alloc::{
    alloc::{alloc_zeroed, dealloc},
    boxed::Box,
    collections::VecDeque,
    format,
    string::String,
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{
    alloc::Layout,
    ptr::{self, NonNull},
    sync::atomic::{Ordering, fence},
};

use super::{devices, pci, screens};
use monitor::Monitor;
use stand_in::StandIn;
use crate::{
    arch::x86_64::tsc,
    memory::paging::{self, DeviceMemory, virt_to_phys},
    sound::{self, Found, Frame, Player, Recorder},
    sync::spinlock::SpinLock,
};

const CLASS: u32 = 0x04_03;
const REGISTERS_SIZE: usize = 0x4000;

const CAPABILITIES: usize = 0x00;
const CONTROL: usize = 0x08;
const CODECS: usize = 0x0e;
const INTERRUPTS: usize = 0x20;
const COMMANDS: usize = 0x40;
const ANSWERS: usize = 0x50;
/// In each of the two queues: address, positions, and what turns it on.
const QUEUE_WRITE: usize = 0x08;
const QUEUE_READ: usize = 0x0a;
const QUEUE_CONTROL: usize = 0x0c;
const QUEUE_STATUS: usize = 0x0d;
const QUEUE_SIZE: usize = 0x0e;
const STREAMS: usize = 0x80;
const STREAM_SIZE: usize = 0x20;

const OUT_OF_RESET: u32 = 1 << 0;
const ACCEPTS_NEWS: u32 = 1 << 8;
/// Intel's controllers have a list of further registers, and one of them is for the speed of links.
const MORE: usize = 0x14;
const MORE_LINKS: u32 = 2;
const LINK_SPEEDS: usize = 0x40;
const LINK_CONTROL: usize = 0x44;
const LINK_SPEED: u32 = 0xf;
const LINK_WANTED: u32 = 1 << 16;
const LINK_IS_ON: u32 = 1 << 23;
/// In the PCI registers of the same
const CLOCKS: u8 = 0x48;
const CLOCK_CAN_STOP: u32 = 1 << 6;
/// Where the codec of Intel's graphics chips always is
const SCREEN_ADDRESS: u32 = 2;

const RESET_POSITION: u16 = 1 << 15;
const QUEUE_RUNS: u8 = 1 << 1;
const QUEUE_INTERRUPTS: u8 = 1 << 0;

const STREAM_STATUS: usize = 0x03;
const STREAM_POSITION: usize = 0x04;
const STREAM_LENGTH: usize = 0x08;
const STREAM_LAST: usize = 0x0c;
const STREAM_FORMAT: usize = 0x12;
const STREAM_LIST: usize = 0x18;
const STREAM_RESET: u32 = 1 << 0;
const STREAM_RUNS: u32 = 1 << 1;
const STREAM_INTERRUPTS: u32 = 1 << 2;

// Verbs (7.3.3)
const GET: u32 = 0xf00;
const SET_CONVERTER_FORMAT: u32 = 0x2;
const SET_AMPLIFIER: u32 = 0x3;
const SELECT_SOURCE: u32 = 0x701;
const GET_SOURCES: u32 = 0xf02;
const SET_POWER: u32 = 0x705;
const SET_STREAM: u32 = 0x706;
const SET_PIN: u32 = 0x707;
const SET_NEWS: u32 = 0x708;
const MEASURE_PIN: u32 = 0x709;
const GET_PIN: u32 = 0xf09;
const GET_PIN_CONTROL: u32 = 0xf07;
const SET_POWER_AMPLIFIER: u32 = 0x70c;
const GET_PIN_CONFIG: u32 = 0xf1c;

// Parameters (7.3.4)
const VENDOR: u32 = 0x00;
const CHILDREN: u32 = 0x04;
const GROUP_KIND: u32 = 0x05;
const WIDGET: u32 = 0x09;
const PIN: u32 = 0x0c;
const INPUT_AMPLIFIER: u32 = 0x0d;
const SOURCE_COUNT: u32 = 0x0e;
const OUTPUT_AMPLIFIER: u32 = 0x12;

const GROUP_AUDIO: u32 = 1;
/// How the numbers of the codecs in Intel's graphics chips begin
const INTEL_SCREENS: u32 = 0x80_8628;

/// 48 kHz, 16 bits, and two channels, which every codec has (3.7.1).
const FORMAT: u32 = 0x0011;
const RATE: u32 = 48_000;
const FRAME: usize = 4;
/// Buffers must start at multiples of 128 bytes.
const PERIOD: usize = 256;
const PERIODS: usize = 32;
const RING: usize = PERIOD * PERIODS;

const PLAYING_TAG: u32 = 1;
const RECORDING_TAG: u32 = 2;
const MONITOR_TAG: u32 = 3;

/// Zeroed memory that the controller uses.
struct Dma {
    data: NonNull<u8>,
    layout: Layout,
}

// SAFETY: it owns its memory.
unsafe impl Send for Dma {}

impl Dma {
    fn new(size: usize) -> Option<Self> {
        let layout = Layout::from_size_align(size, 4096).ok()?;
        // SAFETY: the size is not zero.
        let data = NonNull::new(unsafe { alloc_zeroed(layout) })?;
        Some(Self { data, layout })
    }

    fn physical(&self) -> u64 {
        virt_to_phys(self.data.as_ptr() as usize) as u64
    }

    fn read(&self, word: usize) -> u32 {
        assert!(word * 4 < self.layout.size());
        // SAFETY: it is inside.
        unsafe { ptr::read_volatile(self.data.as_ptr().cast::<u32>().add(word)) }
    }

    fn write(&self, word: usize, value: u32) {
        assert!(word * 4 < self.layout.size());
        // SAFETY: it is inside.
        unsafe { ptr::write_volatile(self.data.as_ptr().cast::<u32>().add(word), value) }
    }
}

impl Drop for Dma {
    fn drop(&mut self) {
        // SAFETY: it was allocated with this layout.
        unsafe { dealloc(self.data.as_ptr(), self.layout) };
    }
}

#[derive(Clone, Copy)]
struct Registers(usize);

macro_rules! access {
    ($read:ident, $write:ident, $kind:ty) => {
        fn $read(self, at: usize) -> $kind {
            debug_assert!(at < REGISTERS_SIZE);
            // SAFETY: the registers stay mapped, and drivers only use places inside.
            unsafe { ptr::read_volatile((self.0 + at) as *const $kind) }
        }

        fn $write(self, at: usize, value: $kind) {
            debug_assert!(at < REGISTERS_SIZE);
            // SAFETY: as above.
            unsafe { ptr::write_volatile((self.0 + at) as *mut $kind, value) }
        }
    };
}

impl Registers {
    access!(read8, write8, u8);
    access!(read16, write16, u16);
    access!(read32, write32, u32);

    /// Waits up to 100 ms.
    fn wait(self, check: impl Fn(Self) -> bool) -> bool {
        for _ in 0..1000 {
            if check(self) {
                return true;
            }
            tsc::delay_us(100);
        }
        false
    }
}

impl Registers {
    /// Codecs on the first link begin with 6 MHz, which Linux finds too slow.
    fn speed_up_link(self) {
        let is_place = |at: &usize| *at != 0 && at + LINK_CONTROL + 4 <= REGISTERS_SIZE;
        let first = Some(usize::from(self.read16(MORE))).filter(is_place);
        let next = |at: &usize| Some(self.read32(*at) as usize & 0xffff).filter(is_place);
        let mut all = core::iter::successors(first, next).take(16);
        let Some(at) = all.find(|at| self.read32(*at) >> 16 & 0xfff == MORE_LINKS) else {
            return;
        };
        let control = at + LINK_CONTROL;
        let now = self.read32(control);
        let is_settled = (now & LINK_WANTED != 0) == (now & LINK_IS_ON != 0);
        if now & LINK_SPEED != 0 || !is_settled {
            return;
        }
        let set_power = |is_on: bool| {
            let wanted = if is_on { LINK_WANTED } else { 0 };
            self.write32(control, self.read32(control) & !LINK_WANTED | wanted);
            self.wait(|it| (it.read32(control) & LINK_IS_ON != 0) == is_on)
        };
        if set_power(false) {
            tsc::delay_us(100);
            let speeds = self.read32(at + LINK_SPEEDS);
            // 24, 48, 12, 96, and 192 MHz, in this order
            let best = [2, 3, 1, 4, 5].into_iter().find(|bit| speeds & 1 << bit != 0);
            self.write32(control, now & !(LINK_SPEED | LINK_WANTED) | best.unwrap_or(0));
        }
        set_power(true);
        tsc::delay_us(100);
    }
}

/// The queues for commands and answers (4.4).
struct Link {
    registers: Registers,
    commands: Dma,
    answers: Dma,
    sizes: [usize; 2],
    next: usize,
    /// A codec did not answer, so nobody asks any more.
    is_dead: bool,
    /// Whether something was plugged in or out.
    has_news: bool,
    stand_in: Option<StandIn>,
}

impl Link {
    fn new(registers: Registers) -> Option<Self> {
        let mut link = Self {
            registers,
            commands: Dma::new(4096)?,
            answers: Dma::new(4096)?,
            sizes: [2; 2],
            next: 0,
            is_dead: false,
            has_news: false,
            stand_in: StandIn::wanted(),
        };
        for (index, queue) in [COMMANDS, ANSWERS].into_iter().enumerate() {
            registers.write8(queue + QUEUE_CONTROL, 0);
            registers.wait(|it| it.read8(queue + QUEUE_CONTROL) & QUEUE_RUNS == 0);
            let size = registers.read8(queue + QUEUE_SIZE);
            let (choice, entries) = match size >> 4 {
                sizes if sizes & 4 != 0 => (2, 256),
                sizes if sizes & 2 != 0 => (1, 16),
                _ => (0, 2),
            };
            registers.write8(queue + QUEUE_SIZE, size & !0b11 | choice);
            link.sizes[index] = entries;
            let memory = [&link.commands, &link.answers][index].physical();
            registers.write32(queue, memory as u32);
            registers.write32(queue + 4, (memory >> 32) as u32);
        }
        // Old controllers need to see this bit come back, and new ones do not show it.
        let read = COMMANDS + QUEUE_READ;
        registers.write16(read, RESET_POSITION);
        tsc::delay_us(100);
        registers.write16(read, 0);
        registers.wait(|it| it.read16(read) & RESET_POSITION == 0);
        registers.write16(COMMANDS + QUEUE_WRITE, 0);
        registers.write16(ANSWERS + QUEUE_WRITE, RESET_POSITION);
        // An interrupt for each answer.
        registers.write16(ANSWERS + QUEUE_READ, 1);
        registers.write8(COMMANDS + QUEUE_CONTROL, QUEUE_RUNS);
        registers.write8(ANSWERS + QUEUE_CONTROL, QUEUE_RUNS | QUEUE_INTERRUPTS);
        Some(link)
    }

    /// The next answer that was asked for. Notices the others.
    fn poll(&mut self) -> Option<u32> {
        loop {
            let newest = usize::from(self.registers.read16(ANSWERS + QUEUE_WRITE)) % self.sizes[1];
            if self.next == newest {
                return None;
            }
            self.next = (self.next + 1) % self.sizes[1];
            fence(Ordering::Acquire);
            let answer = self.answers.read(self.next * 2);
            let is_news = self.answers.read(self.next * 2 + 1) & 1 << 4 != 0;
            // Some stop until this is acknowledged.
            self.registers.write8(ANSWERS + QUEUE_STATUS, 0b101);
            if !is_news {
                return Some(answer);
            }
            self.has_news = true;
        }
    }

    fn ask(&mut self, codec: u32, node: u8, verb: u32, value: u32) -> u32 {
        if codec == SCREEN_ADDRESS
            && let Some(stand_in) = &mut self.stand_in
        {
            let (answer, stream) = stand_in.ask(node, verb, value);
            if let Some(stream) = stream {
                // The converter of a codec of QEMU
                self.ask(0, 2, SET_STREAM, stream << 4);
            }
            return answer;
        }
        if self.is_dead {
            return 0;
        }
        while self.poll().is_some() {}
        // Two verbs are short and have a long value.
        let request = if verb < 0x10 {
            verb << 16 | value & 0xffff
        } else {
            verb << 8 | value & 0xff
        };
        let write = COMMANDS + QUEUE_WRITE;
        let place = (usize::from(self.registers.read16(write)) + 1) % self.sizes[0];
        let command = codec << 28 | u32::from(node) << 20 | request;
        self.commands.write(place, command);
        fence(Ordering::Release);
        self.registers.write16(write, place as u16);
        for _ in 0..2000 {
            if let Some(answer) = self.poll() {
                return answer;
            }
            tsc::delay_us(10);
        }
        self.is_dead = true;
        crate::println!("A sound chip does not answer.");
        0
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Output,
    Input,
    Mixer,
    Selector,
    Pin,
    Other,
}

struct Widget {
    id: u8,
    kind: Kind,
    capabilities: u32,
    sources: Vec<u8>,
    /// What the amplifiers can do, or 0 without one.
    input_amplifier: u32,
    output_amplifier: u32,
    pin: u32,
    /// What the maker of the computer has connected here.
    config: u32,
}

impl Widget {
    fn is_digital(&self) -> bool {
        self.capabilities & 1 << 9 != 0
    }

    /// What is connected to a pin: 0 is a line, 1 speakers, 2 headphones, and 0xa a microphone.
    fn device(&self) -> u32 {
        self.config >> 20 & 0xf
    }

    fn is_connected(&self) -> bool {
        self.kind == Kind::Pin && self.config >> 30 != 1
    }

    fn is_speaker_like(&self) -> bool {
        self.is_connected() && !self.is_digital() && self.pin & 1 << 4 != 0 && self.device() <= 2
    }

    fn is_microphone_like(&self) -> bool {
        self.is_connected()
            && !self.is_digital()
            && self.pin & 1 << 5 != 0
            && matches!(self.device(), 8 | 0xa)
    }

    /// Whether the pin notices a plug.
    fn has_sensor(&self) -> bool {
        self.pin & 1 << 2 != 0 && self.config >> 8 & 1 == 0 && self.config >> 30 != 2
    }
}

/// The step of an amplifier that changes nothing.
fn natural_gain(amplifier: u32) -> u32 {
    let (offset, steps) = (amplifier & 0x7f, amplifier >> 8 & 0x7f);
    offset.min(steps)
}

/// A codec and its widgets.
struct Codec {
    link: Arc<SpinLock<Link>>,
    address: u32,
    widgets: Vec<Widget>,
}

impl Codec {
    fn new(link: &Arc<SpinLock<Link>>, address: u32) -> Option<Self> {
        let mut codec = Self {
            link: link.clone(),
            address,
            widgets: Vec::new(),
        };
        let vendor = codec.get(0, VENDOR);
        if vendor >> 8 == INTEL_SCREENS {
            monitor::show_everything(&codec);
        }
        let (first, count) = codec.children(0);
        let is_audio = |group: &u8| codec.get(*group, GROUP_KIND) & 0xff == GROUP_AUDIO;
        let group = (first..first.saturating_add(count)).find(is_audio)?;
        codec.ask(group, SET_POWER, 0);
        tsc::delay_us(10_000);
        let common = [INPUT_AMPLIFIER, OUTPUT_AMPLIFIER].map(|it| codec.get(group, it));
        let (first, count) = codec.children(group);
        for id in first..first.saturating_add(count) {
            let widget = codec.widget(id, common);
            codec.widgets.push(widget);
        }
        Some(codec)
    }

    fn name(&self) -> String {
        let vendor = self.get(0, VENDOR);
        format!("{} {:04x}", maker(vendor >> 16), vendor & 0xffff)
    }

    fn ask(&self, node: u8, verb: u32, value: u32) -> u32 {
        self.link.lock().ask(self.address, node, verb, value)
    }

    fn get(&self, node: u8, parameter: u32) -> u32 {
        self.ask(node, GET, parameter)
    }

    fn children(&self, node: u8) -> (u8, u8) {
        let answer = self.get(node, CHILDREN);
        ((answer >> 16) as u8, answer as u8)
    }

    fn widget(&self, id: u8, common: [u32; 2]) -> Widget {
        let capabilities = self.get(id, WIDGET);
        let kind = match capabilities >> 20 & 0xf {
            0 => Kind::Output,
            1 => Kind::Input,
            2 => Kind::Mixer,
            3 => Kind::Selector,
            4 => Kind::Pin,
            _ => Kind::Other,
        };
        let amplifier = |bit: u32, parameter: u32, common: u32| {
            if capabilities & 1 << bit == 0 {
                return 0;
            }
            let has_own = capabilities & 1 << 3 != 0;
            // Without steps and a switch there is nothing to set.
            if has_own {
                self.get(id, parameter)
            } else {
                common
            }
        };
        let is_pin = kind == Kind::Pin;
        if capabilities & 1 << 10 != 0 {
            self.ask(id, SET_POWER, 0);
        }
        Widget {
            id,
            kind,
            capabilities,
            sources: match capabilities & 1 << 8 {
                0 => Vec::new(),
                _ => self.sources(id),
            },
            input_amplifier: amplifier(1, INPUT_AMPLIFIER, common[0]),
            output_amplifier: amplifier(2, OUTPUT_AMPLIFIER, common[1]),
            pin: if is_pin { self.get(id, PIN) } else { 0 },
            config: if is_pin {
                self.ask(id, GET_PIN_CONFIG, 0)
            } else {
                0
            },
        }
    }

    /// Where the sound of a widget can come from (7.1.2).
    fn sources(&self, id: u8) -> Vec<u8> {
        let count = self.get(id, SOURCE_COUNT);
        let (is_long, count) = (count & 1 << 7 != 0, (count & 0x7f) as usize);
        let (each, bits) = if is_long { (2, 16) } else { (4, 8) };
        let mut entries = Vec::new();
        for index in (0..count).step_by(each) {
            let answer = self.ask(id, GET_SOURCES, index as u32);
            entries.extend((0..each).map(|part| answer >> (part * bits) & ((1 << bits) - 1)));
        }
        entries.truncate(count);
        expand(&entries, 1 << (bits - 1))
    }

    fn find(&self, id: u8) -> Option<&Widget> {
        self.widgets.iter().find(|widget| widget.id == id)
    }

    /// The shortest way from a widget against the direction of the sound.
    fn way(&self, from: u8, is_end: impl Fn(&Widget) -> bool) -> Option<Vec<u8>> {
        let mut ways = VecDeque::from([vec![from]]);
        let mut seen = vec![from];
        while let Some(way) = ways.pop_front() {
            let widget = self.find(*way.last()?)?;
            if way.len() > 1 && is_end(widget) {
                return Some(way);
            }
            // Sound does not go on behind converters and other pins.
            let is_inside = matches!(widget.kind, Kind::Mixer | Kind::Selector | Kind::Other);
            if way.len() > 1 && !is_inside {
                continue;
            }
            for source in &widget.sources {
                if !seen.contains(source) {
                    seen.push(*source);
                    ways.push_back(way.iter().copied().chain([*source]).collect());
                }
            }
        }
        None
    }

    fn amplify(&self, widget: &Widget, is_input: bool, index: usize, is_on: bool) {
        let amplifier = match is_input {
            true => widget.input_amplifier,
            false => widget.output_amplifier,
        };
        if amplifier == 0 {
            return;
        }
        let side = if is_input { 1 << 14 } else { 1 << 15 };
        let level = if is_on {
            natural_gain(amplifier)
        } else {
            1 << 7
        };
        let value = side | 0b11 << 12 | (index as u32 & 0xf) << 8 | level;
        self.ask(widget.id, SET_AMPLIFIER, value);
    }

    /// Lets the sound through on some ways, and nothing else into them.
    fn open(&self, ways: &[Vec<u8>]) {
        let steps = || ways.iter().flat_map(|way| way.windows(2));
        for widget in &self.widgets {
            let id = widget.id;
            if !ways.iter().any(|way| way.contains(&id)) {
                continue;
            }
            self.amplify(widget, false, 0, true);
            for (index, source) in widget.sources.iter().enumerate() {
                let is_used = steps().any(|step| step == [id, *source]);
                let is_mixer = widget.kind == Kind::Mixer;
                if is_mixer || is_used {
                    self.amplify(widget, true, index, is_used);
                }
                if is_used && !is_mixer && widget.sources.len() > 1 {
                    self.ask(id, SELECT_SOURCE, index as u32);
                }
            }
        }
    }

    fn is_plugged(&self, widget: &Widget) -> bool {
        if !widget.has_sensor() {
            return false;
        }
        if widget.pin & 1 << 1 != 0 {
            self.ask(widget.id, MEASURE_PIN, 0);
            tsc::delay_us(100);
        }
        self.ask(widget.id, GET_PIN, 0) & 1 << 31 != 0
    }

    fn watch(&self, widget: &Widget) {
        if widget.has_sensor() && widget.capabilities & 1 << 7 != 0 {
            self.ask(widget.id, SET_NEWS, 1 << 7 | 1);
        }
    }
}

/// Resolves the entries that stand for a range from the one before.
fn expand(entries: &[u32], range: u32) -> Vec<u8> {
    let mut sources: Vec<u8> = Vec::new();
    for entry in entries {
        let id = (entry & (range - 1)) as u8;
        match sources.last() {
            Some(last) if entry & range != 0 && *last < id => sources.extend(last + 1..=id),
            _ => sources.push(id),
        }
    }
    sources
}

/// One direction of the controller, with a ring of periods in memory (4.5).
struct Stream {
    registers: Registers,
    at: usize,
    tag: u32,
    ring: Dma,
    list: Dma,
    /// Bytes that the controller has used, from its start.
    done: u64,
    is_running: bool,
}

impl Stream {
    fn new(registers: Registers, index: usize, tag: u32) -> Option<Self> {
        let stream = Self {
            registers,
            at: STREAMS + index * STREAM_SIZE,
            tag,
            ring: Dma::new(RING * FRAME)?,
            list: Dma::new(PERIODS * 16)?,
            done: 0,
            is_running: false,
        };
        for index in 0..PERIODS {
            let address = stream.ring.physical() + (index * PERIOD * FRAME) as u64;
            let words = [
                address as u32,
                (address >> 32) as u32,
                (PERIOD * FRAME) as u32,
                1,
            ];
            for (word, value) in words.into_iter().enumerate() {
                stream.list.write(index * 4 + word, value);
            }
        }
        Some(stream)
    }

    fn control(&self, value: u32) {
        // The byte above is the status, where ones would clear something. The number of the stream
        // has to be there before it runs.
        self.registers.write8(self.at + 2, (value >> 16) as u8);
        self.registers.write16(self.at, value as u16);
    }

    fn start(&mut self) {
        let Self { registers, at, .. } = *self;
        self.control(0);
        registers.wait(|it| it.read32(at) & STREAM_RUNS == 0);
        self.control(STREAM_RESET);
        registers.wait(|it| it.read32(at) & STREAM_RESET != 0);
        self.control(0);
        registers.wait(|it| it.read32(at) & STREAM_RESET == 0);
        registers.write8(at + STREAM_STATUS, 0b11100);
        registers.write32(at + STREAM_LENGTH, (RING * FRAME) as u32);
        registers.write16(at + STREAM_LAST, PERIODS as u16 - 1);
        registers.write16(at + STREAM_FORMAT, FORMAT as u16);
        let list = self.list.physical();
        registers.write32(at + STREAM_LIST, list as u32);
        registers.write32(at + STREAM_LIST + 4, (list >> 32) as u32);
        self.done = 0;
        fence(Ordering::Release);
        self.control(self.tag << 20 | STREAM_INTERRUPTS | STREAM_RUNS);
        self.is_running = true;
    }

    /// How many frames the controller has used since the start.
    fn frames(&mut self) -> u64 {
        if self.is_running {
            self.registers.write8(self.at + STREAM_STATUS, 0b11100);
            let size = (RING * FRAME) as u64;
            let place = u64::from(self.registers.read32(self.at + STREAM_POSITION)) % size;
            self.done += (place + size - self.done % size) % size;
        }
        self.done / FRAME as u64
    }

    fn stop(&mut self) {
        self.control(0);
        self.is_running = false;
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // The memory goes away.
        self.stop();
        self.registers
            .wait(|it| it.read32(self.at) & STREAM_RUNS == 0);
    }
}

/// A stream that plays.
struct Output {
    stream: Stream,
    /// Frames since the start of the stream.
    written: u64,
    cleared: u64,
}

impl Output {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            written: 0,
            cleared: 0,
        }
    }

    fn queued(&mut self) -> usize {
        let played = self.stream.frames();
        // What was played must not be heard again if nothing comes after it.
        let start = self.cleared.max(played.saturating_sub(RING as u64));
        for frame in start..played {
            self.stream.ring.write(frame as usize % RING, 0);
        }
        self.cleared = played;
        if self.written < played {
            // It was too late. Go on a little ahead of the controller.
            self.written = (played / PERIOD as u64 + 2) * PERIOD as u64;
            return 0;
        }
        (self.written - played) as usize
    }

    fn play(&mut self, frames: &[Frame]) {
        for [left, right] in frames {
            let value = u32::from(*left as u16) | u32::from(*right as u16) << 16;
            self.stream.ring.write(self.written as usize % RING, value);
            self.written += 1;
        }
        if !self.stream.is_running {
            self.stream.start();
        }
    }

    fn stop(&mut self) {
        self.stream.stop();
        self.stream.done = 0;
        (self.written, self.cleared) = (0, 0);
        (0..RING).for_each(|frame| self.stream.ring.write(frame, 0));
    }
}

struct Speaker {
    codec: Arc<Codec>,
    output: Output,
    outputs: Vec<u8>,
    has_headphones: bool,
}

impl Speaker {
    fn new(codec: &Arc<Codec>, stream: Stream) -> Option<Self> {
        let is_converter = |widget: &Widget| widget.kind == Kind::Output && !widget.is_digital();
        let pins = codec
            .widgets
            .iter()
            .filter(|widget| widget.is_speaker_like());
        let ways: Vec<Vec<u8>> = pins
            .filter_map(|pin| codec.way(pin.id, is_converter))
            .collect();
        if ways.is_empty() {
            return None;
        }
        codec.open(&ways);
        for converter in ways.iter().filter_map(|way| way.last()) {
            codec.ask(*converter, SET_CONVERTER_FORMAT, FORMAT);
            codec.ask(*converter, SET_STREAM, PLAYING_TAG << 4);
        }
        let mut speaker = Self {
            codec: codec.clone(),
            output: Output::new(stream),
            outputs: ways.iter().map(|way| way[0]).collect(),
            has_headphones: false,
        };
        for pin in speaker.pins() {
            codec.watch(pin);
            if pin.pin & 1 << 16 != 0 {
                codec.ask(pin.id, SET_POWER_AMPLIFIER, 0b10);
            }
        }
        speaker.choose();
        Some(speaker)
    }

    fn pins(&self) -> impl Iterator<Item = &Widget> {
        self.outputs.iter().filter_map(|id| self.codec.find(*id))
    }

    /// Headphones turn everything else off, and so does what is plugged into a line output.
    fn choose(&mut self) {
        const OUTPUT: u32 = 1 << 6;
        const STRONG: u32 = 1 << 7;
        let pins: Vec<(&Widget, bool)> = self
            .pins()
            .map(|pin| (pin, self.codec.is_plugged(pin)))
            .collect();
        let has = |device: u32| {
            pins.iter()
                .any(|(pin, is_in)| *is_in && pin.device() == device)
        };
        let only = [2, 0].into_iter().find(|device| has(*device));
        for (pin, is_plugged) in &pins {
            let is_on = only.is_none_or(|only| *is_plugged && pin.device() == only);
            let is_strong = pin.device() == 2 && pin.pin & 1 << 3 != 0;
            let value = match (is_on, is_strong) {
                (false, _) => 0,
                (true, false) => OUTPUT,
                (true, true) => OUTPUT | STRONG,
            };
            self.codec.ask(pin.id, SET_PIN, value);
        }
        self.has_headphones = only == Some(2);
    }
}

impl Player for Speaker {
    fn rate(&self) -> u32 {
        RATE
    }

    fn period(&self) -> usize {
        PERIOD
    }

    fn queued(&mut self) -> usize {
        self.output.queued()
    }

    fn play(&mut self, frames: &[Frame]) {
        self.output.play(frames);
    }

    fn stop(&mut self) {
        self.output.stop();
    }

    fn preference(&self) -> u8 {
        if self.has_headphones { 60 } else { 40 }
    }

    fn tend(&mut self) {
        let has_news = {
            let link = &mut *self.codec.link.lock();
            while link.poll().is_some() {}
            core::mem::take(&mut link.has_news)
        };
        if has_news {
            self.choose();
        }
    }
}

struct Microphone {
    codec: Arc<Codec>,
    stream: Stream,
    /// From a converter to its pin, the best first.
    ways: Vec<Vec<u8>>,
    read: u64,
}

impl Microphone {
    fn new(codec: &Arc<Codec>, stream: Stream) -> Option<Self> {
        let converters = || {
            let widgets = codec.widgets.iter();
            widgets.filter(|widget| widget.kind == Kind::Input && !widget.is_digital())
        };
        let mut pins: Vec<&Widget> = codec
            .widgets
            .iter()
            .filter(|widget| widget.is_microphone_like())
            .collect();
        // Microphones before lines, and those built in before jacks without a sensor.
        pins.sort_by_key(|pin| (pin.device() != 0xa, pin.config >> 30 != 2));
        let ways: Vec<Vec<u8>> = pins
            .iter()
            .filter_map(|pin| converters().find_map(|it| codec.way(it.id, |end| end.id == pin.id)))
            .collect();
        (!ways.is_empty()).then(|| Self {
            codec: codec.clone(),
            stream,
            ways,
            read: 0,
        })
    }
}

impl Recorder for Microphone {
    fn rate(&self) -> u32 {
        RATE
    }

    fn start(&mut self) {
        const INPUT: u32 = 1 << 5;
        let codec = &self.codec;
        let pin = |way: &Vec<u8>| way.last().and_then(|id| codec.find(*id));
        let is_plugged = |way: &&Vec<u8>| pin(way).is_some_and(|pin| codec.is_plugged(pin));
        let Some(way) = self.ways.iter().find(is_plugged).or(self.ways.first()) else {
            return;
        };
        codec.open(core::slice::from_ref(way));
        if let Some(pin) = pin(way) {
            // A microphone needs a voltage, if the pin can give one.
            let voltage = match pin.pin >> 8 {
                _ if pin.device() != 0xa => 0,
                known if known & 1 << 4 != 0 => 0b100,
                known if known & 1 << 1 != 0 => 0b001,
                _ => 0,
            };
            codec.amplify(pin, true, 0, true);
            codec.ask(pin.id, SET_PIN, INPUT | voltage);
        }
        codec.ask(way[0], SET_CONVERTER_FORMAT, FORMAT);
        codec.ask(way[0], SET_STREAM, RECORDING_TAG << 4);
        self.read = 0;
        self.stream.start();
    }

    fn take(&mut self) -> Option<Vec<Frame>> {
        let arrived = self.stream.frames();
        if arrived.saturating_sub(self.read) > (RING - PERIOD) as u64 {
            // Too late: the oldest is being overwritten.
            self.read = arrived / PERIOD as u64 * PERIOD as u64 - PERIOD as u64;
        }
        if arrived < self.read + PERIOD as u64 {
            return None;
        }
        fence(Ordering::Acquire);
        let frames = (self.read..self.read + PERIOD as u64).map(|frame| {
            let value = self.stream.ring.read(frame as usize % RING);
            [value as i16, (value >> 16) as i16]
        });
        let frames = frames.collect();
        self.read += PERIOD as u64;
        Some(frames)
    }

    fn stop(&mut self) {
        self.stream.stop();
    }
}

/// Finds the controllers. Called by the thread for sound, because codecs take their time.
pub fn init() {
    for device in pci::scan_all() {
        if device.class >> 8 == CLASS {
            let result = start(&device);
            devices::report(&device, "hda", result);
        }
    }
}

fn start(device: &pci::PciDevice) -> Result<String, &'static str> {
    let physical = device.memory_bar(0).ok_or("it has no memory")?;
    pci::enable_bus_master(device);
    device.keep_caches_in_step();
    let registers = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached)
        .map_err(|_| "its memory cannot be mapped")?;
    let registers = Registers(registers as usize);

    // Reset (4.3)
    registers.write32(CONTROL, 0);
    registers.wait(|it| it.read32(CONTROL) & OUT_OF_RESET == 0);

    // The codec in a graphics chip only answers when that has woken it. The link is quiet meanwhile: on
    // the target, the codec has hung for good after it had got its power while the link was running.
    let stands_in = StandIn::wanted().is_some();
    let has_screen = device.vendor_id == screens::INTEL_VENDOR && screens::wake_codec();
    let clocks = has_screen.then(|| {
        // Linux keeps this clock on during a reset.
        let clocks = device.read32(CLOCKS);
        device.write32(CLOCKS, clocks & !CLOCK_CAN_STOP);
        clocks
    });

    tsc::delay_us(200);
    registers.write32(CONTROL, OUT_OF_RESET);
    if !registers.wait(|it| it.read32(CONTROL) & OUT_OF_RESET != 0) {
        return Err("it does not start");
    }
    // Codecs have this long to say that they are there.
    tsc::delay_us(1000);
    let is_awake = |it: Registers| it.read16(CODECS) & 1 << SCREEN_ADDRESS != 0;
    if has_screen && !registers.wait(is_awake) {
        // Linux wakes it during the reset, and Intel's manual says to do it afterwards.
        screens::wake_codec();
        if !registers.wait(is_awake) {
            crate::println!("hda: the sound chip for monitors does not answer.");
        }
    }
    if let Some(clocks) = clocks {
        device.write32(CLOCKS, clocks | CLOCK_CAN_STOP);
        registers.speed_up_link();
    }
    let mut found = registers.read16(CODECS);
    registers.write16(CODECS, found);
    found |= u16::from(stands_in) << SCREEN_ADDRESS;
    registers.write32(CONTROL, OUT_OF_RESET | ACCEPTS_NEWS);

    let link = Link::new(registers).ok_or("there is no memory")?;
    let link = Arc::new(SpinLock::new(link));
    let capabilities = usize::from(registers.read16(CAPABILITIES));
    let (outputs, inputs) = (capabilities >> 12 & 0xf, capabilities >> 8 & 0xf);
    if outputs == 0 {
        return Err("it cannot play");
    }
    let codecs = (0..15).filter(|address| found & 1 << address != 0);
    let codecs = codecs.filter_map(|address| Codec::new(&link, address));
    let codecs: Vec<_> = codecs.map(Arc::new).collect();

    let mut cards = Vec::new();
    let mut used = 0;
    // Those for playing come after those for recording.
    for codec in &codecs {
        let stream = Stream::new(registers, inputs, PLAYING_TAG);
        let player = stream.and_then(|stream| Speaker::new(codec, stream));
        let recorder = (inputs > 0)
            .then(|| Stream::new(registers, 0, RECORDING_TAG))
            .flatten()
            .and_then(|stream| Microphone::new(codec, stream));
        if player.is_none() && recorder.is_none() {
            continue;
        }
        used |= 1 << inputs | u32::from(inputs > 0);
        cards.push(Found {
            name: codec.name(),
            driver: "hda",
            player: player.map(|it| Box::new(it) as Box<dyn Player>),
            recorder: recorder.map(|it| Box::new(it) as Box<dyn Recorder>),
        });
        // Others are for telephones.
        break;
    }
    let monitor = codecs.iter().filter(|_| (has_screen || stands_in) && outputs > 1).find_map(|codec| {
        let stream = Stream::new(registers, inputs + 1, MONITOR_TAG)?;
        Monitor::new(codec, stream)
    });
    if let Some(monitor) = monitor {
        used |= 1 << (inputs + 1);
        cards.push(Found {
            name: String::from("HDMI"),
            driver: "hda",
            player: Some(Box::new(monitor)),
            recorder: None,
        });
        match has_screen {
            true => screens::open_sound(),
            false => screens::pretend_sound(stand_in::PORT),
        }
    }
    if cards.is_empty() {
        registers.write32(CONTROL, 0);
        return Err(match codecs.is_empty() {
            true => "it has no sound chip",
            false => "it only leads to screens",
        });
    }
    device.enable_messages(sound::wake);
    registers.write32(INTERRUPTS, 1 << 31 | 1 << 30 | used);
    let names: Vec<_> = cards.into_iter().map(|card| format!("card{}", sound::add(card))).collect();
    Ok(names.join(", "))
}

fn maker(vendor: u32) -> &'static str {
    match vendor {
        0x10ec => "Realtek",
        0x1002 => "AMD",
        0x1013 => "Cirrus Logic",
        0x1022 => "AMD",
        0x10de => "NVIDIA",
        0x1106 => "VIA",
        0x111d => "IDT",
        0x11d4 => "Analog Devices",
        0x14f1 => "Conexant",
        0x1af4 => "QEMU",
        0x8086 => "Intel",
        0x8384 => "SigmaTel",
        _ => "HD Audio",
    }
}

pub fn self_test() -> bool {
    // 2, 3 to 6, and 9
    expand(&[0x02, 0x03, 0x86, 0x09], 0x80) == [2, 3, 4, 5, 6, 9]
        // A range cannot come first or go back.
        && expand(&[0x84, 0x82], 0x80) == [4, 2]
        && natural_gain(0x8003_1f17) == 0x17
        && natural_gain(0x8003_0a17) == 0x0a
        && monitor::self_test()
}
