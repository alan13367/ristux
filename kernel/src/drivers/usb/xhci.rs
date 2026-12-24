//! Driver for xHCI, the USB controller of every modern PC. It only looks for
//! keyboards and the hubs in front of them, so it uses just the USB 2 side of
//! each connector. Section numbers refer to the xHCI specification 1.2.

use alloc::{boxed::Box, vec::Vec};
use core::{mem, ptr};

use super::keyboard::Keyboard;
use crate::{
    arch::x86_64::tsc,
    drivers::pci::{self, PciDevice},
    memory::paging::{self, DeviceMemory, virt_to_phys},
    sched,
};

type Result<T> = core::result::Result<T, &'static str>;

/// Enough for the registers of known controllers.
const REGISTERS_SIZE: usize = 0x1_0000;
const PAGE_WORDS: usize = 1024;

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
/// Bits that keep their value when written back. Others act when written as 1.
const PORT_KEEP: u32 = PORT_POWER | 0b11 << 14 | 0b111 << 25;

// Extended capabilities (7).
const CAPABILITY_LEGACY: u32 = 1;
const CAPABILITY_PROTOCOL: u32 = 2;
const FIRMWARE_OWNS: u32 = 1 << 16;
const SYSTEM_OWNS: u32 = 1 << 24;
const LEGACY_SMI_RESERVED: u32 = 0x7 << 1 | 0xff << 5 | 0x7 << 17;
const LEGACY_SMI_EVENTS: u32 = 0x7 << 29;

// Transfer request blocks (6.4.6).
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_ENDPOINT: u32 = 12;
const TRB_EVALUATE_CONTEXT: u32 = 13;
const TRB_RESET_ENDPOINT: u32 = 14;
const TRB_SET_DEQUEUE: u32 = 16;
const EVENT_TRANSFER: u32 = 32;
const EVENT_COMMAND: u32 = 33;
const EVENT_PORT: u32 = 34;
const CYCLE: u32 = 1 << 0;
const TOGGLE_CYCLE: u32 = 1 << 1;
const INTERRUPT_ON_SHORT: u32 = 1 << 2;
const INTERRUPT_ON_COMPLETION: u32 = 1 << 5;
const IMMEDIATE_DATA: u32 = 1 << 6;
const DIRECTION_IN: u32 = 1 << 16;
const SETUP_HAS_INPUT: u32 = 3 << 16;
const CODE_SUCCESS: u32 = 1;
const CODE_SHORT: u32 = 13;

const ENDPOINT_CONTROL: u32 = 4;
const ENDPOINT_INTERRUPT_IN: u32 = 7;
/// Device context index of the control endpoint.
const CONTROL: u32 = 1;

const FULL_SPEED: u8 = 1;
const LOW_SPEED: u8 = 2;
const HIGH_SPEED: u8 = 3;

// Standard, HID and hub requests: request type and request.
const GET_DESCRIPTOR: (u8, u8) = (0x80, 6);
const SET_CONFIGURATION: (u8, u8) = (0x00, 9);
const HID_SET_IDLE: (u8, u8) = (0x21, 10);
const HID_SET_PROTOCOL: (u8, u8) = (0x21, 11);
const HUB_GET_DESCRIPTOR: (u8, u8) = (0xa0, 6);
const HUB_PORT_STATUS: (u8, u8) = (0xa3, 0);
const HUB_CLEAR_FEATURE: (u8, u8) = (0x23, 1);
const HUB_SET_FEATURE: (u8, u8) = (0x23, 3);
const DESCRIPTOR_DEVICE: u16 = 0x0100;
const DESCRIPTOR_CONFIGURATION: u16 = 0x0200;
const DESCRIPTOR_HUB: u16 = 0x2900;
const HUB_FEATURE_RESET: u16 = 4;
const HUB_FEATURE_POWER: u16 = 8;
const HUB_FEATURE_CONNECT_CHANGE: u16 = 16;
const HUB_CONNECTED: u32 = 1 << 0;
const HUB_LOW_SPEED: u32 = 1 << 9;
const HUB_HIGH_SPEED: u32 = 1 << 10;
const HUB_CONNECT_CHANGE: u32 = 1 << 16;
const HUB_RESET_CHANGE: u32 = 1 << 20;
const CLASS_HUB: u8 = 9;
/// HID, boot interface, keyboard.
const KEYBOARD_INTERFACE: [u8; 3] = [3, 1, 1];

/// Largest report read from an interrupt endpoint.
const REPORT_SIZE: usize = 64;
/// Reports a keyboard can deliver while the kernel is busy, two per key stroke.
/// Must stay below the size of the rings.
const KEYBOARD_REPORTS: usize = 240;
const HUB_REPORTS: usize = 2;
/// Contacts bounce while a plug goes in.
const SETTLE_MS: u64 = 100;
const MAX_HUB_DEPTH: u8 = 5;
const SETUP_ATTEMPTS: usize = 3;
/// Endpoint errors in a row before a device is given up.
const MAX_ERRORS: u8 = 8;

