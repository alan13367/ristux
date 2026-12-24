//! NVMe disks, after the NVM Express Base Specification. Each controller has one queue for
//! administration and one for data, and does one command at a time.

use alloc::{boxed::Box, string::String, sync::Arc, vec, vec::Vec};
use core::{
    mem, ptr,
    sync::atomic::{Ordering, fence},
};

use super::pci;
use crate::{
    memory::paging::{self, DeviceMemory, virt_to_phys},
    sched::{self, Event},
    storage::block::{self, BlockError, Bus, Found, SECTOR},
    sync::mutex::{Mutex, Rank},
};

// Registers.
const CAPABILITIES: usize = 0x00;
const CONFIGURATION: usize = 0x14;
const STATUS: usize = 0x1c;
const ADMIN_QUEUE_SIZES: usize = 0x24;
const ADMIN_SUBMISSION: usize = 0x28;
const ADMIN_COMPLETION: usize = 0x30;
const DOORBELLS: usize = 0x1000;
const REGISTERS_SIZE: usize = 0x2000;

const ENABLE: u32 = 1 << 0;
/// Submission entries of 2^6 bytes and completion entries of 2^4.
const ENTRY_SIZES: u32 = 6 << 16 | 4 << 20;
/// Tells the controller that the power may go.
const SHUT_DOWN: u32 = 1 << 14;
const READY: u32 = 1 << 0;
const FATAL: u32 = 1 << 1;
const SHUTDOWN_STATE: u32 = 0b11 << 2;
const SHUTDOWN_DONE: u32 = 0b10 << 2;

// Commands of administration.
const CREATE_SUBMISSION_QUEUE: u32 = 0x01;
const CREATE_COMPLETION_QUEUE: u32 = 0x05;
const IDENTIFY: u32 = 0x06;
const SET_FEATURES: u32 = 0x09;
const FEATURE_QUEUES: u32 = 0x07;

// Commands for data.
const FLUSH: u32 = 0x00;
const WRITE: u32 = 0x01;
const READ: u32 = 0x02;

// What `IDENTIFY` describes.
const NAMESPACE: u32 = 0;
const CONTROLLER: u32 = 1;
const ACTIVE_NAMESPACES: u32 = 2;

const PAGE: usize = 4096;
const ENTRIES: u16 = 16;
/// Largest transfer in one command.
const MAX_BYTES: usize = 64 * 1024;
/// A controller can have thousands of namespaces, but disks have one.
const MAX_NAMESPACES: usize = 16;
/// Far longer than a working disk needs.
const TIMEOUT_MS: u64 = 30_000;

/// Everything that the controller reads or writes. The kernel heap, where this is, is
/// contiguous in physical memory.
#[repr(C, align(4096))]
struct Shared {
    submissions: [[Submission; PAGE / 64]; 2],
    completions: [[[u32; 4]; PAGE / 16]; 2],
    /// The addresses of the pages of `data`, except the first one.
    pages: [u64; PAGE / 8],
    data: [u8; MAX_BYTES],
}

type Submission = [u32; 16];

/// A pair of queues: 0 for administration and 1 for data.
#[derive(Clone, Copy)]
struct Queue {
    tail: u16,
    head: u16,
    /// The controller changes this bit in each round through the queue.
    phase: bool,
}

struct Controller {
    registers: usize,
    /// Bytes from one doorbell to the next.
    doorbell_stride: usize,
    /// How long starting and stopping may take.
    patience_ms: u64,
    max_bytes: usize,
    /// Whether the disk keeps writes in its own memory first.
    has_cache: bool,
    has_interrupts: bool,
    /// It did not answer. It could still change the shared memory at any time.
    is_lost: bool,
    queues: [Queue; 2],
    shared: Box<Shared>,
}

/// A part of the storage that looks like a disk of its own.
struct Namespace {
    controller: Arc<Mutex<Controller>>,
    id: u32,
}

