//! Driver for xHCI, the USB controller of every modern PC. It knows the registers, commands,
//! and events. What is plugged in is up to `hub` and `device`. Section numbers refer to the
//! xHCI specification 1.2.

use alloc::{sync::Arc, vec::Vec};
use core::{
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    Error, Result,
    pipe::{Pipe, Pipes, Ring, SharedPage},
};
use crate::{
    arch::x86_64::tsc,
    drivers::pci::{self, PciDevice},
    memory::paging::{self, DeviceMemory},
    sched::{self, Event},
    sync::{
        mutex::{Mutex, MutexGuard, Rank},
        spinlock::SpinLock,
    },
};

/// Enough for the registers of known controllers.
const REGISTERS_SIZE: usize = 0x1_0000;

// Operational registers (5.4).
const USB_COMMAND: usize = 0x00;
const USB_STATUS: usize = 0x04;
const PAGE_SIZE: usize = 0x08;
const COMMAND_RING: usize = 0x18;
const CONTEXT_ARRAY: usize = 0x30;
const CONFIGURE: usize = 0x38;
const PORTS: usize = 0x400;
const RUN: u32 = 1 << 0;
const RESET: u32 = 1 << 1;
const HALTED: u32 = 1 << 0;
const NOT_READY: u32 = 1 << 11;
/// In the command: the controller may interrupt. In the status: it has.
const INTERRUPTS: u32 = 1 << 2;
const EVENT_INTERRUPT: u32 = 1 << 3;

// Interrupter 0 (5.5.2), relative to the runtime registers.
const INTERRUPT_MANAGEMENT: usize = 0x20;
const INTERRUPT_PENDING: u32 = 1 << 0;
const INTERRUPT_ENABLE: u32 = 1 << 1;
/// The shortest time between two, in units of 250 ns.
const INTERRUPT_PAUSE: usize = 0x24;
const EVENT_TABLE_SIZE: usize = 0x28;
const EVENT_TABLE: usize = 0x30;
const EVENT_DEQUEUE: usize = 0x38;
const EVENT_HANDLER_BUSY: u32 = 1 << 3;

// Port status and control (5.4.8).
const PORT_CONNECTED: u32 = 1 << 0;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_POWER: u32 = 1 << 9;
const PORT_CONNECT_CHANGE: u32 = 1 << 17;
const PORT_RESET_CHANGE: u32 = 1 << 21;
const PORT_CHANGES: u32 = 0x00fe_0000;
/// For USB 3, when the usual reset does not help.
const PORT_WARM_RESET: u32 = 1 << 31;
/// Bits that keep their value when written back. Others act when written as 1.
const PORT_KEEP: u32 = PORT_POWER | 0b11 << 14 | 0b111 << 25;

// Extended capabilities (7).
const CAPABILITY_LEGACY: u32 = 1;
const CAPABILITY_PROTOCOL: u32 = 2;
const FIRMWARE_OWNS: u32 = 1 << 16;
const SYSTEM_OWNS: u32 = 1 << 24;
const LEGACY_SMI_RESERVED: u32 = 0x7 << 1 | 0xff << 5 | 0x7 << 17;
const LEGACY_SMI_EVENTS: u32 = 0x7 << 29;

// Commands and events (6.4.6).
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_ENDPOINT: u32 = 12;
const TRB_EVALUATE_CONTEXT: u32 = 13;
const TRB_RESET_ENDPOINT: u32 = 14;
const TRB_STOP_ENDPOINT: u32 = 15;
const TRB_SET_DEQUEUE: u32 = 16;
const EVENT_TRANSFER: u32 = 32;
const EVENT_COMMAND: u32 = 33;
const EVENT_PORT: u32 = 34;
const CYCLE: u32 = 1 << 0;
const CODE_SUCCESS: u32 = 1;
/// Longer than any command should need.
const COMMAND_LIMIT_MS: u64 = 5_000;

/// Contacts bounce while a plug goes in.
pub const SETTLE_MS: u64 = 100;

pub type Trb = [u32; 4];

fn trb_type(trb: &Trb) -> u32 {
    trb[3] >> 10 & 0x3f
}

fn completion_code(event: &Trb) -> u32 {
    event[2] >> 24
}

