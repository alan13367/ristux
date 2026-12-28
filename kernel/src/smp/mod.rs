//! Finds the CPUs of the computer and starts them.

use alloc::{vec, vec::Vec};
use core::{
    arch::asm,
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use crate::{
    acpi,
    arch::x86_64::{apic, interrupts, speculation, speed, tsc},
    boot_config,
    memory::{frame_allocator::FRAME_SIZE, paging},
    sched::{self, MAX_CPUS},
};

/// How many CPUs besides the first have reached the kernel.
static STARTED: AtomicUsize = AtomicUsize::new(0);

const AP_TRAMPOLINE_BASE: usize = 0x8000;
const AP_TRAMPOLINE_PAGE: u8 = (AP_TRAMPOLINE_BASE >> 12) as u8;

unsafe extern "C" {
    static __ap_trampoline_start: u8;
    static __ap_trampoline_end: u8;
}

/// The first stack of each CPU, for a moment. One starts after the other.
#[repr(C, align(16))]
pub struct ApBootStack(UnsafeCell<[u8; 4096]>);

// SAFETY: only `ap_long_mode` uses it, on one CPU at a time.
unsafe impl Sync for ApBootStack {}

#[unsafe(no_mangle)]
pub static SMP_AP_BOOT_STACK: ApBootStack = ApBootStack(UnsafeCell::new([0; 4096]));

const AP_STACK_SIZE: usize = 16 * 1024;

/// The stacks on which the other CPUs start, and idle later.
#[repr(C, align(16))]
struct ApStack(UnsafeCell<[u8; AP_STACK_SIZE]>);

// SAFETY: each CPU uses only its own.
unsafe impl Sync for ApStack {}

static AP_STACKS: [ApStack; MAX_CPUS] =
    [const { ApStack(UnsafeCell::new([0; AP_STACK_SIZE])) }; MAX_CPUS];

/// Starts the other CPUs, which then run programs as well. The boot option
/// `maxcpus=<n>` limits their number.
pub fn init() {
    let found = discover_acpi_madt()
        .or_else(discover_mp_table)
        .unwrap_or_else(|| CpuDiscovery {
            source: "no table",
            apic_ids: vec![apic_id()],
        });
    let limit = boot_config::value("maxcpus")
        .and_then(|value| value.parse().ok())
        .unwrap_or(MAX_CPUS)
        .clamp(1, MAX_CPUS);
    crate::println!(
        "CPUs: {} found ({}), {} used at most.",
        found.apic_ids.len(),
        found.source,
        limit
    );
    sched::set_boot_apic_id(apic_id());
    // Without the APIC timer there is no way to interrupt programs on other CPUs.
    if !interrupts::uses_apic() || !install_ap_trampoline() {
        crate::println!("CPUs: only the first one can be used.");
        return;
    }
    for id in found.apic_ids.iter().skip(1).take(limit - 1) {
        let before = STARTED.load(Ordering::Acquire);
        send_init_sipi(*id);
        if !wait_for_start(before + 1) {
            crate::println!("CPU with APIC {} does not start.", id);
        }
    }
    crate::println!("CPUs: {} in use.", sched::cpu_count());
}

fn apic_id() -> u32 {
    if apic::is_mapped() { apic::id() } else { 0 }
}

struct CpuDiscovery {
    source: &'static str,
    apic_ids: Vec<u32>,
}

fn discover_acpi_madt() -> Option<CpuDiscovery> {
    acpi::table(b"APIC")?;
    let mut apic_ids = Vec::new();
    for (kind, entry) in acpi::madt_entries() {
        let (id, flags) = match kind {
            0 if entry.len() >= 8 => (u32::from(entry[3]), acpi::read_u32(entry, 4)?),
            9 if entry.len() >= 16 => (acpi::read_u32(entry, 4)?, acpi::read_u32(entry, 8)?),
            _ => continue,
        };
        // Firmware may list a CPU as both a local APIC and an x2APIC.
        if flags & 0x01 != 0 && !apic_ids.contains(&id) {
            apic_ids.push(id);
        }
    }
    // The CPU that is running this comes first; firmware may list it later.
    let boot = apic_ids.iter().position(|id| *id == apic::id())?;
    apic_ids.swap(0, boot);

    Some(CpuDiscovery {
        source: "ACPI MADT",
        apic_ids,
    })
}

fn discover_mp_table() -> Option<CpuDiscovery> {
    let floating = find_mp_floating_pointer()?;
    let config_addr = read_u32(floating + 4) as usize;
    if read_bytes(config_addr, 4) != *b"PCMP" {
        return None;
    }

    let table_len = read_u16(config_addr + 4) as usize;
    if table_len < 44 || !checksum_ok(config_addr, table_len) {
        return None;
    }

    let entry_count = read_u16(config_addr + 34) as usize;
    let mut entry = config_addr + 44;
    let end = config_addr + table_len;
    let mut apic_ids = Vec::new();
    let mut boot_apic = None;

    for _ in 0..entry_count {
        if entry >= end {
            break;
        }

        let typ = read_u8(entry);
        match typ {
            0 => {
                if entry + 20 > end {
                    return None;
                }
                let apic_id = read_u8(entry + 1) as u32;
                let flags = read_u8(entry + 3);
                if flags & 0x01 != 0 {
                    if flags & 0x02 != 0 {
                        boot_apic = Some(apic_id);
                    }
                    apic_ids.push(apic_id);
                }
                entry += 20;
            }
            1 => entry += 8,
            2 => entry += 8,
            3 | 4 => entry += 8,
            _ => return None,
        }
    }

    if apic_ids.is_empty() {
        return None;
    }
    if let Some(boot_apic) = boot_apic {
        if let Some(index) = apic_ids.iter().position(|id| *id == boot_apic) {
            apic_ids.swap(0, index);
        }
    }

    Some(CpuDiscovery {
        source: "Intel MP table",
        apic_ids,
    })
}

fn find_mp_floating_pointer() -> Option<usize> {
    let mut addr = 0x000f_0000usize;
    while addr < 0x0010_0000 {
        if read_bytes(addr, 4) == *b"_MP_" {
            let len = read_u8(addr + 8) as usize * 16;
            if len >= 16 && checksum_ok(addr, len) {
                return Some(addr);
            }
        }
        addr += 16;
    }
    None
}

fn install_ap_trampoline() -> bool {
    let start = ptr::addr_of!(__ap_trampoline_start) as *const u8;
    let end = ptr::addr_of!(__ap_trampoline_end) as *const u8;
    let size = (end as usize).saturating_sub(start as usize);
    if size == 0 || size > FRAME_SIZE {
        return false;
    }

    // SAFETY: this page is reserved, and the program for other CPUs fits into it.
    unsafe {
        ptr::copy_nonoverlapping(start, AP_TRAMPOLINE_BASE as *mut u8, size);
        ptr::write_bytes((AP_TRAMPOLINE_BASE + size) as *mut u8, 0, FRAME_SIZE - size);
    }
    true
}

/// Starts another CPU with the INIT and startup sequence and delays that Intel
/// documents.
fn send_init_sipi(apic_id: u32) {
    apic::send_init(apic_id);
    tsc::delay_us(10_000);
    for _ in 0..2 {
        apic::send_startup(apic_id, AP_TRAMPOLINE_PAGE);
        tsc::delay_us(200);
    }
}

/// Waits up to a second until this many other CPUs are ready.
fn wait_for_start(count: usize) -> bool {
    for _ in 0..10_000 {
        if sched::cpu_count() > count {
            return true;
        }
        tsc::delay_us(100);
    }
    false
}

fn checksum_ok(addr: usize, len: usize) -> bool {
    let mut sum = 0u8;
    for offset in 0..len {
        sum = sum.wrapping_add(read_u8(addr + offset));
    }
    sum == 0
}

fn read_bytes<const N: usize>(addr: usize, len: usize) -> [u8; N] {
    let mut bytes = [0u8; N];
    let count = len.min(N);
    for (offset, byte) in bytes.iter_mut().take(count).enumerate() {
        *byte = read_u8(addr + offset);
    }
    bytes
}

fn read_u8(addr: usize) -> u8 {
    // SAFETY: the callers only look into tables of the firmware, which are mapped.
    unsafe { ptr::read_volatile(addr as *const u8) }
}

fn read_u16(addr: usize) -> u16 {
    u16::from_le_bytes([read_u8(addr), read_u8(addr + 1)])
}

fn read_u32(addr: usize) -> u32 {
    u32::from_le_bytes([
        read_u8(addr),
        read_u8(addr + 1),
        read_u8(addr + 2),
        read_u8(addr + 3),
    ])
}

#[unsafe(no_mangle)]
pub extern "C" fn smp_ap_start() -> ! {
    let cpu_id = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
    if cpu_id >= AP_STACKS.len() {
        crate::halt_loop();
    }
    let stack_top = AP_STACKS[cpu_id].0.get() as usize + AP_STACK_SIZE;
    // SAFETY: the stack belongs to this CPU, and nothing on the old one is used again.
    unsafe {
        asm!(
            "mov rsp, {}",
            "call {}",
            in(reg) stack_top,
            sym run_ap,
            in("rdi") cpu_id,
            options(noreturn)
        );
    }
}

extern "C" fn run_ap(cpu_id: usize) -> ! {
    paging::init_cpu();
    speculation::init_cpu();
    speed::init_cpu();
    apic::init_ap();
    crate::arch::x86_64::gdt::init_ap(cpu_id);
    sched::init_cpu(cpu_id);
    crate::arch::x86_64::idt::init_cpu();
    apic::init_timer(interrupts::TIMER_VECTOR);
    crate::println!("AP {} entering scheduler idle loop.", cpu_id);
    sched::go_online();
    sched::idle();
}

/// Checks that threads run on all CPUs at the same time.
pub fn self_test() -> bool {
    static VISITED: AtomicU64 = AtomicU64::new(0);
    static MET: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn meet(_: usize) {
        let end = crate::time::uptime_nanos() + 1_000_000_000;
        VISITED.fetch_or(1 << sched::current_cpu(), Ordering::SeqCst);
        // Without a pause, so that everybody needs a CPU of their own.
        while VISITED.load(Ordering::SeqCst) != sched::online_cpus() {
            if crate::time::uptime_nanos() > end {
                return;
            }
            core::hint::spin_loop();
        }
        MET.fetch_add(1, Ordering::SeqCst);
    }

    let count = sched::cpu_count();
    let has_met = sched::run_kernel_threads(meet, count, || MET.load(Ordering::SeqCst) == count);
    if has_met {
        crate::println!("SMP self-test passed: {} CPU(s) at the same time.", count);
    }
    has_met
}
