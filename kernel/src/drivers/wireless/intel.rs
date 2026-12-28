//! The chips of Intel for networks without a cable, of the family AX210. The maker calls the one
//! that was tried AC 9560, after its radio.
//!
//! The firmware does the work that has to be fast. The driver sends it commands in a ring, and
//! gives it buffers for answers, messages, and frames.

use alloc::{boxed::Box, collections::VecDeque, vec::Vec};

use ristux_wireless::{
    Channel,
    frame::Address,
    intel::{
        Command, Firmware, FirmwareError,
        context::{BUFFERS, COMMANDS, Places},
        message::{self, About, Alive, Received},
    },
};

use super::{
    chip::{self, Chip},
    standin,
};
use crate::{
    drivers::pci::PciDevice,
    memory::{block::Block, frame_allocator::FRAME_SIZE, page::Page},
    println,
    sched::{self, Event},
    time::uptime_nanos,
};

pub const VENDOR: u16 = 0x8086;
/// In processors for small computers since 2021, such as the N150.
pub const DEVICES: &[u16] = &[0x54f0];
const KIND: u32 = 0x370;
/// The file that fits to this chip and radio.
pub const FIRMWARE: &str = "/usr/lib/firmware/intel/iwlwifi/iwlwifi-so-a0-jf-b0-77.ucode";

/// How long an answer may take, and the start.
const ANSWER_MS: u64 = 2_000;
const START_MS: u64 = 5_000;

/// The size of an entry in the ring for commands, and in those for free and filled buffers.
const ENTRY: usize = 256;
const FREE: usize = 16;
const FILLED: usize = 32;
/// The first part of a command, which the chip reads together with the entry.
const FIRST_PART: usize = 20;
const HEADER: usize = 8;

/// A message from the firmware.
pub struct Message {
    pub group: u8,
    pub code: u8,
    /// For which queue it is, if it is about one.
    pub queue: u8,
    pub data: Vec<u8>,
}

/// The firmware with everything that it uses. It has to be stopped before the memory is freed.
pub struct Radio {
    pub address: Address,
    pub channels: Vec<Channel>,
    pub country: [u8; 2],
    device: PciDevice,
    chip: Chip,
    antennas: (u32, u32),
    commands: Block,
    command: Block,
    /// It counts up to 65535, although the ring is shorter.
    next_command: u16,
    free: Block,
    filled: Block,
    filled_count: Block,
    buffers: Vec<Page>,
    next_buffer: usize,
    messages: VecDeque<Message>,
    /// The answer to a command, with its number.
    answer: Option<(u8, Result<Vec<u8>, ()>)>,
    alive: Option<Alive>,
    failure: Option<&'static str>,
    /// What the chip reads and writes while it runs.
    _kept: Vec<Block>,
}

type Outcome<T> = Result<T, &'static str>;

const NO_MEMORY: &str = "there is not enough memory";

/// Looks whether this is a chip that the driver knows.
pub fn look(device: &PciDevice) -> Outcome<Chip> {
    let chip = Chip::new(device)?;
    if chip.kind() != KIND {
        println!("wifi: unknown chip {:#x}", chip.version());
        return Err("this version of the chip is not supported");
    }
    chip.use_interrupts(device);
    Ok(chip)
}

