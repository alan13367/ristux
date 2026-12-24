//! USB sound cards of the audio classes 1 and 2: their speakers and microphones.
//!
//! An interface for control has terminals, where sound enters and leaves, and units between
//! them. Interfaces for streams have settings that differ in the format, and one without a pipe
//! for when there is no sound.

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::{
    Error, Result,
    device::{Attached, Configuration, Device, Endpoint, Setting, Transfer},
    hub,
    pipe::{Buffer, Pipe},
};
use crate::sound::{self, Found, Frame, Player, Recorder};

const CLASS_AUDIO: u8 = 1;
const SUBCLASS_CONTROL: u8 = 1;
const SUBCLASS_STREAM: u8 = 2;
const PROTOCOL_2: u8 = 0x20;

const KIND_INTERFACE: u8 = 0x24;
const KIND_ENDPOINT: u8 = 0x25;

const INPUT_TERMINAL: u8 = 2;
const OUTPUT_TERMINAL: u8 = 3;
const MIXER: u8 = 4;
const SELECTOR: u8 = 5;
const FEATURES: u8 = 6;
/// Only class 2 has these numbers for clocks.
const CLOCK_SOURCE: u8 = 0x0a;
const CLOCK_SELECTOR: u8 = 0x0b;
const CLOCK_MULTIPLIER: u8 = 0x0c;

const STREAM_GENERAL: u8 = 1;
const STREAM_FORMAT: u8 = 2;
const FORMAT_SIMPLE: u8 = 1;
const PCM: u32 = 1;

const SET_INTERFACE: u8 = 0x21;
const GET_INTERFACE: u8 = 0xa1;
const SET_ENDPOINT: u8 = 0x22;
/// `CUR` of class 2, and `SET_CUR` of class 1.
const CURRENT: u8 = 1;
const RANGE: u8 = 2;
const GET_MIN: u8 = 0x82;
const GET_MAX: u8 = 0x83;
const RATE: u16 = 1 << 8;
const MUTE: u16 = 1;
const VOLUME: u16 = 2;

/// How long one transfer lasts, and how many wait for a microphone.
const TRANSFER_MS: u32 = 5;
const INPUTS: usize = 4;
/// Fractions of frames have 16 bits.
const ONE: u64 = 1 << 16;

/// A setting that can be used, and how.
struct Stream<'a> {
    setting: &'a Setting,
    endpoint: &'a Endpoint,
    /// The terminal that it leads to.
    terminal: u8,
    channels: usize,
    /// Bytes for each number.
    size: usize,
    rate: u32,
}

/// The descriptors of the control interface.
struct Control<'a> {
    interface: u16,
    is_second: bool,
    units: Vec<&'a [u8]>,
}

impl<'a> Control<'a> {
    fn new(setting: &'a Setting) -> Self {
        let units = setting.others.iter().map(Vec::as_slice);
        Self {
            interface: setting.interface.into(),
            is_second: setting.class[2] == PROTOCOL_2,
            units: units
                .filter(|unit| unit.len() >= 5 && unit[1] == KIND_INTERFACE && unit[2] > 1)
                .collect(),
        }
    }