/// Starts a controller, and returns the names of its disks.
pub fn start(device: &pci::PciDevice) -> Result<String, &'static str> {
    let physical = device.memory_bar(0).ok_or("it has no memory")?;
    pci::enable_bus_master(device);
    let registers = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached)
        .map_err(|_| "its memory cannot be mapped")?;
    let mut controller = Controller::new(registers)?;
    match controller.open(device) {
        Ok((model, namespaces)) => {
            crate::println!(
                "NVMe: {}.",
                super::interrupt_name(controller.has_interrupts)
            );
            let number = block::all()
                .iter()
                .filter_map(|disk| match disk.bus {
                    Bus::Nvme { controller, .. } => Some(controller + 1),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            let controller = Arc::new(Mutex::new(Rank::DiskDriver, controller));
            let names: Vec<String> = namespaces
                .into_iter()
                .map(|(id, sectors)| {
                    block::add(Found {
                        bus: Bus::Nvme {
                            controller: number,
                            namespace: id,
                        },
                        sectors,
                        model: model.clone(),
                        identity: None,
                        driver: Box::new(Namespace {
                            controller: controller.clone(),
                            id,
                        }),
                    })
                })
                .collect();
            Ok(names.join(" "))
        }
        Err(error) => {
            if !controller.disable() {
                // It may still use this memory.
                mem::forget(controller);
            }
            Err(error)
        }
    }
}

impl Controller {
    /// Stops a controller, which the firmware may have used, and describes it.
    fn new(registers: usize) -> Result<Self, &'static str> {
        let capabilities = u64::from(read(registers + CAPABILITIES))
            | u64::from(read(registers + CAPABILITIES + 4)) << 32;
        if capabilities == u64::MAX {
            return Err("it does not answer");
        }
        let entries = (capabilities & 0xffff) + 1;
        let doorbell_stride = 4usize << (capabilities >> 32 & 0xf);
        let has_data_commands = capabilities >> 37 & 1 != 0;
        let smallest_page = capabilities >> 48 & 0xf;
        if entries < u64::from(ENTRIES)
            || DOORBELLS + 4 * doorbell_stride > REGISTERS_SIZE
            || !has_data_commands
            || smallest_page != 0
        {
            return Err("it is of an unsupported kind");
        }
        let queue = Queue {
            tail: 0,
            head: 0,
            phase: true,
        };
        let controller = Self {
            registers,
            doorbell_stride,
            // In units of 500 ms, where 0 is not a sensible answer.
            patience_ms: (capabilities >> 24 & 0xff).max(1) * 500,
            max_bytes: MAX_BYTES,
            has_cache: true,
            has_interrupts: false,
            is_lost: false,
            queues: [queue; 2],
            // SAFETY: zeros are valid for all its fields.
            shared: unsafe { Box::<Shared>::new_zeroed().assume_init() },
        };
        match controller.disable() {
            true => Ok(controller),
            false => Err("it does not stop"),
        }
    }

    fn disable(&self) -> bool {
        let configuration = read(self.registers + CONFIGURATION);
        write(self.registers + CONFIGURATION, configuration & !ENABLE);
        sched::poll_until(self.patience_ms, || {
            read(self.registers + STATUS) & READY == 0
        })
    }

    /// Returns the model, and the number and the sectors of each namespace.
    fn open(&mut self, device: &pci::PciDevice) -> Result<(String, Vec<(u32, u64)>), &'static str> {
        let sizes = u32::from(ENTRIES - 1);
        write(self.registers + ADMIN_QUEUE_SIZES, sizes << 16 | sizes);
        write_address(
            self.registers + ADMIN_SUBMISSION,
            address(&raw const self.shared.submissions[0]),
        );
        write_address(
            self.registers + ADMIN_COMPLETION,
            address(&raw const self.shared.completions[0]),
        );
        fence(Ordering::SeqCst);
        write(self.registers + CONFIGURATION, ENTRY_SIZES | ENABLE);
        let status = || read(self.registers + STATUS);
        if !sched::poll_until(self.patience_ms, || status() & (READY | FATAL) != 0)
            || status() & FATAL != 0
        {
            return Err("it does not start");
        }

        self.identify(CONTROLLER, 0)
            .map_err(|_| "it does not say what it is")?;
        let model: String = self.shared.data[24..64]
            .iter()
            .map(|byte| char::from(*byte))
            .filter(|letter| letter.is_ascii_graphic() || *letter == ' ')
            .collect();
        // The largest transfer in pages, as a power of two. 0 means no limit.
        if let pages @ 1..=3 = self.shared.data[77] {
            self.max_bytes = PAGE << pages;
        }
        self.has_cache = self.shared.data[525] & 1 != 0;
        let count = u32_at(&self.shared.data, 516);

        self.has_interrupts = device.enable_messages(|| sched::notify(Event::Disk));
        self.create_queues()
            .map_err(|_| "it does not accept a queue for data")?;

        // Old controllers do not have the list, but number the namespaces from 1.
        let ids: Vec<u32> = match self.identify(ACTIVE_NAMESPACES, 0) {
            Ok(()) => (0..MAX_NAMESPACES)
                .map(|index| u32_at(&self.shared.data, index * 4))
                .take_while(|id| *id != 0)
                .collect(),
            Err(_) => (1..=count.min(MAX_NAMESPACES as u32)).collect(),
        };
        let mut namespaces = vec![];
        for id in ids {
            match self.size_of_namespace(id) {
                Ok(0) => {}
                Ok(sectors) => namespaces.push((id, sectors)),
                Err(error) => crate::println!("NVMe namespace {}: {}.", id, error),
            }
        }
        match namespaces.is_empty() {
            true => Err("it has no storage that can be used"),
            false => Ok((String::from(model.trim()), namespaces)),
        }
    }

    fn create_queues(&mut self) -> Result<(), BlockError> {
        // One pair, counted from 0.
        self.administrate([SET_FEATURES, 0, FEATURE_QUEUES, 0], 0)?;
        let size = u32::from(ENTRIES - 1) << 16 | 1;
        const CONTIGUOUS: u32 = 1 << 0;
        const INTERRUPTS: u32 = 1 << 1;
        let options = CONTIGUOUS | if self.has_interrupts { INTERRUPTS } else { 0 };
        let completions = address(&raw const self.shared.completions[1]);
        self.administrate([CREATE_COMPLETION_QUEUE, 0, size, options], completions)?;
        let submissions = address(&raw const self.shared.submissions[1]);
        // Its answers go to queue 1.
        let options = CONTIGUOUS | 1 << 16;
        self.administrate([CREATE_SUBMISSION_QUEUE, 0, size, options], submissions)
    }

    /// Fills the first page of `data`.
    fn identify(&mut self, what: u32, namespace: u32) -> Result<(), BlockError> {
        self.shared.data[..PAGE].fill(0);
        let data = address(&raw const self.shared.data);
        self.administrate([IDENTIFY, namespace, what, 0], data)
    }

    fn size_of_namespace(&mut self, id: u32) -> Result<u64, &'static str> {
        self.identify(NAMESPACE, id)
            .map_err(|_| "it does not say how large it is")?;
        let data = &self.shared.data;
        let sectors = u64::from(u32_at(data, 0)) | u64::from(u32_at(data, 4)) << 32;
        // The format in use, and what it means.
        let format = usize::from(data[26] & 0xf);
        let format = u32_at(data, 128 + format * 4);
        let extra_bytes = format & 0xffff;
        let sector_bits = format >> 16 & 0xff;
        if sectors != 0 && (extra_bytes != 0 || 1u64.checked_shl(sector_bits) != Some(512)) {
            return Err("only sectors of 512 bytes are supported");
        }
        Ok(sectors)
    }

    /// Runs a command of administration: its number, the namespace, two arguments, and
    /// the address of its data.
    fn administrate(&mut self, command: [u32; 4], data: u64) -> Result<(), BlockError> {
        let mut entry = [0; 16];
        [entry[0], entry[1], entry[10], entry[11]] = command;
        [entry[6], entry[7]] = [data as u32, (data >> 32) as u32];
        self.run(0, entry)
    }

    /// Moves `bytes` between a namespace and `data`.
    fn transfer(
        &mut self,
        command: u32,
        namespace: u32,
        sector: u64,
        bytes: usize,
    ) -> Result<(), BlockError> {
        let data = address(&raw const self.shared.data);
        for (index, page) in self.shared.pages[..MAX_BYTES / PAGE - 1]
            .iter_mut()
            .enumerate()
        {
            *page = data + ((index + 1) * PAGE) as u64;
        }
        // The first page, and then the second one, or the list of all others.
        let second = match bytes.div_ceil(PAGE) {
            0 | 1 => 0,
            2 => data + PAGE as u64,
            _ => address(&raw const self.shared.pages),
        };
        let mut entry = [0; 16];
        entry[0] = command;
        entry[1] = namespace;
        [entry[6], entry[7]] = [data as u32, (data >> 32) as u32];
        [entry[8], entry[9]] = [second as u32, (second >> 32) as u32];
        [entry[10], entry[11]] = [sector as u32, (sector >> 32) as u32];
        entry[12] = (bytes / SECTOR) as u32 - 1;
        self.run(1, entry)
    }

    /// Runs one command, and waits for its answer.
    fn run(&mut self, index: usize, mut entry: Submission) -> Result<(), BlockError> {
        if self.is_lost {
            return Err(BlockError::IoError);
        }
        let queue = self.queues[index];
        // The number of the command is its position in the queue.
        entry[0] |= u32::from(queue.tail) << 16;
        let place = &raw mut self.shared.submissions[index][usize::from(queue.tail)];
        // SAFETY: a valid entry, which the controller does not read yet.
        unsafe { place.write_volatile(entry) };
        let tail = (queue.tail + 1) % ENTRIES;
        self.queues[index].tail = tail;
        fence(Ordering::SeqCst);
        self.ring(index * 2, tail);

        let answer = &raw const self.shared.completions[index][usize::from(queue.head)];
        // SAFETY: a valid entry, of which the controller writes this word last.
        let state = || unsafe { (&raw const (*answer)[3]).read_volatile() };
        let is_done = || (state() >> 16 & 1 != 0) == queue.phase;
        // The queue for administration works before there are interrupts.
        let has_interrupts = self.has_interrupts && index != 0;
        if !sched::wait_for_disk(TIMEOUT_MS, has_interrupts, is_done) {
            crate::println!("NVMe: no answer to command {:#x}.", entry[0] & 0xff);
            self.is_lost = true;
            return Err(BlockError::IoError);
        }
        fence(Ordering::SeqCst);
        let state = state();
        let head = (queue.head + 1) % ENTRIES;
        self.queues[index].head = head;
        if head == 0 {
            self.queues[index].phase = !queue.phase;
        }
        self.ring(index * 2 + 1, head);
        // The kind of the error, and its number.
        match state >> 17 & 0x7ff {
            0 => Ok(()),
            error => {
                crate::println!(
                    "NVMe command {:#x} failed: error {:#x}.",
                    entry[0] & 0xff,
                    error
                );
                Err(BlockError::IoError)
            }
        }
    }

    /// Tells the controller how far a queue is.
    fn ring(&self, doorbell: usize, position: u16) {
        write(
            self.registers + DOORBELLS + doorbell * self.doorbell_stride,
            position.into(),
        );
    }
}

