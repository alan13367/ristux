//! Plays a chip with its firmware, and some access points, so that QEMU can check the driver. The
//! boot option `wifi=test` starts it. It uses the same rings in memory as a real chip.
//!
//! There are three networks: `Ristux test` lets everybody in, and has a computer that answers to
//! `ping` at 10.9.8.1. At 10.9.8.9, there is one that makes it send everybody away. `Refuses` lets
//! nobody in, and `Locked` never goes on with the login.

use alloc::vec::Vec;
use core::{
    ptr,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

use ristux_wireless::{
    Writer,
    frame::{self, Address, element, password_element},
    intel::{
        Firmware,
        context::{BUFFERS, COMMANDS},
        join::FRAMES,
    },
};

use super::chip::Chip;
use crate::{
    memory::{block::Block, paging::phys_to_virt},
    sched::{self, Event},
};

const OPEN: Address = [2, 0, 0, 0, 1, 1];
const REFUSES: Address = [2, 0, 0, 0, 1, 2];
const LOCKED: Address = [2, 0, 0, 0, 1, 3];
const NETWORKS: [(Address, &str, u8); 3] = [
    (OPEN, "Ristux test", 6),
    (REFUSES, "Refuses", 36),
    (LOCKED, "Locked", 11),
];

/// What the thread does: nothing, its work, or it was asked to stop.
const RESTS: u8 = 0;
const WORKS: u8 = 1;
const STOPS: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(RESTS);
static REGISTERS: AtomicUsize = AtomicUsize::new(0);

pub fn is_wanted() -> bool {
    crate::boot_config::value("wifi") == Some("test")
}

/// The file that this chip wants.
pub fn firmware() -> Vec<u8> {
    Firmware::sample()
}

/// The chip, with a thread that plays its part.
pub fn chip() -> Option<Chip> {
    const KIND: u32 = 0x370;
    const CLOCK_RUNS: u32 = 1 << 0;
    const RADIO_ALLOWED: u32 = 1 << 27;
    const HAS_STOPPED: u32 = 1 << 8;

    let block = Block::new(chip_size())?;
    block.write(0x020, &HAS_STOPPED.to_le_bytes());
    block.write(0x024, &(CLOCK_RUNS | RADIO_ALLOWED).to_le_bytes());
    block.write(0x028, &KIND.to_le_bytes());
    // The address 02:77:69:66:69:01, in two numbers with the highest byte first.
    block.write(0x380, &[0x66, 0x69, 0x77, 0x02, 0x01, 0x69, 0, 0]);
    let registers = phys_to_virt(block.physical() as usize);
    // A chip never goes away.
    core::mem::forget(block);
    REGISTERS.store(registers, Ordering::Release);
    sched::start_server(serve).then(|| Chip::at(registers))
}

fn chip_size() -> usize {
    super::chip::SIZE
}

/// Waits until the thread does not use the memory of the driver any more.
pub fn stop() {
    if STATE.compare_exchange(WORKS, STOPS, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        while STATE.load(Ordering::Acquire) != RESTS {
            sched::pause(1_000_000);
        }
    }
}

extern "C" fn serve(_: usize) {
    const OVERVIEW: usize = 0x118;
    let registers = REGISTERS.load(Ordering::Acquire);
    loop {
        if read_long(registers + OVERVIEW) == 0 {
            sched::pause(5_000_000);
            continue;
        }
        STATE.store(WORKS, Ordering::Release);
        let mut firmware = Running::new(registers, read_address(registers + OVERVIEW));
        firmware.say_alive();
        while STATE.load(Ordering::Acquire) == WORKS {
            if !firmware.step() {
                sched::pause(500_000);
            }
        }
        write(registers + OVERVIEW, &[0; 8]);
        STATE.store(RESTS, Ordering::Release);
    }
}

fn read(at: usize, len: usize) -> Vec<u8> {
    // SAFETY: the driver has given this memory to the chip, and it stays until `stop` returns.
    let byte = |index| unsafe { ptr::read_volatile((at + index) as *const u8) };
    (0..len).map(byte).collect()
}

fn write(at: usize, bytes: &[u8]) {
    for (index, byte) in bytes.iter().enumerate() {
        // SAFETY: as in `read`.
        unsafe { ptr::write_volatile((at + index) as *mut u8, *byte) };
    }
}

fn read_long(at: usize) -> u64 {
    let bytes = read(at, 8).try_into();
    u64::from_le_bytes(bytes.expect("eight bytes"))
}

/// An address for devices in memory, as one for the kernel.
fn read_address(at: usize) -> usize {
    phys_to_virt(read_long(at) as usize)
}

/// What the firmware knows while it runs.
struct Running {
    registers: usize,
    commands: usize,
    next_command: usize,
    free: usize,
    filled: usize,
    count: usize,
    next_buffer: usize,
    /// The ring for frames, if there is one, and the next one there.
    frames: Option<usize>,
    next_frame: usize,
    own: Address,
}

impl Running {
    fn new(registers: usize, overview: usize) -> Self {
        let details = read_address(overview + 88);
        Self {
            registers,
            commands: read_address(overview + 52),
            next_command: 0,
            free: read_address(details + 48),
            filled: read_address(overview + 60),
            count: read_address(overview + 16),
            next_buffer: 0,
            frames: None,
            next_frame: 0,
            own: [0; 6],
        }
    }

    /// Puts a message into the next buffer.
    fn tell(&mut self, (group, code): (u8, u8), index: u8, queue: u8, data: &[u8], event: u32) {
        const NOTHING: u32 = 0x5555_0000;
        const EVENTS: usize = 0x008;
        let entry = self.free + self.next_buffer * 16;
        let (number, buffer) = (read(entry, 2), read_address(entry + 8));
        let message = Writer::new().u32(data.len() as u32 + 4);
        let message = message.bytes(&[code, group, index, queue]).bytes(data);
        let len = message.len();
        let message = message.up_to(len.next_multiple_of(64)).u32(NOTHING);
        write(buffer, &message.finish());
        write(self.filled + self.next_buffer * 32 + 4, &number);
        self.next_buffer = (self.next_buffer + 1) % BUFFERS;
        write(self.count, &(self.next_buffer as u16).to_le_bytes());
        write(self.registers + EVENTS, &event.to_le_bytes());
        sched::notify(Event::Wireless);
    }

    fn announce(&mut self, what: (u8, u8), data: &[u8]) {
        const IS_MESSAGE: u8 = 0x80;
        const RECEIVED: u32 = 1 << 31;
        self.tell(what, 0, IS_MESSAGE, data, RECEIVED);
    }

    fn say_alive(&mut self) {
        const ALIVE: u32 = 1 << 0;
        let message = Writer::new().u16(0xcafe).up_to(200).finish();
        self.tell((0, 0x01), 0, 0x80, &message, ALIVE);
    }

    /// Does one thing, if there is any.
    fn step(&mut self) -> bool {
        const ENTRY: usize = 256;
        let entry = self.commands + self.next_command % COMMANDS * ENTRY;
        if read(entry, 1) != [0] {
            self.obey(entry);
            write(entry, &[0]);
            self.next_command += 1;
            return true;
        }
        let Some(frames) = self.frames else {
            return false;
        };
        let entry = frames + self.next_frame % FRAMES * ENTRY;
        if read(entry, 1) == [0] {
            return false;
        }
        self.send(entry);
        write(entry, &[0]);
        self.next_frame += 1;
        let done = Writer::new().u8(1).up_to(40).u32(1).u32(self.next_frame as u32 & 0xffff);
        self.tell((0, 0x1c), 0, 1, &done.finish(), 1 << 31);
        true
    }

    /// All parts of an entry in a ring.
    fn contents(entry: usize) -> Vec<u8> {
        let parts = usize::from(read(entry, 1)[0]);
        let part = |index: usize| {
            let at = entry + 2 + index * 10;
            let len = u16::from_le_bytes([read(at, 1)[0], read(at + 1, 1)[0]]);
            read(read_address(at + 2), len.into())
        };
        (0..parts).flat_map(part).collect()
    }

    fn obey(&mut self, entry: usize) {
        let command = Self::contents(entry);
        let (code, group, index) = (command[0], command[1], command[2]);
        let data = &command[8..];
        let answer = match (group, code) {
            // It has a radio for both bands.
            (12, 0x02) => Writer::new().zeros(8).u32(1 << 1).up_to(60).finish(),
            // All channels are allowed in this country, but not number 14.
            (1, 0xc8) => {
                let country = Writer::new().u32(0).bytes(b"TX").zeros(10).u32(51);
                (0..51).fold(country, |writer, index| writer.u32(u32::from(index != 13))).finish()
            }
            // An access point or a key was added.
            (1, 0x17 | 0x18) => Writer::new().u32(1).finish(),
            (5, 0x17) => {
                let is_new = data[0] == 0;
                self.frames = is_new.then(|| {
                    let address = data[28..36].try_into().expect("eight bytes");
                    phys_to_virt(u64::from_le_bytes(address) as usize)
                });
                self.next_frame = 0;
                Writer::new().u16(1).zeros(6).finish()
            }
            _ => Writer::new().u32(0).finish(),
        };
        if (group, code) == (1, 0x28) {
            self.own = data[16..22].try_into().expect("six bytes");
        }
        self.tell((group, code), index, 0, &answer, 1 << 31);
        match (group, code) {
            (12, 0x00) => self.announce((0, 0x04), &[0; 8]),
            (1, 0x0d) => {
                for (address, name, channel) in NETWORKS {
                    let beacon = beacon(address, name);
                    self.receive(channel, &beacon);
                }
                self.announce((0, 0x0f), &[0; 16]);
            }
            _ => {}
        }
    }

    /// A frame arrives.
    fn receive(&mut self, channel: u8, frame: &[u8]) {
        const IS_WHOLE: u32 = 3;
        let message = Writer::new().u16(frame.len() as u16).zeros(10).u32(IS_WHOLE);
        let message = message.zeros(24).bytes(&[48, 52, channel, 0]).up_to(64);
        self.announce((0, 0xc1), &message.bytes(frame).finish());
    }

    /// The driver sends a frame, and an access point answers.
    fn send(&mut self, entry: usize) {
        const COMMAND: usize = 4 + 28;
        const KNOW: u8 = 0xb0;
        const JOIN: u8 = 0x00;
        const DATA: u8 = 0x08;

        let contents = Self::contents(entry);
        let Some(frame) = contents.get(COMMAND..).filter(|frame| frame.len() >= 24) else {
            return;
        };
        let (own, frame) = (self.own, frame.to_vec());
        let access_point: Address = frame[4..10].try_into().expect("six bytes");
        let known = NETWORKS.iter().find(|(address, ..)| *address == access_point);
        let Some(&(_, _, channel)) = known else {
            return;
        };
        let answer = |kind| header(kind, own, access_point);
        let refusal = if access_point == REFUSES { 17 } else { 0 };
        let answer = match frame[0] {
            KNOW => answer(KNOW).u16(0).u16(2).u16(0).finish(),
            JOIN => answer(0x10).u16(1).u16(refusal).u16(5 | 0xc000).finish(),
            DATA if access_point == OPEN => match other_computer(&frame[24..], own) {
                Some(answer) => answer,
                None => return,
            },
            _ => return,
        };
        self.receive(channel, &answer);
    }
}

fn header(kind: u8, to: Address, access_point: Address) -> Writer {
    let writer = Writer::new().u8(kind).zeros(3);
    writer.bytes(&to).bytes(&access_point).bytes(&access_point).u16(0)
}

fn beacon(address: Address, name: &str) -> Vec<u8> {
    let is_open = address != LOCKED;
    let writer = header(frame::BEACON, frame::EVERYBODY, address).u64(0).u16(100);
    let writer = writer.u16(if is_open { 1 } else { 0x11 });
    let writer = writer.bytes(&element(0, name.as_bytes()));
    match is_open {
        true => writer,
        false => writer.bytes(&password_element()),
    }
    .finish()
}

/// What the computers behind the access point answer to a packet.
fn other_computer(packet: &[u8], own: Address) -> Option<Vec<u8>> {
    const ADDRESS: Address = [2, 0, 0, 0, 2, 1];
    const HERE: [u8; 4] = [10, 9, 8, 1];
    const ENDS: [u8; 4] = [10, 9, 8, 9];
    const FROM_ACCESS_POINT: u8 = 2;

    let (kind, contents) = packet.split_at_checked(8)?;
    let mut answer = contents.to_vec();
    match (kind[6], kind[7]) {
        // Who has this address?
        (0x08, 0x06) if contents.get(6..8)? == [0, 1] => {
            let wanted = contents.get(24..28)?;
            if wanted != HERE && wanted != ENDS {
                return None;
            }
            answer[7] = 2;
            answer[8..14].copy_from_slice(&ADDRESS);
            answer[14..18].copy_from_slice(wanted);
            answer[18..28].copy_from_slice(&contents[8..18]);
        }
        // An echo. The sums stay right when both addresses change places, and that of the echo
        // grows by what its kind loses.
        (0x08, 0x00) if contents.len() >= 28 && contents[9] == 1 && contents[20] == 8 => {
            if contents[16..20] == ENDS {
                return Some(header(0xc0, own, OPEN).u16(3).finish());
            }
            answer[12..16].copy_from_slice(&contents[16..20]);
            answer[16..20].copy_from_slice(&contents[12..16]);
            answer[20] = 0;
            let sum = u16::from_be_bytes([contents[22], contents[23]]);
            let (sum, carry) = sum.overflowing_add(0x0800);
            answer[22..24].copy_from_slice(&(sum + u16::from(carry)).to_be_bytes());
        }
        _ => return None,
    }
    let writer = Writer::new().bytes(&[0x08, FROM_ACCESS_POINT, 0, 0]);
    let writer = writer.bytes(&own).bytes(&OPEN).bytes(&ADDRESS).u16(0);
    Some(writer.bytes(kind).bytes(&answer).finish())
}