/// A page shared with the controller. Heap memory is physically contiguous and
/// lies below 4 GiB, which every controller can address.
#[repr(C, align(4096))]
struct Page([u32; PAGE_WORDS]);

struct SharedPage(Box<Page>);

impl SharedPage {
    fn new() -> Self {
        Self(unsafe { Box::<Page>::new_zeroed().assume_init() })
    }

    fn physical(&self) -> u32 {
        virt_to_phys(&raw const *self.0 as usize) as u32
    }

    fn read(&self, word: usize) -> u32 {
        unsafe { ptr::read_volatile(&raw const self.0.0[word]) }
    }

    fn write(&mut self, word: usize, value: u32) {
        unsafe { ptr::write_volatile(&raw mut self.0.0[word], value) };
    }

    fn write_all(&mut self, word: usize, values: &[u32]) {
        for (index, value) in values.iter().enumerate() {
            self.write(word + index, *value);
        }
    }

    fn clear(&mut self) {
        for word in 0..PAGE_WORDS {
            self.write(word, 0);
        }
    }

    fn bytes<const N: usize>(&self, start: usize) -> [u8; N] {
        core::array::from_fn(|index| {
            let at = start + index;
            self.read(at / 4).to_le_bytes()[at % 4]
        })
    }
}

type Trb = [u32; 4];

fn trb_type(trb: &Trb) -> u32 {
    trb[3] >> 10 & 0x3f
}

fn completion_code(event: &Trb) -> u32 {
    event[2] >> 24
}

/// A queue of requests to the controller (4.9.2).
struct Ring {
    page: SharedPage,
    next: usize,
    cycle: u32,
}

impl Ring {
    /// The last entry links back to the first.
    const ENTRIES: usize = PAGE_WORDS / 4 - 1;

    fn new() -> Self {
        Self {
            page: SharedPage::new(),
            next: 0,
            cycle: CYCLE,
        }
    }

    fn reset(&mut self) {
        self.page.clear();
        self.next = 0;
        self.cycle = CYCLE;
    }

    /// Where the controller starts, with the first cycle state.
    fn start(&self) -> u32 {
        self.page.physical() | CYCLE
    }

    /// Adds a request and returns its physical address.
    fn push(&mut self, trb: Trb) -> u32 {
        let entry = self.next;
        self.put(entry, trb);
        self.next += 1;
        if self.next == Self::ENTRIES {
            let link = [self.page.physical(), 0, 0, TRB_LINK << 10 | TOGGLE_CYCLE];
            self.put(Self::ENTRIES, link);
            self.next = 0;
            self.cycle ^= CYCLE;
        }
        self.page.physical() + entry as u32 * 16
    }

    fn put(&mut self, entry: usize, trb: Trb) {
        // The cycle bit hands the entry over, so it comes last.
        self.page.write_all(entry * 4, &trb[..3]);
        self.page.write(entry * 4 + 3, trb[3] | self.cycle);
    }
}

/// An interrupt endpoint that delivers reports. Entry `n` of the ring uses
/// report buffer `n`.
struct Pipe {
    endpoint: u32,
    ring: Ring,
    buffers: Vec<SharedPage>,
    report_size: usize,
    reports: usize,
    errors: u8,
    halted: bool,
}

impl Pipe {
    fn new(endpoint: u32, max_packet: usize, reports: usize) -> Self {
        let pages = (Ring::ENTRIES * REPORT_SIZE).div_ceil(4096);
        Self {
            endpoint,
            ring: Ring::new(),
            buffers: (0..pages).map(|_| SharedPage::new()).collect(),
            report_size: max_packet.min(REPORT_SIZE),
            reports,
            errors: 0,
            halted: false,
        }
    }

    fn queue_report(&mut self) {
        let at = self.ring.next * REPORT_SIZE;
        let buffer = self.buffers[at / 4096].physical() + (at % 4096) as u32;
        self.ring.push([
            buffer,
            0,
            self.report_size as u32,
            TRB_NORMAL << 10 | INTERRUPT_ON_COMPLETION | INTERRUPT_ON_SHORT,
        ]);
    }

    /// The report that a transfer event is about.
    fn report(&self, event: &Trb) -> Option<[u8; 8]> {
        let entry = event[0].checked_sub(self.ring.page.physical())? as usize / 16;
        if entry >= Ring::ENTRIES {
            return None;
        }
        let at = entry * REPORT_SIZE;
        let mut report = self.buffers[at / 4096].bytes(at % 4096);
        let missing = (event[2] & 0x00ff_ffff) as usize;
        let length = self.report_size.saturating_sub(missing);
        report.iter_mut().skip(length).for_each(|byte| *byte = 0);
        Some(report)
    }
}

enum Kind {
    /// Not set up yet, or of no use to us.
    Other,
    Keyboard(Keyboard),
    Hub {
        ports: u8,
        /// When a port reported a change.
        changed_ms: Option<u64>,
    },
}

