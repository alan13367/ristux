//! A codec for tests without the graphics chip of the target, turned on with the boot option `hdmi=stand-in`.
//!
//! It has the widgets of the one in the N150, as Linux shows them there with a TV at the second port, and
//! remembers what it was told. Only when all of it is right, the first codec of the computer plays the same
//! stream, so that somebody can listen. Others need not be told about mistakes: they hear them.

use alloc::vec::Vec;

use super::{Kind, monitor};
use crate::boot_config;

pub const PORT: usize = 1;
const PIN: u8 = 6;
const FIRST_CONVERTER: u8 = 3;
const FIRST_PIN: u8 = 4;
const LAST: u8 = 0xf;

#[derive(Default)]
pub struct StandIn {
    of_vendor: u32,
    nodes: [Node; 16],
    /// The stream that can be heard now
    heard: u32,
}

#[derive(Clone, Copy, Default)]
struct Node {
    is_awake: bool,
    source: usize,
    control: u32,
    is_loud: bool,
    stream: u32,
    format: u32,
    channels: u32,
    digital: [u32; 3],
    slots: [u32; 8],
    message: [u8; 32],
    place: usize,
    sending: u32,
}

fn kind(id: u8) -> Kind {
    match id {
        FIRST_CONVERTER | 5 | 7 | 9 => Kind::Output,
        FIRST_PIN..=LAST => Kind::Pin,
        _ => Kind::Other,
    }
}

impl StandIn {
    pub fn wanted() -> Option<Self> {
        (boot_config::value("hdmi") == Some("stand-in")).then(Self::default)
    }

    /// Answers a verb, and says which stream the other codec should play from now on, if that changes.
    pub fn ask(&mut self, id: u8, verb: u32, value: u32) -> (u32, Option<u32>) {
        let answer = self.answer(id, verb, value);
        let heard = self.stream();
        let is_new = core::mem::replace(&mut self.heard, heard) != heard;
        (answer, is_new.then_some(heard))
    }

    fn answer(&mut self, id: u8, verb: u32, value: u32) -> u32 {
        const SOURCES: u32 = 0x09_07_05_03;
        let has_all = self.of_vendor & 1 != 0;
        if usize::from(id) >= self.nodes.len() {
            return 0;
        }
        let node = &mut self.nodes[usize::from(id)];
        match (verb, value, kind(id)) {
            (super::GET, super::VENDOR, _) if id == 0 => 0x8086_281c,
            (super::GET, super::CHILDREN, _) if id == 0 => 1 << 16 | 1,
            (super::GET, super::CHILDREN, _) if id == 1 => 2 << 16 | if has_all { 14 } else { 3 },
            (super::GET, super::GROUP_KIND, _) if id == 1 => super::GROUP_AUDIO,
            (super::GET, super::WIDGET, Kind::Output) => 0x6611,
            (super::GET, super::WIDGET, Kind::Pin) => 0x40_778d,
            (super::GET, super::WIDGET, _) => 0xf << 20,
            (super::GET, super::PIN, Kind::Pin) => 0x0900_0094,
            (super::GET, super::OUTPUT_AMPLIFIER, Kind::Pin) => 1 << 31,
            // The others have no sources while nothing is at their ports.
            (super::GET, super::SOURCE_COUNT, Kind::Pin) if id == PIN => 4,
            (super::GET_SOURCES, 0, Kind::Pin) if id == PIN => SOURCES,
            (super::GET_PIN_CONFIG, ..) => 0x1856_0010,
            (super::GET_PIN_CONTROL, ..) => node.control,
            (monitor::GET_OF_VENDOR, ..) => self.of_vendor,
            (monitor::GET_DIGITAL, ..) => node.digital[0] | node.digital[1] << 8 | node.digital[2] << 16,
            (verb, ..) => {
                match verb {
                    monitor::SET_OF_VENDOR if id == monitor::VENDOR_NODE => self.of_vendor = value,
                    super::SET_POWER => node.is_awake = value == 0,
                    super::SELECT_SOURCE => node.source = value as usize,
                    super::SET_PIN => node.control = value,
                    super::SET_AMPLIFIER if value & 1 << 15 != 0 => node.is_loud = value & 1 << 7 == 0,
                    super::SET_STREAM => node.stream = value,
                    super::SET_CONVERTER_FORMAT => node.format = value,
                    monitor::SET_CHANNELS => node.channels = value,
                    monitor::SET_DIGITAL_1 => node.digital[0] = value,
                    monitor::SET_DIGITAL_3 => node.digital[2] = value,
                    monitor::SET_SLOT => node.slots[value as usize & 7] = value >> 4 & 0xf,
                    monitor::SET_MESSAGE_PLACE => node.place = value as usize & 0x1f,
                    monitor::SET_MESSAGE_BYTE => {
                        node.message[node.place] = value as u8;
                        node.place = (node.place + 1) % node.message.len();
                    }
                    monitor::SEND_MESSAGE => node.sending = value,
                    _ => {}
                }
                0
            }
        }
    }

    /// The stream that a TV at the port would play, or 0.
    fn stream(&self) -> u32 {
        let pin = &self.nodes[usize::from(PIN)];
        let Some(converter) = [3, 5, 7, 9].get(pin.source).map(|id: &usize| &self.nodes[*id]) else {
            return 0;
        };
        // How CTA-861 describes two channels: what it is, its version, its length, and a sum of 0
        let sum = pin.message.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte));
        let about = &pin.message[..3] == b"\x84\x01\x0a" && pin.message[4..].iter().sum::<u8>() == 1;
        let rules: Vec<bool> = alloc::vec![
            pin.is_awake && converter.is_awake,
            pin.is_loud && pin.control == 1 << 6,
            pin.slots == [0, 1, 0xf, 0xf, 0xf, 0xf, 0xf, 0xf],
            sum == 0 && about && pin.sending == 3 << 6,
            converter.channels == 1 && converter.format == super::FORMAT,
            // It is on, and stays awake.
            converter.digital[0] & 1 != 0 && converter.digital[2] == 1 << 7,
        ];
        if rules.into_iter().all(|is_right| is_right) { converter.stream >> 4 } else { 0 }
    }
}
