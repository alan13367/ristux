pub mod block;
mod cache;
pub mod encrypted;
pub mod packed;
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
    wait_for_root();
    crate::fs::mount_root();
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

pub fn stats() -> ramdisk::StorageStats {
    ramdisk::stats()
}
