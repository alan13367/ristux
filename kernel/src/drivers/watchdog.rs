//! The watchdog in the chipsets of Intel: a clock that restarts the computer when nobody winds it
//! up any more. A computer that is stuck so badly that the kernel cannot even tell about it is
//! there again afterwards.

use core::{
    ops::RangeInclusive,
    sync::atomic::{AtomicU16, Ordering},
};

use super::pci::{self, PciDevice};
use crate::{
    arch::x86_64::port,
    boot_config,
    memory::paging::{self, DeviceMemory},
    println, sched,
};

const VENDOR: u16 = 0x8086;
/// The devices for the SMBus of chipsets since 2017, which name the ports.
const DEVICES: &[u16] = &[
    0x02a3, 0x06a3, 0x34a3, 0x38a3, 0x43a3, 0x4b23, 0x4d22, 0x4da3, 0x51a3, 0x54a3, 0x7722, 0x7a23,
    0x7aa3, 0x7e22, 0x7f23, 0x9da3, 0xa0a3, 0xa323, 0xae22, 0xe322, 0xe422,
];
/// Before that, it belongs to the bridge for old devices. These are the ones for desktops from ICH9
/// up to series 9; QEMU has the first.
const OLD_BRIDGES: &[RangeInclusive<u16>] = &[
    0x2910..=0x291f,
    0x3a10..=0x3a1f,
    0x3b00..=0x3b1f,
    0x1c40..=0x1c5f,
    0x1e40..=0x1e5f,
    0x8c40..=0x8c5f,
    0x8cc0..=0x8cdf,
];

const WIND_UP: u16 = 0x00;
const STATE: u16 = 0x04;
const LAST_STATE: u16 = 0x06;
const CONTROL: u16 = 0x08;
const TIME: u16 = 0x12;

/// In `CONTROL`.
const ONLY_COUNTS: u16 = 1 << 0;
const HAS_MESSAGE: u16 = 1 << 8;
const STOPS: u16 = 1 << 11;
/// In `STATE` and `LAST_STATE`: the time was over once, and twice.
const IS_LATE: u16 = 1 << 3;
const HAS_RESTARTED: u16 = 1 << 1;

/// The time has to be over twice before the computer restarts.
const SECONDS: u64 = 30;
const PAUSE: u64 = 10;

/// The first port, or 0.
static PORTS: AtomicU16 = AtomicU16::new(0);

/// Starts it, if this computer has one. `watchdog=off` prevents that, and with `watchdog=test`
/// nobody winds it up, so that the computer has to restart after a minute.
pub fn start() {
    let wanted = boot_config::value("watchdog");
    if wanted == Some("off") {
        return;
    }
    let Some(ports) = pci::scan_all().iter().find_map(find) else {
        return;
    };
    // SAFETY: the chipset names these ports, and only this driver uses them.
    unsafe {
        if port::inw(ports + LAST_STATE) & HAS_RESTARTED != 0 {
            println!("The computer was stuck before this start, and its watchdog restarted it.");
        }
        port::outw(ports + STATE, IS_LATE);
        port::outw(ports + LAST_STATE, HAS_RESTARTED);
        // Some firmware does not let anybody use it.
        change_control(ports, |control| control & !ONLY_COUNTS);
        if port::inw(ports + CONTROL) & ONLY_COUNTS != 0 {
            return;
        }
        // It counts in 0.6 seconds.
        let time = (SECONDS * 10 / 6) as u16;
        port::outw(ports + TIME, port::inw(ports + TIME) & !0x3ff | time);
        port::outw(ports + WIND_UP, 1);
        change_control(ports, |control| control & !STOPS);
    }
    PORTS.store(ports, Ordering::Release);
    println!("Watchdog: restarts the computer when it is stuck for {} seconds.", 2 * SECONDS);
    if wanted != Some("test") {
        sched::start_server(wind_up);
    }
}

/// For a kernel that has stopped, and wants to stay that way so that somebody can read why.
/// This needs no lock.
pub fn stop() {
    let ports = PORTS.swap(0, Ordering::AcqRel);
    if ports != 0 {
        // SAFETY: as in `start`.
        unsafe { change_control(ports, |control| control | STOPS | ONLY_COUNTS) };
    }
}

/// A thread does this, because interrupts can still work when nothing else does.
extern "C" fn wind_up(_: usize) {
    loop {
        let ports = PORTS.load(Ordering::Acquire);
        if ports == 0 {
            return;
        }
        // SAFETY: as in `start`.
        unsafe {
            port::outw(ports + WIND_UP, 1);
            port::outw(ports + STATE, IS_LATE);
        }
        sched::pause(PAUSE * 1_000_000_000);
    }
}

/// # Safety
///
/// These are the ports of a watchdog.
unsafe fn change_control(ports: u16, change: impl FnOnce(u16) -> u16) {
    // SAFETY: the caller promises it. Writing this bit would send a message to all processors.
    unsafe {
        let control = port::inw(ports + CONTROL) & !HAS_MESSAGE;
        port::outw(ports + CONTROL, change(control));
    }
}

/// The first port of the watchdog, if this device has it.
fn find(device: &PciDevice) -> Option<u16> {
    const PORTS_AT: u8 = 0x50;
    const IS_ENABLED_AT: u8 = 0x54;
    const IS_ENABLED: u16 = 1 << 8;

    if device.vendor_id != VENDOR {
        return None;
    }
    let ports = if DEVICES.contains(&device.device_id) {
        let is_enabled = device.read(IS_ENABLED_AT) & IS_ENABLED != 0;
        is_enabled.then(|| device.read(PORTS_AT) & !0x1f)?
    } else if OLD_BRIDGES.iter().any(|range| range.contains(&device.device_id)) {
        find_old(device)?
    } else {
        return None;
    };
    (ports != 0).then_some(ports)
}

/// In older chipsets it is behind the ports for power, and what prevents a restart is elsewhere.
fn find_old(device: &PciDevice) -> Option<u16> {
    const POWER_PORTS_AT: u8 = 0x40;
    const WATCHDOG: u16 = 0x60;
    const SETTINGS_AT: u8 = 0xf0;
    const SETTINGS: usize = 0x3410;
    const NO_RESTART: u32 = 1 << 5;

    let power = device.read(POWER_PORTS_AT) & 0xff80;
    let settings = device.read32(SETTINGS_AT);
    if power == 0 || settings & 1 == 0 {
        return None;
    }
    let page = (settings & !0x3fff) as usize + SETTINGS / 4096 * 4096;
    let page = paging::map_device(page, 4096, DeviceMemory::Uncached).ok()?;
    let register = (page + SETTINGS % 4096) as *mut u32;
    // SAFETY: the chipset has these settings at this address, and `map_device` has mapped them.
    let can_restart = unsafe {
        register.write_volatile(register.read_volatile() & !NO_RESTART);
        register.read_volatile() & NO_RESTART == 0
    };
    can_restart.then_some(power + WATCHDOG)
}
