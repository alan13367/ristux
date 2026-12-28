pub mod ahci;
pub mod devices;
pub mod display;
pub mod framebuffer;
pub mod gpu;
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
