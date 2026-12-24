//! USB: `xhci` drives the controllers, `pipe` has the transfers, `device` what is plugged in,
//! and `hub` finds the drivers for it.
//!
//! One thread handles the events of all controllers and never waits for a device. Another one
//! sets up what is plugged in. Drivers can use pipes from any thread.

mod audio;
mod device;
mod ethernet;
mod hid;
mod hub;
mod pipe;
mod storage;
mod xhci;

use alloc::{format, string::String, sync::Arc, vec::Vec};
use core::fmt;

use self::{
    device::{Attached, Configuration, Device, Setting},
    xhci::Controller,
};
use super::{devices, pci};
use crate::{
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time::uptime_nanos,
};

const CLASS_XHCI: u32 = 0x0c_03_30;

/// How often to look for events without interrupts, and with them, in case one gets lost.
const SHORT: u64 = 5_000_000;
const LONG: u64 = 1_000_000_000;

static CONTROLLERS: SpinLock<Vec<Arc<Controller>>> = SpinLock::new(Vec::new());
/// Everything that is plugged in, in the order in which it was found.
static DEVICES: SpinLock<Vec<Arc<Device>>> = SpinLock::new(Vec::new());

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Error {
    /// It was unplugged, or its controller does not work any more.
    Gone,
    /// The device does not support a request, or a disk cannot do it now.
    Refused,
    TimedOut,
    /// Something got lost on the way.
    Transfer,
    /// The pipe has to be revived first.
    Halted,
    /// There are too many transfers already.
    Busy,
    Memory,
    /// The device says something that makes no sense.
    Nonsense,
}

pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    pub fn text(self) -> &'static str {
        match self {
            Self::Gone => "it is gone",
            Self::Refused => "it refused a request",
            Self::TimedOut => "it does not answer",
            Self::Transfer => "a transfer failed",
            Self::Halted => "it does not go on",
            Self::Busy => "it is busy",
            Self::Memory => "there is no memory",
            Self::Nonsense => "it says something that makes no sense",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())
    }
}

/// A driver for some class of devices.
struct Driver {
    name: &'static str,
    fits: fn(&Setting) -> bool,
    start: fn(&Arc<Device>, &Configuration, &Setting) -> Result<Arc<dyn Attached>>,
}

/// The first one that fits is used. Hubs are up to `hub` itself.
const DRIVERS: &[Driver] = &[
    Driver {
        name: "hid",
        fits: hid::fits,
        start: hid::start,
    },
    Driver {
        name: "usb-ethernet",
        fits: ethernet::fits,
        start: ethernet::start,
    },
    Driver {
        name: "usb-audio",
        fits: audio::fits,
        start: audio::start,
    },
    Driver {
        name: "usb-storage",
        fits: storage::fits,
        start: storage::start,
    },
];

/// Starts the USB controllers, and sets up what is plugged in.
pub fn init() {
    for device in pci::scan_all() {
        if device.class != CLASS_XHCI {
            continue;
        }
        let bus = CONTROLLERS.lock().len() + 1;
        match Controller::start(&device, bus) {
            Ok(controller) => {
                crate::println!(
                    "USB controller {} at {:02x}:{:02x}.{}: {} port(s), {}.",
                    bus,
                    device.bus,
                    device.slot,
                    device.func,
                    controller.ports.len(),
                    super::interrupt_name(controller.has_interrupts)
                );
                devices::report(&device, "xhci", Ok(format!("usb{bus}")));
                CONTROLLERS.lock().push(Arc::new(controller));
            }
            Err(error) => devices::report(&device, "xhci", Err(error)),
        }
    }
    hub::init(&controllers());
}

/// Waits a little, and looks once more for what is plugged in. Only for the time before the threads run.
/// Returns whether there is a controller at all.
pub fn look_again() -> bool {
    let controllers = controllers();
    for controller in &controllers {
        controller.poll();
    }
    hub::look_again();
    xhci::delay_ms(50);
    !controllers.is_empty()
}

/// Starts the threads. Until then, whoever waits for a device looks for its events.
pub fn start() {
    if controllers().is_empty() {
        return;
    }
    if !sched::start_urgent_server(serve_events) || !sched::start_server(hub::serve) {
        crate::println!("No memory for the threads that serve USB.");
    }
}

fn controllers() -> Vec<Arc<Controller>> {
    CONTROLLERS.lock().clone()
}

/// What the interrupts of all controllers do.
fn interrupt() {
    sched::notify(Event::Usb);
}

extern "C" fn serve_events(_: usize) {
    let controllers = controllers();
    let has_interrupts = controllers
        .iter()
        .all(|controller| controller.has_interrupts);
    loop {
        let changes = sched::changes(Event::Usb);
        for controller in &controllers {
            if !controller.has_failed() {
                controller.poll();
            }
        }
        let pause = if has_interrupts { LONG } else { SHORT };
        let deadline = uptime_nanos() + pause;
        let _ = sched::wait_without_signals(&[Event::Usb], Some(deadline), || {
            (sched::changes(Event::Usb) != changes).then_some(())
        });
    }
}

/// Lines for `/proc/devices.txt`: the place, numbers of the maker and the product, class,
/// drivers, state, why it has none, revision, speed, number, and names.
pub fn list(text: &mut String) {
    use fmt::Write;
    let devices = DEVICES.lock().clone();
    for device in devices {
        let identity = &device.identity;
        let class = match identity.class {
            // Then it has one for each interface.
            [0, ..] | [0xef, 2, 1] => device
                .configurations
                .first()
                .and_then(|configuration| configuration.settings.first())
                .map_or(identity.class, |setting| setting.class),
            class => class,
        };
        let (drivers, error) = {
            let state = device.drivers.lock();
            (state.0.join("+"), state.1)
        };
        let state = match error {
            Some(_) => "failed",
            None if drivers.is_empty() => "unsupported",
            None => "ok",
        };
        let speed = match device.location.speed {
            device::LOW_SPEED => "1.5",
            device::FULL_SPEED => "12",
            device::HIGH_SPEED => "480",
            device::SUPER_SPEED => "5000",
            _ => "10000",
        };
        let _ = writeln!(
            text,
            "usb\t{}\t{:04x}:{:04x}\t{:02x}{:02x}{:02x}\t{}\t{}\t{}\t{:x}.{:02x}\t{}\t{}\t{}\t{}",
            device.place(),
            identity.vendor,
            identity.product,
            class[0],
            class[1],
            class[2],
            drivers,
            state,
            error.unwrap_or(""),
            identity.revision >> 8,
            identity.revision & 0xff,
            speed,
            device.number,
            identity.manufacturer,
            identity.name
        );
    }
}

pub fn self_test() -> bool {
    hid::self_test() && ethernet::self_test() && audio::self_test()
}
