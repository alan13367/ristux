//! USB network adapters that follow the standards CDC ECM, with one frame in each transfer, or
//! CDC NCM, with several. Phones that share their connection are among them. Section numbers
//! refer to the NCM specification 1.0.

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use super::{
    Error, Result,
    device::{Attached, Configuration, Device, Setting, Transfer},
    hub,
    pipe::{Buffer, Pipe},
};
use crate::net::{self, Card, EthernetFrame, MacAddr};

const CLASS_COMMUNICATION: u8 = 2;
const SUBCLASS_ECM: u8 = 6;
const SUBCLASS_NCM: u8 = 13;

const KIND_FUNCTION: u8 = 0x24;
const FUNCTION_UNION: u8 = 6;
const FUNCTION_ETHERNET: u8 = 15;

const GET_CLASS: u8 = 0xa1;
const SET_CLASS: u8 = 0x21;
const SET_FILTER: u8 = 0x43;
const GET_BLOCK_FACTS: u8 = 0x80;
const SET_BLOCK_FORMAT: u8 = 0x84;
const SET_BLOCK_SIZE: u8 = 0x86;
/// Frames for this computer, for all, and for groups.
const FILTER: u16 = 1 << 1 | 1 << 2 | 1 << 3;

/// What the device reports by itself.
const CONNECTION: u8 = 0;

/// Room for one frame, as whole packets of any speed.
const FRAME_ROOM: usize = 2048;
const BLOCK_ROOM: usize = 16 * 1024;
const MOST_FRAME: usize = 1514;
const HEADER: usize = 14;
/// Transfers that wait for something to arrive, and frames on their way out.
const INPUTS: usize = 32;
const OUTPUTS: usize = 64;

/// How an NCM device wants its blocks (6.2.1).
#[derive(Clone, Copy)]
struct Blocks {
    /// Frames start at a multiple of this, plus `rest`.
    divisor: usize,
    rest: usize,
    /// The table is at a multiple of this.
    alignment: usize,
}

const BLOCK_HEAD: usize = 12;
/// A table for one frame, and its end.
const TABLE: usize = 16;

impl Blocks {
    fn parse(facts: &[u8; 28]) -> Self {
        let short = |at: usize| usize::from(u16::from_le_bytes([facts[at], facts[at + 1]]));
        let or = |value: usize, usual: usize| match value.is_power_of_two() && value <= 1024 {
            true => value,
            false => usual,
        };
        let divisor = or(short(20), 4);
        // The device means where the contents of a frame start, after its header.
        let rest = (short(22) % divisor + divisor * HEADER - HEADER) % divisor;
        Self {
            divisor,
            rest,
            alignment: or(short(24), 4).max(4),
        }
    }

    /// Packs one frame into a block (3.2 and 3.3). Returns its length.
    fn pack(&self, frame: &[u8], sequence: u16, output: &mut [u8]) -> usize {
        let table = BLOCK_HEAD.next_multiple_of(self.alignment);
        let mut start = table + TABLE;
        while start % self.divisor != self.rest {
            start += 1;
        }
        let end = start + frame.len();
        output[..start].fill(0);
        let mut put = |at: usize, value: usize| {
            output[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
        };
        put(4, BLOCK_HEAD);
        put(6, sequence.into());
        put(8, end);
        put(10, table);
        put(table + 4, TABLE);
        put(table + 8, start);
        put(table + 10, frame.len());
        output[..4].copy_from_slice(b"NCMH");
        output[table..table + 4].copy_from_slice(b"NCM0");
        output[start..end].copy_from_slice(frame);
        end
    }

    /// Finds the frames in a block. Whatever makes no sense is left out.
    fn unpack(block: &[u8]) -> Vec<&[u8]> {
        const MOST_TABLES: usize = 32;
        let short = |at: usize| -> Option<usize> {
            let bytes = block.get(at..at + 2)?;
            Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
        };
        let mut frames = Vec::new();
        if !block.starts_with(b"NCMH") {
            return frames;
        }
        let mut table = short(10).unwrap_or(0);
        for _ in 0..MOST_TABLES {
            // With a checksum after each frame, or without.
            let has_checksum = match block.get(table..table + 4) {
                Some(b"NCM0") => false,
                Some(b"NCM1") => true,
                _ => break,
            };
            let len = short(table + 4).unwrap_or(0);
            for entry in (table + 8..(table + len).min(block.len())).step_by(4) {
                let (Some(start), Some(len)) = (short(entry), short(entry + 2)) else {
                    break;
                };
                if start == 0 || len == 0 {
                    break;
                }
                let len = if has_checksum {
                    len.saturating_sub(4)
                } else {
                    len
                };
                frames.extend(block.get(start..start + len));
            }
            match short(table + 6) {
                Some(next) if next != 0 => table = next,
                _ => break,
            }
        }
        frames
    }
}

struct Shared {
    device: Arc<Device>,
    input: Arc<Pipe>,
    output: Arc<Pipe>,
    has_link: Arc<AtomicBool>,
    is_input_stuck: AtomicBool,
    is_output_stuck: AtomicBool,
}

/// What the network uses. It must not sleep.
struct Adapter {
    shared: Arc<Shared>,
    mac: MacAddr,
    /// None for ECM.
    blocks: Option<Blocks>,
    sequence: u16,
    /// Frames of a block that arrived together.
    arrived: VecDeque<EthernetFrame>,
    /// Transfers on their way out.
    sending: usize,
}

impl Shared {
    fn room(&self, has_blocks: bool) -> usize {
        if has_blocks { BLOCK_ROOM } else { FRAME_ROOM }
    }