impl Radio {
    /// Starts the firmware, and asks it where it is.
    pub fn start(device: PciDevice, chip: Chip, file: &[u8]) -> Outcome<Box<Self>> {
        let firmware = Firmware::parse(file).map_err(|error| match error {
            FirmwareError::Broken => "the file with the firmware is damaged",
            FirmwareError::Incomplete => "the firmware is for other chips",
        })?;
        if let Some((group, code)) = Command::differs(&firmware) {
            println!("wifi: another version of command {:x}.{:02x}", group, code);
            return Err("the firmware has another version");
        }
        chip.prepare()?;

        let block = |len| Block::new(len).ok_or(NO_MEMORY);
        let load = |sections: &[&[u8]]| -> Outcome<Vec<Block>> {
            let blocks = sections.iter().map(|section| Block::with(section));
            blocks.collect::<Option<_>>().ok_or(NO_MEMORY)
        };
        let [lower, upper] = [load(&firmware.lower)?, load(&firmware.upper)?];
        let mut kept = load(&firmware.in_memory)?;
        let loader = Block::with(firmware.loader).ok_or(NO_MEMORY)?;
        let about = block(FRAME_SIZE)?;

        let buffers = (0..BUFFERS).map(|_| Page::new().map_err(|_| NO_MEMORY));
        let mut radio = Box::new(Self {
            address: chip.address()?,
            channels: Vec::new(),
            country: *b"??",
            device,
            chip,
            antennas: firmware.antennas(),
            commands: block(COMMANDS * ENTRY)?,
            command: block(FRAME_SIZE)?,
            next_command: 0,
            free: block(BUFFERS * FREE)?,
            filled: block(BUFFERS * FILLED)?,
            filled_count: block(FRAME_SIZE)?,
            buffers: buffers.collect::<Outcome<_>>()?,
            next_buffer: 0,
            messages: VecDeque::new(),
            answer: None,
            alive: None,
            failure: None,
            _kept: Vec::new(),
        });
        for index in 0..BUFFERS {
            radio.offer(index, index as u16);
        }

        let addresses = |blocks: &[Block]| blocks.iter().map(Block::physical).collect::<Vec<_>>();
        let places = Places {
            chip: chip.version(),
            lower: &addresses(&lower),
            upper: &addresses(&upper),
            in_memory: &addresses(&kept),
            free: radio.free.physical(),
            filled: radio.filled.physical(),
            count: radio.filled_count.physical(),
            commands: radio.commands.physical(),
            about: about.physical(),
        };
        let details = Block::with(&places.details()).ok_or(NO_MEMORY)?;
        let overview = Block::with(&places.overview(details.physical())).ok_or(NO_MEMORY)?;
        kept.extend([about, details]);
        radio._kept = kept;

        // From here on, dropping `radio` stops the chip. What only the start needs lives longer.
        let result = chip
            .start(overview.physical(), loader.physical(), firmware.loader.len())
            .and_then(|()| radio.set_up(&firmware));
        if let Err(error) = result {
            radio.explain();
            drop(radio);
            return Err(error);
        }
        Ok(radio)
    }

    fn set_up(&mut self, firmware: &Firmware) -> Outcome<()> {
        /// It stops when it gets the command without having this.
        const ASKS_FOR_QUEUES: usize = 12;
        const SYSTEM_MESSAGE: (u8, u8) = (0, 0x04);
        const DATA_DONE: (u8, u8) = (12, 0xfe);

        let is_alive = self.wait(START_MS, |radio| radio.alive);
        let alive = is_alive.ok_or("the firmware does not start")?;
        if !alive.is_ok {
            return Err("the firmware could not start");
        }
        if alive.waits_for_data {
            self.chip.go_on_without_data()?;
            self.wait_for_message(DATA_DONE, START_MS)
                .ok_or("the firmware waits for more data")?;
        }
        self.send(Command::begin())?;
        self.send(Command::go_on())?;
        self.wait_for_message(SYSTEM_MESSAGE, START_MS)
            .ok_or("the firmware does not finish its start")?;
        let about = self.send(Command::ask_about_chip())?;
        let about = About::parse(&about).ok_or("the chip says nothing about itself")?;

        for command in [
            Command::use_antennas(self.antennas.0),
            Command::share_with_bluetooth(),
            Command::describe_clock(),
        ] {
            self.send(command)?;
        }
        if firmware.has_feature(ASKS_FOR_QUEUES) {
            self.send(Command::use_queues())?;
        }
        self.send(Command::watch_temperature())?;
        self.send(Command::stay_awake())?;
        let answer = self.send(Command::find_country())?;
        let (country, channels) =
            message::country(&answer).ok_or("the chip knows no channels")?;
        (self.country, self.channels) = (country, channels);
        if !about.has_high_band {
            self.channels.retain(|it| it.band == ristux_wireless::Band::Low);
        }
        self.send(Command::prepare_search(self.antennas))?;
        self.send(Command::pass_beacons())?;
        Ok(())
    }

    /// Listens for networks. The frames come as messages, and then `is_search_end`.
    pub fn search(&mut self, name: Option<&[u8]>) -> Outcome<()> {
        let command = Command::search(self.address, &self.channels, name);
        self.send(command).map(|_| ())
    }

    /// Stops listening on other channels. No end is announced then.
    pub fn end_search(&mut self) -> Outcome<()> {
        self.send(Command::end_search()).map(|_| ())
    }

    pub fn chip(&self) -> Chip {
        self.chip
    }

    /// Those that send, and those that receive.
    pub fn antennas(&self) -> (u32, u32) {
        self.antennas
    }

    /// Sends a command, and waits for the answer.
    pub fn send(&mut self, command: Command) -> Outcome<Vec<u8>> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        let index = usize::from(self.next_command) % COMMANDS;
        let len = u16::try_from(command.data.len()).expect("commands are short");
        let [low, high] = len.to_le_bytes();
        let header = [command.code, command.group, index as u8, 0, low, high, 0, 0];
        self.command.write(0, &header);
        self.command.write(HEADER, &command.data);

