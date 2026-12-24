pub mod block;
mod cache;
pub mod partitions;
pub mod ramdisk;

use crate::time::uptime_millis;

pub fn init(boot_info: &crate::multiboot::BootInfo) {
    crate::drivers::devices::start_disks();
    // The system can be on a USB disk.
    crate::drivers::usb::init();
    block::init(boot_info);
    crate::fs::refresh_block_devices();
    ramdisk::init();
    ramdisk::self_test();
    if crate::boot_config::is_installer() {
        // The installer only uses the disk that its user agrees to erase.
        add_root_image(boot_info);
    } else {
        wait_for_root();
        crate::fs::mount_root();
    }
}

/// A USB disk with the system may need a while before it shows up.
fn wait_for_root() {
    const LIMIT_MS: u64 = 10_000;
    let end = uptime_millis() + LIMIT_MS;
    while crate::fs::root_device().is_none() && crate::drivers::usb::look_again() {
        if uptime_millis() > end {
            break;
        }
    }
}

/// The system to install comes as the boot module `rootimage`.
fn add_root_image(boot_info: &crate::multiboot::BootInfo) {
    match boot_info
        .modules()
        .find(|module| module.command_line.split_whitespace().next() == Some("rootimage"))
    {
        Some(module) => {
            if let Err(err) = crate::fs::add_boot_file("/install/root.img", module.bytes()) {
                crate::println!("WARNING: cannot add the system to install: {}.", err);
            }
        }
        None => crate::println!("WARNING: the boot loader did not load the system to install."),
    }
}

pub fn stats() -> ramdisk::StorageStats {
    ramdisk::stats()
}