    fn queue_inputs(&self, has_blocks: bool) -> Result<()> {
        let room = self.room(has_blocks);
        for _ in 0..INPUTS {
            self.input.submit(Buffer::new(room)?, room)?;
        }
        Ok(())
    }

    /// Asks the thread for ports to start a pipe again.
    fn is_stuck(&self, flag: &AtomicBool) {
        flag.store(true, Ordering::Release);
        hub::wake();
    }
}

impl Card for Adapter {
    fn mac(&self) -> MacAddr {
        self.mac
    }

    fn has_link(&self) -> bool {
        self.shared.has_link.load(Ordering::Relaxed) && !self.shared.device.is_gone()
    }

    fn transmit(&mut self, frame: &EthernetFrame) -> bool {
        let shared = &self.shared;
        while let Some(result) = shared.output.take() {
            self.sending = self.sending.saturating_sub(1);
            if matches!(result, Err(error) if error != Error::Gone) {
                self.sending = 0;
                shared.is_stuck(&shared.is_output_stuck);
            }
        }
        let len = HEADER + frame.payload.len();
        if len > MOST_FRAME {
            return true;
        }
        if self.sending >= OUTPUTS {
            return false;
        }
        let Ok(mut buffer) = Buffer::new(FRAME_ROOM) else {
            return true;
        };
        let mut bytes = [0; MOST_FRAME];
        bytes[..6].copy_from_slice(&frame.dst.0);
        bytes[6..12].copy_from_slice(&frame.src.0);
        bytes[12..HEADER].copy_from_slice(&frame.ethertype.to_be_bytes());
        bytes[HEADER..len].copy_from_slice(&frame.payload);
        let len = match &self.blocks {
            Some(blocks) => {
                self.sequence = self.sequence.wrapping_add(1);
                blocks.pack(&bytes[..len], self.sequence, &mut buffer)
            }
            None => {
                buffer[..len].copy_from_slice(&bytes[..len]);
                len
            }
        };
        if shared.output.submit(buffer, len).is_err() {
            // It is stuck or gone, and the frame is lost.
            return true;
        }
        self.sending += 1;
        // Only a short packet ends a transfer.
        if len.is_multiple_of(shared.output.max_packet)
            && let Ok(empty) = Buffer::new(1)
            && shared.output.submit(empty, 0).is_ok()
        {
            self.sending += 1;
        }
        true
    }

