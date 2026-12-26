//! USB sticks and disks: SCSI commands over two pipes, "bulk-only transport". Section numbers
//! refer to its specification, revision 1.0.

use alloc::{
    boxed::Box,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};

use super::{
    Error, Result,
    device::{Attached, Configuration, Device, Setting, Transfer},
    pipe::{Buffer, Pipe},
    xhci::delay_ms,
};
use crate::{
    storage::block::{self, BlockError, Bus, Driver, Found, SECTOR},
    sync::mutex::{Mutex, Rank},
    time::uptime_millis,
};

/// Storage, SCSI, bulk-only.
const CLASS: [u8; 3] = [8, 6, 0x50];

const GET_CLASS: u8 = 0xa1;
const SET_CLASS: u8 = 0x21;
const RESET: u8 = 0xff;
const GET_LAST_UNIT: u8 = 0xfe;

// Commands of SCSI.
const TEST_UNIT_READY: u8 = 0x00;
const REQUEST_SENSE: u8 = 0x03;
const INQUIRY: u8 = 0x12;
const MODE_SENSE: u8 = 0x1a;
const START_STOP: u8 = 0x1b;
const READ_CAPACITY: u8 = 0x25;
const READ: u8 = 0x28;
const WRITE: u8 = 0x2a;
const SYNCHRONIZE: u8 = 0x35;
const READ_LONG: u8 = 0x88;
const WRITE_LONG: u8 = 0x8a;
const READ_CAPACITY_LONG: u8 = 0x9e;

// What REQUEST SENSE says is wrong.
const NOT_READY: u8 = 2;
const NOT_SUPPORTED: u8 = 5;
/// Something has changed, for example it was just plugged in. The next command works.
const ATTENTION: u8 = 6;
const BECOMES_READY: (u8, u8) = (4, 1);
const NEEDS_START: (u8, u8) = (4, 2);
const NO_MEDIUM: u8 = 0x3a;

const LIMIT_MS: u64 = 20_000;
/// A disk may have to spin up first.
const READY_MS: u64 = 15_000;
const ATTEMPTS: usize = 3;

/// The two pipes, which all disks of a device share.
struct Transport {
    device: Arc<Device>,
    interface: u8,
    input: Arc<Pipe>,
    output: Arc<Pipe>,
    tag: u32,
}

/// How a command ended.
#[derive(Clone, Copy, PartialEq)]
enum Status {
    Done(usize),
    /// The device can say why.
    Failed,
}

enum Data<'a> {
    None,
    From(&'a mut [u8]),
    To(&'a [u8]),
}

impl Data<'_> {
    fn len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::From(bytes) => bytes.len(),
            Self::To(bytes) => bytes.len(),
        }
    }
}

impl Transport {
    /// Sends one command, moves its data, and reads how it went (5).
    fn command(&mut self, unit: u8, command: &[u8], data: Data) -> Result<Status> {
        let result = self.try_command(unit, command, data);
        if let Err(error) = result
            && error != Error::Gone
        {
            self.recover()?;
        }
        result
    }