    fn unit(&self, id: u8) -> Option<&'a [u8]> {
        self.units.iter().copied().find(|unit| unit[3] == id)
    }

    /// Where the sound of a unit comes from.
    fn sources(&self, unit: &'a [u8]) -> &'a [u8] {
        let pins = |at: usize| {
            let count = unit.get(at).map_or(0, |count| usize::from(*count));
            unit.get(at + 1..at + 1 + count).unwrap_or(&[])
        };
        match unit[2] {
            INPUT_TERMINAL => &[],
            OUTPUT_TERMINAL => unit.get(7..8).unwrap_or(&[]),
            MIXER | SELECTOR => pins(4),
            FEATURES => &unit[4..5],
            CLOCK_SOURCE | CLOCK_SELECTOR | CLOCK_MULTIPLIER if self.is_second => &[],
            // An effect of class 2 has one source, and all others have pins.
            7 if self.is_second => unit.get(6..7).unwrap_or(&[]),
            _ => pins(6),
        }
    }

    /// Everything that the sound of a unit has gone through, with the unit itself.
    fn upstream(&self, id: u8) -> Vec<u8> {
        let mut found = vec![id];
        let mut next = 0;
        while let Some(id) = found.get(next) {
            if let Some(unit) = self.unit(*id) {
                for source in self.sources(unit) {
                    if !found.contains(source) {
                        found.push(*source);
                    }
                }
            }
            next += 1;
        }
        found
    }

    fn index(&self, id: u8) -> u16 {
        u16::from(id) << 8 | self.interface
    }

    /// The clock of a terminal of class 2.
    fn clock(&self, device: &Device, terminal: u8) -> Option<u8> {
        let unit = self.unit(terminal)?;
        let mut id = match unit[2] {
            INPUT_TERMINAL => *unit.get(7)?,
            _ => *unit.get(8)?,
        };
        // A device can say nonsense that goes in circles.
        for _ in 0..8 {
            let unit = self.unit(id)?;
            id = match unit[2] {
                CLOCK_SOURCE => return Some(id),
                CLOCK_MULTIPLIER => unit[4],
                CLOCK_SELECTOR => {
                    let mut chosen = [1];
                    let _ = device.get((GET_INTERFACE, CURRENT, RATE, self.index(id)), &mut chosen);
                    let pin = usize::from(chosen[0].max(1));
                    *unit.get(4 + pin).or(unit.get(5))?
                }
                _ => return None,
            };
        }
        None
    }

    /// The rates of a clock, as pairs of the lowest and the highest.
    fn rates(&self, device: &Device, clock: u8) -> Vec<(u32, u32)> {
        let mut answer = [0; 2 + 12 * 32];
        let setup = (GET_INTERFACE, RANGE, RATE, self.index(clock));
        let len = device.get(setup, &mut answer).unwrap_or(0);
        let number = |bytes: &[u8]| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let ranges = answer[..len].get(2..).unwrap_or(&[]).chunks_exact(12);
        ranges
            .map(|range| (number(range), number(&range[4..])))
            .collect()
    }

    /// Lets the sound through at its natural strength, because the kernel has volumes of its
    /// own. What leads from a microphone straight to the speakers is turned off.
    fn open_paths(&self, device: &Device, playing: Option<u8>, recording: Option<u8>) {
        let recorded = recording.map_or(Vec::new(), |terminal| self.upstream(terminal));
        for unit in self.units.iter().filter(|unit| unit[2] == FEATURES) {
            let id = unit[3];
            let is_played = playing.is_some_and(|it| self.upstream(id).contains(&it));
            let is_used = is_played || recorded.contains(&id);
            for (channel, (has_mute, has_volume)) in (0..).zip(self.features(unit)) {
                let index = self.index(id);
                if has_mute {
                    let value = [u8::from(!is_used)];
                    let setup = (SET_INTERFACE, CURRENT, MUTE << 8 | channel, index);
                    let _ = device.set(setup, &value);
                }
                if has_volume && is_used {
                    let control = VOLUME << 8 | channel;
                    if let Some((lowest, highest)) = self.volumes(device, control, index) {
                        // 0 is the natural strength.
                        let value = 0.clamp(lowest, highest.max(lowest)).to_le_bytes();
                        let _ = device.set((SET_INTERFACE, CURRENT, control, index), &value);
                    }
                }
            }
        }
    }

    /// Whether the channels have a switch and a volume. The first one stands for all together.
    fn features(&self, unit: &[u8]) -> Vec<(bool, bool)> {
        if self.is_second {
            let controls = unit.get(5..unit.len() - 1).unwrap_or(&[]).chunks_exact(4);
            // Two bits for each: whether it is there, and whether it can be changed.
            return controls
                .map(|it| (it[0] & 0b11 == 0b11, it[0] >> 2 & 0b11 == 0b11))
                .collect();
        }
        let size = unit.get(5).map_or(1, |size| usize::from(*size).max(1));
        let controls = unit
            .get(6..unit.len() - 1)
            .unwrap_or(&[])
            .chunks_exact(size);
        controls
            .map(|it| (it[0] & 1 != 0, it[0] & 2 != 0))
            .collect()
    }

    fn volumes(&self, device: &Device, control: u16, index: u16) -> Option<(i16, i16)> {
        let number = |bytes: &[u8]| i16::from_le_bytes([bytes[0], bytes[1]]);
        if self.is_second {
            let mut range = [0; 8];
            let len = device.get((GET_INTERFACE, RANGE, control, index), &mut range);
            return (len.ok()? == 8).then(|| (number(&range[2..]), number(&range[4..])));
        }
        let ask = |request| {
            let mut value = [0; 2];
            let len = device.get((GET_INTERFACE, request, control, index), &mut value);
            (len.ok()? == 2).then(|| number(&value))
        };
        Some((ask(GET_MIN)?, ask(GET_MAX)?))
    }
}