    fn receive(&mut self) -> Option<EthernetFrame> {
        let room = self.shared.room(self.blocks.is_some());
        // At most one round, so that a flood of bad frames cannot keep us here.
        for _ in 0..INPUTS {
            if let Some(frame) = self.arrived.pop_front() {
                return Some(frame);
            }
            match self.shared.input.take()? {
                Ok((buffer, len)) => {
                    let bytes = &buffer[..len];
                    if self.blocks.is_some() {
                        let frames = Blocks::unpack(bytes);
                        self.arrived
                            .extend(frames.into_iter().filter_map(EthernetFrame::parse));
                    } else {
                        self.arrived.extend(EthernetFrame::parse(bytes));
                    }
                    let _ = self.shared.input.submit(buffer, room);
                }
                Err(Error::Gone) => return None,
                Err(_) => self.shared.is_stuck(&self.shared.is_input_stuck),
            }
        }
        self.arrived.pop_front()
    }

    fn has_interrupts(&self) -> bool {
        // The thread for events wakes the network either way.
        true
    }

    fn listen(&mut self, _: bool) -> bool {
        !self.arrived.is_empty() || self.shared.input.has_ended()
    }
}

struct Ethernet {
    shared: Arc<Shared>,
    has_blocks: bool,
    name: String,
    /// Reports whether there is a cable.
    _status: Option<Arc<Pipe>>,
}

impl Attached for Ethernet {
    fn detach(&self) {
        net::remove_card(&self.name);
        crate::println!("Network card {} removed.", self.name);
    }

