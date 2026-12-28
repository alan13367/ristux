#![no_std]
#![no_main]

extern crate alloc;

use core::arch::global_asm;

global_asm!(include_str!("../boot/multiboot2_header.asm"));
global_asm!(include_str!("../boot/boot.asm"));

mod acpi;
mod arch;
mod boot_config;
mod config;
mod console;
mod drivers;
mod dynamic_linker;
mod entropy;
mod firmware;
mod fs;
mod initrd;
mod ipc;
mod last_words;
mod log;
mod memory;
mod messages;
mod multiboot;
mod net;
mod panic;
mod power;
mod process;
mod sched;
mod security;
mod shell;
mod signal;
mod smp;
mod sound;
mod storage;
mod sync;
mod syscall;
mod testing;
mod time;
mod tty;
mod userspace;

unsafe extern "C" {
    static mut boot_stack_bottom: u64;
}

/// Marks the end of the boot stack. The boot page tables lie below it, so an
/// overflow would otherwise corrupt memory mappings unnoticed.
const BOOT_STACK_CANARY: u64 = 0x5afe_57ac_b007_c0de;

/// Where the mark is. The linker knows a low address, which goes away.
fn boot_stack_end() -> *mut u64 {
    (&raw mut boot_stack_bottom).wrapping_byte_add(memory::paging::KERNEL_HIGH_BASE)
}

fn boot_stack_intact() -> bool {
    // SAFETY: the stack is always there.
    unsafe { core::ptr::read_volatile(boot_stack_end()) == BOOT_STACK_CANARY }
}

#[unsafe(no_mangle)]
pub extern "C" fn kernel_main(multiboot_magic: u32, multiboot_info_addr: u32) -> ! {
    // SAFETY: the stack is not that full yet.
    unsafe { core::ptr::write_volatile(boot_stack_end(), BOOT_STACK_CANARY) };
    log::init();

    println!("{}", config::KERNEL_HELLO);
    println!("Multiboot2 magic: {:#010x}", multiboot_magic);
    println!("Multiboot2 info:  {:#010x}", multiboot_info_addr);

    if multiboot_magic != config::MULTIBOOT2_BOOTLOADER_MAGIC {
        panic!("invalid Multiboot2 magic: {:#010x}", multiboot_magic);
    }

    println!("Multiboot2 handoff validated.");
    arch::x86_64::init();
    arch::x86_64::idt::trigger_breakpoint();

    let boot_info = unsafe {
        multiboot::BootInfo::load(multiboot_info_addr as usize)
            .unwrap_or_else(|message| panic!("{}", message))
    };
    boot_info.print_summary();
    memory::init(&boot_info);
    sched::init();
    let boot_info = boot_info.through_physical_map();
    boot_config::init(boot_info.command_line());
    tty::configure_keyboard_layout();
    acpi::init(boot_info.acpi_rsdp());
    power::init();
    time::init();
    entropy::init();
    console::init(boot_info.framebuffer());
    let initrd =
        initrd::Initrd::from_boot_info(&boot_info).unwrap_or_else(|message| panic!("{}", message));
    initrd.print_summary();
    firmware::init(&boot_info);
    last_words::show();
    fs::init(&initrd);
    dynamic_linker::init();
    userspace::init();
    process::init();
    ipc::init();
    security::init();
    tty::init();
    // Drivers ask for their interrupts.
    arch::x86_64::interrupts::init();
    power::start();
    net::init();
    storage::init(&boot_info);
    drivers::devices::start_screens();
    shell::init();

    println!(
        "Initial timer tick count: {}",
        arch::x86_64::interrupts::timer_ticks()
    );

    memory::paging::protect_kernel();
    arch::x86_64::speculation::init();
    arch::x86_64::speed::init();
    sched::rest::init();
    smp::init();
    memory::paging::forget_low_addresses();
    testing::run_kernel_self_tests();
    assert!(boot_stack_intact(), "the boot stack overflowed");

    console::reset();
    console::start();
    process::start_alarms();
    net::start();
    fs::saving::init();
    fs::ahead::start();
    drivers::usb::start();
    drivers::sdhci::watch();
    sound::start();
    drivers::input::start();
    drivers::wireless::start();
    drivers::watchdog::start();
    arch::x86_64::hardware_errors::start_watch();
    // An installed disk can have several versions of the system, and the boot loader chooses one.
    // If the disk is encrypted, a program from the boot files opens it first.
    let first = boot_config::value("rdinit")
        .or_else(|| boot_config::value("init"))
        .unwrap_or("/bin/init");
    println!("init: spawning {}", first);
    if let Err(err) = process::start_init(first) {
        panic!("cannot run {}: {:?}", first, err);
    }
    // From here on this is what the CPU does when no program wants it.
    sched::idle();
}

#[inline(always)]
pub fn halt_loop() -> ! {
    loop {
        arch::x86_64::instructions::halt();
    }
}