/// The nearest to what most sound has.
fn best_rate(ranges: &[(u32, u32)]) -> Option<u32> {
    let has = |rate: u32| {
        ranges
            .iter()
            .any(|(low, high)| (*low..=*high).contains(&rate))
    };
    if let Some(rate) = [48_000, 44_100, 96_000, 88_200]
        .into_iter()
        .find(|rate| has(*rate))
    {
        return Some(rate);
    }
    let usable = sound::LOWEST_RATE..=sound::HIGHEST_RATE;
    let highest = ranges.iter().map(|(_, high)| *high);
    highest.filter(|rate| usable.contains(rate)).max()
}

impl<'a> Stream<'a> {
    fn new(
        control: &Control,
        setting: &'a Setting,
        is_input: bool,
        speed: u8,
        clock_rates: &dyn Fn(u8) -> Vec<(u32, u32)>,
    ) -> Option<Self> {
        let endpoint = setting.endpoint(Transfer::Isochronous, is_input)?;
        let described = |kind: u8, len: usize| {
            let mut others = setting.others.iter();
            others.find(|it| it.len() >= len && it[1] == KIND_INTERFACE && it[2] == kind)
        };
        let (channels, size, terminal, rate);
        if control.is_second {
            let general = described(STREAM_GENERAL, 16)?;
            let format = described(STREAM_FORMAT, 6)?;
            let formats = u32::from_le_bytes([general[6], general[7], general[8], general[9]]);
            if general[5] != FORMAT_SIMPLE || formats & PCM == 0 {
                return None;
            }
            (channels, size, terminal) = (general[10], format[4], general[3]);
            rate = best_rate(&clock_rates(terminal))?;
        } else {
            let general = described(STREAM_GENERAL, 7)?;
            let format = described(STREAM_FORMAT, 8)?;
            let tag = u16::from_le_bytes([general[5], general[6]]);
            if format[3] != FORMAT_SIMPLE || u32::from(tag) != PCM {
                return None;
            }
            (channels, size, terminal) = (format[4], format[5], general[3]);
            let number = |it: &[u8]| u32::from_le_bytes([it[0], it[1], it[2], 0]);
            let rates: Vec<u32> = format[8..].chunks_exact(3).map(number).collect();
            let ranges: Vec<(u32, u32)> = match (format[7], rates.as_slice()) {
                (0, [low, high, ..]) => vec![(*low, *high)],
                (count, rates) => rates
                    .iter()
                    .take(count.into())
                    .map(|rate| (*rate, *rate))
                    .collect(),
            };
            rate = best_rate(&ranges)?;
        }
        let stream = Self {
            setting,
            endpoint,
            terminal,
            channels: channels.into(),
            size: size.into(),
            rate,
        };
        let is_simple = (1..=8).contains(&stream.channels) && (2..=4).contains(&stream.size);
        let frames = rate.div_ceil(stream.endpoint.packets_per_second(speed)) as usize;
        (is_simple && frames * stream.frame_size() <= endpoint.max_transfer()).then_some(stream)
    }

    /// The best setting for one direction. `clock_rates` asks for the rates of a terminal of
    /// class 2.
    fn find(
        configuration: &'a Configuration,
        control: &Control,
        is_input: bool,
        speed: u8,
        clock_rates: &dyn Fn(u8) -> Vec<(u32, u32)>,
    ) -> Option<Self> {
        let settings = configuration.settings.iter();
        settings
            .filter(|it| it.class[0] == CLASS_AUDIO && it.class[1] == SUBCLASS_STREAM)
            .filter_map(|setting| Self::new(control, setting, is_input, speed, clock_rates))
            .min_by_key(|it| {
                let is_usual = it.rate == 48_000;
                (
                    it.channels.abs_diff(2),
                    !is_usual,
                    it.size,
                    it.setting.number,
                )
            })
    }

    fn frame_size(&self) -> usize {
        self.channels * self.size
    }

    fn packets_per_second(&self, device: &Device) -> u32 {
        self.endpoint.packets_per_second(device.location.speed)
    }

