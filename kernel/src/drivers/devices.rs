//! The devices of the computer, and which driver each of them has.

use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::fmt::Write;

use super::{ahci, intel_net, nvme, pci, rtl8168, screens, sdhci, virtio_blk, virtio_net};
use crate::{net::Card, storage::block, sync::spinlock::SpinLock};

/// How a driver knows its devices.
enum Match {
    /// Class, subclass, and programming interface.
    Class(u32),
    /// The maker, and the numbers of its products.
    Products(u16, &'static [u16]),
}

struct Driver {
    name: &'static str,
    matches: Match,
    start: Start,
}

enum Start {
    /// Returns the names of the disks, such as `sda sdb`.
    Disks(fn(&pci::PciDevice) -> Result<String, &'static str>),
    Card(fn(&pci::PciDevice) -> Result<Box<dyn Card>, &'static str>),
    /// Returns the name of the monitor.
    Screen(fn(&pci::PciDevice) -> Result<String, &'static str>),
}

/// The disks, in the order in which they are searched for a system.
const DISK_DRIVERS: &[Driver] = &[
    Driver {
        name: "virtio-blk",
        matches: Match::Products(virtio_blk::VENDOR, &[virtio_blk::LEGACY_DEVICE]),
        start: Start::Disks(virtio_blk::start),
    },
    Driver {
        name: "ahci",
        matches: Match::Class(0x01_06_01),
        start: Start::Disks(ahci::start),
    },
    Driver {
        name: "nvme",
        matches: Match::Class(0x01_08_02),
        start: Start::Disks(nvme::start),
    },
    Driver {
        name: "sdhci",
        matches: Match::Class(0x08_05_01),
        start: Start::Disks(sdhci::start),
    },
];

/// These start in the order of the devices.
const CARD_DRIVERS: &[Driver] = &[
    Driver {
        name: "virtio-net",
        matches: Match::Products(virtio_net::VENDOR, &[virtio_net::DEVICE]),
        start: Start::Card(virtio_net::start),
    },
    Driver {
        name: "rtl8168",
        matches: Match::Products(rtl8168::VENDOR, &[rtl8168::DEVICE]),
        start: Start::Card(rtl8168::start),
    },
    Driver {
        name: "intel",
        matches: Match::Products(intel_net::VENDOR, intel_net::OLD),
        start: Start::Card(intel_net::start),
    },
    Driver {
        name: "intel",
        matches: Match::Products(intel_net::VENDOR, intel_net::NEW),
        start: Start::Card(intel_net::start),
    },
    Driver {
        name: "intel",
        matches: Match::Products(intel_net::VENDOR, intel_net::LATEST),
        start: Start::Card(intel_net::start),
    },
];

/// Those that can change the size of the picture.
const SCREEN_DRIVERS: &[Driver] = &[
    Driver {
        name: "intel-display",
        matches: Match::Products(screens::INTEL_VENDOR, screens::INTEL_DEVICES),
        start: Start::Screen(screens::start_intel),
    },
    Driver {
        name: "bochs",
        matches: Match::Products(screens::BOCHS_VENDOR, &[screens::BOCHS_DEVICE]),
        start: Start::Screen(screens::start_bochs),
    },
];

/// What became of a device.
struct Report {
    device: pci::PciDevice,
    driver: &'static str,
    result: Result<String, &'static str>,
}

static REPORTS: SpinLock<Vec<Report>> = SpinLock::new(Vec::new());

/// Remembers which driver took a device, with the names of what it has found, or why it
/// does not work.
pub fn report(device: &pci::PciDevice, driver: &'static str, result: Result<String, &'static str>) {
    if let Err(error) = result {
        crate::println!("{} at {}: {}.", driver, place(device), error);
    }
    REPORTS.lock().push(Report {
        device: *device,
        driver,
        result,
    });
}

/// Starts all disks.
pub fn start_disks() {
    let devices = pci::scan_all();
    for driver in DISK_DRIVERS {
        for device in devices.iter().filter(|device| driver.matches.fits(device)) {
            driver.start(device);
        }
    }
}

/// Finds out which sizes the screen can have.
pub fn start_screens() {
    for device in pci::scan_all() {
        let mut drivers = SCREEN_DRIVERS.iter();
        if let Some(driver) = drivers.find(|driver| driver.matches.fits(&device)) {
            driver.start(&device);
        }
    }
}

/// Starts all network cards.
pub fn start_cards() {
    for device in pci::scan_all() {
        if let Some(driver) = CARD_DRIVERS
            .iter()
            .find(|driver| driver.matches.fits(&device))
        {
            driver.start(&device);
        }
    }
}

impl Driver {
    fn start(&self, device: &pci::PciDevice) {
        let result = match self.start {
            Start::Disks(start) | Start::Screen(start) => start(device),
            Start::Card(start) => start(device).map(|card| {
                let (mac, has_interrupts) = (card.mac(), card.has_interrupts());
                let name = crate::net::add_card(card);
                crate::println!(
                    "Network card {}: {}, {}, {}.",
                    name,
                    self.name,
                    mac,
                    super::interrupt_name(has_interrupts)
                );
                name
            }),
        };
        report(device, self.name, result);
    }
}

impl Match {
    fn fits(&self, device: &pci::PciDevice) -> bool {
        match self {
            Self::Class(class) => device.class == *class,
            Self::Products(vendor, products) => {
                device.vendor_id == *vendor && products.contains(&device.device_id)
            }
        }
    }
}

fn place(device: &pci::PciDevice) -> String {
    format!("{:02x}:{:02x}.{}", device.bus, device.slot, device.func)
}

/// The text of `/proc/devices.txt`: a line for each device, with tabs between
///
/// - `pci`, the place, the number, the class, the driver, the state, the names of what the
///   driver has found or what is wrong, the revision, and the number of the subsystem,
/// - `usb`, the place, the number, the class, the drivers, the state, what is wrong, the
///   version, the speed in Mbit/s, its number on the bus, and the names of the maker and the
///   product,
/// - `disk`, the name, the device number, the sectors, the bus, `rw` or `ro`, and the model.
pub fn list() -> String {
    let mut text = String::new();
    let reports = REPORTS.lock();
    for device in pci::scan_all() {
        // The screen and the engines of a graphics chip have a driver each. One that works counts.
        let mut found = reports.iter().filter(|report| {
            let other = &report.device;
            (other.bus, other.slot, other.func) == (device.bus, device.slot, device.func)
        });
        let first = found.clone().next();
        let found = found.find(|report| report.result.is_ok()).or(first);
        let (driver, state, detail) = match found {
            Some(report) => match &report.result {
                Ok(names) => (report.driver, "ok", names.as_str()),
                Err(error) => (report.driver, "failed", *error),
            },
            None if needs_no_driver(device.class) => ("", "ok", ""),
            None => ("", "unsupported", ""),
        };
        let (revision, [vendor, product]) = (device.revision(), device.subsystem());
        let _ = writeln!(
            text,
            "pci\t{}\t{:04x}:{:04x}\t{:06x}\t{driver}\t{state}\t{detail}\t{revision:02x}\t\
             {vendor:04x}:{product:04x}",
            place(&device),
            device.vendor_id,
            device.device_id,
            device.class,
        );
    }
    drop(reports);
    super::usb::list(&mut text);
    crate::sound::list(&mut text);
    for disk in block::all() {
        let (major, minor) = disk.number(0);
        let _ = writeln!(
            text,
            "disk\t{}\t{major}:{minor}\t{}\t{}\t{}\t{}",
            disk.name,
            disk.sectors,
            disk.bus.text(),
            if disk.is_read_only() { "ro" } else { "rw" },
            disk.model
        );
    }
    text
}

/// Bridges and the like work by themselves, and the firmware has set up the screen.
fn needs_no_driver(class: u32) -> bool {
    matches!(class >> 16, 0x03 | 0x05 | 0x06 | 0x08 | 0x0b)
}
