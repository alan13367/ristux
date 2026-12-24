//! What the hardware says when it is broken: machine checks of the processor, and
//! interrupts that cannot be turned off.
//!
//! Both can come at any time, also while this CPU holds a lock. Their handlers therefore
//! only note what happened, unless they end the system. An ordinary interrupt follows,
//! which reports it.

use core::{
    arch::x86_64::__cpuid,
    fmt,
    sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};

use super::{apic, idt::TrapFrame, instructions, port, tsc};
use crate::{
    memory::{
        paging::{read_msr, write_msr},
        refcount,
    },
    sched,
    sync::spinlock::is_panicking,
};

/// The ordinary interrupt.
pub const REPORT_VECTOR: u8 = 0xf3;

const CAPABILITIES: u32 = 0x179;
const STATE: u32 = 0x17a;
const CONTROL: u32 = 0x17b;
/// Each bank has four registers: control, status, address, and more.
const FIRST_BANK: u32 = 0x400;

const CPUID_MACHINE_CHECK: u32 = 1 << 7;
const CPUID_BANKS: u32 = 1 << 14;
/// In the capabilities
const HAS_CONTROL: u64 = 1 << 8;
const CAN_RECOVER: u64 = 1 << 24;
/// In the state: the interrupted code can go on, and an exception is being handled.
const CAN_RETURN: u64 = 1 << 0;
const IN_PROGRESS: u64 = 1 << 2;

/// The number of banks of each CPU. 0 also means that it was not asked yet.
static BANKS: AtomicU32 = AtomicU32::new(0);

/// The status of a bank.
#[derive(Clone, Copy)]
struct Status(u64);

impl Status {
    const VALID: u64 = 1 << 63;
    const LOST_OTHERS: u64 = 1 << 62;
    const UNCORRECTED: u64 = 1 << 61;
    const ENABLED: u64 = 1 << 60;
    const HAS_ADDRESS: u64 = 1 << 58;
    const STATE_IS_BROKEN: u64 = 1 << 57;
    /// These two exist only if the processor can recover.
    const IS_SIGNALED: u64 = 1 << 56;
    const NEEDS_ACTION: u64 = 1 << 55;

    fn has(self, bits: u64) -> bool {
        self.0 & bits == bits
    }

    /// What has failed. The numbers have the same meaning on all processors.
    fn place(self) -> &'static str {
        let code = self.0 as u16 & !0x1000;
        match code {
            0x0005 => "the memory for microcode",
            0x0400 => "the timer of the processor",
            0x000c..=0x000f => "a cache",
            0x0010..=0x001f => "the cache for page tables",
            0x0080..=0x00ff | 0x0280..=0x02ff => "the memory",
            0x0100..=0x01ff => "a cache",
            0x0800..=0x0fff => "the bus or memory",
            _ => "the processor",
        }
    }
}

#[derive(Clone, Copy)]
struct Report {
    cpu: u32,
    bank: u32,
    status: Status,
    address: Option<u64>,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let kind = if self.status.has(Status::UNCORRECTED) {
            "error"
        } else {
            "corrected error"
        };
        write!(
            f,
            "{kind} in {} (CPU {}, bank {}, status {:#018x}",
            self.status.place(),
            self.cpu,
            self.bank,
            self.status.0
        )?;
        if let Some(address) = self.address {
            write!(f, ", address {address:#x}")?;
        }
        if self.status.has(Status::LOST_OTHERS) {
            write!(f, ", and others")?;
        }
        write!(f, ")")
    }
}

fn read_bank(bank: u32) -> Option<Report> {
    let first = FIRST_BANK + bank * 4;
    let status = Status(read_msr(first + 1));
    status.has(Status::VALID).then(|| Report {
        cpu: apic::id(),
        bank,
        status,
        address: status.has(Status::HAS_ADDRESS).then(|| read_msr(first + 2)),
    })
}

fn clear_bank(bank: u32) {
    write_msr(FIRST_BANK + bank * 4 + 1, 0);
}

fn banks() -> core::ops::Range<u32> {
    0..BANKS.load(Ordering::Relaxed)
}

/// Lets this CPU report errors.
pub fn init_cpu() {
    let features = __cpuid(1).edx;
    if features & CPUID_MACHINE_CHECK == 0 || features & CPUID_BANKS == 0 {
        return;
    }
    let capabilities = read_msr(CAPABILITIES);
    let count = capabilities as u32 & 0xff;
    if BANKS.load(Ordering::Relaxed) == 0 {
        BANKS.store(count, Ordering::Relaxed);
    }
    if capabilities & HAS_CONTROL != 0 {
        write_msr(CONTROL, u64::MAX);
    }
    // They survive a restart, unless the power was off.
    for bank in banks() {
        if let Some(report) = read_bank(bank) {
            crate::println!("Hardware: before the restart, there was an {}.", report);
        }
        write_msr(FIRST_BANK + bank * 4, u64::MAX);
        clear_bank(bank);
    }
    write_msr(STATE, 0);
    instructions::allow_machine_checks();
}