    /// Chooses the setting and its rate.
    fn prepare(&self, device: &Device, control: &Control) -> Result<()> {
        if control.is_second {
            let clock = control.clock(device, self.terminal);
            let index = control.index(clock.ok_or(Error::Nonsense)?);
            let rate = self.rate.to_le_bytes();
            // A clock with one rate refuses this.
            let _ = device.set((SET_INTERFACE, CURRENT, RATE, index), &rate);
            return device.choose(self.setting);
        }
        device.choose(self.setting)?;
        let mut others = self.setting.others.iter();
        let has_rate = others.any(|it| it.len() >= 4 && it[1] == KIND_ENDPOINT && it[3] & 1 != 0);
        if has_rate {
            let rate = self.rate.to_le_bytes();
            let setup = (SET_ENDPOINT, CURRENT, RATE, self.endpoint.address.into());
            device.set(setup, &rate[..3])?;
        }
        Ok(())
    }
}

/// A pipe that may need the thread for ports to go on.
struct Line {
    pipe: Arc<Pipe>,
    is_stuck: AtomicBool,
}

impl Line {
    fn open(device: &Device, endpoint: &Endpoint) -> Result<Arc<Self>> {
        let listener = Box::new(|_: &Pipe| sound::wake());
        Ok(Arc::new(Self {
            pipe: device.open(endpoint, Some(listener))?,
            is_stuck: AtomicBool::new(false),
        }))
    }

    fn get_stuck(&self) {
        self.is_stuck.store(true, Ordering::Release);
        hub::wake();
    }
}

struct Speaker {
    line: Arc<Line>,
    rate: u32,
    channels: usize,
    size: usize,
    /// Packets in one transfer.
    packets: usize,
    /// Frames for each packet, as the rate says, and as the device wants it now.
    usual: u64,
    wanted: Arc<AtomicU32>,
    _feedback: Option<Arc<Pipe>>,
    /// What is left of a frame after the last packet.
    fraction: u64,
    waiting: VecDeque<Frame>,
    /// The frames of each transfer on its way.
    sent: VecDeque<usize>,
}

impl Speaker {
    /// How many frames the next packets have.
    fn plan(&self) -> (Vec<usize>, u64) {
        let step = match self.wanted.load(Ordering::Relaxed) {
            0 => self.usual,
            wanted => wanted.into(),
        };
        let mut fraction = self.fraction;
        let mut next = || {
            fraction += step;
            let frames = fraction / ONE;
            fraction %= ONE;
            frames as usize
        };
        let plan = (0..self.packets).map(|_| next()).collect();
        (plan, fraction)
    }

    fn send(&mut self, plan: &[usize]) -> Result<()> {
        let count = plan.iter().sum::<usize>();
        let frame_size = self.channels * self.size;
        let mut buffer = Buffer::new(count * frame_size)?;
        for (bytes, frame) in buffer
            .chunks_exact_mut(frame_size)
            .zip(self.waiting.drain(..count))
        {
            bytes.fill(0);
            let mut put = |channel: usize, value: i16| {
                let end = (channel + 1) * self.size;
                bytes[end - 2..end].copy_from_slice(&value.to_le_bytes());
            };
            if self.channels == 1 {
                put(0, ((i32::from(frame[0]) + i32::from(frame[1])) / 2) as i16);
            } else {
                put(0, frame[0]);
                put(1, frame[1]);
            }
        }
        let mut start = 0;
        let mut place = |frames: &usize| {
            let len = frames * frame_size;
            start += len;
            (start - len, len)
        };
        let packets: Vec<_> = plan.iter().map(&mut place).collect();
        self.line.pipe.submit_packets(buffer, &packets)?;
        self.sent.push_back(count);
        Ok(())
    }
}

impl Player for Speaker {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn period(&self) -> usize {
        (self.rate * TRANSFER_MS / 1000) as usize
    }

    fn queued(&mut self) -> usize {
        while let Some(result) = self.line.pipe.take_packets() {
            match result {
                Ok(_) => {
                    self.sent.pop_front();
                }
                Err(error) => {
                    self.sent.clear();
                    if error != Error::Gone {
                        self.line.get_stuck();
                    }
                }
            }
        }
        self.sent.iter().sum()
    }

