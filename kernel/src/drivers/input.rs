//! The thread that looks after keyboards: those with USB, and keys that are held.

use alloc::vec::Vec;

use super::usb::{self, Controller};
use crate::{
    sched::{self, Event},
    time::uptime_nanos,
    tty,
};

/// How often to look when something is going on that gives no interrupt.
const SHORT: u64 = 10_000_000;
/// And otherwise, in case an interrupt gets lost.
const LONG: u64 = 1_000_000_000;

pub fn start() {
    if !sched::start_server(serve) {
        crate::println!("No memory for the thread that serves keyboards.");
    }
}

/// Something has happened that the thread has to look at. Interrupts may call this.
pub fn wake() {
    sched::notify(Event::Input);
}

extern "C" fn serve(_: usize) {
    let mut controllers: Vec<Controller> = usb::take_controllers();
    let mut scancodes = Vec::new();
    loop {
        let changes = sched::changes(Event::Input);
        let mut is_busy = false;
        for controller in &mut controllers {
            is_busy |= controller.poll(&mut scancodes);
        }
        for scancode in scancodes.drain(..) {
            super::keyboard::receive(scancode);
        }
        is_busy |= tty::poll_key_repeats();
        let pause = if is_busy { SHORT } else { LONG };
        let deadline = uptime_nanos() + pause;
        let _ = sched::wait_without_signals(&[Event::Input], Some(deadline), || {
            (sched::changes(Event::Input) != changes).then_some(())
        });
    }
}
