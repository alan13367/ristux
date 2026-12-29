//! Sound over HDMI. The codec is in the graphics chip and has a pin for each port. It says nothing about the
//! monitor: that comes from the driver of the screen, which also opens the way into the picture.
//!
//! The order is that of Linux (`hdmi.c` and `intelhdmi.c`), and the verbs are those of section 7.3.3.

use alloc::sync::Arc;

use super::{
    Codec, FORMAT, GET, Kind, MONITOR_TAG, Output, PERIOD, RATE, SELECT_SOURCE, SET_CONVERTER_FORMAT,
    SET_PIN, SET_POWER, SET_STREAM, Stream, Widget,
};
use crate::{
    arch::x86_64::tsc,
    drivers::screens::{self, Sink},
    sound::{Frame, Player},
};

pub const GET_DIGITAL: u32 = 0xf0d;
pub const SET_DIGITAL_1: u32 = 0x70d;
pub const SET_DIGITAL_3: u32 = 0x73e;
pub const SET_CHANNELS: u32 = 0x72d;
pub const SET_MESSAGE_PLACE: u32 = 0x730;
pub const SET_MESSAGE_BYTE: u32 = 0x731;
pub const SEND_MESSAGE: u32 = 0x732;
pub const SET_SLOT: u32 = 0x734;
const SELECT_DEVICE: u32 = 0x735;
pub const GET_OF_VENDOR: u32 = 0xf81;
pub const SET_OF_VENDOR: u32 = 0x781;
const DEVICES: u32 = 0x15;

/// All pins and converters, and pins for several monitors, which Linux always turns on
const EVERYTHING: u32 = 0b11;
pub const VENDOR_NODE: u8 = 2;
/// A codec from Intel's 12th generation on has these pins for its ports.
const PINS: [u8; 9] = [0x4, 0x6, 0x8, 0xa, 0xb, 0xc, 0xd, 0xe, 0xf];
/// A stream that nobody sends
const NO_STREAM: u32 = 15;
/// The codec goes on with silence when no sound comes. Without it, TVs need a moment for each start.
const STAYS_AWAKE: u32 = 1 << 7;
const CODING: u32 = 0xf;
const IS_DIGITAL: u32 = 1;
const PIN_CAN_HDMI: u32 = 1 << 7;
const PIN_ON: u32 = 1 << 6;
const PIN_KIND: u32 = 0b11;
const SEND_ALWAYS: u32 = 0b11 << 6;

pub struct Monitor {
    codec: Arc<Codec>,
    output: Output,
    converter: u8,
    /// How often the monitor had changed when it was looked at.
    seen: Option<u32>,
    sink: Option<Sink>,
}

/// What the TV has to know about the sound: two channels in front. The rest comes with the sound (CTA-861).
const fn message() -> [u8; 14] {
    let mut bytes = [0; 14];
    [bytes[0], bytes[1], bytes[2]] = [0x84, 1, 10];
    bytes[4] = 2 - 1;
    bytes[3] = 0_u8.wrapping_sub(0x84 + 1 + 10 + 1);
    bytes
}

fn can_hdmi(widget: &Widget) -> bool {
    widget.kind == Kind::Pin && widget.is_digital() && widget.pin & PIN_CAN_HDMI != 0
}

/// Shows what else is in a codec of a graphics chip of Intel, before its widgets are read.
pub fn show_everything(codec: &Codec) {
    let now = codec.ask(VENDOR_NODE, GET_OF_VENDOR, 0);
    if now & EVERYTHING != EVERYTHING && now != u32::MAX {
        codec.ask(VENDOR_NODE, SET_OF_VENDOR, now | EVERYTHING);
    }
}

impl Monitor {
    pub fn new(codec: &Arc<Codec>, stream: Stream) -> Option<Self> {
        let is_converter = |widget: &&Widget| widget.kind == Kind::Output && widget.is_digital();
        let converter = codec.widgets.iter().find(is_converter)?.id;
        codec.widgets.iter().any(can_hdmi).then(|| Self {
            codec: codec.clone(),
            output: Output::new(stream),
            converter,
            seen: None,
            sink: None,
        })
    }

