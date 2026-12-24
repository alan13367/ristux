pub mod ahci;
pub mod devices;
pub mod font;
pub mod framebuffer;
pub mod input;
pub mod intel_net;
pub mod keyboard;
pub mod nvme;
pub mod pci;
pub mod rtl8168;
pub mod serial;
pub mod usb;
pub mod vga;
pub mod virtio_blk;
pub mod virtio_net;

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
        name: "ps2-keyboard",
        kind: "input",
    },
    DriverInfo {
        name: "usb-keyboard",
        kind: "input",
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
        name: "virtio-blk",
        kind: "block",
    },
];

pub fn init() {
    serial::init();
    vga::clear_screen();
    vga::init_cursor();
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