        // Two parts, or one if the command is short.
        let whole = HEADER + command.data.len();
        let first = whole.min(FIRST_PART);
        let mut entry = [0; ENTRY];
        entry[0] = if whole > first { 2 } else { 1 };
        for (at, start, len) in [(2, 0, first), (12, first, whole - first)] {
            if len > 0 {
                entry[at..at + 2].copy_from_slice(&(len as u16).to_le_bytes());
                let address = self.command.physical() + start as u64;
                entry[at + 2..at + 10].copy_from_slice(&address.to_le_bytes());
            }
        }
        self.commands.write(index * ENTRY, &entry);
        self.next_command = self.next_command.wrapping_add(1);
        self.answer = None;
        self.chip.ring(0, self.next_command);

        let answer = self.wait(ANSWER_MS, |radio| {
            let answer = radio.answer.take();
            answer.filter(|(number, _)| usize::from(*number) == index)
        });
        match answer {
            Some((_, Ok(data))) => Ok(data),
            Some((_, Err(()))) => {
                println!("wifi: command {:x}.{:02x} failed", command.group, command.code);
                Err("the firmware refuses a command")
            }
            None => {
                println!("wifi: no answer to command {:x}.{:02x}", command.group, command.code);
                self.explain();
                // It will not answer to anything else either.
                Err(*self.failure.get_or_insert("the firmware does not answer"))
            }
        }
    }

    /// The next message that nobody has waited for.
    pub fn take_message(&mut self) -> Option<Message> {
        self.look();
        self.messages.pop_front()
    }

    /// Why it does not work any more.
    pub fn failure(&self) -> Option<&'static str> {
        self.failure
    }

    fn wait_for_message(&mut self, wanted: (u8, u8), limit_ms: u64) -> Option<Message> {
        self.wait(limit_ms, |radio| {
            let mut messages = radio.messages.iter();
            let index = messages.position(|it| (it.group, it.code) == wanted)?;
            radio.messages.remove(index)
        })
    }

    /// Waits until the chip has sent all frames of a queue before this entry.
    pub fn wait_until_sent(&mut self, queue: u16, end: u16, limit_ms: u64) -> bool {
        let is_end = |message: &Message| {
            u16::from(message.queue) == queue
                && message.is_about_sending()
                && message::sent_up_to(&message.data) == Some(end.into())
        };
        let sent = self.wait(limit_ms, |radio| radio.messages.iter().any(is_end).then_some(()));
        sent.is_some()
    }

    /// Forgets what was sent. The next queue counts from 0 again.
    pub fn forget_sent(&mut self) {
        self.messages.retain(|message| !message.is_about_sending());
    }

    /// Sleeps until `check` returns something, the time is over, or the firmware fails.
    fn wait<T>(&mut self, limit_ms: u64, check: impl Fn(&mut Self) -> Option<T>) -> Option<T> {
        let deadline = uptime_nanos() + limit_ms * 1_000_000;
        loop {
            let changes = sched::changes(Event::Wireless);
            self.look();
            let result = check(self);
            if result.is_some() || self.failure.is_some() || uptime_nanos() >= deadline {
                return result;
            }
            // Looks also without an interrupt now and then, in case one gets lost.
            const LONGEST: u64 = 50_000_000;
            let until = deadline.min(uptime_nanos() + LONGEST);
            let _ = sched::wait_without_signals(&[Event::Wireless], Some(until), || {
                (sched::changes(Event::Wireless) != changes).then_some(())
            });
        }
    }

    /// Takes everything that the chip has, and asks for an interrupt for the rest.
    fn look(&mut self) {
        // What comes after this interrupts again.
        let events = self.chip.take_events();
        if events & chip::ALIVE != 0 {
            // Only now it takes buffers.
            self.chip.offer_buffers(last_free(self.next_buffer));
        }
        for (event, failure) in [
            (chip::FIRMWARE_FAILED, "the firmware has stopped with an error"),
            (chip::CHIP_FAILED, "the chip has stopped with an error"),
            (chip::TOO_HOT, "the chip is too hot"),
        ] {
            if events & event != 0 && self.failure.is_none() {
                self.failure = Some(failure);
            }
        }
        if events & chip::SWITCHED != 0 && !self.chip.is_radio_allowed() {
            self.failure = Some("a switch has turned the radio off");
        }
        self.receive();
        self.chip.listen();
    }

    fn receive(&mut self) {
        let end = usize::from(self.filled_count.read_u16(0)) % BUFFERS;
        let start = self.next_buffer;
        while self.next_buffer != end {
            let index = self.next_buffer;
            let mut number = [0; 2];
            self.filled.read(index * FILLED + 4, &mut number);
            let number = u16::from_le_bytes(number);
            if usize::from(number) >= BUFFERS {
                self.failure = Some("the chip has mixed up its memory");
                return;
            }
            self.read_buffer(number.into());
            self.offer(index, number);
            self.next_buffer = (index + 1) % BUFFERS;
        }
        if self.next_buffer != start {
            self.chip.offer_buffers(last_free(self.next_buffer));
        }
    }

    /// Lets the chip fill a buffer again.
    fn offer(&mut self, index: usize, number: u16) {
        let address = self.buffers[usize::from(number)].frame().start as u64;
        let [low, high] = number.to_le_bytes();
        let mut entry = [low, high, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        entry[8..].copy_from_slice(&address.to_le_bytes());
        self.free.write(index * FREE, &entry);
    }

    /// Reads all messages in a buffer.
    fn read_buffer(&mut self, number: usize) {
        const LEN: u32 = 0x3fff;
        const NOTHING: u32 = 0x5555_0000;
        const DISTANCE: usize = 64;

        let mut start = 0;
        while start + HEADER <= FRAME_SIZE {
            let mut header = [0; HEADER];
            self.buffers[number].read(start, &mut header);
            let [a, b, c, d, code, group, index, queue] = header;
            let len = u32::from_le_bytes([a, b, c, d]);
            if len == NOTHING || (code, group, index, queue) == (0, 0, 0, 0) {
                return;
            }
            // It counts four bytes of the header.
            let len = (len & LEN) as usize;
            if len < 4 || start + 4 + len > FRAME_SIZE {
                return;
            }
            let mut data = Vec::from_iter(core::iter::repeat_n(0, len - 4));
            self.buffers[number].read(start + HEADER, &mut data);
            self.handle(code, group, index, queue, data);
            start = (start + 4 + len).next_multiple_of(DISTANCE);
        }
    }

    fn handle(&mut self, code: u8, group: u8, index: u8, queue: u8, data: Vec<u8>) {
        /// In the group.
        const HAS_FAILED: u8 = 1 << 6;
        /// In the number of the queue: nobody has asked for it.
        const IS_MESSAGE: u8 = 1 << 7;
        const STARTED: (u8, u8) = (0, 0x01);
        const ERROR: (u8, u8) = (0, 0x02);
        /// More than that wait only if nobody looks at them.
        const MOST_MESSAGES: usize = 2048;

        // Other numbers of queues mean that nobody has asked for it.
        if queue == 0 && self.alive.is_some() {
            let result = if group & HAS_FAILED != 0 { Err(()) } else { Ok(data) };
            self.answer = Some((index, result));
            return;
        }
        match (group, code) {
            STARTED => self.alive = Alive::parse(&data),
            ERROR => println!("wifi: the firmware reports an error: {:02x?}", data),
            _ if self.messages.len() < MOST_MESSAGES => {
                self.messages.push_back(Message {
                    group,
                    code,
                    queue: queue & !IS_MESSAGE,
                    data,
                });
            }
            _ => {}
        }
    }

    /// Writes down what the firmware says about its end.
    fn explain(&self) {
        let Some(alive) = &self.alive else {
            println!("wifi: the firmware never said anything");
            return;
        };
        for (name, address) in [("lower", alive.lower_errors), ("upper", alive.upper_errors)] {
            if let Some(numbers) = self.chip.read_memory::<16>(address)
                && numbers[0] != 0
            {
                println!("wifi: error of the {} processor: {:x?}", name, numbers);
            }
        }
    }
}

impl Message {
    pub fn is_search_end(&self) -> bool {
        (self.group, self.code) == (0, 0x0f) || (self.group, self.code) == (1, 0x0f)
    }

    pub fn is_about_sending(&self) -> bool {
        (self.group, self.code) == (0, 0x1c)
    }

    /// A frame, if it is one.
    pub fn frame(&self) -> Option<Received> {
        const FRAME: (u8, u8) = (0, 0xc1);
        ((self.group, self.code) == FRAME)
            .then(|| Received::parse(&self.data))
            .flatten()
    }
}

impl Drop for Radio {
    fn drop(&mut self) {
        standin::stop();
        self.chip.stop(&self.device);
    }
}

/// The chip takes a multiple of 8, and must never reach the buffer that is read next.
fn last_free(next: usize) -> usize {
    (next + BUFFERS - 1) % BUFFERS & !7
}
