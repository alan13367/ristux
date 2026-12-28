//! The simple adapter of virtual machines (QEMU, Bochs), whose size is only a few numbers.
//!
//! It is how everything about sizes of the screen gets tested without a real monitor.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::ptr;

use ristux_monitor::{Edid, Mode};

use super::Chip;
use crate::{
    drivers::{framebuffer::Surface, pci::PciDevice},
    memory::paging::{self, DeviceMemory},
};

pub const VENDOR: u16 = 0x1234;
pub const DEVICE: u16 = 0x1111;

/// Where the EDID and the numbers are in the second memory of the device.
const EDID: usize = 0;
const EDID_SIZE: usize = 256;
const NUMBERS: usize = 0x500;
const REGISTERS_SIZE: usize = 0x600;

const ID: usize = 0;
const WIDTH: usize = 1;
const HEIGHT: usize = 2;
const BITS: usize = 3;
const ENABLE: usize = 4;
const VIRTUAL_WIDTH: usize = 6;
const LEFT: usize = 8;
const TOP: usize = 9;
/// The memory in units of 64 KiB
const MEMORY: usize = 10;

const ON: u16 = 1;
const LINEAR: u16 = 1 << 6;

struct Bochs {
    registers: usize,
    memory: usize,
    size: usize,
}

pub fn start(device: &PciDevice) -> Result<String, &'static str> {
    let registers = device.memory_bar(2).ok_or("it has no registers")?;
    let registers = paging::map_device(registers, REGISTERS_SIZE, DeviceMemory::Uncached)
        .map_err(|_| "its registers cannot be mapped")?;
    let mut chip = Bochs {
        registers,
        memory: 0,
        size: 0,
    };
    if chip.read(ID) & 0xfff0 != 0xb0c0 {
        return Err("it is not known");
    }
    chip.size = usize::from(chip.read(MEMORY)) << 16;
    if !super::is_of(device, 0, chip.size) {
        return Err("the picture is not from it");
    }
    let memory = device.memory_bar(0).ok_or("it has no memory")?;
    chip.memory = paging::map_device(memory, chip.size, DeviceMemory::WriteCombining)
        .map_err(|_| "its memory cannot be mapped")?;
    let size = [WIDTH, HEIGHT].map(|index| chip.read(index).into());
    Ok(super::add(Box::new(chip), size.into()))
}

impl Bochs {
    fn read(&self, index: usize) -> u16 {
        // SAFETY: the registers are mapped, and all of them have 16 bits.
        unsafe { ptr::read_volatile((self.registers + NUMBERS + index * 2) as *const u16) }
    }

    fn write(&self, index: usize, value: u16) {
        // SAFETY: as above.
        unsafe { ptr::write_volatile((self.registers + NUMBERS + index * 2) as *mut u16, value) }
    }
}

impl Chip for Bochs {
    fn monitor(&mut self) -> Vec<u8> {
        let address = self.registers + EDID;
        // SAFETY: the EDID is at the start of the registers.
        let byte = |index| unsafe { ptr::read_volatile((address + index) as *const u8) };
        (0..EDID_SIZE).map(byte).collect()
    }

    fn can_show(&self, mode: &Mode) -> bool {
        mode.width() * mode.height() * 4 <= self.size && mode.width().is_multiple_of(8)
    }

    fn show(&mut self, mode: &Mode, _: &Edid) -> Result<Surface, &'static str> {
        let old = [WIDTH, HEIGHT, BITS].map(|index| self.read(index));
        let set = |[width, height, bits]: [u16; 3]| {
            self.write(ENABLE, 0);
            for (index, value) in [
                (WIDTH, width),
                (HEIGHT, height),
                (BITS, bits),
                (VIRTUAL_WIDTH, width),
                (LEFT, 0),
                (TOP, 0),
            ] {
                self.write(index, value);
            }
            self.write(ENABLE, ON | LINEAR);
        };
        let new = [mode.across.shown, mode.down.shown, 32];
        set(new);
        if [WIDTH, HEIGHT, BITS].map(|index| self.read(index)) != new {
            set(old);
            return Err("the adapter does not take it");
        }
        let pitch = mode.width() * 4;
        // SAFETY: all of the memory is mapped, and `can_show` has checked the size.
        Ok(unsafe { Surface::at(self.memory, pitch, mode.width(), mode.height()) })
    }

    fn renew(&mut self, _: &Edid) -> Result<(), &'static str> {
        Ok(())
    }

    fn has_changed(&mut self) -> bool {
        false
    }
}
