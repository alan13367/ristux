use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{drivers, dynamic_linker, memory, net, process, smp, storage, time};

static FAILURES: AtomicUsize = AtomicUsize::new(0);

/// Checks the running kernel. A failure is reported and the boot goes on, so
/// that one broken part does not make a PC unusable. With `ristux.strict` on
/// the kernel command line it stops the boot instead.
pub fn run_kernel_self_tests() {
    run();
    match FAILURES.load(Ordering::Relaxed) {
        0 => crate::println!("Kernel self-test harness passed."),
        count if crate::boot_config::contains("ristux.strict") => {
            panic!("{} kernel self-test(s) failed", count)
        }
        count => crate::println!("WARNING: {} kernel self-test(s) failed.", count),
    }
}

fn run() {
    let stats = memory::stats();
    ensure(
        stats.frames.free_frames > 0,
        "frame allocator reported no free frames",
    );
    ensure(stats.heap.used_bytes > 0, "heap self-test did not allocate");
    ensure(
        crate::arch::x86_64::speculation::self_test(),
        "limits for guesses of the processor are wrong",
    );
    ensure(
        crate::arch::x86_64::aes::self_test(),
        "the processor encrypts wrongly",
    );
    ensure(
        memory::paging::is_protected(),
        "memory of the kernel can be both written and run",
    );
    ensure(
        memory::paging::is_cached(),
        "memory of the kernel is used without the caches",
    );
    ensure(
        crate::drivers::usb::self_test(),
        "USB self-test failed: input reports or network blocks",
    );
    ensure(
        crate::sound::self_test(),
        "sound self-test failed: rates or formats",
    );
    ensure(
        crate::drivers::ps2::self_test(),
        "PS/2 scancode self-test failed",
    );
    ensure(
        crate::power::self_test(),
        "ACPI power table self-test failed",
    );
    ensure(
        !drivers::registered_drivers().is_empty(),
        "no kernel drivers registered",
    );
    ensure(crate::sched::self_test(), "scheduler self-test failed");
    ensure(
        crate::firmware::self_test(),
        "a fault of the firmware was not noticed",
    );
    ensure(crate::sync::mutex::self_test(), "mutex self-test failed");
    ensure(
        crate::sync::shared_mutex::self_test(),
        "shared mutex self-test failed",
    );
    let processes = process::stats();
    let storage = storage::stats();
    ensure(storage.files >= 1, "storage layer did not persist files");
    let net = net::stats();
    let time = time::stats();
    ensure(
        time.boot_unix_time > 0,
        "timekeeper did not read wall clock",
    );
    let linker = dynamic_linker::stats();
    ensure(
        linker.libraries_loaded >= 1 && linker.relocations_applied >= 4,
        "dynamic linker did not resolve the Rust runtime shim",
    );
    ensure(smp::self_test(), "SMP self-test failed");
    let sched = crate::sched::stats();
    ensure(sched.cpus >= 1, "per-CPU scheduler did not initialize");
    ensure(
        storage::partitions::self_test(),
        "partition table self-test failed",
    );
    ensure(
        crate::drivers::sdhci::self_test(),
        "SD card self-test failed",
    );
    if let Err(what) = crate::console::self_test() {
        panic!("console self-test failed: {}", what);
    }
    crate::println!("Console self-test passed.");

    crate::println!(
        "Memory manager stats: {} free frames, heap {:#x}..{:#x}, {} used / {} free bytes",
        stats.frames.free_frames,
        stats.heap.start,
        stats.heap.end,
        stats.heap.used_bytes,
        stats.heap.free_bytes
    );

    crate::println!("Registered drivers:");
    for driver in drivers::registered_drivers() {
        crate::println!("  {} ({})", driver.name, driver.kind);
    }
    crate::println!("Serial port: {}", drivers::serial::is_present());

    crate::println!(
        "Process table stats: {} process(es)",
        processes.process_count
    );
    crate::println!("Process fd stats: {} descriptor(s)", processes.fd_count);
    crate::println!(
        "Storage stats: {} byte RAM disk, {} persistent file(s)",
        storage.bytes,
        storage.files
    );
    crate::println!(
        "Network stats: {} rx, {} tx, {} ARP entrie(s), {} TCP and {} other socket(s)",
        net.rx_frames,
        net.tx_frames,
        net.arp_entries,
        net.tcp_sockets,
        net.datagram_sockets
    );
    crate::println!(
        "Time stats: boot unix {}, uptime {} ms",
        time.boot_unix_time,
        time.uptime_millis
    );
    crate::println!(
        "Dynamic linker stats: {} librar(y/ies), {} symbol(s), {} relocation(s)",
        linker.libraries_loaded,
        linker.symbols_exported,
        linker.relocations_applied
    );
    crate::println!(
        "Scheduler stats: {} userspace CPU(s), {} thread(s), {} switch(es), {} flush(es), {} kernel stack(s), {} in use, {} byte(s) deep",
        sched.cpus,
        sched.threads,
        sched.switches,
        sched.flushes,
        sched.stacks.created,
        sched.stacks.in_use,
        sched.stacks.deepest
    );
}

fn ensure(condition: bool, message: &'static str) {
    if !condition {
        FAILURES.fetch_add(1, Ordering::Relaxed);
        crate::println!("SELF-TEST FAILED: {}", message);
    }
}