    fn stay_awake(&self, is_on: bool) {
        // The third byte of the answer is what this verb sets.
        let now = self.codec.ask(self.converter, GET_DIGITAL, 0) >> 16 & 0xff;
        let new = now & !(CODING | STAYS_AWAKE) | if is_on { STAYS_AWAKE } else { 0 };
        self.codec.ask(self.converter, SET_DIGITAL_3, new);
        // What is on its way comes to an end.
        tsc::delay_us(150);
    }

    /// Leads a stream to the pin of the monitor.
    fn connect(&self, port: usize, tag: u32) {
        let Self { codec, converter, .. } = self;
        let Some(pin) = PINS.get(port).and_then(|id| codec.find(*id)) else {
            return;
        };
        self.stay_awake(false);
        codec.ask(*converter, SET_POWER, 0);
        for other in codec.widgets.iter().filter(|it| can_hdmi(it)) {
            self.choose_device(other);
            // Pins only have sources while a monitor is there, so what they had at the start does not count.
            let sources = codec.sources(other.id);
            // No other pin may have the same converter, or one that is off makes it silent.
            let is_it = |id: &u8| (id == converter) == (other.id == pin.id);
            if let Some(source) = sources.iter().position(is_it) {
                codec.ask(other.id, SELECT_SOURCE, source as u32);
            }
        }
        codec.ask(pin.id, SET_POWER, 0);
        codec.amplify(pin, false, 0, true);

        let digital = codec.ask(*converter, GET_DIGITAL, 0) & 0xff;
        codec.ask(*converter, SET_DIGITAL_1, digital | IS_DIGITAL);
        codec.ask(*converter, SET_CHANNELS, 2 - 1);
        for slot in 0..8 {
            let channel = if slot < 2 { slot } else { 0xf };
            codec.ask(pin.id, SET_SLOT, channel << 4 | slot);
        }
        codec.ask(pin.id, SET_MESSAGE_PLACE, 0);
        codec.ask(pin.id, SEND_MESSAGE, 0);
        // The room for it is larger, and has what was there before.
        let message = message().into_iter().chain([0; 32 - message().len()]);
        for byte in message {
            codec.ask(pin.id, SET_MESSAGE_BYTE, byte.into());
        }
        codec.ask(pin.id, SET_MESSAGE_PLACE, 0);
        codec.ask(pin.id, SEND_MESSAGE, SEND_ALWAYS);

        let control = codec.ask(pin.id, super::GET_PIN_CONTROL, 0) & 0xff;
        codec.ask(pin.id, SET_PIN, control & !PIN_KIND | PIN_ON);
        codec.ask(*converter, SET_STREAM, tag << 4);
        codec.ask(*converter, SET_CONVERTER_FORMAT, FORMAT);
        tsc::delay_us(150);
        self.stay_awake(true);
    }

    /// A pin can have several monitors in a row with `DisplayPort`. This is always the first.
    fn choose_device(&self, pin: &Widget) {
        if self.codec.ask(pin.id, GET, DEVICES) & 0x3f != 0 {
            self.codec.ask(pin.id, SELECT_DEVICE, 0);
        }
    }
}

impl Player for Monitor {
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
        if !self.output.stream.is_running
            && let Some(sink) = &self.sink
        {
            self.connect(sink.port, MONITOR_TAG);
        }
        self.output.play(frames);
    }

    fn stop(&mut self) {
        self.output.stop();
    }

    /// A TV has speakers. Many monitors only say so.
    fn preference(&self) -> u8 {
        match &self.sink {
            Some(sink) if sink.is_large => 55,
            Some(_) => 35,
            None => 5,
        }
    }

    fn tend(&mut self) {
        let (changes, sink) = screens::sink();
        if self.seen == Some(changes) {
            return;
        }
        self.seen = Some(changes);
        self.sink = sink;
        if let Some(sink) = &self.sink {
            crate::println!("Sound for \"{}\" at port {}.", sink.name, sink.port + 1);
            let is_running = self.output.stream.is_running;
            self.connect(sink.port, if is_running { MONITOR_TAG } else { NO_STREAM });
        }
    }
}

pub fn self_test() -> bool {
    message().iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte)) == 0
}