/// Reports what the banks of this CPU have, and empties them. Interrupts are off.
fn report_banks() {
    for bank in banks() {
        if let Some(report) = read_bank(bank) {
            clear_bank(bank);
            crate::println!("Hardware: {}.", report);
        }
    }
}

/// Runs on the stack of the thread if a program was interrupted, and otherwise on its own.
#[unsafe(no_mangle)]
extern "C" fn machine_check_dispatch(frame: &mut TrapFrame) {
    // Another one now would restart the computer.
    let state = read_msr(STATE);
    let can_recover = read_msr(CAPABILITIES) & CAN_RECOVER != 0;
    let mut broken = None;
    for report in banks().filter_map(read_bank) {
        let status = report.status;
        if !status.has(Status::UNCORRECTED | Status::ENABLED) {
            continue;
        }
        if !can_recover || status.has(Status::STATE_IS_BROKEN) {
            stop(frame, report);
        }
        if status.has(Status::IS_SIGNALED | Status::NEEDS_ACTION) {
            // What the program wanted to read does not exist any more.
            if !frame.is_user() {
                stop(frame, report);
            }
            broken = Some(report);
        }
    }
    if broken.is_none() && state & CAN_RETURN == 0 {
        // The error can be in another CPU, which explains it better.
        tsc::delay_us(200_000);
        panic!("the processor reports an error, rip {:#x}", frame.rip);
    }
    if let Some(report) = broken {
        clear_bank(report.bank);
        write_msr(STATE, 0);
        crate::println!("Hardware: {}.", report);
        if let Some(address) = report.address {
            // Nobody gets this memory again.
            let _ = refcount::try_increment(address as usize & !0xfff);
        }
        super::idt::raise_for_broken_memory(frame);
        return;
    }
    // The bank keeps the error until it is reported.
    write_msr(STATE, state & !IN_PROGRESS);
    apic::interrupt_self(REPORT_VECTOR);
}

fn stop(frame: &TrapFrame, report: Report) -> ! {
    panic!("hardware: {}, rip {:#x}", report, frame.rip);
}

/// The system controller has seen an error on a bus.
const SYSTEM_CONTROL: u16 = 0x61;
const BUS_ERROR: u8 = 1 << 7;
const DEVICE_ERROR: u8 = 1 << 6;
/// These take back the errors above, and turn the reports off.
const IGNORE_BUS: u8 = 1 << 2;
const IGNORE_DEVICES: u8 = 1 << 3;

static BUS_ERRORS: AtomicUsize = AtomicUsize::new(0);
static DEVICE_ERRORS: AtomicUsize = AtomicUsize::new(0);
static UNKNOWN: AtomicUsize = AtomicUsize::new(0);

#[unsafe(no_mangle)]
extern "C" fn unmaskable_dispatch(_frame: &mut TrapFrame) {
    if is_panicking() {
        crate::halt_loop();
    }
    // SAFETY: this only concerns these errors.
    let reason = unsafe { port::inb(SYSTEM_CONTROL) };
    let mut ignore = 0;
    if reason & BUS_ERROR != 0 {
        BUS_ERRORS.fetch_add(1, Ordering::Relaxed);
        ignore |= IGNORE_BUS;
    }
    if reason & DEVICE_ERROR != 0 {
        DEVICE_ERRORS.fetch_add(1, Ordering::Relaxed);
        ignore |= IGNORE_DEVICES;
    }
    if ignore == 0 {
        UNKNOWN.fetch_add(1, Ordering::Relaxed);
    } else {
        let control = reason & 0xf;
        // SAFETY: as above.
        unsafe {
            port::outb(SYSTEM_CONTROL, control | ignore);
            port::outb(SYSTEM_CONTROL, control & !ignore);
        }
    }
    apic::interrupt_self(REPORT_VECTOR);
}

/// The ordinary interrupt after one of the others.
pub fn report() {
    report_banks();
    for (count, reason) in [
        (&BUS_ERRORS, "an error on a bus (SERR)"),
        (&DEVICE_ERRORS, "an error of a device (IOCHK)"),
        (&UNKNOWN, "an interrupt without a reason (NMI)"),
    ] {
        match count.swap(0, Ordering::Relaxed) {
            0 => {}
            1 => crate::println!("Hardware: {}.", reason),
            count => crate::println!("Hardware: {}, {} times.", reason, count),
        }
    }
}

/// Corrected errors give no interrupt. They tell early that something will break.
extern "C" fn watch(_: usize) {
    const PAUSE: u64 = 60_000_000_000;
    let Some(thread) = sched::current_arc() else {
        return;
    };
    loop {
        for cpu in (0..u64::BITS).filter(|cpu| sched::online_cpus() & 1 << cpu != 0) {
            sched::set_allowed_cpus(&thread, 1 << cpu);
            sched::schedule();
            instructions::without_interrupts(report);
        }
        sched::pause(PAUSE);
    }
}

/// Starts a thread that asks all CPUs for errors from time to time.
pub fn start_watch() {
    let count = banks().len();
    crate::println!("Hardware errors: {} banks for each CPU.", count);
    if count > 0
        && let Some(thread) = sched::Thread::for_kernel(watch, 0)
    {
        sched::start(thread);
    }
}
