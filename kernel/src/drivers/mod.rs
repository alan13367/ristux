pub mod ahci;
pub mod devices;
pub mod display;
pub mod framebuffer;
pub mod hda;
pub mod input;
pub mod intel_net;
pub mod keyboard;
pub mod nvme;
pub mod pci;
pub mod ps2;
pub mod rtl8168;
pub mod screens;
pub mod sdhci;
pub mod serial;
pub mod usb;
pub mod vga;
pub mod virtio_blk;
pub mod virtio_net;
pub mod watchdog;
pub mod wireless;

pub struct DriverInfo {
    pub name: &'static str,
    pub kind: &'static str,
}

const REGISTERED_DRIVERS: &[DriverInfo] = &[
    DriverInfo {
        name: "serial-com1",
        kind: "text-output",
    },
    DriverInfo {
        name: "vga-text",
        kind: "text-output",
    },
    DriverInfo {
        name: "ps2",
        kind: "input",
    },
    DriverInfo {
        name: "usb-hid",
        kind: "input",
    },
    DriverInfo {
        name: "usb-audio",
        kind: "sound",
    },
    DriverInfo {
        name: "hda",
        kind: "sound",
    },
    DriverInfo {
        name: "framebuffer",
        kind: "graphics-output",
    },
    DriverInfo {
        name: "virtio-net",
        kind: "network",
    },
    DriverInfo {
        name: "rtl8168",
        kind: "network",
    },
    DriverInfo {
        name: "ahci",
        kind: "block",
    },
    DriverInfo {
        name: "nvme",
        kind: "block",
    },
    DriverInfo {
        name: "sdhci",
        kind: "block",
    },
    DriverInfo {
        name: "virtio-blk",
        kind: "block",
    },
];

pub fn init() {
    serial::init();
}

/// For messages about devices.
fn interrupt_name(has_interrupts: bool) -> &'static str {
    if has_interrupts {
        "with interrupts"
    } else {
        "without interrupts"
    }
}

pub fn registered_drivers() -> &'static [DriverInfo] {
    REGISTERED_DRIVERS
}