    fn try_command(&mut self, unit: u8, command: &[u8], data: Data) -> Result<Status> {
        self.tag = self.tag.wrapping_add(1);
        let len = data.len();
        let mut head = Buffer::new(31)?;
        head[..4].copy_from_slice(b"USBC");
        head[4..8].copy_from_slice(&self.tag.to_le_bytes());
        head[8..12].copy_from_slice(&(len as u32).to_le_bytes());
        head[12] = if matches!(data, Data::From(_)) {
            0x80
        } else {
            0
        };
        head[13] = unit;
        head[14] = command.len() as u8;
        head[15..31].fill(0);
        head[15..15 + command.len()].copy_from_slice(command);
        self.transfer(&self.output, head, 31)?;

        let moved = match data {
            Data::None => Ok(0),
            Data::From(bytes) => self
                .transfer(&self.input, Buffer::new(bytes.len())?, bytes.len())
                .map(|(buffer, len)| {
                    let len = len.min(bytes.len());
                    bytes[..len].copy_from_slice(&buffer[..len]);
                    len
                }),
            Data::To(bytes) => {
                let mut buffer = Buffer::new(bytes.len())?;
                buffer[..bytes.len()].copy_from_slice(bytes);
                self.transfer(&self.output, buffer, bytes.len())
                    .map(|(_, len)| len)
            }
        };
        match moved {
            // It stops a pipe if it has less than wanted, and still says how it went.
            Ok(_) | Err(Error::Refused) => {}
            Err(error) => return Err(error),
        }
        let answer = match self.transfer(&self.input, Buffer::new(13)?, 13) {
            Err(Error::Refused) => self.transfer(&self.input, Buffer::new(13)?, 13),
            answer => answer,
        };
        let (answer, answer_len) = answer?;
        if answer_len != 13 || answer[..4] != *b"USBS" || answer[4..8] != self.tag.to_le_bytes() {
            return Err(Error::Nonsense);
        }
        match answer[12] {
            0 => {
                let left = u32::from_le_bytes([answer[8], answer[9], answer[10], answer[11]]);
                let done = len.saturating_sub(left as usize);
                Ok(Status::Done(moved.unwrap_or(0).min(done)))
            }
            1 => Ok(Status::Failed),
            _ => Err(Error::Nonsense),
        }
    }

    fn transfer(&self, pipe: &Pipe, buffer: Buffer, len: usize) -> Result<(Buffer, usize)> {
        pipe.submit(buffer, len)?;
        let result = pipe.wait(&self.device.controller, LIMIT_MS);
        if matches!(result, Err(Error::Refused)) {
            self.device.revive(pipe)?;
        }
        result
    }

    /// Starts again after a transfer that went wrong (5.3.4).
    fn recover(&self) -> Result<()> {
        let setup = (SET_CLASS, RESET, 0, self.interface.into());
        self.device.set(setup, &[])?;
        self.device.revive(&self.input)?;
        self.device.revive(&self.output)
    }

    /// Asks why a command failed: the kind of the error, and two numbers with details.
    fn reason(&mut self, unit: u8) -> Result<(u8, (u8, u8))> {
        let mut sense = [0; 18];
        let command = [REQUEST_SENSE, 0, 0, 0, 18, 0];
        self.command(unit, &command, Data::From(&mut sense))?;
        Ok((sense[2] & 0xf, (sense[12], sense[13])))
    }

    /// Waits until a disk can be used. Returns false if there is none in it.
    fn wait_until_ready(&mut self, unit: u8) -> Result<bool> {
        let end = uptime_millis() + READY_MS;
        while uptime_millis() < end {
            if self.command(unit, &[TEST_UNIT_READY, 0, 0, 0, 0, 0], Data::None)? != Status::Failed
            {
                return Ok(true);
            }
            match self.reason(unit)? {
                (_, (NO_MEDIUM, _)) => return Ok(false),
                (NOT_READY, NEEDS_START) => {
                    self.command(unit, &[START_STOP, 0, 0, 0, 1, 0], Data::None)?;
                }
                (NOT_READY, BECOMES_READY) => delay_ms(200),
                (ATTENTION, _) => {}
                _ => delay_ms(100),
            }
        }
        Err(Error::TimedOut)
    }

    /// Runs a command that must fill the whole answer.
    fn ask(&mut self, unit: u8, command: &[u8], answer: &mut [u8]) -> Result<()> {
        for _ in 0..ATTEMPTS {
            let len = answer.len();
            match self.command(unit, command, Data::From(answer))? {
                Status::Done(done) if done == len => return Ok(()),
                Status::Done(_) => return Err(Error::Nonsense),
                Status::Failed => {
                    let _ = self.reason(unit)?;
                }
            }
        }
        Err(Error::Refused)
    }