/// A connector of the computer. One of USB 3 has two of these.
#[derive(Clone, Copy)]
pub struct Port {
    pub number: u8,
    /// Whether it is for USB 3.
    pub is_fast: bool,
}

struct Events {
    page: SharedPage,
    next: usize,
    cycle: u32,
}

/// What only one thread at a time can use.
pub struct Commands {
    ring: Ring,
    /// What a command says about a device and its endpoints.
    pub input: SharedPage,
}

pub struct Controller {
    /// Counted from 1, as on Linux.
    pub bus: usize,
    operational: usize,
    runtime: usize,
    doorbells: usize,
    /// Words per context: 8 or 16.
    pub context_words: usize,
    pub ports: Vec<Port>,
    events: SpinLock<Events>,
    commands: Mutex<Commands>,
    /// What the last command gave.
    answer: SpinLock<Option<Trb>>,
    answered: Event,
    /// Where the states of all devices are.
    contexts: SpinLock<SharedPage>,
    pipes: SpinLock<Pipes>,
    has_port_change: AtomicBool,
    pub has_interrupts: bool,
    has_failed: AtomicBool,
    /// Memory that only the controller uses.
    _others: Vec<SharedPage>,
}

impl Controller {
    pub fn start(pci: &PciDevice, bus: usize) -> core::result::Result<Self, &'static str> {
        let physical = pci.memory_bar(0).ok_or("it has no registers")?;
        pci::enable_bus_master(pci);
        let base = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached)
            .map_err(|_| "its registers cannot be mapped")?;

        let operational = base + (read(base) & 0xff) as usize;
        let structure = read(base + 0x04);
        let structure_2 = read(base + 0x08);
        let capabilities = read(base + 0x10);
        let doorbells = base + (read(base + 0x14) & !0x3) as usize;
        let runtime = base + (read(base + 0x18) & !0x1f) as usize;
        let slots = structure & 0xff;
        let port_count = (structure >> 24) as u8;
        let end = base + REGISTERS_SIZE;
        if doorbells + 4 * 256 > end || runtime + 0x40 > end {
            return Err("its registers are somewhere else");
        }

        let extended = base + (capabilities >> 16) as usize * 4;
        let has_extended = capabilities >> 16 != 0;
        let mut ports = Vec::new();
        let mut protocols = false;
        if has_extended {
            each_capability(extended, end, |id, address| match id {
                CAPABILITY_LEGACY => take_from_firmware(address),
                CAPABILITY_PROTOCOL => {
                    protocols = true;
                    let range = read(address + 8);
                    let first = range & 0xff;
                    let is_fast = read(address) >> 24 == 3;
                    ports.extend((first..first + (range >> 8 & 0xff)).map(|port| Port {
                        number: port as u8,
                        is_fast,
                    }));
                }
                _ => {}
            });
        }
        if !protocols {
            ports.extend((1..=port_count).map(|number| Port {
                number,
                is_fast: false,
            }));
        }
        ports.retain(|port: &Port| (1..=port_count).contains(&port.number));

        write(
            operational + USB_COMMAND,
            read(operational + USB_COMMAND) & !RUN,
        );
        if !wait_ms(100, || read(operational + USB_STATUS) & HALTED != 0) {
            return Err("it does not stop");
        }
        write(operational + USB_COMMAND, RESET);
        // Some controllers must not be accessed right after a reset.
        tsc::delay_us(1_000);
        if !wait_ms(1_000, || {
            read(operational + USB_COMMAND) & RESET == 0
                && read(operational + USB_STATUS) & NOT_READY == 0
        }) {
            return Err("it does not reset");
        }
        if read(operational + PAGE_SIZE) & 1 == 0 {
            return Err("it does not support 4 KiB pages");
        }

        // Memory for the controller's own use (4.20).
        let mut contexts = SharedPage::new();
        let scratch_count = (structure_2 >> 21 & 0x1f) << 5 | structure_2 >> 27;
        let mut scratchpad = Vec::new();
        if scratch_count > 0 {
            if scratch_count as usize > SharedPage::WORDS / 2 {
                return Err("it needs too much memory");
            }
            let mut table = SharedPage::new();
            for index in 0..scratch_count as usize {
                let page = SharedPage::new();
                table.write(index * 2, page.physical());
                scratchpad.push(page);
            }
            contexts.write(0, table.physical());
            scratchpad.push(table);
        }

        let events = SharedPage::new();
        let mut event_table = SharedPage::new();
        event_table.write_all(0, &[events.physical(), 0, SharedPage::WORDS as u32 / 4, 0]);

        write(operational + CONFIGURE, slots);
        write_address(operational + CONTEXT_ARRAY, contexts.physical());
        let commands = Ring::new();
        write_address(operational + COMMAND_RING, commands.start());
        write(runtime + EVENT_TABLE_SIZE, 1);
        write_address(runtime + EVENT_DEQUEUE, events.physical());
        write_address(runtime + EVENT_TABLE, event_table.physical());
        scratchpad.push(event_table);
        let has_interrupts = pci.enable_messages(super::interrupt);
        if has_interrupts {
            write(runtime + INTERRUPT_PAUSE, 1_000);
            write(
                runtime + INTERRUPT_MANAGEMENT,
                INTERRUPT_PENDING | INTERRUPT_ENABLE,
            );
            write(operational + USB_COMMAND, INTERRUPTS);
        }
        let controller = Self {
            bus,
            operational,
            runtime,
            doorbells,
            context_words: if capabilities & 1 << 2 != 0 { 16 } else { 8 },
            ports,
            events: SpinLock::new(Events {
                page: events,
                next: 0,
                cycle: CYCLE,
            }),
            commands: Mutex::new(
                Rank::UsbCommand,
                Commands {
                    ring: commands,
                    input: SharedPage::new(),
                },
            ),
            answer: SpinLock::new(None),
            answered: Event::Special(crate::fs::special::new_id()),
            contexts: SpinLock::new(contexts),
            pipes: SpinLock::new(Vec::new()),
            has_port_change: AtomicBool::new(false),
            has_interrupts,
            has_failed: AtomicBool::new(false),
            _others: scratchpad,
        };
        write(
            operational + USB_COMMAND,
            read(operational + USB_COMMAND) | RUN,
        );
        if !wait_ms(100, || read(operational + USB_STATUS) & HALTED == 0) {
            controller.stop();
            return Err("it does not start");
        }

        for port in &controller.ports {
            controller.write_port(port.number, PORT_POWER);
        }
        Ok(controller)
    }

    /// Stops the controller for good, so that its memory can be freed.
    pub fn stop(&self) {
        write(self.operational + USB_COMMAND, 0);
        wait_ms(100, || read(self.operational + USB_STATUS) & HALTED != 0);
    }

    pub fn has_failed(&self) -> bool {
        self.has_failed.load(Ordering::Relaxed)
    }

    // Events

    /// Handles all events that are there. Only one thread at a time may call this.
    pub fn poll(&self) {
        // Before the events, so that the next one gives an interrupt.
        write(self.operational + USB_STATUS, EVENT_INTERRUPT);
        while let Some(event) = self.next_event() {
            match trb_type(&event) {
                EVENT_TRANSFER => {
                    let (slot, index) = ((event[3] >> 24) as u8, event[3] >> 16 & 0x1f);
                    let pipe = self
                        .pipes
                        .lock()
                        .iter()
                        .find(|pipe| pipe.slot == slot && pipe.index == index)
                        .cloned();
                    if let Some(pipe) = pipe {
                        pipe.handle(&event);
                    }
                }
                EVENT_COMMAND => {
                    *self.answer.lock() = Some(event);
                    sched::notify(self.answered);
                }
                EVENT_PORT => {
                    self.has_port_change.store(true, Ordering::Release);
                    super::hub::wake();
                }
                _ => {}
            }
        }
    }

    fn next_event(&self) -> Option<Trb> {
        let mut events = self.events.lock();
        let at = events.next * 4;
        let control = events.page.read(at + 3);
        if control & CYCLE != events.cycle {
            return None;
        }
        let [first, second, third] = [0, 1, 2].map(|word| events.page.read(at + word));
        events.next += 1;
        if events.next == SharedPage::WORDS / 4 {
            events.next = 0;
            events.cycle ^= CYCLE;
        }
        let next = events.page.physical() + events.next as u32 * 16;
        write_address(self.runtime + EVENT_DEQUEUE, next | EVENT_HANDLER_BUSY);
        Some([first, second, third, control])
    }

    /// Waits until `check` returns something. Before threads run, this looks for events.
    pub fn wait<T>(
        &self,
        event: Event,
        limit_ms: u64,
        mut check: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let end = crate::time::uptime_nanos() + limit_ms * 1_000_000;
        if sched::can_sleep() {
            return sched::wait_without_signals(&[event], Some(end), check).ok();
        }
        while crate::time::uptime_nanos() < end {
            self.poll();
            if let Some(result) = check() {
                return Some(result);
            }
            tsc::delay_us(10);
        }
        None
    }

    /// Whether a port of the computer has changed since the last call.
    pub fn take_port_change(&self) -> bool {
        self.has_port_change.swap(false, Ordering::Acquire)
    }

    // Commands

    pub fn commands(&self) -> MutexGuard<'_, Commands> {
        self.commands.lock()
    }

    /// Runs a command and returns the slot that the answer names.
    fn command(&self, commands: &mut Commands, parameter: u32, control: u32) -> Result<u8> {
        if self.has_failed() {
            return Err(Error::Gone);
        }
        *self.answer.lock() = None;
        let address = commands.ring.push([parameter, 0, 0, control]);
        write(self.doorbells, 0);
        let answer = self.wait(self.answered, COMMAND_LIMIT_MS, || {
            let mut answer = self.answer.lock();
            answer.take_if(|answer| answer[0] == address)
        });
        let Some(answer) = answer else {
            // Without this, every later command would wait again.
            self.has_failed.store(true, Ordering::Relaxed);
            crate::println!("USB controller {} stopped answering.", self.bus);
            return Err(Error::TimedOut);
        };
        if completion_code(&answer) != CODE_SUCCESS {
            return Err(Error::Refused);
        }
        Ok((answer[3] >> 24) as u8)
    }

    /// Finds a number for a new device, whose state the controller keeps in `context`.
    pub fn enable_slot(&self, context: &SharedPage) -> Result<u8> {
        let slot = self.command(&mut self.commands(), 0, TRB_ENABLE_SLOT << 10)?;
        let at = usize::from(slot) * 2;
        self.contexts.lock().write(at, context.physical());
        Ok(slot)
    }

    /// Returns whether the controller does not use the memory of the device any more.
    pub fn disable_slot(&self, slot: u8) -> bool {
        let control = TRB_DISABLE_SLOT << 10 | u32::from(slot) << 24;
        let is_done = self.command(&mut self.commands(), 0, control).is_ok();
        if is_done {
            self.contexts.lock().write(usize::from(slot) * 2, 0);
        }
        is_done
    }

    fn device_command(&self, commands: &mut Commands, slot: u8, command: u32) -> Result<()> {
        let input = commands.input.physical();
        self.command(commands, input, command << 10 | u32::from(slot) << 24)
            .map(drop)
    }

    // These take what they need from `Commands::input`.

    pub fn set_address(&self, commands: &mut Commands, slot: u8) -> Result<()> {
        self.device_command(commands, slot, TRB_ADDRESS_DEVICE)
    }

    pub fn change_device(&self, commands: &mut Commands, slot: u8) -> Result<()> {
        self.device_command(commands, slot, TRB_EVALUATE_CONTEXT)
    }

    pub fn change_endpoints(&self, commands: &mut Commands, slot: u8) -> Result<()> {
        self.device_command(commands, slot, TRB_CONFIGURE_ENDPOINT)
    }

    /// Makes a pipe usable again that has halted, or that somebody gave up waiting for. All its
    /// transfers are lost (4.6.8, 4.6.9).
    pub fn restart_pipe(&self, pipe: &Pipe) -> Result<()> {
        let target = pipe.index << 16 | u32::from(pipe.slot) << 24;
        let commands = &mut *self.commands();
        let command = if pipe.is_halted() {
            TRB_RESET_ENDPOINT
        } else {
            TRB_STOP_ENDPOINT
        };
        // It fails if the pipe is in another state than expected, and then the next one tells.
        let _ = self.command(commands, 0, command << 10 | target);
        // The old requests must stay until the controller has a new place.
        let start = pipe.restart();
        self.command(commands, start, TRB_SET_DEQUEUE << 10 | target)
            .map(drop)
    }

    // Pipes

    /// Where to announce new transfers for a device.
    pub fn doorbell(&self, slot: u8) -> usize {
        self.doorbells + usize::from(slot) * 4
    }

    pub fn add_pipe(&self, pipe: Arc<Pipe>) {
        self.pipes.lock().push(pipe);
    }

    /// Forgets the pipes of a device, and returns them.
    pub fn remove_pipes(&self, slot: u8) -> Pipes {
        let mut pipes = self.pipes.lock();
        pipes.extract_if(.., |pipe| pipe.slot == slot).collect()
    }

    // Ports of the computer

    fn port_register(&self, port: u8) -> usize {
        self.operational + PORTS + (usize::from(port) - 1) * 0x10
    }

    fn read_port(&self, port: u8) -> u32 {
        read(self.port_register(port))
    }

    fn write_port(&self, port: u8, action: u32) {
        let value = self.read_port(port) & PORT_KEEP | action;
        write(self.port_register(port), value);
    }

    /// Whether something was plugged in or out.
    pub fn has_changed(&self, port: Port) -> bool {
        self.read_port(port.number) & PORT_CONNECT_CHANGE != 0
    }

    pub fn is_connected(&self, port: Port) -> bool {
        self.read_port(port.number) & PORT_CONNECTED != 0
    }

    /// Forgets what has changed at a port.
    pub fn clear_changes(&self, port: Port) {
        self.write_port(port.number, PORT_CHANGES);
    }

    /// Resets the device at a port, and returns its speed.
    pub fn reset_port(&self, port: Port) -> Option<u8> {
        let Port { number, is_fast } = port;
        let is_ready = || self.read_port(number) & (PORT_ENABLED | PORT_RESET) == PORT_ENABLED;
        // The ports of USB 3 do this by themselves.
        let is_done = is_fast && wait_ms(200, is_ready);
        if !is_done {
            let action = if is_fast { PORT_WARM_RESET } else { PORT_RESET };
            self.write_port(number, action);
            wait_ms(500, || self.read_port(number) & PORT_RESET_CHANGE != 0);
        }
        self.clear_changes(port);
        delay_ms(10);
        let status = self.read_port(number);
        (status & PORT_ENABLED != 0).then_some((status >> 10 & 0xf) as u8)
    }
}