    fn play(&mut self, frames: &[Frame]) {
        self.waiting.extend(frames);
        loop {
            let (plan, fraction) = self.plan();
            if plan.iter().sum::<usize>() > self.waiting.len() {
                return;
            }
            if self.send(&plan).is_err() {
                // It is stuck or gone. The sound goes on without being heard.
                self.waiting.clear();
                return;
            }
            self.fraction = fraction;
        }
    }

    fn stop(&mut self) {
        self.waiting.clear();
    }

    fn preference(&self) -> u8 {
        50
    }
}

struct Microphone {
    line: Arc<Line>,
    rate: u32,
    channels: usize,
    size: usize,
    packets: usize,
    /// Room for each packet.
    room: usize,
    queued: usize,
    is_running: bool,
}

impl Microphone {
    fn submit(&mut self, buffer: Buffer) {
        let packets: Vec<_> = (0..self.packets)
            .map(|index| (index * self.room, self.room))
            .collect();
        if self.line.pipe.submit_packets(buffer, &packets).is_ok() {
            self.queued += 1;
        }
    }

    fn fill(&mut self) {
        while self.queued < INPUTS {
            let before = self.queued;
            match Buffer::new(self.packets * self.room) {
                Ok(buffer) => self.submit(buffer),
                Err(_) => return,
            }
            if self.queued == before {
                return;
            }
        }
    }
}

impl Recorder for Microphone {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn start(&mut self) {
        // What is still there is from the last time.
        while let Some(result) = self.line.pipe.take_packets() {
            self.queued = match result {
                Ok(_) => self.queued.saturating_sub(1),
                Err(_) => 0,
            };
        }
        self.is_running = true;
        self.fill();
    }

    fn take(&mut self) -> Option<Vec<Frame>> {
        let Some(result) = self.line.pipe.take_packets() else {
            if self.is_running && self.queued == 0 {
                self.fill();
            }
            return None;
        };
        let (buffer, moved) = match result {
            Ok(done) => done,
            Err(error) => {
                self.queued = 0;
                if error != Error::Gone {
                    self.line.get_stuck();
                }
                return None;
            }
        };
        self.queued = self.queued.saturating_sub(1);
        let mut frames = Vec::new();
        for (index, len) in moved.into_iter().enumerate() {
            let start = index * self.room;
            for bytes in buffer[start..start + len].chunks_exact(self.channels * self.size) {
                let value = |channel: usize| {
                    let end = (channel + 1) * self.size;
                    i16::from_le_bytes([bytes[end - 2], bytes[end - 1]])
                };
                let left = value(0);
                let right = if self.channels > 1 { value(1) } else { left };
                frames.push([left, right]);
            }
        }
        if self.is_running {
            self.submit(buffer);
        }
        Some(frames)
    }

    fn stop(&mut self) {
        self.is_running = false;
    }
}

struct Audio {
    device: Arc<Device>,
    number: usize,
    lines: Vec<Arc<Line>>,
}

impl Attached for Audio {
    fn detach(&self) {
        sound::remove(self.number);
    }

    fn tend(&self) {
        for line in &self.lines {
            if line.is_stuck.swap(false, Ordering::Acquire) {
                let _ = self.device.revive(&line.pipe);
                sound::wake();
            }
        }
    }
}

pub fn fits(setting: &Setting) -> bool {
    setting.class[..2] == [CLASS_AUDIO, SUBCLASS_CONTROL]
}

pub fn start(
    device: &Arc<Device>,
    configuration: &Configuration,
    setting: &Setting,
) -> Result<Arc<dyn Attached>> {
    let control = Control::new(setting);
    let clock_rates = |terminal| {
        let clock = control.clock(device, terminal);
        clock.map_or(Vec::new(), |clock| control.rates(device, clock))
    };
    let find = |is_input| {
        let speed = device.location.speed;
        Stream::find(configuration, &control, is_input, speed, &clock_rates)
    };
    let (playing, recording) = (find(false), find(true));
    if playing.is_none() && recording.is_none() {
        return Err(Error::Nonsense);
    }
    let terminal = |stream: &Option<Stream>| stream.as_ref().map(|stream| stream.terminal);
    control.open_paths(device, terminal(&playing), terminal(&recording));

    let mut lines = Vec::new();
    let mut player: Option<Box<dyn Player>> = None;
    if let Some(stream) = playing {
        stream.prepare(device, &control)?;
        let line = Line::open(device, stream.endpoint)?;
        lines.push(line.clone());
        player = Some(Box::new(speaker(device, &stream, line)));
    }
    let mut recorder: Option<Box<dyn Recorder>> = None;
    if let Some(stream) = recording {
        stream.prepare(device, &control)?;
        let line = Line::open(device, stream.endpoint)?;
        lines.push(line.clone());
        let packets = stream.packets_per_second(device) * TRANSFER_MS / 1000;
        let packets = packets.max(1) as usize;
        recorder = Some(Box::new(Microphone {
            line,
            rate: stream.rate,
            channels: stream.channels,
            size: stream.size,
            packets,
            room: stream.endpoint.max_transfer().min(Buffer::MOST / packets),
            queued: 0,
            is_running: false,
        }));
    }
    let name = match device.identity.name.trim() {
        "" => String::from("USB sound card"),
        name => name.into(),
    };
    let number = sound::add(Found {
        name,
        driver: "usb-audio",
        player,
        recorder,
    });
    Ok(Arc::new(Audio {
        device: device.clone(),
        number,
        lines,
    }))
}