/// Where a device is plugged in.
#[derive(Clone, Copy)]
struct Location {
    root_port: u8,
    /// Port numbers of the hubs on the way, four bits each (8.9 in USB 3.2).
    route: u32,
    /// Number of hubs on the way.
    depth: u8,
    speed: u8,
    /// Slot and port of the high-speed hub that translates for a slow device.
    translator: Option<(u8, u8)>,
}

struct Device {
    slot: u8,
    location: Location,
    context: SharedPage,
    control: Ring,
    pipe: Option<Pipe>,
    kind: Kind,
}

pub struct Controller {
    operational: usize,
    runtime: usize,
    doorbells: usize,
    /// Words per context: 8 or 16.
    context_words: usize,
    /// USB 2 ports, counted from 1.
    ports: Vec<u8>,
    contexts: SharedPage,
    commands: Ring,
    events: SharedPage,
    event_next: usize,
    event_cycle: u32,
    _event_table: SharedPage,
    _scratchpad: Vec<SharedPage>,
    input: SharedPage,
    data: SharedPage,
    devices: Vec<Device>,
    /// When a port of the computer reported a change.
    changed_ms: Option<u64>,
    /// Scancodes that wait for the next `poll`.
    scancodes: Vec<u8>,
    has_interrupts: bool,
    failed: bool,
}

