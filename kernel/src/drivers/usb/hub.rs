//! Finds what is plugged into the computer and into hubs, and its drivers.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use super::{
    DEVICES, DRIVERS, Error, Result,
    device::{
        Attached, Configuration, Device, FULL_SPEED, HIGH_SPEED, LOW_SPEED, Location, SUPER_SPEED,
        Setting, Transfer,
    },
    pipe::{Buffer, Pipe},
    xhci::{Controller, Port, SETTLE_MS, delay_ms, wait_ms},
};
use crate::{
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time::uptime_nanos,
};

const CLASS_HUB: u8 = 9;

// Requests to a hub, and to one of its ports.
const GET_HUB: u8 = 0xa0;
const SET_HUB: u8 = 0x20;
const GET_PORT: u8 = 0xa3;
const SET_PORT: u8 = 0x23;
const GET_STATUS: u8 = 0;
const CLEAR_FEATURE: u8 = 1;
const SET_FEATURE: u8 = 3;
const GET_DESCRIPTOR: u8 = 6;
const SET_DEPTH: u8 = 12;
const DESCRIPTOR_HUB: u16 = 0x2900;
const DESCRIPTOR_FAST_HUB: u16 = 0x2a00;

const FEATURE_RESET: u16 = 4;
const FEATURE_POWER: u16 = 8;
/// The bits of what has changed at a port, in the order of the status, and what clears them.
const CHANGES: [(u32, u16); 5] = [(0, 16), (1, 17), (2, 18), (3, 19), (4, 20)];
const FAST_CHANGES: [(u32, u16); 6] = [(0, 16), (3, 19), (4, 20), (5, 29), (6, 25), (7, 26)];
const CONNECTED: u32 = 1 << 0;
const LOW: u32 = 1 << 9;
const HIGH: u32 = 1 << 10;
const CONNECT_CHANGE: u32 = 1 << 16;
const RESET_CHANGE: u32 = 1 << 20;

const MAX_DEPTH: u8 = 5;
const SETUP_ATTEMPTS: usize = 3;
/// How often to look after all, in case something gets lost.
const LONG: u64 = 2_000_000_000;

/// Something for the thread for ports to look at. The thread for events may call this.
pub fn wake() {
    sched::notify(Event::UsbPorts);
}

/// The changes that a hub reports.
struct Hub {
    device: Arc<Device>,
    ports: u8,
    has_change: Arc<AtomicBool>,
    pipe: Arc<Pipe>,
}

struct Plugged {
    device: Arc<Device>,
    attached: Vec<Arc<dyn Attached>>,
    hub: Option<Hub>,
}

/// Everything that is plugged in. Only one thread uses it, which can wait for devices.
struct Tree {
    controllers: Vec<Arc<Controller>>,
    plugged: Vec<Plugged>,
    /// How many devices each controller has had.
    numbers: Vec<usize>,
}

/// Until the thread takes it.
static TREE: SpinLock<Option<Tree>> = SpinLock::new(None);

pub fn init(controllers: &[Arc<Controller>]) {
    let mut tree = Tree {
        controllers: controllers.to_vec(),
        plugged: Vec::new(),
        // The first number is for the controller itself, as on Linux.
        numbers: controllers.iter().map(|_| 1).collect(),
    };
    if !controllers.is_empty() {
        delay_ms(SETTLE_MS);
    }
    for controller in controllers {
        for port in &controller.ports {
            tree.set_up_port(controller, *port);
        }
    }
    *TREE.lock() = Some(tree);
}

pub fn look_again() {
    let tree = TREE.lock().take();
    if let Some(mut tree) = tree {
        tree.look();
        *TREE.lock() = Some(tree);
    }
}

pub extern "C" fn serve(_: usize) {
    let Some(mut tree) = TREE.lock().take() else {
        return;
    };
    loop {
        let changes = sched::changes(Event::UsbPorts);
        tree.look();
        let deadline = uptime_nanos() + LONG;
        let _ = sched::wait_without_signals(&[Event::UsbPorts], Some(deadline), || {
            (sched::changes(Event::UsbPorts) != changes).then_some(())
        });
    }
}

impl Tree {
    /// Looks after everything that has changed, or that needs help.
    fn look(&mut self) {
        for plugged in &self.plugged {
            for attached in &plugged.attached {
                attached.tend();
            }
        }
        let hubs = self.plugged.iter().filter_map(|other| other.hub.as_ref());
        for hub in hubs {
            hub.tend();
        }
        let changed: Vec<_> = self
            .controllers
            .iter()
            .filter(|controller| controller.take_port_change() && !controller.has_failed())
            .cloned()
            .collect();
        let has_hub_change = |plugged: &Plugged| {
            let hub = plugged.hub.as_ref();
            hub.is_some_and(|hub| hub.has_change.load(Ordering::Acquire))
        };
        if changed.is_empty() && !self.plugged.iter().any(has_hub_change) {
            return;
        }
        delay_ms(SETTLE_MS);
        for controller in changed {
            for port in controller.ports.clone() {
                if controller.has_changed(port) {
                    self.set_up_port(&controller, port);
                }
            }
        }
        // Each can add or remove others.
        while let Some(plugged) = self.plugged.iter().find(|other| has_hub_change(other))
            && let Some(hub) = &plugged.hub
        {
            hub.has_change.store(false, Ordering::Release);
            let device = plugged.device.clone();
            let ports = hub.ports;
            self.set_up_hub_ports(&device, ports, false);
        }
    }

