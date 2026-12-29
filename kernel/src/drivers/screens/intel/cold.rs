//! Starts the display engine from nothing, as it is after another system has turned it off, or in a
//! virtual machine that gets the real chip. The boot option `intel-display=cold` asks for it.
//!
//! Firmware does this on every start of a real computer, and knows its board. This knows only the
//! N150 of the target with a monitor at its second port, so it is for tests. The order is that of
//! Linux (`icl_display_core_init`), and so are the values, which were read there.

use super::{CORE_PLL, IS_ON, Intel, ON, PLANE_BUFFER, PLUGS, Registers};
use crate::boot_config;

/// The port with the monitor, counted from 0.
pub const PORT: usize = 1;

const SLEEP: usize = 0x45504;
const RESET: usize = 0x46408;
const POWER_RULES: usize = 0x46430;
pub const FUSES: usize = 0x42000;
/// Two bits for each part: whether it is wanted, and whether it is there.
pub const POWER: usize = 0x45404;
const PORT_POWER: usize = 0x45454;
const PART_1: u32 = 0;
const PART_A: u32 = 5;
/// The memory of the engine between RAM and the pipes, in four pieces
const PIECES: [usize; 4] = [0x45008, 0x44fe8, 0x44300, 0x44304];
const MEMORY_BUS: usize = 0x4438c;
const PIPE_BUS: usize = 0x7003c;
const CURSOR_BUFFER: usize = 0x7017c;
/// The electrical parts of the first two ports
const WIRES: [usize; 2] = [0x16_2000, 0x6_c000];
const WIRES_POWER: usize = 0x64c00;

pub fn is_wanted() -> bool {
    boot_config::value("intel-display") == Some("cold")
}

/// Everything up to the clocks of the port, which `Intel::send_times` starts.
pub fn start(chip: &Intel, pixels: u32) -> Result<(), &'static str> {
    let registers = &chip.registers;
    registers.write(SLEEP, 0);
    registers.change(RESET, 0, 1 << 4);
    (0..WIRES.len()).for_each(|port| start_wires(registers, port));

    // The first part must not end when the chip is reset.
    registers.change(POWER_RULES, 0, 1 << 15);
    if !registers.wait(FUSES, 1 << 27, 1 << 27, 1) {
        return Err("the display has no power");
    }
    turn_on(registers, POWER, PART_1)?;
    if !registers.wait(FUSES, 1 << 26, 1 << 26, 1) {
        return Err("the first part of the display does not start");
    }
    if registers.read(CORE_PLL) & IS_ON == 0 {
        // Linux leaves the divider as it was, and `speed_up` believes it.
        registers.write(CORE_PLL, 0);
    }
    chip.speed_up(pixels)?;

    // One pipe gets all of the memory, over the whole bus.
    const JOINED: u32 = 1 << 31 | 1 << 30;
    const WHOSE: u32 = 7 << 26;
    registers.change(MEMORY_BUS, WHOSE, JOINED);
    for piece in PIECES {
        const REQUESTS: u32 = 0x1f << 19 | 7 << 16;
        registers.change(piece, REQUESTS, 8 << 19 | 3 << 16 | ON);
        if !registers.wait(piece, IS_ON, IS_ON, 1) {
            return Err("the memory of the display has no power");
        }
    }
    turn_on(registers, POWER, PART_A)?;
    if !registers.wait(FUSES, 1 << 21, 1 << 21, 1) {
        return Err("the first pipe does not start");
    }
    registers.write(PIPE_BUS, 0xa903_8806);
    registers.write(CURSOR_BUFFER, 0x0fff_0fbb);
    registers.write(PLANE_BUFFER, 0x0fba_0000);
    turn_on(registers, PORT_POWER, PORT as u32)?;
    set_strength(registers, PORT);
    // Tells when a cable is plugged into one of the two ports.
    registers.write(PLUGS, 0x88);
    Ok(())
}

pub fn turn_on(registers: &Registers, register: usize, part: u32) -> Result<(), &'static str> {
    let is_there = 1 << (part * 2);
    registers.change(register, 0, is_there << 1);
    match registers.wait(register, is_there, is_there, 1) {
        true => Ok(()),
        false => Err("a part of the display gets no power"),
    }
}

fn start_wires(registers: &Registers, port: usize) {
    const LANE: usize = 0x800;
    const ALL_LANES: usize = 0x600;
    let wires = WIRES[port];
    registers.change(WIRES_POWER + port * 4, 1 << 23, 0);
    // The duty of the clock is measured once, with half of the clock.
    let clock = registers.read(wires + LANE + 0xa0) & !(3 << 29) | ON | 1 << 29;
    registers.write(wires + ALL_LANES + 0xa0, clock);
    let common = registers.read(wires + LANE + 4) & !(3 << 20);
    registers.write(wires + ALL_LANES + 4, common);
    // How the wafer turned out: Linux has five sets, and the N150 of the target has this one.
    registers.change(wires + 0x104, 0xff << 16 | 0xff, 0);
    registers.write(wires + 0x124, 0x62ab_67bb);
    registers.write(wires + 0x128, 0x5191_4f96);
    if port == 0 {
        // The other one compares itself with this one.
        registers.change(wires + 0x120, 0, 1 << 24);
    }
    registers.change(wires + 0x100, 0, ON);
    registers.change(wires + 0x14, 0, 1 << 4);
}

/// How strong the signal is, for HDMI at the port of the target.
fn set_strength(registers: &Registers, port: usize) {
    let wires = WIRES[port];
    let lanes = [0x800, 0x900, 0xa00, 0xb00].map(|lane| wires + lane);
    let all = wires + 0x600;
    let common = registers.read(lanes[0] + 4) & !(1 << 26);
    registers.write(all + 4, common);
    registers.change(wires + 0x14, 0, 0b11);
    let training = registers.read(lanes[0] + 0x94);
    registers.write(all + 0x94, training & !ON);
    const CHOICES: u32 = 7 << 18 | 7 << 3 | 1 << 25 | 1 << 26 | 1 << 30 | 1 << 29;
    let choices = training & !(CHOICES | ON) | 2 << 18 | 6 << 3 | 1 << 29;
    registers.write(all + 0x94, choices);
    for (index, lane) in lanes.into_iter().enumerate() {
        let is_loaded = if index == 0 { 0 } else { ON };
        registers.change(lane + 0x88, 1 << 15 | 7 << 11 | 0xff, 0x9098);
        registers.change(lane + 0x90, ON | 0x3_ffff, is_loaded | 0x3f);
        registers.change(lane + 0x9c, 0x7f << 24, 0x60 << 24);
    }
    registers.write(all + 0x94, choices | ON);
}
