pub const MULTIBOOT2_BOOTLOADER_MAGIC: u32 = 0x36d7_6289;
pub const KERNEL_HELLO: &str = "Hello from my Rust kernel loaded by GRUB.";
pub const PIT_TARGET_HZ: u32 = 100;
pub const KERNEL_HEAP_SIZE: usize = 512 * 1024 * 1024;

/// What `uname` says. Programs and scripts choose by the first name what they do, and what
/// Ristux offers them is the interface of Linux. `/etc/os-release` says what it really is.
pub const SYSTEM_NAME: &str = "Linux";
pub const RELEASE: &str = "6.12.0-ristux";
pub const VERSION: &str = "#1 SMP PREEMPT Ristux 0.1.0";