    fn set_up_port(&mut self, controller: &Arc<Controller>, port: Port) {
        let mut location = Location {
            root_port: port.number,
            route: 0,
            depth: 0,
            speed: 0,
            translator: None,
        };
        for _ in 0..SETUP_ATTEMPTS {
            self.remove(controller, location);
            controller.clear_changes(port);
            if !controller.is_connected(port) {
                return;
            }
            let Some(speed) = controller.reset_port(port) else {
                continue;
            };
            location.speed = speed;
            match self.set_up_device(controller, location) {
                Ok(()) => return,
                Err(error) => {
                    crate::println!("USB port {}-{}: {}.", controller.bus, port.number, error)
                }
            }
        }
    }

    fn set_up_hub_ports(&mut self, hub: &Arc<Device>, ports: u8, all: bool) {
        for port in 1..=ports {
            if let Err(error) = self.set_up_hub_port(hub, port, all)
                && !hub.is_gone()
            {
                crate::println!("USB port {}.{}: {}.", hub.place(), port, error);
            }
        }
    }

    fn set_up_hub_port(&mut self, hub: &Arc<Device>, port: u8, all: bool) -> Result<()> {
        let status = port_status(hub, port)?;
        clear_changes(hub, port, status)?;
        if !all && status & CONNECT_CHANGE == 0 {
            return Ok(());
        }
        let parent = hub.location;
        let mut location = Location {
            root_port: parent.root_port,
            route: parent.route | u32::from(port.min(15)) << (u32::from(parent.depth) * 4),
            depth: parent.depth + 1,
            speed: parent.speed,
            translator: None,
        };
        let mut result = Ok(());
        for _ in 0..SETUP_ATTEMPTS {
            self.remove(&hub.controller, location);
            if port_status(hub, port)? & CONNECTED == 0 {
                return Ok(());
            }
            if location.depth > MAX_DEPTH {
                return Err(Error::Nonsense);
            }
            hub.set((SET_PORT, SET_FEATURE, FEATURE_RESET, port.into()), &[])?;
            let mut status = 0;
            wait_ms(500, || {
                delay_ms(10);
                status = port_status(hub, port).unwrap_or(RESET_CHANGE);
                status & RESET_CHANGE != 0
            });
            clear_changes(hub, port, status)?;
            delay_ms(10);
            if parent.speed < SUPER_SPEED {
                location.speed = if status & LOW != 0 {
                    LOW_SPEED
                } else if status & HIGH != 0 {
                    HIGH_SPEED
                } else {
                    FULL_SPEED
                };
                location.translator = match (location.speed, parent.speed) {
                    (HIGH_SPEED, _) => None,
                    (_, HIGH_SPEED) => Some((hub.slot, port)),
                    _ => parent.translator,
                };
            }
            result = self.set_up_device(&hub.controller, location);
            if result.is_ok() {
                break;
            }
        }
        result
    }

    fn set_up_device(&mut self, controller: &Arc<Controller>, location: Location) -> Result<()> {
        let number = &mut self.numbers[controller.bus - 1];
        *number += 1;
        let device = Arc::new(Device::new(controller, location, *number)?);
        DEVICES.lock().push(device.clone());
        let mut plugged = Plugged {
            device: device.clone(),
            attached: Vec::new(),
            hub: None,
        };
        // Whatever a driver says, the device itself works.
        let result = if device.identity.class[0] == CLASS_HUB {
            start_hub(&device).map(|hub| plugged.hub = Some(hub))
        } else {
            start_drivers(&device, &mut plugged.attached)
        };
        if let Err(error) = result {
            device.drivers.lock().1 = Some(error.text());
        }
        let identity = &device.identity;
        crate::println!(
            "USB device {}: {:04x}:{:04x} {}, {}.",
            device.place(),
            identity.vendor,
            identity.product,
            identity.name,
            match (&result, device.drivers.lock().0.join(" and ")) {
                (Err(error), _) => error.text().into(),
                (Ok(()), drivers) if drivers.is_empty() => "no driver".into(),
                (Ok(()), drivers) => drivers,
            }
        );
        let ports = plugged.hub.as_ref().map(|hub| hub.ports);
        self.plugged.push(plugged);
        if let Some(ports) = ports {
            self.set_up_hub_ports(&device, ports, true);
        }
        Ok(())
    }

