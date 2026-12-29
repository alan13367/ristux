//! Sound for the monitor. The display engine contains a codec, a chip that the controller for HD
//! Audio finds beside the others, and puts what it gets into the pauses of the picture.
//! `drivers/hda/monitor.rs` talks to the codec. This gives it power, a clock, and the way to the port.
//!
//! The registers are in volume 2c of Intel's manual, and the order is that of Linux
//! (`intel_audio.c`), whose values were read on the same computer.

use ristux_monitor::{Edid, Mode, intel};

use super::{FUNCTION, Intel, cold};
use crate::drivers::screens::Sink;

/// The clock of the link between the controller and the codec, and how the codec answers on it
const LINK: usize = 0x65900;
const LINK_VALUE: u32 = 2 << 14 | 1 << 4;
const LINK_WIRES: usize = 0x48414;
const CODEC: usize = 0x65f10;
const WAKES_LINK: u32 = 1 << 15;
/// How long a microsecond is for the codec, as a fraction of the clock of the engine
const TIME_PARTS: usize = 0x65ea0;
const TIME_WHOLE: usize = 0x65ea4;
/// How the monitor gets the rate of the sound back from the clock of the picture
const RATE: usize = 0x65000;
const RATE_NUMBER_IS_OWN: u32 = 1 << 28;
const RATE_IS_DISPLAY_PORT: u32 = 1 << 29;
const RATE_NUMBER: u32 = 0xff << 20 | 0xfff << 4;
const RATE_CLOCK: u32 = 0xf << 16;
const RATE_COUNT: usize = 0x65028;
const STATE: usize = 0x650c0;
const HAS_FACTS: u32 = 1 << 0;
const IS_ON: u32 = 1 << 2;

const PART_2: u32 = 1;
const PART_2_READY: u32 = 1 << 25;

/// The engine has to be twice as fast as the link, in kHz.
pub const SLOWEST_CORE: u32 = 2 * 96_000;

impl Intel {
    /// Gives the codec power and a clock. It has to have them when the controller looks for codecs.
    pub(super) fn wake_codec(&self) -> Result<(), &'static str> {
        let registers = &self.registers;
        cold::turn_on(registers, cold::POWER, PART_2)?;
        if !registers.wait(cold::FUSES, PART_2_READY, PART_2_READY, 1) {
            return Err("the part for sound does not start");
        }
        registers.write(LINK, LINK_VALUE);
        registers.change(LINK_WIRES, 0, super::ON);
        self.tell_time();
        // A change of this bit wakes it.
        registers.change(CODEC, WAKES_LINK, 0);
        super::wait_millis(1);
        registers.change(CODEC, 0, WAKES_LINK);
        super::wait_millis(1);
        Ok(())
    }

    /// After the controller has found the codec, it wakes up by itself.
    pub(super) fn codec_is_found(&self) {
        self.registers.change(CODEC, WAKES_LINK, 0);
    }

    /// The codec measures time with the clock of the engine, so this comes after each change.
    pub(super) fn tell_time(&self) {
        const PARTS: u32 = 60;
        let registers = &self.registers;
        registers.write(TIME_WHOLE, self.core_clock() * PARTS / 24_000);
        registers.write(TIME_PARTS, super::ON | PARTS);
    }

    /// Opens the way from the codec into the picture, which has to be on its way.
    pub(super) fn start_sound(&self, mode: &Mode, monitor: &Edid) -> Option<Sink> {
        let registers = &self.registers;
        // DVI has no sound, and the firmware may have chosen it.
        let is_hdmi = registers.read(FUNCTION) >> 24 & 7 == 0;
        if !monitor.is_hdmi || !monitor.has_sound || !is_hdmi {
            return None;
        }
        if self.core_clock() < SLOWEST_CORE {
            crate::println!("intel-display: there is no sound before the size changes.");
            return None;
        }
        registers.change(STATE, 0, IS_ON);
        registers.next_picture();
        // The driver for the codec asks this one what the monitor can do.
        registers.change(STATE, HAS_FACTS, 0);
        let (clock, number) = intel::sound(mode.clock);
        let own = number.map_or(0, |number| {
            RATE_NUMBER_IS_OWN | number >> 12 << 20 | (number & 0xfff) << 4
        });
        let all = RATE_NUMBER_IS_OWN | RATE_IS_DISPLAY_PORT | RATE_NUMBER | RATE_CLOCK;
        registers.change(RATE, all, clock << 16 | own);
        // The engine counts the other number itself.
        registers.change(RATE_COUNT, 1 << 21 | 1 << 20, 0);
        Some(Sink {
            port: self.port,
            name: monitor.name.clone(),
            is_large: monitor.is_large(),
        })
    }

    /// Before the picture ends
    pub(super) fn stop_sound(&self) {
        let registers = &self.registers;
        if registers.read(STATE) & IS_ON == 0 {
            return;
        }
        let number = RATE_IS_DISPLAY_PORT | RATE_NUMBER;
        registers.change(RATE, number, RATE_NUMBER_IS_OWN);
        registers.change(STATE, HAS_FACTS, 0);
        // What is on its way still arrives.
        registers.next_picture();
        registers.next_picture();
        registers.change(STATE, IS_ON, 0);
    }
}
