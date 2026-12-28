use core::{arch::asm, mem, ptr};

use crate::sched::MAX_CPUS;

const KERNEL_CODE_SELECTOR: u16 = 0x08;
const KERNEL_DATA_SELECTOR: u16 = 0x10;
const TSS_SELECTOR: u16 = 0x18;
const USER_DATA_SELECTOR: u16 = 0x28 | 3;
const USER_CODE_SELECTOR: u16 = 0x30 | 3;
const STACK_SIZE: usize = 4096 * 5;

#[repr(C, packed)]
struct DescriptorTablePointer {
    limit: u16,
    base: u64,
}

#[repr(C, packed)]
struct TaskStateSegment {
    reserved_1: u32,
    privilege_stack_table: [u64; 3],
    reserved_2: u64,
    interrupt_stack_table: [u64; 7],
    reserved_3: u64,
    reserved_4: u16,
    io_map_base: u16,
}

impl TaskStateSegment {
    const fn new() -> Self {
        Self {
            reserved_1: 0,
            privilege_stack_table: [0; 3],
            reserved_2: 0,
            interrupt_stack_table: [0; 7],
            reserved_3: 0,
            reserved_4: 0,
            io_map_base: mem::size_of::<TaskStateSegment>() as u16,
        }
    }
}

#[repr(C, align(16))]
struct Stack([u8; STACK_SIZE]);

/// Interrupts that come when the kernel stack itself cannot be used, or is not in use yet.
/// Each has a stack of its own, because one can interrupt the other.
#[derive(Clone, Copy)]
pub enum OwnStack {
    DoubleFault = 1,
    Unmaskable = 2,
    MachineCheck = 3,
}

const OWN_STACKS: usize = 3;
#[unsafe(link_section = ".bss.entry")]
static mut STACKS: [[Stack; OWN_STACKS]; MAX_CPUS] =
    [const { [const { Stack([0; STACK_SIZE]) }; OWN_STACKS] }; MAX_CPUS];
#[unsafe(link_section = ".data.entry")]
static mut CPU_TSS: [TaskStateSegment; MAX_CPUS] = [const { TaskStateSegment::new() }; MAX_CPUS];
#[unsafe(link_section = ".data.entry")]
static mut CPU_GDT: [[u64; 7]; MAX_CPUS] = [[0; 7]; MAX_CPUS];

/// What interrupts of a program use until the page tables of the kernel are loaded.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct EntryStack([u8; 256]);

#[unsafe(link_section = ".bss.entry")]
static mut ENTRY_STACKS: [EntryStack; MAX_CPUS] = [EntryStack([0; 256]); MAX_CPUS];

pub fn entry_stack(cpu_id: usize) -> usize {
    // SAFETY: only the address is taken.
    unsafe { ptr::addr_of!(ENTRY_STACKS[cpu_id]) as usize + mem::size_of::<EntryStack>() }
}

pub fn init() {
    init_cpu(0);
    crate::println!("GDT and TSS initialized.");
}

pub fn init_ap(cpu_id: usize) {
    if cpu_id >= MAX_CPUS {
        return;
    }
    init_cpu(cpu_id);
}

fn init_cpu(cpu_id: usize) {
    // SAFETY: each CPU changes only its own tables, before it uses them.
    unsafe {
        let tss = ptr::addr_of_mut!(CPU_TSS[cpu_id]);
        for index in 0..OWN_STACKS {
            (*tss).interrupt_stack_table[index] =
                ptr::addr_of!(STACKS[cpu_id][index].0) as u64 + STACK_SIZE as u64;
        }

        let gdt = ptr::addr_of_mut!(CPU_GDT[cpu_id]);
        (*gdt)[0] = 0;
        (*gdt)[1] = 0x00af_9a00_0000_ffff;
        (*gdt)[2] = 0x00af_9200_0000_ffff;

        let (tss_low, tss_high) = tss_descriptor(tss as u64);
        (*gdt)[3] = tss_low;
        (*gdt)[4] = tss_high;
        (*gdt)[5] = 0x00af_f200_0000_ffff;
        (*gdt)[6] = 0x00af_fa00_0000_ffff;

        let pointer = DescriptorTablePointer {
            limit: (mem::size_of::<[u64; 7]>() - 1) as u16,
            base: gdt as u64,
        };

        asm!("lgdt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags));
        asm!(
            "mov ds, ax",
            "mov es, ax",
            "mov fs, ax",
            "mov gs, ax",
            "mov ss, ax",
            in("ax") KERNEL_DATA_SELECTOR,
            options(nostack, preserves_flags)
        );
        // Interrupts return to the code segment that was in use, and other CPUs start
        // with one that means something else in this table.
        asm!(
            "push {selector}",
            "lea {address}, [rip + 2f]",
            "push {address}",
            "retfq",
            "2:",
            selector = in(reg) u64::from(KERNEL_CODE_SELECTOR),
            address = lateout(reg) _,
            options(preserves_flags)
        );
        asm!("ltr ax", in("ax") TSS_SELECTOR, options(nostack, preserves_flags));
    }
    super::fpu::init_cpu(cpu_id == 0);
}

pub const fn kernel_code_selector() -> u16 {
    KERNEL_CODE_SELECTOR
}

pub const fn user_data_selector() -> u16 {
    USER_DATA_SELECTOR
}

pub const fn user_code_selector() -> u16 {
    USER_CODE_SELECTOR
}

pub fn init_user_segments() {
    crate::println!(
        "User mode segments configured: code {:#x}, data {:#x}",
        user_code_selector(),
        user_data_selector()
    );
}

/// Sets the stack that interrupts of programs use from now on.
pub fn set_kernel_stack(cpu_id: usize, top: usize) {
    // SAFETY: only the CPU itself changes its entry, while it runs in the kernel.
    unsafe {
        let tss = ptr::addr_of_mut!(CPU_TSS[cpu_id]);
        (*tss).privilege_stack_table[0] = top as u64;
    }
}

fn tss_descriptor(base: u64) -> (u64, u64) {
    let limit = (mem::size_of::<TaskStateSegment>() - 1) as u64;
    let low = (limit & 0xffff)
        | ((base & 0x00ff_ffff) << 16)
        | (0x89 << 40)
        | (((limit >> 16) & 0x0f) << 48)
        | (((base >> 24) & 0xff) << 56);
    let high = base >> 32;

    (low, high)
}