    /// The number of sectors, and their size.
    fn capacity(&mut self, unit: u8) -> Result<(u64, u32)> {
        let mut answer = [0; 8];
        self.ask(
            unit,
            &[READ_CAPACITY, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            &mut answer,
        )?;
        let [a, b, c, d, size @ ..] = answer;
        let last = u32::from_be_bytes([a, b, c, d]);
        if last != u32::MAX {
            return Ok((u64::from(last) + 1, u32::from_be_bytes(size)));
        }
        let mut answer = [0; 32];
        let mut command = [0; 16];
        command[0] = READ_CAPACITY_LONG;
        command[1] = 0x10;
        command[13] = 32;
        self.ask(unit, &command, &mut answer)?;
        let (last, rest) = answer.split_at(8);
        let last = last.iter().fold(0, |sum, byte| sum << 8 | u64::from(*byte));
        let size = rest[..4]
            .iter()
            .fold(0, |sum, byte| sum << 8 | u32::from(*byte));
        Ok((last.checked_add(1).ok_or(Error::Nonsense)?, size))
    }

    /// Whether a switch on the stick protects it. Many do not know the question.
    fn is_protected(&mut self, unit: u8) -> Result<bool> {
        const PROTECTED: u8 = 1 << 7;
        let mut answer = [0; 192];
        let command = [MODE_SENSE, 0, 0x3f, 0, 192, 0];
        Ok(
            match self.command(unit, &command, Data::From(&mut answer))? {
                Status::Done(done) => done >= 4 && answer[2] & PROTECTED != 0,
                Status::Failed => {
                    self.reason(unit)?;
                    false
                }
            },
        )
    }
}

/// One disk of a device. Card readers have several.
struct Unit {
    transport: Arc<Mutex<Transport>>,
    unit: u8,
    has_flush: bool,
}

impl Unit {
    /// Runs a command for sectors, again if something got in between.
    fn run(&self, command: &[u8], mut data: Data) -> core::result::Result<(), BlockError> {
        let mut transport = self.transport.lock();
        for _ in 0..ATTEMPTS {
            let len = data.len();
            let again = match &mut data {
                Data::None => Data::None,
                Data::From(bytes) => Data::From(bytes),
                Data::To(bytes) => Data::To(bytes),
            };
            match transport.command(self.unit, command, again) {
                Ok(Status::Done(done)) if done == len => return Ok(()),
                Ok(Status::Failed) => match transport.reason(self.unit) {
                    Ok((NOT_READY, _)) => {
                        let _ = transport.wait_until_ready(self.unit);
                    }
                    Ok((NOT_SUPPORTED, _)) | Err(Error::Gone) => break,
                    _ => {}
                },
                Err(Error::Gone) => break,
                _ => {}
            }
        }
        Err(BlockError::IoError)
    }
}

/// The command for some sectors. The old form has room for 32 bits.
fn sectors_command(codes: (u8, u8), sector: u64, count: usize) -> ([u8; 16], usize) {
    let mut command = [0; 16];
    match u32::try_from(sector) {
        Ok(sector) => {
            command[0] = codes.0;
            command[2..6].copy_from_slice(&sector.to_be_bytes());
            command[7..9].copy_from_slice(&(count as u16).to_be_bytes());
            (command, 10)
        }
        Err(_) => {
            command[0] = codes.1;
            command[2..10].copy_from_slice(&sector.to_be_bytes());
            command[10..14].copy_from_slice(&(count as u32).to_be_bytes());
            (command, 16)
        }
    }
}

impl Driver for Unit {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> core::result::Result<(), BlockError> {
        let mut sector = sector;
        for part in output.chunks_mut(Buffer::MOST) {
            let count = part.len() / SECTOR;
            let (command, len) = sectors_command((READ, READ_LONG), sector, count);
            self.run(&command[..len], Data::From(part))?;
            sector += count as u64;
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, input: &[u8]) -> core::result::Result<(), BlockError> {
        let mut sector = sector;
        for part in input.chunks(Buffer::MOST) {
            let count = part.len() / SECTOR;
            let (command, len) = sectors_command((WRITE, WRITE_LONG), sector, count);
            self.run(&command[..len], Data::To(part))?;
            sector += count as u64;
        }
        Ok(())
    }

