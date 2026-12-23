//! USB keyboards, directly on the computer or behind hubs.

mod keyboard;
mod xhci;

use alloc::vec::Vec;

use super::pci;
use crate::sync::spinlock::SpinLock;

const CLASS_XHCI: u32 = 0x0c_03_30;

static CONTROLLERS: SpinLock<Vec<xhci::Controller>> = SpinLock::new(Vec::new());

/// Starts the USB controllers and the keyboards that are plugged in.
pub fn init() {
    let mut controllers = Vec::new();
    for device in pci::scan_all() {
        if device.class != CLASS_XHCI {
            continue;
        }
        match xhci::Controller::start(&device) {
            Ok(controller) => controllers.push(controller),
            Err(error) => crate::println!(
                "USB controller {:02x}:{:02x}.{}: {}.",
                device.bus,
                device.slot,
                device.func,
                error
            ),
        }
    }
    *CONTROLLERS.lock() = controllers;
}

/// Handles key presses and newly connected devices. Called on every timer tick.
/// Setting up a new device takes some tenths of a second, during which the
/// system does nothing else.
pub fn poll() {
    let mut scancodes = Vec::new();
    for controller in CONTROLLERS.lock().iter_mut() {
        controller.poll(&mut scancodes);
    }
    for scancode in &scancodes {
        super::keyboard::receive(*scancode);
    }
}

pub fn self_test() -> bool {
    keyboard::self_test()
}