impl Controller {
    pub fn start(pci: &PciDevice) -> Result<Self> {
        let physical = pci.memory_bar(0).ok_or("no registers")?;
        pci::enable_bus_master(pci);
        let base = paging::map_device(physical, REGISTERS_SIZE, DeviceMemory::Uncached)
            .map_err(|_| "registers cannot be mapped")?;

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
            return Err("unsupported register layout");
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
                    if read(address) >> 24 == 2 {
                        ports.extend((first..first + (range >> 8 & 0xff)).map(|port| port as u8));
                    }
                }
                _ => {}
            });
        }
        if !protocols {
            ports.extend(1..=port_count);
        }
        ports.retain(|port| (1..=port_count).contains(port));

        write(
            operational + USB_COMMAND,
            read(operational + USB_COMMAND) & !RUN,
        );
        if !wait_ms(100, || read(operational + USB_STATUS) & HALTED != 0) {
            return Err("does not stop");
        }
        write(operational + USB_COMMAND, RESET);
        // Some controllers must not be accessed right after a reset.
        tsc::delay_us(1_000);
        if !wait_ms(1_000, || {
            read(operational + USB_COMMAND) & RESET == 0
                && read(operational + USB_STATUS) & NOT_READY == 0
        }) {
            return Err("does not reset");
        }
        if read(operational + PAGE_SIZE) & 1 == 0 {
            return Err("does not support 4 KiB pages");
        }

        // Memory for the controller's own use (4.20).
        let mut contexts = SharedPage::new();
        let scratch_count = (structure_2 >> 21 & 0x1f) << 5 | structure_2 >> 27;
        let mut scratchpad = Vec::new();
        if scratch_count > 0 {
            if scratch_count as usize > PAGE_WORDS / 2 {
                return Err("needs too much memory");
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
        event_table.write_all(0, &[events.physical(), 0, PAGE_WORDS as u32 / 4, 0]);

        let mut controller = Self {
            operational,
            runtime,
            doorbells,
            context_words: if capabilities & 1 << 2 != 0 { 16 } else { 8 },
            ports,
            contexts,
            commands: Ring::new(),
            events,
            event_next: 0,
            event_cycle: CYCLE,
            _event_table: event_table,
            _scratchpad: scratchpad,
            input: SharedPage::new(),
            data: SharedPage::new(),
            devices: Vec::new(),
            changed_ms: None,
            scancodes: Vec::new(),
            has_interrupts: false,
            failed: false,
        };
        write(operational + CONFIGURE, slots);
        write_address(operational + CONTEXT_ARRAY, controller.contexts.physical());
        write_address(operational + COMMAND_RING, controller.commands.start());
        write(runtime + EVENT_TABLE_SIZE, 1);
        write_address(runtime + EVENT_DEQUEUE, controller.events.physical());
        write_address(runtime + EVENT_TABLE, controller._event_table.physical());
        let has_interrupts = pci.enable_messages(crate::drivers::input::wake);
        if has_interrupts {
            write(runtime + INTERRUPT_PAUSE, 1_000);
            write(
                runtime + INTERRUPT_MANAGEMENT,
                INTERRUPT_PENDING | INTERRUPT_ENABLE,
            );
            write(operational + USB_COMMAND, INTERRUPTS);
        }
        controller.has_interrupts = has_interrupts;
        write(
            operational + USB_COMMAND,
            read(operational + USB_COMMAND) | RUN,
        );
        if !wait_ms(100, || read(operational + USB_STATUS) & HALTED == 0) {
            controller.stop();
            return Err("does not start");
        }

        for port in controller.ports.clone() {
            controller.write_port(port, PORT_POWER);
        }
        tsc::delay_us(SETTLE_MS * 1_000);
        for port in controller.ports.clone() {
            controller.set_up_root_port(port);
        }
        if controller.failed {
            controller.stop();
            return Err("does not answer");
        }
        crate::println!(
            "USB controller {:02x}:{:02x}.{}: {} USB 2 port(s), {} keyboard(s), {}.",
            pci.bus,
            pci.slot,
            pci.func,
            controller.ports.len(),
            controller
                .devices
                .iter()
                .filter(|device| matches!(device.kind, Kind::Keyboard(_)))
                .count(),
            crate::drivers::interrupt_name(controller.has_interrupts)
        );
        Ok(controller)
    }

    /// Stops the controller for good, so that its memory can be freed.
    fn stop(&mut self) {
        write(self.operational + USB_COMMAND, 0);
        wait_ms(100, || read(self.operational + USB_STATUS) & HALTED != 0);
    }

    /// Handles key presses and newly connected devices. Returns whether something is going
    /// on that gives no interrupt, so that the next call should come soon.
    pub fn poll(&mut self, scancodes: &mut Vec<u8>) -> bool {
        if self.failed {
            return false;
        }
        // Before the events, so that the next one gives an interrupt.
        write(self.operational + USB_STATUS, EVENT_INTERRUPT);
        while let Some(event) = self.next_event() {
            self.handle(&event);
        }
        let now = crate::time::uptime_millis();
        let settled = |changed: Option<u64>| changed.is_some_and(|at| now >= at + SETTLE_MS);

        if settled(self.changed_ms) {
            self.changed_ms = None;
            for port in self.ports.clone() {
                if self.read_port(port) & PORT_CONNECT_CHANGE != 0 {
                    self.set_up_root_port(port);
                }
            }
        }
        for index in 0..self.devices.len() {
            // Setting up a hub adds and removes devices.
            let Some(device) = self.devices.get_mut(index) else {
                break;
            };
            let slot = device.slot;
            match &mut device.kind {
                Kind::Keyboard(keyboard) => keyboard.repeat(now, &mut self.scancodes),
                Kind::Hub { changed_ms, .. } if settled(*changed_ms) => {
                    *changed_ms = None;
                    self.set_up_hub_ports(slot, false);
                }
                _ => {}
            }
            self.revive_pipe(slot);
        }
        scancodes.append(&mut self.scancodes);
        !self.has_interrupts
            || self.changed_ms.is_some()
            || self.devices.iter().any(|device| match &device.kind {
                Kind::Keyboard(keyboard) => keyboard.is_repeating(),
                Kind::Hub { changed_ms, .. } => changed_ms.is_some(),
                _ => false,
            })
    }

    // Events and commands.

    fn next_event(&mut self) -> Option<Trb> {
        let at = self.event_next * 4;
        let control = self.events.read(at + 3);
        if control & CYCLE != self.event_cycle {
            return None;
        }
        let event = [
            self.events.read(at),
            self.events.read(at + 1),
            self.events.read(at + 2),
            control,
        ];
        self.event_next += 1;
        if self.event_next == PAGE_WORDS / 4 {
            self.event_next = 0;
            self.event_cycle ^= CYCLE;
        }
        let next = self.events.physical() + self.event_next as u32 * 16;
        write_address(self.runtime + EVENT_DEQUEUE, next | EVENT_HANDLER_BUSY);
        Some(event)
    }

    /// Waits for an event and handles all others that come before it.
    fn wait_event(&mut self, limit_ms: u64, wanted: impl Fn(&Trb) -> bool) -> Option<Trb> {
        let end = crate::time::uptime_nanos() + limit_ms * 1_000_000;
        while crate::time::uptime_nanos() < end {
            while let Some(event) = self.next_event() {
                if wanted(&event) {
                    return Some(event);
                }
                self.handle(&event);
            }
            pause();
        }
        None
    }

    fn handle(&mut self, event: &Trb) {
        let now = crate::time::uptime_millis();
        match trb_type(event) {
            EVENT_PORT => self.changed_ms = Some(now),
            EVENT_TRANSFER => {
                let slot = (event[3] >> 24) as u8;
                let endpoint = event[3] >> 16 & 0x1f;
                let Some(device) = self.devices.iter_mut().find(|device| device.slot == slot)
                else {
                    return;
                };
                let Some(pipe) = &mut device.pipe else { return };
                if pipe.endpoint != endpoint || pipe.halted {
                    return;
                }
                if !matches!(completion_code(event), CODE_SUCCESS | CODE_SHORT) {
                    pipe.halted = true;
                    return;
                }
                pipe.errors = 0;
                let report = pipe.report(event);
                pipe.queue_report();
                match (&mut device.kind, report) {
                    (Kind::Keyboard(keyboard), Some(report)) => {
                        keyboard.report(&report, now, &mut self.scancodes);
                    }
                    (Kind::Hub { changed_ms, .. }, _) => *changed_ms = Some(now),
                    _ => {}
                }
                self.ring_doorbell(slot, endpoint);
            }
            _ => {}
        }
    }

    fn ring_doorbell(&self, slot: u8, target: u32) {
        write(self.doorbells + usize::from(slot) * 4, target);
    }

    /// Runs a command and returns the slot that the answer names.
    fn command(&mut self, parameter: u32, control: u32) -> Result<u8> {
        if self.failed {
            return Err("controller failed");
        }
        let address = self.commands.push([parameter, 0, 0, control]);
        self.ring_doorbell(0, 0);
        let event = self.wait_event(1_000, |event| {
            trb_type(event) == EVENT_COMMAND && event[0] == address
        });
        let Some(event) = event else {
            // Without this, every later command would wait again.
            self.failed = true;
            crate::println!("USB controller stopped answering.");
            return Err("command timed out");
        };
        if completion_code(&event) != CODE_SUCCESS {
            return Err("command failed");
        }
        Ok((event[3] >> 24) as u8)
    }

    // Devices.

    fn device(&mut self, slot: u8) -> Result<&mut Device> {
        self.devices
            .iter_mut()
            .find(|device| device.slot == slot)
            .ok_or("device is gone")
    }

    fn set_up_root_port(&mut self, port: u8) {
        for _ in 0..SETUP_ATTEMPTS {
            self.remove_devices(|location| location.root_port == port);
            self.write_port(port, PORT_CHANGES);
            if self.read_port(port) & PORT_CONNECTED == 0 {
                return;
            }
            self.write_port(port, PORT_RESET);
            wait_ms(500, || {
                read(self.port_register(port)) & PORT_RESET_CHANGE != 0
            });
            self.write_port(port, PORT_CHANGES);
            tsc::delay_us(10_000);
            let status = self.read_port(port);
            if status & PORT_ENABLED == 0 {
                continue;
            }
            let location = Location {
                root_port: port,
                route: 0,
                depth: 0,
                speed: (status >> 10 & 0xf) as u8,
                translator: None,
            };
            match self.set_up_device(location) {
                Ok(()) => return,
                Err(error) => crate::println!("USB port {}: {}.", port, error),
            }
        }
    }

    fn set_up_hub_ports(&mut self, hub: u8, all: bool) {
        let Ok(device) = self.device(hub) else { return };
        let Kind::Hub { ports, .. } = device.kind else {
            return;
        };
        let location = device.location;
        for port in 1..=ports {
            if let Err(error) = self.set_up_hub_port(hub, location, port, all) {
                crate::println!("USB hub port {}: {}.", port, error);
            }
        }
    }

    fn set_up_hub_port(&mut self, hub: u8, parent: Location, port: u8, all: bool) -> Result<()> {
        let status = self.hub_port_status(hub, port)?;
        self.clear_hub_changes(hub, port, status)?;
        if !all && status & HUB_CONNECT_CHANGE == 0 {
            return Ok(());
        }
        let shift = u32::from(parent.depth) * 4;
        let route = parent.route | u32::from(port.min(15)) << shift;
        let below = (1 << (shift + 4)) - 1;
        let mut result = Ok(());
        for _ in 0..SETUP_ATTEMPTS {
            self.remove_devices(|location| {
                location.root_port == parent.root_port
                    && location.depth > parent.depth
                    && location.route & below == route
            });
            if self.hub_port_status(hub, port)? & HUB_CONNECTED == 0 {
                return Ok(());
            }
            if parent.depth + 1 > MAX_HUB_DEPTH {
                return Err("too many hubs in a row");
            }
            self.control(hub, HUB_SET_FEATURE, HUB_FEATURE_RESET, port.into(), 0)?;
            let mut status = 0;
            for _ in 0..50 {
                tsc::delay_us(10_000);
                status = self.hub_port_status(hub, port)?;
                if status & HUB_RESET_CHANGE != 0 {
                    break;
                }
            }
            self.clear_hub_changes(hub, port, status)?;
            tsc::delay_us(10_000);
            let speed = if status & HUB_LOW_SPEED != 0 {
                LOW_SPEED
            } else if status & HUB_HIGH_SPEED != 0 {
                HIGH_SPEED
            } else {
                FULL_SPEED
            };
            let translator = match (speed, parent.speed) {
                (HIGH_SPEED, _) => None,
                (_, HIGH_SPEED) => Some((hub, port)),
                _ => parent.translator,
            };
            result = self.set_up_device(Location {
                root_port: parent.root_port,
                route,
                depth: parent.depth + 1,
                speed,
                translator,
            });
            if result.is_ok() {
                break;
            }
        }
        result
    }

    fn hub_port_status(&mut self, hub: u8, port: u8) -> Result<u32> {
        self.control(hub, HUB_PORT_STATUS, 0, port.into(), 4)?;
        Ok(self.data.read(0))
    }

    fn clear_hub_changes(&mut self, hub: u8, port: u8, status: u32) -> Result<()> {
        for change in 0..5 {
            if status >> 16 & 1 << change != 0 {
                let feature = HUB_FEATURE_CONNECT_CHANGE + change;
                self.control(hub, HUB_CLEAR_FEATURE, feature, port.into(), 0)?;
            }
        }
        Ok(())
    }

    /// Gives a freshly reset device an address and puts it to use.
    fn set_up_device(&mut self, location: Location) -> Result<()> {
        let slot = self.command(0, TRB_ENABLE_SLOT << 10)?;
        self.devices.push(Device {
            slot,
            location,
            context: SharedPage::new(),
            control: Ring::new(),
            pipe: None,
            kind: Kind::Other,
        });
        let result = self.identify(slot);
        if !matches!(result, Ok(true)) {
            self.remove_devices_by_slot(slot);
        } else if let Kind::Hub { .. } = self.device(slot)?.kind {
            self.set_up_hub_ports(slot, true);
        }
        result.map(|_| ())
    }

    /// Returns whether the device is of use.
    fn identify(&mut self, slot: u8) -> Result<bool> {
        let device = self.device(slot)?;
        let context = device.context.physical();
        let speed = device.location.speed;
        self.contexts.write(usize::from(slot) * 2, context);
        // Full-speed devices may use up to 64, which the first 8 bytes of the
        // device descriptor tell.
        let max_packet = match speed {
            FULL_SPEED | LOW_SPEED => 8,
            HIGH_SPEED => 64,
            _ => 512,
        };
        self.write_address_input(slot, max_packet)?;
        self.device_command(slot, TRB_ADDRESS_DEVICE)?;
        tsc::delay_us(10_000);

        self.control(slot, GET_DESCRIPTOR, DESCRIPTOR_DEVICE, 0, 8)?;
        let start: [u8; 8] = self.data.bytes(0);
        if speed == FULL_SPEED && start[7] != 8 {
            if !matches!(start[7], 16 | 32 | 64) {
                return Err("invalid device descriptor");
            }
            self.write_address_input(slot, start[7].into())?;
            self.input.write(1, 1 << CONTROL);
            self.device_command(slot, TRB_EVALUATE_CONTEXT)?;
        }
        self.control(slot, GET_DESCRIPTOR, DESCRIPTOR_DEVICE, 0, 18)?;
        let descriptor: [u8; 18] = self.data.bytes(0);
        let vendor = u16::from_le_bytes([descriptor[8], descriptor[9]]);
        let product = u16::from_le_bytes([descriptor[10], descriptor[11]]);
        let is_hub = descriptor[4] == CLASS_HUB;

        self.control(slot, GET_DESCRIPTOR, DESCRIPTOR_CONFIGURATION, 0, 9)?;
        let header: [u8; 9] = self.data.bytes(0);
        let length = u16::from_le_bytes([header[2], header[3]]).min(4096);
        self.control(slot, GET_DESCRIPTOR, DESCRIPTOR_CONFIGURATION, 0, length)?;
        let configuration: Vec<u8> = (0..usize::from(length))
            .map(|at| self.data.read(at / 4).to_le_bytes()[at % 4])
            .collect();
        let Some(endpoint) = find_endpoint(&configuration, is_hub) else {
            return Ok(false);
        };

        let kind = if is_hub { "hub" } else { "keyboard" };
        if is_hub {
            self.start_hub(slot, header[5], &endpoint)?;
        } else {
            self.start_keyboard(slot, header[5], &endpoint)?;
        }
        crate::println!("USB {}: {:04x}:{:04x}.", kind, vendor, product);
        Ok(true)
    }

    fn start_keyboard(&mut self, slot: u8, configuration: u8, endpoint: &Endpoint) -> Result<()> {
        self.open_pipe(slot, endpoint, KEYBOARD_REPORTS, None)?;
        self.control(slot, SET_CONFIGURATION, configuration.into(), 0, 0)?;
        let interface = u16::from(endpoint.interface);
        // Simple reports, and only when something changes. Keyboards that refuse
        // usually behave like this anyway.
        let _ = self.control(slot, HID_SET_PROTOCOL, 0, interface, 0);
        let _ = self.control(slot, HID_SET_IDLE, 0, interface, 0);
        self.device(slot)?.kind = Kind::Keyboard(Keyboard::default());
        self.start_pipe(slot)
    }

    fn start_hub(&mut self, slot: u8, configuration: u8, endpoint: &Endpoint) -> Result<()> {
        // Hubs answer this only once they are configured.
        self.control(slot, SET_CONFIGURATION, configuration.into(), 0, 0)?;
        self.control(slot, HUB_GET_DESCRIPTOR, DESCRIPTOR_HUB, 0, 8)?;
        let hub: [u8; 8] = self.data.bytes(0);
        let ports = hub[2].min(15);
        let think_time = u32::from(hub[3]) >> 5 & 0b11;
        self.open_pipe(slot, endpoint, HUB_REPORTS, Some((ports, think_time)))?;
        for port in 1..=ports {
            self.control(slot, HUB_SET_FEATURE, HUB_FEATURE_POWER, port.into(), 0)?;
        }
        // The hub tells how long its ports need, in units of 2 ms.
        tsc::delay_us(u64::from(hub[5]) * 2_000 + SETTLE_MS * 1_000);
        self.device(slot)?.kind = Kind::Hub {
            ports,
            changed_ms: None,
        };
        self.start_pipe(slot)
    }

    fn remove_devices_by_slot(&mut self, slot: u8) {
        if let Some(index) = self.devices.iter().position(|device| device.slot == slot) {
            let mut device = self.devices.swap_remove(index);
            if let Kind::Keyboard(keyboard) = &mut device.kind {
                keyboard.release_all(&mut self.scancodes);
                crate::println!("USB keyboard removed.");
            }
            let disabled = self.command(0, TRB_DISABLE_SLOT << 10 | u32::from(slot) << 24);
            if disabled.is_ok() {
                self.contexts.write(usize::from(slot) * 2, 0);
            } else {
                // The controller may still write to this memory.
                mem::forget(device);
            }
        }
    }

    fn remove_devices(&mut self, gone: impl Fn(&Location) -> bool) {
        while let Some(device) = self.devices.iter().find(|device| gone(&device.location)) {
            self.remove_devices_by_slot(device.slot);
        }
    }

    // Contexts and endpoints.

    /// Runs a command that takes the input context.
    fn device_command(&mut self, slot: u8, command: u32) -> Result<()> {
        let input = self.input.physical();
        self.command(input, command << 10 | u32::from(slot) << 24)
            .map(|_| ())
    }

    /// Fills the input context with the device and its control endpoint.
    fn write_address_input(&mut self, slot: u8, max_packet: u32) -> Result<()> {
        let device = self.device(slot)?;
        let location = device.location;
        let ring = device.control.start();
        let (hub, port) = location.translator.unwrap_or((0, 0));
        self.input.clear();
        self.input.write(1, 1 | 1 << CONTROL);
        self.input.write_all(
            self.context_words,
            &[
                location.route | u32::from(location.speed) << 20 | CONTROL << 27,
                u32::from(location.root_port) << 16,
                u32::from(hub) | u32::from(port) << 8,
            ],
        );
        self.input.write_all(
            self.context_words * 2,
            &[
                0,
                3 << 1 | ENDPOINT_CONTROL << 3 | max_packet << 16,
                ring,
                0,
                8,
            ],
        );
        Ok(())
    }

    /// Adds an interrupt endpoint. `hub` is a hub's port count and think time.
    fn open_pipe(
        &mut self,
        slot: u8,
        endpoint: &Endpoint,
        reports: usize,
        hub: Option<(u8, u32)>,
    ) -> Result<()> {
        let index = u32::from(endpoint.number) * 2 + 1;
        let pipe = Pipe::new(index, endpoint.max_packet.into(), reports);
        let ring = pipe.ring.start();
        let device = self.device(slot)?;
        let speed = device.location.speed;
        let mut slot_context = [0, 1, 2].map(|word| device.context.read(word));
        device.pipe = Some(pipe);

        slot_context[0] = slot_context[0] & !(0x1f << 27) | index << 27;
        if let Some((ports, think_time)) = hub {
            slot_context[0] |= 1 << 26;
            slot_context[1] |= u32::from(ports) << 24;
            if speed == HIGH_SPEED {
                slot_context[2] |= think_time << 16;
            }
        }
        // The controller wants the interval as a power of two of 125 us.
        let interval = match speed {
            FULL_SPEED | LOW_SPEED => (u32::from(endpoint.interval.max(1)) * 8)
                .ilog2()
                .clamp(3, 10),
            _ => u32::from(endpoint.interval.clamp(1, 16)) - 1,
        };
        let size = u32::from(endpoint.max_packet);
        self.input.clear();
        self.input.write(1, 1 | 1 << index);
        self.input.write_all(self.context_words, &slot_context);
        self.input.write_all(
            self.context_words * (index as usize + 1),
            &[
                interval << 16,
                3 << 1 | ENDPOINT_INTERRUPT_IN << 3 | size << 16,
                ring,
                0,
                size | size << 16,
            ],
        );
        self.device_command(slot, TRB_CONFIGURE_ENDPOINT)
    }

    fn start_pipe(&mut self, slot: u8) -> Result<()> {
        let pipe = self.device(slot)?.pipe.as_mut().ok_or("no endpoint")?;
        for _ in 0..pipe.reports {
            pipe.queue_report();
        }
        let endpoint = pipe.endpoint;
        self.ring_doorbell(slot, endpoint);
        Ok(())
    }

    /// Restarts an interrupt endpoint that stopped after an error.
    fn revive_pipe(&mut self, slot: u8) {
        let Ok(device) = self.device(slot) else {
            return;
        };
        let Some(pipe) = &mut device.pipe else { return };
        if !pipe.halted || pipe.errors >= MAX_ERRORS {
            return;
        }
        pipe.errors += 1;
        let endpoint = pipe.endpoint;
        let revived = self.reset_endpoint(slot, endpoint);
        let Ok(device) = self.device(slot) else {
            return;
        };
        if let Some(pipe) = &mut device.pipe
            && revived.is_ok()
        {
            pipe.halted = false;
            let _ = self.start_pipe(slot);
        }
    }

    /// Makes a halted endpoint usable again, with an empty ring (4.6.8).
    fn reset_endpoint(&mut self, slot: u8, endpoint: u32) -> Result<()> {
        let target = endpoint << 16 | u32::from(slot) << 24;
        self.command(0, TRB_RESET_ENDPOINT << 10 | target)?;
        let device = self.device(slot)?;
        let ring = match &mut device.pipe {
            Some(pipe) if pipe.endpoint == endpoint => &mut pipe.ring,
            _ => &mut device.control,
        };
        ring.reset();
        let start = ring.start();
        self.command(start, TRB_SET_DEQUEUE << 10 | target)
            .map(|_| ())
    }

    /// Sends a request to a device. An answer of `length` bytes goes to `data`.
    fn control(
        &mut self,
        slot: u8,
        (request_type, request): (u8, u8),
        value: u16,
        index: u16,
        length: u16,
    ) -> Result<()> {
        self.data.clear();
        let data = self.data.physical();
        let ring = &mut self.device(slot)?.control;
        let setup = [
            u32::from(request_type) | u32::from(request) << 8 | u32::from(value) << 16,
            u32::from(index) | u32::from(length) << 16,
            8,
        ];
        let kind = TRB_SETUP << 10 | IMMEDIATE_DATA;
        let status = TRB_STATUS << 10 | INTERRUPT_ON_COMPLETION;
        let last = if length > 0 {
            ring.push([setup[0], setup[1], setup[2], kind | SETUP_HAS_INPUT]);
            ring.push([data, 0, length.into(), TRB_DATA << 10 | DIRECTION_IN]);
            ring.push([0, 0, 0, status])
        } else {
            ring.push([setup[0], setup[1], setup[2], kind]);
            ring.push([0, 0, 0, status | DIRECTION_IN])
        };
        self.ring_doorbell(slot, CONTROL);

        let event = self.wait_event(1_000, |event| {
            trb_type(event) == EVENT_TRANSFER
                && (event[3] >> 24) as u8 == slot
                && event[3] >> 16 & 0x1f == CONTROL
                && (event[0] == last || completion_code(event) != CODE_SHORT)
        });
        match event.map(|event| completion_code(&event)) {
            Some(CODE_SUCCESS | CODE_SHORT) => Ok(()),
            Some(_) => {
                self.reset_endpoint(slot, CONTROL)?;
                Err("device refused a request")
            }
            None => Err("device does not answer"),
        }
    }

    // Ports of the computer.

    fn port_register(&self, port: u8) -> usize {
        self.operational + PORTS + (usize::from(port) - 1) * 0x10
    }

    fn read_port(&self, port: u8) -> u32 {
        read(self.port_register(port))
    }

    fn write_port(&self, port: u8, action: u32) {
        write(
            self.port_register(port),
            self.read_port(port) & PORT_KEEP | action,
        );
    }
}

