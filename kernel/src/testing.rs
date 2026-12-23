use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{drivers, dynamic_linker, memory, net, process, smp, storage, task, time, userspace};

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
        crate::drivers::usb::self_test(),
        "USB keyboard report self-test failed",
    );
    ensure(
        crate::power::self_test(),
        "ACPI power table self-test failed",
    );
    ensure(
        !drivers::registered_drivers().is_empty(),
        "no kernel drivers registered",
    );
    let scheduler = task::scheduler::stats();
    ensure(
        scheduler.task_count >= 4,
        "scheduler did not create kernel tasks",
    );
    let userspace = userspace::stats();
    ensure(userspace.processes_loaded >= 1, "no user process loaded");
    // Phase A: /bin/init now runs as a real ring-3 process and is expected to
    // stay alive for the lifetime of the kernel, so we no longer require an
    // exit status from it during self-tests.
    let processes = process::stats();
    ensure(
        processes.process_count >= 1,
        "process table did not initialize init process",
    );
    let storage = storage::stats();
    ensure(storage.files >= 1, "storage layer did not persist files");
    let net = net::stats();
    ensure(net.tx_frames >= 3, "network stack did not transmit frames");
    ensure(
        net.udp_sockets >= 1,
        "network stack did not bind UDP socket",
    );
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
    let smp = smp::stats();
    ensure(smp.started_cpus >= 1, "SMP did not start bootstrap CPU");
    ensure(
        smp.acpi_table_detected && smp.local_apic_mapped,
        "SMP firmware/APIC discovery did not complete",
    );
    ensure(smp.shared_lock_audit_passed, "SMP lock audit did not pass");
    ensure(
        smp.tlb_shootdown_timeouts == 0,
        "SMP TLB shootdown acknowledgement timed out",
    );
    let sched = crate::sched::stats();
    ensure(sched.cpu_count >= 1, "per-CPU scheduler did not initialize");
    ensure(
        sched.user_cpu_count == 1,
        "userspace scheduler is not constrained to one CPU",
    );
    ensure(
        sched.non_bootstrap_dispatches == 0,
        "userspace scheduler dispatched on an application processor",
    );
    ensure(
        storage::partitions::self_test(),
        "partition table self-test failed",
    );
    if storage::block::name().is_none() {
        crate::println!("No system disk: skipping disk self-tests.");
    } else if crate::boot_config::is_installer()
        || !crate::fs::vfs::root_is_whole_disk()
    {
        crate::println!("Partitioned disk mode: skipping whole-disk ext2 self-tests.");
    } else {
        ensure(
            !drivers::virtio_blk::is_present() || drivers::virtio_blk::self_test(),
            "VirtIO block layer self-test failed",
        );
        ensure(
            crate::fs::ext2::self_test().is_ok(),
            "ext2 read-only parser self-test failed",
        );
    }
    ensure(
        crate::drivers::virtio_queue::self_test(),
        "VirtIO virtqueue layer self-test failed",
    );
    ensure(
        crate::drivers::vga::self_test(),
        "VGA ANSI terminal self-test failed",
    );
    crate::println!("VGA ANSI terminal self-test passed");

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
    match drivers::framebuffer::stats() {
        Some(screen) => crate::println!(
            "Console: {}x{}x{} framebuffer, text scale {}, serial port {}",
            screen.width,
            screen.height,
            screen.bits_per_pixel,
            screen.scale,
            drivers::serial::is_present()
        ),
        None => crate::println!(
            "Console: VGA text, serial port {}",
            drivers::serial::is_present()
        ),
    }

    crate::println!(
        "Scheduler stats: {} tasks, {} ready, {} timer dispatches",
        scheduler.task_count,
        scheduler.ready_count,
        scheduler.preemption_count
    );
    crate::println!(
        "Userspace stats: {} process(es), {} syscall(s), init exit {:?}, last exit {:?}",
        userspace.processes_loaded,
        userspace.syscalls_handled,
        userspace.init_exit_status,
        userspace.last_exit_status
    );
    crate::println!(
        "Process table stats: {} process(es)",
        processes.process_count
    );
    crate::println!(
        "Process fd stats: {} descriptor(s), {} cwd(s), checksum {}",
        processes.fd_count,
        processes.cwd_count,
        processes.fd_path_checksum
    );
    crate::println!(
        "Storage stats: {} byte RAM disk, {} persistent file(s)",
        storage.bytes,
        storage.files
    );
    crate::println!(
        "Network stats: {} rx, {} tx, {} ARP entrie(s), {} UDP socket(s)",
        net.rx_frames,
        net.tx_frames,
        net.arp_entries,
        net.udp_sockets
    );
    crate::println!(
        "Time stats: boot unix {}, uptime {} ms, file timestamp counter {}",
        time.boot_unix_time,
        time.uptime_millis,
        time.file_timestamp_counter
    );
    crate::println!(
        "Dynamic linker stats: {} librar(y/ies), {} symbol(s), {} relocation(s)",
        linker.libraries_loaded,
        linker.symbols_exported,
        linker.relocations_applied
    );
    crate::println!(
        "SMP stats: {} CPU(s), {} firmware, {} started, LAPIC {:#x}, APIC version {:#x}, mapped {}, AP boots {}/{}, trampoline {}, {} IPI(s), {} dispatch(es), {} TLB broadcast(s), {} ack(s), {} timeout(s)",
        smp.cpu_count,
        smp.firmware_cpu_count,
        smp.started_cpus,
        smp.local_apic_addr,
        smp.apic_version,
        smp.local_apic_mapped,
        smp.booted_aps,
        smp.ap_start_attempts,
        smp.trampoline_installed,
        smp.ipis_sent,
        smp.scheduled_tasks,
        smp.tlb_shootdown_broadcasts,
        smp.tlb_shootdown_acks,
        smp.tlb_shootdown_timeouts
    );
    crate::println!(
        "Scheduler stats: {} CPU(s), {} userspace CPU(s), {} queued, {} dispatch(es), {} AP dispatch(es), {} idle loop(s)",
        sched.cpu_count,
        sched.user_cpu_count,
        sched.queued,
        sched.dispatches,
        sched.non_bootstrap_dispatches,
        sched.idle_loops
    );
}

fn ensure(condition: bool, message: &'static str) {
    if !condition {
        FAILURES.fetch_add(1, Ordering::Relaxed);
        crate::println!("SELF-TEST FAILED: {}", message);
    }
}
