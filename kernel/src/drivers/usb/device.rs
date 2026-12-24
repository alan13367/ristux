//! A device that is plugged in: what it says about itself, and how drivers talk to it.

use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, Ordering};

use super::{
    Error, Result,
    pipe::{Buffer, Listener, Pipe, SharedPage},
    xhci::{Controller, delay_ms},
};
use crate::sync::{
    mutex::{Mutex, Rank},
    spinlock::SpinLock,
};

pub const LOW_SPEED: u8 = 2;
pub const FULL_SPEED: u8 = 1;
pub const HIGH_SPEED: u8 = 3;
/// This one and all above are of USB 3.
pub const SUPER_SPEED: u8 = 4;

// Kinds of requests, by who gets them, and in which direction the data goes.
const GET: u8 = 0x80;
const SET: u8 = 0x00;
pub const GET_INTERFACE: u8 = 0x81;
const SET_INTERFACE: u8 = 0x01;
const SET_ENDPOINT: u8 = 0x02;

const REQUEST_CLEAR_FEATURE: u8 = 1;
pub const REQUEST_GET_DESCRIPTOR: u8 = 6;
const REQUEST_SET_CONFIGURATION: u8 = 9;
const REQUEST_SET_INTERFACE: u8 = 11;

const DESCRIPTOR_DEVICE: u16 = 1 << 8;
const DESCRIPTOR_CONFIGURATION: u16 = 2 << 8;
const DESCRIPTOR_STRING: u16 = 3 << 8;
const KIND_INTERFACE: u8 = 4;
const KIND_ENDPOINT: u8 = 5;
const KIND_COMPANION: u8 = 0x30;
const ENGLISH: u16 = 0x0409;

/// The control endpoint in the lists of the controller.
const CONTROL: u32 = 1;
const ENDPOINT_CONTROL: u32 = 4;
/// Longest data of a request.
const CONTROL_ROOM: usize = 4096;
const CONTROL_LIMIT_MS: u64 = 1_000;

/// Where a device is plugged in.
#[derive(Clone, Copy, PartialEq)]
pub struct Location {
    pub root_port: u8,
    /// Port numbers of the hubs on the way, four bits each (8.9 in USB 3.2).
    pub route: u32,
    /// Number of hubs on the way.
    pub depth: u8,
    pub speed: u8,
    /// Slot and port of the high-speed hub that translates for a slow device.
    pub translator: Option<(u8, u8)>,
}

impl Location {
    /// How many frames of 1 ms, or of 125 us for fast devices, one packet lasts.
    pub fn packet_units(&self, endpoint: &Endpoint) -> u64 {
        let all = if self.speed == FULL_SPEED { 1000 } else { 8000 };
        u64::from(all / endpoint.packets_per_second(self.speed).max(1))
    }