struct Endpoint {
    interface: u8,
    number: u8,
    max_packet: u16,
    interval: u8,
}

/// Finds the interrupt endpoint of the first keyboard or hub interface.
fn find_endpoint(mut configuration: &[u8], hub: bool) -> Option<Endpoint> {
    let mut interface = None;
    while let [length, kind, ..] = *configuration {
        let length = usize::from(length);
        if length < 2 || length > configuration.len() {
            return None;
        }
        let (descriptor, rest) = configuration.split_at(length);
        configuration = rest;
        match kind {
            4 if length >= 9 => {
                let class = &descriptor[5..8];
                let wanted = if hub {
                    class[0] == CLASS_HUB
                } else {
                    class == KEYBOARD_INTERFACE
                };
                interface = (wanted && descriptor[3] == 0).then_some(descriptor[2]);
            }
            // Interrupt transfers towards the computer.
            5 if length >= 7 && descriptor[2] & 0x80 != 0 && descriptor[3] & 0b11 == 0b11 => {
                let max_packet = u16::from_le_bytes([descriptor[4], descriptor[5]]) & 0x7ff;
                if let Some(interface) = interface
                    && max_packet != 0
                {
                    return Some(Endpoint {
                        interface,
                        number: descriptor[2] & 0xf,
                        max_packet,
                        interval: descriptor[6],
                    });
                }
            }
            _ => {}
        }
    }
    None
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
fn wait_ms(limit: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = crate::time::uptime_nanos() + limit * 1_000_000;
    while crate::time::uptime_nanos() < end {
        if done() {
            return true;
        }
        pause();
    }
    done()
}

fn pause() {
    if sched::can_sleep() {
        sched::pause(100_000);
    } else {
        tsc::delay_us(10);
    }
}

fn read(address: usize) -> u32 {
    unsafe { ptr::read_volatile(address as *const u32) }
}

fn write(address: usize, value: u32) {
    unsafe { ptr::write_volatile(address as *mut u32, value) };
}

/// Writes a 64-bit address register, low half first.
fn write_address(register: usize, value: u32) {
    write(register, value);
    write(register + 4, 0);
}