    fn flush(&mut self) -> core::result::Result<(), BlockError> {
        if !self.has_flush {
            return Ok(());
        }
        let command = [SYNCHRONIZE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        for _ in 0..ATTEMPTS {
            let mut transport = self.transport.lock();
            match transport.command(self.unit, &command, Data::None) {
                Ok(Status::Done(_)) => return Ok(()),
                Ok(Status::Failed) => {
                    if let Ok((NOT_SUPPORTED, _)) = transport.reason(self.unit) {
                        // Without the command there is nothing that it would save.
                        self.has_flush = false;
                        return Ok(());
                    }
                }
                Err(Error::Gone) => break,
                Err(_) => {}
            }
        }
        Err(BlockError::IoError)
    }
}

struct Storage {
    names: Vec<String>,
}

impl Attached for Storage {
    fn detach(&self) {
        for name in &self.names {
            block::remove(name);
        }
        crate::fs::refresh_block_devices();
    }
}

pub fn fits(setting: &Setting) -> bool {
    setting.class == CLASS
        && setting.endpoint(Transfer::Bulk, true).is_some()
        && setting.endpoint(Transfer::Bulk, false).is_some()
}

pub fn start(
    device: &Arc<Device>,
    _: &Configuration,
    setting: &Setting,
) -> Result<Arc<dyn Attached>> {
    let open = |is_input| {
        let endpoint = setting.endpoint(Transfer::Bulk, is_input);
        device.open(endpoint.ok_or(Error::Nonsense)?, None)
    };
    let mut transport = Transport {
        device: device.clone(),
        interface: setting.interface,
        input: open(true)?,
        output: open(false)?,
        tag: 0,
    };
    // Those with only one disk may refuse the question.
    let mut last = [0];
    let setup = (GET_CLASS, GET_LAST_UNIT, 0, setting.interface.into());
    if device.get(setup, &mut last).is_err() {
        last = [0];
    }
    let transport_for = |transport| Arc::new(Mutex::new(Rank::UsbDisk, transport));
    let mut found = Vec::new();
    let mut result = Ok(());
    for unit in 0..=last[0].min(15) {
        match identify(&mut transport, unit) {
            Ok(Some(facts)) => found.push((unit, facts)),
            Ok(None) => {}
            Err(error) => result = Err(error),
        }
    }
    if found.is_empty() {
        result?;
    }
    let transport = transport_for(transport);
    let mut names = Vec::new();
    for (unit, facts) in found {
        let name = block::add(Found {
            bus: Bus::Usb,
            sectors: facts.sectors,
            model: facts.model,
            identity: None,
            driver: Box::new(Unit {
                transport: transport.clone(),
                unit,
                has_flush: true,
            }),
        });
        if facts.is_protected {
            block::set_read_only(&name, true);
        }
        names.push(name);
    }
    crate::fs::refresh_block_devices();
    Ok(Arc::new(Storage { names }))
}

struct Facts {
    sectors: u64,
    model: String,
    is_protected: bool,
}

/// Returns nothing for what is not a disk, or an empty slot for cards.
fn identify(transport: &mut Transport, unit: u8) -> Result<Option<Facts>> {
    const DISK: u8 = 0;
    let mut inquiry = [0; 36];
    transport.ask(unit, &[INQUIRY, 0, 0, 0, 36, 0], &mut inquiry)?;
    if inquiry[0] != DISK || !transport.wait_until_ready(unit)? {
        return Ok(None);
    }
    let (sectors, size) = transport.capacity(unit)?;
    if size as usize != SECTOR {
        crate::println!(
            "USB disk {}: sectors of {} bytes are not supported yet.",
            transport.device.place(),
            size
        );
        return Err(Error::Refused);
    }
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    let model = format!("{} {}", text(&inquiry[8..16]), text(&inquiry[16..32]));
    Ok(Some(Facts {
        sectors,
        model: model.trim().to_string(),
        is_protected: transport.is_protected(unit)?,
    }))
}
