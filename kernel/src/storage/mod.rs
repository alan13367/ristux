pub mod block;
mod cache;
pub mod partitions;
pub mod ramdisk;

pub fn init(boot_info: &crate::multiboot::BootInfo) {
    crate::drivers::virtio_blk::init();
    crate::drivers::ahci::init();
    block::init(boot_info);
    crate::fs::refresh_block_devices();
    ramdisk::init();
    ramdisk::self_test();
    if crate::boot_config::is_installer() {
        // The installer only uses the disk that its user agrees to erase.
        add_root_image(boot_info);
    } else {
        mount_hybrid_ext2();
    }
}

/// The system to install comes as the boot module `rootimage`.
fn add_root_image(boot_info: &crate::multiboot::BootInfo) {
    match boot_info
        .modules()
        .find(|module| module.command_line.split_whitespace().next() == Some("rootimage"))
    {
        Some(module) => crate::fs::vfs::add_boot_file("/install/root.img", module.bytes()),
        None => crate::println!("WARNING: the boot loader did not load the system to install."),
    }
}

fn mount_hybrid_ext2() {
    if crate::drivers::virtio_blk::self_test() {
        crate::println!("VirtIO block self-test passed (ext2 magic 0xEF53).");
    }
    if crate::fs::ext2::self_test().is_ok() {
        crate::println!("Ext2 parser self-test passed.");
    }
    crate::fs::mount_hybrid_ext2();
}

pub fn stats() -> ramdisk::StorageStats {
    ramdisk::stats()
}