fn each_capability(mut address: usize, end: usize, mut visit: impl FnMut(u32, usize)) {
    while address + 16 <= end {
        let header = read(address);
        visit(header & 0xff, address);
        let next = (header >> 8 & 0xff) as usize * 4;
        if next == 0 {
            return;
        }
        address += next;
    }
}

/// Takes the controller from the firmware, which may use it to imitate a PS/2
/// keyboard.
fn take_from_firmware(address: usize) {
    write(address, read(address) | SYSTEM_OWNS);
    if !wait_ms(1_000, || read(address) & FIRMWARE_OWNS == 0) {
        crate::println!("USB: the firmware did not release the controller.");
        write(address, read(address) & !FIRMWARE_OWNS);
    }
    // No more calls into the firmware for USB events.
    write(
        address + 4,
        read(address + 4) & LEGACY_SMI_RESERVED | LEGACY_SMI_EVENTS,
    );
}

/// Lets others run meanwhile, except during the boot.
pub fn wait_ms(limit: u64, mut is_done: impl FnMut() -> bool) -> bool {
    let end = crate::time::uptime_nanos() + limit * 1_000_000;
    while crate::time::uptime_nanos() < end {
        if is_done() {
            return true;
        }
        if sched::can_sleep() {
            sched::pause(100_000);
        } else {
            tsc::delay_us(10);
        }
    }
    is_done()
}

pub fn delay_ms(millis: u64) {
    if sched::can_sleep() {
        sched::pause(millis * 1_000_000);
    } else {
        tsc::delay_us(millis * 1_000);
    }
}

fn read(address: usize) -> u32 {
    // SAFETY: `Controller::start` mapped the registers, and `address` is one of them.
    unsafe { ptr::read_volatile(address as *const u32) }
}

fn write(address: usize, value: u32) {
    // SAFETY: as in `read`.
    unsafe { ptr::write_volatile(address as *mut u32, value) };
}

/// Writes a 64-bit address register, low half first.
fn write_address(register: usize, value: u32) {
    write(register, value);
    write(register + 4, 0);
}