impl block::Driver for Namespace {
    fn read(&mut self, sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        let mut controller = self.controller.lock();
        let size = controller.max_bytes;
        for (index, chunk) in output.chunks_mut(size).enumerate() {
            let first = sector + (index * size / SECTOR) as u64;
            controller.transfer(READ, self.id, first, chunk.len())?;
            chunk.copy_from_slice(&controller.shared.data[..chunk.len()]);
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, input: &[u8]) -> Result<(), BlockError> {
        let mut controller = self.controller.lock();
        let size = controller.max_bytes;
        for (index, chunk) in input.chunks(size).enumerate() {
            let first = sector + (index * size / SECTOR) as u64;
            controller.shared.data[..chunk.len()].copy_from_slice(chunk);
            controller.transfer(WRITE, self.id, first, chunk.len())?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        let mut controller = self.controller.lock();
        if !controller.has_cache {
            return Ok(());
        }
        let mut entry = [0; 16];
        entry[0] = FLUSH;
        entry[1] = self.id;
        controller.run(1, entry)
    }

    fn stop(&mut self) {
        let mut controller = self.controller.lock();
        if controller.is_lost {
            return;
        }
        // Nothing works after this, also not for its other namespaces.
        controller.is_lost = true;
        let registers = controller.registers;
        let configuration = read(registers + CONFIGURATION);
        write(registers + CONFIGURATION, configuration | SHUT_DOWN);
        sched::poll_until(controller.patience_ms, || {
            read(registers + STATUS) & SHUTDOWN_STATE == SHUTDOWN_DONE
        });
    }
}

/// Where the controller finds something.
fn address<T>(place: *const T) -> u64 {
    virt_to_phys(place as usize) as u64
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    (0..4).fold(0, |value, i| value | u32::from(bytes[at + i]) << (8 * i))
}

fn read(address: usize) -> u32 {
    // SAFETY: only called for the mapped registers of a controller.
    unsafe { ptr::read_volatile(address as *const u32) }
}

fn write(address: usize, value: u32) {
    // SAFETY: as above.
    unsafe { ptr::write_volatile(address as *mut u32, value) };
}

fn write_address(register: usize, address: u64) {
    write(register, address as u32);
    write(register + 4, (address >> 32) as u32);
}