    /// Whether this is behind the same port as another one, or that one itself.
    pub fn is_behind(&self, other: &Self) -> bool {
        let below = (1u32 << (u32::from(other.depth) * 4)) - 1;
        self.root_port == other.root_port
            && self.depth >= other.depth
            && self.route & below == other.route
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Transfer {
    Control,
    Isochronous,
    Bulk,
    Interrupt,
}

#[derive(Clone)]
pub struct Endpoint {
    pub address: u8,
    attributes: u8,
    /// With the number of additional packets in the bits above 11.
    packet: u16,
    interval: u8,
    /// How many packets follow each other, less one, from the descriptor for USB 3.
    burst: u8,
}

impl Endpoint {
    pub fn is_input(&self) -> bool {
        self.address & 0x80 != 0
    }

    pub fn transfer(&self) -> Transfer {
        match self.attributes & 0b11 {
            0 => Transfer::Control,
            1 => Transfer::Isochronous,
            2 => Transfer::Bulk,
            _ => Transfer::Interrupt,
        }
    }

    pub fn max_packet(&self) -> usize {
        usize::from(self.packet & 0x7ff)
    }

    /// The most that fits into one interval.
    pub fn max_transfer(&self) -> usize {
        let burst = usize::from(self.burst).max(usize::from(self.packet >> 11 & 0b11).min(2));
        self.max_packet() * (burst + 1)
    }

    /// How many times a second it takes or gives a packet, if that is regular.
    pub fn packets_per_second(&self, speed: u8) -> u32 {
        let all = if speed == FULL_SPEED { 1000 } else { 8000 };
        all >> (u32::from(self.interval.clamp(1, 16)) - 1)
    }

    /// The number of the endpoint in the lists of the controller.
    fn index(&self) -> u32 {
        u32::from(self.address & 0xf) * 2 + u32::from(self.is_input())
    }
}

/// One way to use an interface.
#[derive(Clone)]
pub struct Setting {
    pub interface: u8,
    pub number: u8,
    /// Class, subclass, and protocol.
    pub class: [u8; 3],
    pub endpoints: Vec<Endpoint>,
    /// The descriptors that only drivers for this class know.
    pub others: Vec<Vec<u8>>,
}

impl Setting {
    pub fn endpoint(&self, transfer: Transfer, is_input: bool) -> Option<&Endpoint> {
        let mut endpoints = self.endpoints.iter();
        endpoints.find(|endpoint| {
            endpoint.transfer() == transfer
                && endpoint.is_input() == is_input
                && endpoint.max_packet() != 0
        })
    }
}

pub struct Configuration {
    pub number: u8,
    pub settings: Vec<Setting>,
}

impl Configuration {
    /// Whether there are several ways to use an interface.
    pub fn has_choice(&self, interface: u8) -> bool {
        let settings = self.settings.iter();
        settings
            .filter(|other| other.interface == interface)
            .count()
            > 1
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let number = *bytes.get(5)?;
        let mut settings: Vec<Setting> = Vec::new();
        let mut rest = bytes;
        while let [length, kind, ..] = *rest {
            let length = usize::from(length);
            // What comes after a broken one is lost.
            if length < 2 || length > rest.len() {
                break;
            }
            let (descriptor, next) = rest.split_at(length);
            rest = next;
            if kind == KIND_INTERFACE && length >= 9 {
                settings.push(Setting {
                    interface: descriptor[2],
                    number: descriptor[3],
                    class: [descriptor[5], descriptor[6], descriptor[7]],
                    endpoints: Vec::new(),
                    others: Vec::new(),
                });
                continue;
            }
            let Some(setting) = settings.last_mut() else {
                continue;
            };
            match kind {
                KIND_ENDPOINT if length >= 7 => setting.endpoints.push(Endpoint {
                    address: descriptor[2],
                    attributes: descriptor[3],
                    packet: u16::from_le_bytes([descriptor[4], descriptor[5]]),
                    interval: descriptor[6],
                    burst: 0,
                }),
                KIND_COMPANION if length >= 6 => {
                    if let Some(endpoint) = setting.endpoints.last_mut() {
                        endpoint.burst = descriptor[2].min(15);
                    }
                }
                _ => setting.others.push(descriptor.to_vec()),
            }
        }
        Some(Self { number, settings })
    }
}

/// What a device says about itself.
#[derive(Default)]
pub struct Identity {
    pub vendor: u16,
    pub product: u16,
    pub revision: u16,
    pub class: [u8; 3],
    pub manufacturer: String,
    pub name: String,
    pub serial: String,
}

/// A driver that uses a device. It is dropped after the device was unplugged.
pub trait Attached: Send + Sync {
    /// The device is gone, and all its pipes are closed. This runs in the thread for ports.
    fn detach(&self) {}

    /// Runs in the thread for ports after `hub::wake`, for what cannot be done in the one for
    /// events, such as reviving a pipe.
    fn tend(&self) {}
}

pub struct Device {
    pub controller: Arc<Controller>,
    pub slot: u8,
    /// Counted from 2 for each bus. It is never used again.
    pub number: usize,
    pub location: Location,
    pub identity: Identity,
    pub configurations: Vec<Configuration>,
    /// The state that the controller keeps.
    context: SpinLock<SharedPage>,
    /// Held during a request.
    control: Mutex<()>,
    control_pipe: Arc<Pipe>,
    is_gone: AtomicBool,
    /// The names of the drivers that use it, or why one failed.
    pub drivers: SpinLock<(Vec<&'static str>, Option<&'static str>)>,
}

impl Device {
    /// Gives a freshly reset device an address, and asks what it is.
    pub fn new(controller: &Arc<Controller>, location: Location, number: usize) -> Result<Self> {
        let context = SharedPage::new();
        let slot = controller.enable_slot(&context)?;
        // Full-speed devices may use up to 64, which the first 8 bytes of the device descriptor
        // tell.
        let max_packet = match location.speed {
            FULL_SPEED | LOW_SPEED => 8,
            HIGH_SPEED => 64,
            _ => 512,
        };
        let doorbell = controller.doorbell(slot);
        let pipe = Arc::new(Pipe::new(slot, CONTROL, max_packet, doorbell, None));
        controller.add_pipe(pipe.clone());
        let mut device = Self {
            controller: controller.clone(),
            slot,
            number,
            location,
            identity: Identity::default(),
            configurations: Vec::new(),
            context: SpinLock::new(context),
            control: Mutex::new(Rank::UsbDevice, ()),
            control_pipe: pipe,
            is_gone: AtomicBool::new(false),
            drivers: SpinLock::new((Vec::new(), None)),
        };
        match device.identify(max_packet as u32) {
            Ok(()) => Ok(device),
            Err(error) => {
                device.disconnect();
                Err(error)
            }
        }
    }

    fn identify(&mut self, max_packet: u32) -> Result<()> {
        {
            let commands = &mut *self.controller.commands();
            self.write_address_input(&mut commands.input, max_packet);
            self.controller.set_address(commands, self.slot)?;
        }
        delay_ms(10);
        let mut start = [0; 8];
        self.get_descriptor(DESCRIPTOR_DEVICE, 0, &mut start)?;
        if self.location.speed == FULL_SPEED && start[7] != 8 {
            if !matches!(start[7], 16 | 32 | 64) {
                return Err(Error::Nonsense);
            }
            let commands = &mut *self.controller.commands();
            self.write_address_input(&mut commands.input, start[7].into());
            commands.input.write(1, 1 << CONTROL);
            self.controller.change_device(commands, self.slot)?;
        }
        let mut descriptor = [0; 18];
        self.get_descriptor(DESCRIPTOR_DEVICE, 0, &mut descriptor)?;
        let short = |at: usize| u16::from_le_bytes([descriptor[at], descriptor[at + 1]]);
        self.identity = Identity {
            vendor: short(8),
            product: short(10),
            revision: short(12),
            class: [descriptor[4], descriptor[5], descriptor[6]],
            manufacturer: self.text(descriptor[14]),
            name: self.text(descriptor[15]),
            serial: self.text(descriptor[16]),
        };
        for index in 0..descriptor[17].min(8) {
            let value = DESCRIPTOR_CONFIGURATION | u16::from(index);
            let mut header = [0; 9];
            self.get_descriptor(value, 0, &mut header)?;
            let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
            let mut bytes = alloc::vec![0; length.clamp(9, CONTROL_ROOM)];
            let length = self.get_descriptor(value, 0, &mut bytes)?;
            self.configurations
                .extend(Configuration::parse(&bytes[..length]));
        }
        Ok(())
    }

    /// A text that the device has, or nothing.
    pub fn text(&self, index: u8) -> String {
        if index == 0 {
            return String::new();
        }
        let mut bytes = [0; 255];
        let value = DESCRIPTOR_STRING | u16::from(index);
        let length = self
            .get_descriptor(value, ENGLISH, &mut bytes)
            .unwrap_or(0)
            .min(bytes[0].into());
        let (units, _) = bytes[..length].get(2..).unwrap_or(&[]).as_chunks::<2>();
        let units = units.iter().map(|unit| u16::from_le_bytes(*unit));
        let text: String = char::decode_utf16(units)
            .map(|found| found.unwrap_or(char::REPLACEMENT_CHARACTER))
            .map(|found| if found.is_control() { ' ' } else { found })
            .collect();
        text.trim().to_string()
    }

    fn get_descriptor(&self, value: u16, index: u16, output: &mut [u8]) -> Result<usize> {
        self.get((GET, REQUEST_GET_DESCRIPTOR, value, index), output)
    }

    /// The name on the bus, as on Linux: the number of the bus, and the ports on the way.
    pub fn place(&self) -> String {
        let mut place = format!("{}-{}", self.controller.bus, self.location.root_port);
        for level in 0..self.location.depth {
            let port = self.location.route >> (u32::from(level) * 4) & 0xf;
            place += &format!(".{port}");
        }
        place
    }

    pub fn is_gone(&self) -> bool {
        self.is_gone.load(Ordering::Relaxed)
    }

    // Requests

    /// Asks for data. Returns how much came.
    pub fn get(&self, setup: super::pipe::Setup, output: &mut [u8]) -> Result<usize> {
        let mut buffer = Buffer::new(CONTROL_ROOM)?;
        let len = output.len().min(CONTROL_ROOM);
        buffer.fill(0);
        let (buffer, len) = self.request(setup, buffer, len)?;
        output[..len].copy_from_slice(&buffer[..len]);
        Ok(len)
    }

    /// Sends data, or only a request.
    pub fn set(&self, setup: super::pipe::Setup, input: &[u8]) -> Result<()> {
        let mut buffer = Buffer::new(CONTROL_ROOM)?;
        buffer
            .get_mut(..input.len())
            .ok_or(Error::Memory)?
            .copy_from_slice(input);
        self.request(setup, buffer, input.len()).map(drop)
    }

    fn request(
        &self,
        setup: super::pipe::Setup,
        buffer: Buffer,
        len: usize,
    ) -> Result<(Buffer, usize)> {
        let _turn = self.control.lock();
        let pipe = &self.control_pipe;
        pipe.submit_control(setup, buffer, len)?;
        let result = pipe.wait(&self.controller, CONTROL_LIMIT_MS);
        if result.is_err() && !self.is_gone() {
            // The next request must find it ready.
            self.controller.restart_pipe(pipe)?;
        }
        result
    }

    pub fn configure(&self, configuration: &Configuration) -> Result<()> {
        let value = configuration.number.into();
        self.set((SET, REQUEST_SET_CONFIGURATION, value, 0), &[])
    }

    /// Chooses one of the ways to use an interface.
    pub fn choose(&self, setting: &Setting) -> Result<()> {
        let (value, index) = (setting.number.into(), setting.interface.into());
        self.set((SET_INTERFACE, REQUEST_SET_INTERFACE, value, index), &[])
    }

    // Pipes

    /// Fills the input for a command with the device and its control endpoint.
    fn write_address_input(&self, input: &mut SharedPage, max_packet: u32) {
        let location = self.location;
        let words = self.controller.context_words;
        let (hub, port) = location.translator.unwrap_or((0, 0));
        input.clear();
        input.write(1, 1 | 1 << CONTROL);
        input.write_all(
            words,
            &[
                location.route | u32::from(location.speed) << 20 | CONTROL << 27,
                u32::from(location.root_port) << 16,
                u32::from(hub) | u32::from(port) << 8,
            ],
        );
        let ring = self.control_pipe.start();
        input.write_all(
            words * 2,
            &[
                0,
                3 << 1 | ENDPOINT_CONTROL << 3 | max_packet << 16,
                ring,
                0,
                8,
            ],
        );
    }

    /// Opens an endpoint. `listener` runs after each transfer.
    pub fn open(&self, endpoint: &Endpoint, listener: Option<Listener>) -> Result<Arc<Pipe>> {
        self.open_with(endpoint, listener, None)
    }

    /// The same for the pipe of a hub, which has a number of ports, and a time that it needs to
    /// think.
    pub fn open_with(
        &self,
        endpoint: &Endpoint,
        listener: Option<Listener>,
        hub: Option<(u8, u32)>,
    ) -> Result<Arc<Pipe>> {
        let index = endpoint.index();
        let transfer = endpoint.transfer();
        let speed = self.location.speed;
        let max_packet = endpoint.max_packet();
        let doorbell = self.controller.doorbell(self.slot);
        let mut pipe = Pipe::new(self.slot, index, max_packet, doorbell, listener);
        if transfer == Transfer::Isochronous {
            pipe = pipe.isochronous();
        }
        let pipe = Arc::new(pipe);

        let is_periodic = matches!(transfer, Transfer::Interrupt | Transfer::Isochronous);
        // The controller wants the interval as a power of two of 125 us.
        let interval = match (speed, transfer) {
            (_, Transfer::Bulk | Transfer::Control) => 0,
            (FULL_SPEED, Transfer::Isochronous) => u32::from(endpoint.interval.clamp(1, 16)) + 2,
            (FULL_SPEED | LOW_SPEED, _) => (u32::from(endpoint.interval.max(1)) * 8)
                .ilog2()
                .clamp(3, 10),
            _ => u32::from(endpoint.interval.clamp(1, 16)) - 1,
        };
        let burst = match speed {
            SUPER_SPEED.. => u32::from(endpoint.burst),
            HIGH_SPEED if is_periodic => u32::from(endpoint.packet >> 11 & 0b11).min(2),
            _ => 0,
        };
        let kind = match (transfer, endpoint.is_input()) {
            (Transfer::Isochronous, false) => 1,
            (Transfer::Bulk, false) => 2,
            (Transfer::Interrupt, false) => 3,
            (Transfer::Isochronous, true) => 5,
            (Transfer::Bulk, true) => 6,
            (Transfer::Interrupt, true) => 7,
            (Transfer::Control, _) => return Err(Error::Nonsense),
        };
        // Sound has no use for a second attempt, which would come too late.
        let attempts = if transfer == Transfer::Isochronous {
            0
        } else {
            3
        };
        let size = max_packet as u32;
        let (average, most) = if is_periodic {
            (size, size * (burst + 1))
        } else {
            (3072, 0)
        };

        let commands = &mut *self.controller.commands();
        let mut slot_context = {
            let context = self.context.lock();
            [0, 1, 2].map(|word| context.read(word))
        };
        let last = (slot_context[0] >> 27).max(index);
        slot_context[0] = slot_context[0] & !(0x1f << 27) | last << 27;
        if let Some((ports, think_time)) = hub {
            slot_context[0] |= 1 << 26;
            slot_context[1] |= u32::from(ports) << 24;
            if speed == HIGH_SPEED {
                slot_context[2] |= think_time << 16;
            }
        }
        let words = self.controller.context_words;
        let input = &mut commands.input;
        input.clear();
        input.write(1, 1 | 1 << index);
        input.write_all(words, &slot_context);
        input.write_all(
            words * (index as usize + 1),
            &[
                interval << 16,
                attempts << 1 | kind << 3 | burst << 8 | size << 16,
                pipe.start(),
                0,
                average | most << 16,
            ],
        );
        self.controller.change_endpoints(commands, self.slot)?;
        self.controller.add_pipe(pipe.clone());
        Ok(pipe)
    }

    /// Makes a pipe usable again after an error. All its transfers are lost.
    pub fn revive(&self, pipe: &Pipe) -> Result<()> {
        if self.is_gone() {
            return Err(Error::Gone);
        }
        self.controller.restart_pipe(pipe)?;
        // Both ends start to count the packets from 0 again.
        let address = pipe.index as u16 / 2 | (pipe.index as u16 & 1) << 7;
        self.set((SET_ENDPOINT, REQUEST_CLEAR_FEATURE, 0, address), &[])
    }

    /// Ends all transfers, after the device was unplugged or did not work.
    pub fn disconnect(&self) {
        self.is_gone.store(true, Ordering::Relaxed);
        let pipes = self.controller.remove_pipes(self.slot);
        for pipe in &pipes {
            pipe.close();
        }
        let is_stopped = self.controller.disable_slot(self.slot);
        for pipe in &pipes {
            pipe.end(is_stopped);
        }
        if !is_stopped {
            // The controller may still use them.
            core::mem::forget(pipes);
            let context = core::mem::replace(&mut *self.context.lock(), SharedPage::new());
            core::mem::forget(context);
        }
    }
}
