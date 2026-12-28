//! Frames that wait until the chip has sent them.

use alloc::vec::Vec;

use ristux_wireless::{
    Channel, Writer,
    frame::{self, Address},
    data::Packet,
    intel::join::{self, FRAMES},
};

use super::chip::Chip;
use crate::memory::{block::Block, frame_allocator::FRAME_SIZE, page::Page};

/// The size of an entry in the ring, and of what the chip reads first of a frame.
const ENTRY: usize = 256;
const FIRST_PART: usize = 20;
/// Each frame has this much room, with the command before it.
const SLOT: usize = 2048;
const SLOTS: usize = FRAME_SIZE / SLOT;
/// So many frames can wait. The chip must be able to tell a full ring from an empty one.
const MOST_WAITING: u16 = FRAMES as u16 - 8;

const SEND: u8 = 0x1c;

/// The ring for all frames to the access point. The thread of the radio uses it, and that of the
/// network.
pub struct Queue {
    chip: Chip,
    number: u16,
    entries: Block,
    lengths: Block,
    frames: Vec<Page>,
    /// The next entry, and the first that the chip has not sent. They count up to 65535, and the
    /// ring is shorter.
    next: u16,
    done: u16,
    /// The number of the next frame, which has 12 bits.
    order: u16,
    channel: Channel,
    access_point: Address,
    is_encrypted: bool,
}

impl Queue {
    /// None if there is not enough memory. It needs a number from the firmware before it works.
    pub fn new(chip: Chip, channel: Channel, access_point: Address) -> Option<Self> {
        let frames = (0..FRAMES / SLOTS).map(|_| Page::new().ok());
        Some(Self {
            chip,
            number: 0,
            entries: Block::new(FRAMES * ENTRY)?,
            lengths: Block::new(FRAME_SIZE)?,
            frames: frames.collect::<Option<_>>()?,
            next: 0,
            done: 0,
            order: 0,
            channel,
            access_point,
            is_encrypted: false,
        })
    }

    /// Where the ring is, and the table with the lengths of its frames.
    pub fn places(&self) -> (u64, u64) {
        (self.entries.physical(), self.lengths.physical())
    }

    pub fn number(&self) -> u16 {
        self.number
    }

    pub fn open(&mut self, number: u16) {
        self.number = number;
    }

    /// There is a key, so everything is encrypted from now on.
    pub fn encrypt(&mut self) {
        self.is_encrypted = true;
    }

    /// Sends a packet. False if there is no room at the moment. One that is too long is lost.
    pub fn send_packet(&mut self, packet: &Packet) -> bool {
        let frame = packet.to_air(self.access_point, self.order, self.is_encrypted);
        // The login has to arrive, also when it is far away.
        let is_urgent = packet.kind == ristux_wireless::data::LOGIN;
        let is_sent = self.send(&frame, self.is_encrypted, is_urgent);
        if is_sent {
            self.order = (self.order + 1) & 0xfff;
        }
        is_sent
    }

    /// Sends a frame that manages the connection, with the next number.
    pub fn send_frame(&mut self, mut frame: Vec<u8>) -> bool {
        const NUMBER: core::ops::Range<usize> = 22..24;
        let Some(number) = frame.get_mut(NUMBER) else {
            return false;
        };
        number.copy_from_slice(&(self.order << 4).to_le_bytes());
        self.order = (self.order + 1) & 0xfff;
        self.send(&frame, false, true)
    }

    fn send(&mut self, frame: &[u8], is_encrypted: bool, is_slow: bool) -> bool {
        /// Shorter than that of other commands.
        const HEADER: usize = 4;
        if self.number == 0 || self.next.wrapping_sub(self.done) >= MOST_WAITING {
            return false;
        }
        let Some(header) = frame::header_len(frame).filter(|len| *len <= frame.len()) else {
            return true;
        };
        let rate = is_slow.then(|| join::slowest_rate(self.channel));
        let command = join::sending(frame, header, is_encrypted, rate).finish();
        let contents = &frame[header..];
        let start = HEADER + command.len();
        if start + contents.len() > SLOT {
            return true;
        }

        let index = usize::from(self.next) % FRAMES;
        let (page, slot) = (&self.frames[index / SLOTS], index % SLOTS * SLOT);
        page.write(slot, &[SEND, 0, index as u8, self.number as u8]);
        page.write(slot + HEADER, &command);
        page.write(slot + start, contents);

        let address = (page.frame().start + slot) as u64;
        let parts = [
            (0, FIRST_PART),
            (FIRST_PART, start - FIRST_PART),
            (start, contents.len()),
        ];
        let count = if contents.is_empty() { 2 } else { 3 };
        let entry = parts[..count].iter().fold(Writer::new().u16(count as u16), |entry, part| {
            let (offset, len) = *part;
            entry.u16(len as u16).u64(address + offset as u64)
        });
        self.entries.write(index * ENTRY, &entry.up_to(ENTRY).finish());
        // Without the command. The entry fits into the first 64 bytes that the chip reads.
        self.lengths.write(index * 2, &(frame.len() as u16).to_le_bytes());
        self.next = self.next.wrapping_add(1);
        self.chip.ring(self.number, self.next);
        true
    }

    /// The chip has sent everything before this entry. Returns whether there is new room.
    pub fn finish(&mut self, up_to: usize) -> bool {
        let Ok(up_to) = u16::try_from(up_to) else {
            return false;
        };
        // It never goes back, and never beyond the end.
        let count = up_to.wrapping_sub(self.done);
        let is_valid = count > 0 && count <= self.next.wrapping_sub(self.done);
        if is_valid {
            self.done = up_to;
        }
        is_valid
    }

    /// Nothing more may be added. Returns the entry after the last one, if some are not sent yet.
    pub fn close(&mut self) -> Option<u16> {
        self.number = 0;
        (self.next != self.done).then_some(self.next)
    }
}