    fn tend(&self) {
        let shared = &self.shared;
        if shared.is_input_stuck.swap(false, Ordering::Acquire)
            && shared.device.revive(&shared.input).is_ok()
        {
            let _ = shared.queue_inputs(self.has_blocks);
        }
        if shared.is_output_stuck.swap(false, Ordering::Acquire) {
            let _ = shared.device.revive(&shared.output);
        }
    }
}

pub fn fits(setting: &Setting) -> bool {
    setting.class[0] == CLASS_COMMUNICATION
        && matches!(setting.class[1], SUBCLASS_ECM | SUBCLASS_NCM)
        && function(setting, FUNCTION_ETHERNET, 13).is_some()
}

/// One of the descriptors that say what an interface can do.
fn function(setting: &Setting, kind: u8, len: usize) -> Option<&[u8]> {
    let mut others = setting.others.iter();
    others
        .find(|other| other.len() >= len && other[1] == KIND_FUNCTION && other[2] == kind)
        .map(Vec::as_slice)
}

pub fn start(
    device: &Arc<Device>,
    configuration: &Configuration,
    setting: &Setting,
) -> Result<Arc<dyn Attached>> {
    let interface = setting.interface.into();
    let ethernet = function(setting, FUNCTION_ETHERNET, 13).ok_or(Error::Nonsense)?;
    let mac = parse_mac(&device.text(ethernet[3])).ok_or(Error::Nonsense)?;
    // The frames go through another interface, and only in the setting that has pipes.
    let data_interface = function(setting, FUNCTION_UNION, 5)
        .map_or(setting.interface.wrapping_add(1), |union| union[4]);
    let data = configuration
        .settings
        .iter()
        .filter(|other| other.interface == data_interface)
        .find(|other| {
            other.endpoint(Transfer::Bulk, true).is_some()
                && other.endpoint(Transfer::Bulk, false).is_some()
        })
        .ok_or(Error::Nonsense)?;

    let blocks = if setting.class[1] == SUBCLASS_NCM {
        // This has to be decided while the other interface still rests.
        let mut facts = [0; 28];
        let len = device.get((GET_CLASS, GET_BLOCK_FACTS, 0, interface), &mut facts)?;
        if len != facts.len() {
            return Err(Error::Nonsense);
        }
        // The usual format is the one with 16 bits, also for those that refuse this.
        let _ = device.set((SET_CLASS, SET_BLOCK_FORMAT, 0, interface), &[]);
        let size = (BLOCK_ROOM as u32).to_le_bytes();
        device.set((SET_CLASS, SET_BLOCK_SIZE, 0, interface), &size)?;
        Some(Blocks::parse(&facts))
    } else {
        None
    };
    if data.number != 0 || configuration.has_choice(data_interface) {
        device.choose(data)?;
    }
    let open = |is_input| {
        let endpoint = data.endpoint(Transfer::Bulk, is_input);
        let listener = Box::new(|_: &Pipe| net::card_interrupt());
        device.open(endpoint.ok_or(Error::Nonsense)?, Some(listener))
    };
    // Most say something only if there is no cable.
    let has_link = Arc::new(AtomicBool::new(true));
    let shared = Arc::new(Shared {
        device: device.clone(),
        input: open(true)?,
        output: open(false)?,
        has_link: has_link.clone(),
        is_input_stuck: AtomicBool::new(false),
        is_output_stuck: AtomicBool::new(false),
    });
    shared.queue_inputs(blocks.is_some())?;
    let status = watch_cable(device, setting, has_link);
    let _ = device.set((SET_CLASS, SET_FILTER, FILTER, interface), &[]);

    let name = net::add_card(Box::new(Adapter {
        shared: shared.clone(),
        mac,
        blocks,
        sequence: 0,
        arrived: VecDeque::new(),
        sending: 0,
    }));
    crate::println!(
        "Network card {}: USB {}, {}.",
        name,
        if blocks.is_some() { "NCM" } else { "ECM" },
        mac
    );
    Ok(Arc::new(Ethernet {
        shared,
        has_blocks: blocks.is_some(),
        name,
        _status: status,
    }))
}

/// Listens to what an adapter says about its cable. It works without, too.
fn watch_cable(device: &Device, setting: &Setting, has_link: Arc<AtomicBool>) -> Option<Arc<Pipe>> {
    let endpoint = setting.endpoint(Transfer::Interrupt, true)?;
    let listener = move |pipe: &Pipe| {
        while let Some(Ok((buffer, len))) = pipe.take() {
            if len >= 8 && buffer[0] == GET_CLASS && buffer[1] == CONNECTION {
                has_link.store(buffer[2] != 0, Ordering::Relaxed);
                net::card_interrupt();
            }
            let _ = pipe.submit(buffer, pipe.max_packet);
        }
    };
    let pipe = device.open(endpoint, Some(Box::new(listener))).ok()?;
    for _ in 0..2 {
        let buffer = Buffer::new(pipe.max_packet).ok()?;
        pipe.submit(buffer, pipe.max_packet).ok()?;
    }
    Some(pipe)
}

/// The address is a text of twelve digits.
fn parse_mac(text: &str) -> Option<MacAddr> {
    if text.len() != 12 {
        return None;
    }
    let mut mac = [0; 6];
    for (index, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    // Nobody can have one for groups.
    (mac[0] & 1 == 0).then_some(MacAddr(mac))
}

pub fn self_test() -> bool {
    let mut facts = [0; 28];
    // Contents at multiples of 32, tables at those of 8.
    facts[20] = 32;
    facts[24] = 8;
    let blocks = Blocks::parse(&facts);
    let frame: Vec<u8> = (0..100).collect();
    let mut block = [0xff; 512];
    let len = blocks.pack(&frame, 7, &mut block);
    let start = len - frame.len();
    let packs =
        (start + HEADER).is_multiple_of(32) && Blocks::unpack(&block[..len]) == [&frame[..]];

    // Two frames in two tables, of which the second one has checksums.
    let mut two = Vec::from(*b"NCMH\x0c\0\x01\0\x40\0\x0c\0");
    two.extend(b"NCM0\x10\0\x1c\0\x2c\0\x03\0\0\0\0\0");
    two.extend(b"NCM1\x10\0\0\0\x2f\0\x06\0\0\0\0\0");
    two.extend(b"abcde____");
    let unpacks = Blocks::unpack(&two) == [&b"abc"[..], &b"de"[..]];
    // Tables that point to themselves or out of the block.
    let mut broken = two.clone();
    broken[18] = 12;
    let is_careful = Blocks::unpack(&broken).len() <= 64
        && (0..two.len()).all(|len| Blocks::unpack(&two[..len]).len() <= 2)
        && Blocks::unpack(b"NCMH\x0c\0\0\0\0\0\xff\xff").is_empty();
    packs
        && unpacks
        && is_careful
        && parse_mac("525400123456") == Some(MacAddr([0x52, 0x54, 0, 0x12, 0x34, 0x56]))
        && parse_mac("ffffffffffff").is_none()
        && parse_mac("52540012345").is_none()
}