fn speaker(device: &Device, stream: &Stream, line: Arc<Line>) -> Speaker {
    let per_second = stream.packets_per_second(device);
    let usual = u64::from(stream.rate) * ONE / u64::from(per_second);
    let most = (stream.endpoint.max_transfer() / stream.frame_size()) as u64 * ONE;
    let wanted = Arc::new(AtomicU32::new(0));
    // A device with a clock of its own says how much it needs.
    let feedback = stream.setting.endpoint(Transfer::Isochronous, true);
    let feedback = feedback.and_then(|endpoint| {
        let units = device.location.packet_units(stream.endpoint);
        watch_feedback(device, endpoint, wanted.clone(), units, usual, most)
    });
    Speaker {
        line,
        rate: stream.rate,
        channels: stream.channels,
        size: stream.size,
        packets: (per_second * TRANSFER_MS / 1000).max(1) as usize,
        usual,
        wanted,
        _feedback: feedback,
        fraction: 0,
        waiting: VecDeque::new(),
        sent: VecDeque::new(),
    }
}

/// Listens to how many frames a device wants for each packet, which lasts `units` of what the
/// device counts in.
fn watch_feedback(
    device: &Device,
    endpoint: &Endpoint,
    wanted: Arc<AtomicU32>,
    units: u64,
    usual: u64,
    most: u64,
) -> Option<Arc<Pipe>> {
    let submit = |pipe: &Pipe, buffer| {
        let len = pipe.max_packet;
        pipe.submit_packets(buffer, &[(0, len)])
    };
    let listener = move |pipe: &Pipe| {
        while let Some(Ok((buffer, moved))) = pipe.take_packets() {
            let value = match moved[..] {
                // With 14 bits after the point, and with 16.
                [3] => u64::from(u32::from_le_bytes([buffer[0], buffer[1], buffer[2], 0])) << 2,
                [4] => u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]).into(),
                _ => 0,
            } * units;
            // Whatever is far from the rate is a mistake.
            if value.abs_diff(usual) <= usual / 8 && value <= most {
                wanted.store(value as u32, Ordering::Relaxed);
            }
            let _ = submit(pipe, buffer);
        }
    };
    let pipe = device.open(endpoint, Some(Box::new(listener))).ok()?;
    for _ in 0..2 {
        submit(&pipe, Buffer::new(pipe.max_packet).ok()?).ok()?;
    }
    Some(pipe)
}

