//! USB keyboards, directly on the computer or behind hubs.

mod keyboard;
mod xhci;

use alloc::{string::String, vec::Vec};

use super::{devices, pci};
use crate::sync::spinlock::SpinLock;

const CLASS_XHCI: u32 = 0x0c_03_30;

pub use xhci::Controller;

/// Until the thread in `input` takes them.
static CONTROLLERS: SpinLock<Vec<Controller>> = SpinLock::new(Vec::new());

/// Starts the USB controllers and the keyboards that are plugged in.
pub fn init() {
    let mut controllers = Vec::new();
    for device in pci::scan_all() {
        if device.class != CLASS_XHCI {
            continue;
        }
        match xhci::Controller::start(&device) {
            Ok(controller) => {
                devices::report(&device, "xhci", Ok(String::new()));
                controllers.push(controller);
            }
            Err(error) => devices::report(&device, "xhci", Err(error)),
        }
    }
    *CONTROLLERS.lock() = controllers;
}

/// The caller has to call `poll` for each.
pub fn take_controllers() -> Vec<Controller> {
    core::mem::take(&mut CONTROLLERS.lock())
}

pub fn self_test() -> bool {
    keyboard::self_test()
}