    /// Forgets what was plugged in at a place, and behind it.
    fn remove(&mut self, controller: &Arc<Controller>, location: Location) {
        let is_there = |device: &Device| {
            Arc::ptr_eq(&device.controller, controller) && device.location.is_behind(&location)
        };
        let gone: Vec<_> = self
            .plugged
            .extract_if(.., |plugged| is_there(&plugged.device))
            .collect();
        // The ones that are furthest away come first.
        for plugged in gone.iter().rev() {
            plugged.device.disconnect();
            for attached in &plugged.attached {
                attached.detach();
            }
            DEVICES
                .lock()
                .retain(|other| !Arc::ptr_eq(other, &plugged.device));
            crate::println!("USB device {} removed.", plugged.device.place());
        }
    }
}

/// Uses the first configuration that some driver knows.
fn start_drivers(device: &Arc<Device>, attached: &mut Vec<Arc<dyn Attached>>) -> Result<()> {
    let first = |setting: &&Setting| setting.number == 0;
    let driver_for = |setting: &Setting| DRIVERS.iter().find(|driver| (driver.fits)(setting));
    let is_known = |configuration: &&Configuration| {
        let mut settings = configuration.settings.iter().filter(first);
        settings.any(|setting| driver_for(setting).is_some())
    };
    let Some(configuration) = device.configurations.iter().find(is_known) else {
        return Ok(());
    };
    device.configure(configuration)?;
    let mut result = Ok(());
    for setting in configuration.settings.iter().filter(first) {
        let Some(driver) = driver_for(setting) else {
            continue;
        };
        match (driver.start)(device, configuration, setting) {
            Ok(driver_state) => {
                attached.push(driver_state);
                let names = &mut device.drivers.lock().0;
                if !names.contains(&driver.name) {
                    names.push(driver.name);
                }
            }
            Err(error) => result = Err(error),
        }
    }
    result
}

fn start_hub(device: &Arc<Device>) -> Result<Hub> {
    let configuration = device.configurations.first().ok_or(Error::Nonsense)?;
    let setting = configuration.settings.first().ok_or(Error::Nonsense)?;
    let endpoint = setting
        .endpoint(Transfer::Interrupt, true)
        .ok_or(Error::Nonsense)?;
    // Hubs answer the rest only once they are configured.
    device.configure(configuration)?;
    let is_fast = device.location.speed >= SUPER_SPEED;
    let kind = if is_fast {
        let depth = device.location.depth.into();
        device.set((SET_HUB, SET_DEPTH, depth, 0), &[])?;
        DESCRIPTOR_FAST_HUB
    } else {
        DESCRIPTOR_HUB
    };
    let mut descriptor = [0; 12];
    device.get((GET_HUB, GET_DESCRIPTOR, kind, 0), &mut descriptor)?;
    let ports = descriptor[2].min(15);
    let think_time = u32::from(descriptor[3]) >> 5 & 0b11;
    let has_change = Arc::new(AtomicBool::new(false));
    let listener = {
        let has_change = has_change.clone();
        move |_: &Pipe| {
            has_change.store(true, Ordering::Release);
            wake();
        }
    };
    let facts = Some((ports, think_time));
    let pipe = device.open_with(endpoint, Some(alloc::boxed::Box::new(listener)), facts)?;
    for port in 1..=ports {
        device.set((SET_PORT, SET_FEATURE, FEATURE_POWER, port.into()), &[])?;
    }
    // The hub tells how long its ports need, in units of 2 ms.
    delay_ms(u64::from(descriptor[5]) * 2 + SETTLE_MS);
    let hub = Hub {
        device: device.clone(),
        ports,
        has_change,
        pipe,
    };
    hub.listen()?;
    device.drivers.lock().0.push("hub");
    Ok(hub)
}

impl Hub {
    /// Waits for the next change. Its report only says which ports have one.
    fn listen(&self) -> Result<()> {
        let len = self.pipe.max_packet;
        self.pipe.submit(Buffer::new(len)?, len)
    }

    fn tend(&self) {
        while let Some(result) = self.pipe.take() {
            let is_ready = match result {
                Ok(_) => true,
                Err(Error::Gone) => false,
                Err(_) => self.device.revive(&self.pipe).is_ok(),
            };
            if is_ready {
                let _ = self.listen();
            }
        }
    }
}

/// The state of a port, and what has changed in the upper half.
fn port_status(hub: &Device, port: u8) -> Result<u32> {
    let mut status = [0; 4];
    hub.get((GET_PORT, GET_STATUS, 0, port.into()), &mut status)?;
    Ok(u32::from_le_bytes(status))
}

fn clear_changes(hub: &Device, port: u8, status: u32) -> Result<()> {
    let changes: &[(u32, u16)] = match hub.location.speed {
        SUPER_SPEED.. => &FAST_CHANGES,
        _ => &CHANGES,
    };
    for (bit, feature) in changes {
        if status >> 16 & 1 << bit != 0 {
            hub.set((SET_PORT, CLEAR_FEATURE, *feature, port.into()), &[])?;
        }
    }
    Ok(())
}