/// What the chip at the headphone jack of the SOYO M4 Mini says, the first real one that this
/// has to work with.
#[rustfmt::skip]
const HEADPHONE_JACK: &[u8] = &[
    0x09, 0x02, 0xe5, 0x00, 0x04, 0x01, 0x00, 0xa0, 0x32,
    0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00,
    0x0a, 0x24, 0x01, 0x00, 0x01, 0x46, 0x00, 0x02, 0x01, 0x02,
    0x0c, 0x24, 0x02, 0x01, 0x01, 0x01, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00,
    0x08, 0x24, 0x06, 0x05, 0x04, 0x01, 0x03, 0x00,
    0x09, 0x24, 0x03, 0x02, 0x01, 0x01, 0x00, 0x05, 0x00,
    0x0a, 0x24, 0x06, 0x06, 0x01, 0x01, 0x01, 0x02, 0x02, 0x00,
    0x09, 0x24, 0x03, 0x03, 0x01, 0x03, 0x00, 0x06, 0x00,
    0x0c, 0x24, 0x02, 0x04, 0x01, 0x02, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00,
    0x09, 0x04, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
    0x09, 0x04, 0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00,
    0x07, 0x24, 0x01, 0x02, 0x01, 0x01, 0x00,
    0x11, 0x24, 0x02, 0x01, 0x01, 0x02, 0x10, 0x03, 0x40, 0x1f, 0x00, 0x80, 0x3e, 0x00, 0x80, 0xbb, 0x00,
    0x09, 0x05, 0x82, 0x05, 0x64, 0x00, 0x01, 0x00, 0x00,
    0x07, 0x25, 0x01, 0x01, 0x00, 0x00, 0x00,
    0x09, 0x04, 0x02, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
    0x09, 0x04, 0x02, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00,
    0x07, 0x24, 0x01, 0x01, 0x01, 0x01, 0x00,
    0x11, 0x24, 0x02, 0x01, 0x02, 0x02, 0x10, 0x03, 0x40, 0x1f, 0x00, 0x80, 0x3e, 0x00, 0x80, 0xbb, 0x00,
    0x09, 0x05, 0x01, 0x09, 0xc0, 0x00, 0x01, 0x00, 0x00,
    0x07, 0x25, 0x01, 0x01, 0x00, 0x00, 0x00,
    0x09, 0x04, 0x03, 0x00, 0x01, 0x03, 0x00, 0x00, 0x00,
    0x09, 0x21, 0x10, 0x01, 0x00, 0x01, 0x22, 0x1b, 0x00,
    0x07, 0x05, 0x02, 0x03, 0x40, 0x00, 0x01,
];

/// Whether the right settings of a real chip are found, and the right switches.
fn knows_headphone_jack() -> bool {
    let Some(configuration) = Configuration::parse(HEADPHONE_JACK) else {
        return false;
    };
    let Some(setting) = configuration.settings.iter().find(|setting| fits(setting)) else {
        return false;
    };
    let control = Control::new(setting);
    let find = |is_input| {
        let stream = Stream::find(&configuration, &control, is_input, 1, &|_| Vec::new())?;
        let place = (stream.setting.interface, stream.setting.number);
        Some((
            place,
            stream.terminal,
            stream.channels,
            stream.size,
            stream.rate,
        ))
    };
    find(false) == Some(((2, 1), 1, 2, 2, 48_000))
        && find(true) == Some(((1, 1), 2, 1, 2, 48_000))
        && control.upstream(2) == [2, 5, 4]
        && control.upstream(6) == [6, 1]
        && control.unit(5).map(|unit| control.features(unit)) == Some(vec![(true, true)])
}

pub fn self_test() -> bool {
    // A headset: terminal 1 plays through unit 2 to 3, and the microphone 4 is recorded through
    // 5 to 6, and heard through 7 and the mixer 8.
    let units: [&[u8]; 8] = [
        &[12, 0x24, 2, 1, 1, 1, 0, 2, 3, 0, 0, 0],
        &[10, 0x24, 6, 2, 8, 1, 1, 2, 2, 0],
        &[9, 0x24, 3, 3, 2, 3, 0, 2, 0],
        &[12, 0x24, 2, 4, 1, 2, 0, 1, 0, 0, 0, 0],
        &[8, 0x24, 6, 5, 4, 1, 3, 0],
        &[9, 0x24, 3, 6, 1, 1, 0, 5, 0],
        &[8, 0x24, 6, 7, 4, 1, 3, 0],
        &[13, 0x24, 4, 8, 2, 1, 7, 2, 3, 0, 0, 0, 0],
    ];
    let control = Control {
        interface: 0,
        is_second: false,
        units: units.to_vec(),
    };
    let heard = control.upstream(2);
    let recorded = control.upstream(6);
    heard == [2, 8, 1, 7, 4]
        && recorded == [6, 5, 4]
        && !control.upstream(7).contains(&1)
        && control.features(units[1]) == [(true, false), (false, true), (false, true)]
        && best_rate(&[(8_000, 8_000), (44_100, 44_100)]) == Some(44_100)
        && best_rate(&[(8_000, 96_000)]) == Some(48_000)
        && best_rate(&[(16_000, 16_000)]) == Some(16_000)
        && best_rate(&[]).is_none()
        && knows_headphone_jack()
}
