use core::{
    arch::{asm, global_asm},
    mem, ptr,
};

use super::gdt;

const IDT_ENTRIES: usize = 256;
const INTERRUPT_GATE: u16 = 0x8e00;
const USER_INTERRUPT_GATE: u16 = 0xee00;
const SYSCALL_VECTOR: usize = 0x80;

global_asm!(
    r#"
.global syscall_interrupt_stub
syscall_interrupt_stub:
    cld
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax
    mov rdi, rsp
    call syscall_interrupt_dispatch
    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    iretq

.macro cpu_exception_stub dispatch
    cld
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax
    mov rdi, rsp
    sub rsp, 8
    call \dispatch
    add rsp, 8
    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    add rsp, 8
    iretq
.endm

.global timer_interrupt_stub
timer_interrupt_stub:
    push 0
    cpu_exception_stub timer_interrupt_dispatch

/* A spurious interrupt must not be acknowledged. */
.global spurious_interrupt_stub
spurious_interrupt_stub:
    iretq

.global divide_error_stub
divide_error_stub:
    push 0
    cpu_exception_stub divide_error_dispatch

.global invalid_opcode_stub
invalid_opcode_stub:
    push 0
    cpu_exception_stub invalid_opcode_dispatch

.global general_protection_fault_stub
general_protection_fault_stub:
    cpu_exception_stub general_protection_fault_dispatch

.global page_fault_stub
page_fault_stub:
    cpu_exception_stub page_fault_dispatch

.global breakpoint_stub
breakpoint_stub:
    push 0
    cpu_exception_stub breakpoint_dispatch

.global double_fault_stub
double_fault_stub:
    cpu_exception_stub double_fault_dispatch

.global stack_segment_fault_stub
stack_segment_fault_stub:
    cpu_exception_stub stack_segment_fault_dispatch

.global keyboard_interrupt_stub
keyboard_interrupt_stub:
    push 0
    cpu_exception_stub keyboard_interrupt_dispatch

.global tlb_shootdown_interrupt_stub
tlb_shootdown_interrupt_stub:
    push 0
    cpu_exception_stub tlb_shootdown_interrupt_dispatch

.global reschedule_interrupt_stub
reschedule_interrupt_stub:
    push 0
    cpu_exception_stub reschedule_interrupt_dispatch
"#
);

unsafe extern "C" {
    fn syscall_interrupt_stub();
    fn timer_interrupt_stub();
    fn spurious_interrupt_stub();
    fn divide_error_stub();
    fn invalid_opcode_stub();
    fn general_protection_fault_stub();
    fn page_fault_stub();
    fn breakpoint_stub();
    fn double_fault_stub();
    fn stack_segment_fault_stub();
    fn keyboard_interrupt_stub();
    fn tlb_shootdown_interrupt_stub();
    fn reschedule_interrupt_stub();
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    options: u16,
    offset_middle: u16,
    offset_high: u32,
    reserved: u32,
}

impl IdtEntry {
    const fn missing() -> Self {
        Self {
            offset_low: 0,
            selector: 0,
            options: 0,
            offset_middle: 0,
            offset_high: 0,
            reserved: 0,
        }
    }

    fn set_handler_addr(&mut self, addr: u64, ist: u16) {
        self.set_handler_addr_with_options(addr, ist, INTERRUPT_GATE);
    }

    fn set_user_handler_addr(&mut self, addr: u64) {
        self.set_handler_addr_with_options(addr, 0, USER_INTERRUPT_GATE);
    }

    fn set_handler_addr_with_options(&mut self, addr: u64, ist: u16, options: u16) {
        self.offset_low = addr as u16;
        self.selector = gdt::kernel_code_selector();
        self.options = options | (ist & 0x7);
        self.offset_middle = (addr >> 16) as u16;
        self.offset_high = (addr >> 32) as u32;
        self.reserved = 0;
    }
}

#[repr(C, align(16))]
struct InterruptDescriptorTable {
    entries: [IdtEntry; IDT_ENTRIES],
}

impl InterruptDescriptorTable {
    const fn new() -> Self {
        Self {
            entries: [IdtEntry::missing(); IDT_ENTRIES],
        }
    }

    fn set_handler(&mut self, index: usize, addr: u64) {
        self.entries[index].set_handler_addr(addr, 0);
    }

    fn set_handler_with_ist(&mut self, index: usize, addr: u64, ist: u16) {
        self.entries[index].set_handler_addr(addr, ist);
    }

    fn set_user_handler(&mut self, index: usize, addr: u64) {
        self.entries[index].set_user_handler_addr(addr);
    }
}

#[repr(C, packed)]
struct DescriptorTablePointer {
    limit: u16,
    base: u64,
}

#[repr(C)]
pub struct CpuExceptionInterruptFrame {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rbp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    error_code: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

impl CpuExceptionInterruptFrame {
    fn is_user(&self) -> bool {
        self.cs & 3 == 3
    }

    fn saved(&self) -> crate::process::SavedSyscallFrame {
        crate::process::SavedSyscallFrame {
            rax: self.rax,
            rbx: self.rbx,
            rcx: self.rcx,
            rdx: self.rdx,
            rsi: self.rsi,
            rdi: self.rdi,
            rbp: self.rbp,
            r8: self.r8,
            r9: self.r9,
            r10: self.r10,
            r11: self.r11,
            r12: self.r12,
            r13: self.r13,
            r14: self.r14,
            r15: self.r15,
            rip: self.rip,
            cs: self.cs,
            rflags: self.rflags,
            rsp: self.rsp,
            ss: self.ss,
        }
    }

    fn apply_saved(&mut self, saved: crate::process::SavedSyscallFrame) {
        self.rax = saved.rax;
        self.rbx = saved.rbx;
        self.rcx = saved.rcx;
        self.rdx = saved.rdx;
        self.rsi = saved.rsi;
        self.rdi = saved.rdi;
        self.rbp = saved.rbp;
        self.r8 = saved.r8;
        self.r9 = saved.r9;
        self.r10 = saved.r10;
        self.r11 = saved.r11;
        self.r12 = saved.r12;
        self.r13 = saved.r13;
        self.r14 = saved.r14;
        self.r15 = saved.r15;
        self.rip = saved.rip;
        self.cs = saved.cs;
        self.rflags = saved.rflags;
        self.rsp = saved.rsp;
        self.ss = saved.ss;
    }
}

static mut IDT: InterruptDescriptorTable = InterruptDescriptorTable::new();

pub fn init() {
    unsafe {
        let idt = ptr::addr_of_mut!(IDT);
        (*idt).set_handler(0, divide_error_stub as *const () as u64);
        (*idt).set_handler(3, breakpoint_stub as *const () as u64);
        (*idt).set_handler(6, invalid_opcode_stub as *const () as u64);
        (*idt).set_handler_with_ist(
            8,
            double_fault_stub as *const () as u64,
            gdt::double_fault_ist(),
        );
        (*idt).set_handler(12, stack_segment_fault_stub as *const () as u64);
        (*idt).set_handler(13, general_protection_fault_stub as *const () as u64);
        (*idt).set_handler(14, page_fault_stub as *const () as u64);
        (*idt).set_handler(
            super::interrupts::TIMER_VECTOR as usize,
            timer_interrupt_stub as *const () as u64,
        );
        (*idt).set_handler(
            super::interrupts::KEYBOARD_VECTOR as usize,
            keyboard_interrupt_stub as *const () as u64,
        );
        // PIC lines 7 and 15, and the local APIC, can report interrupts that
        // went away before they were handled.
        for vector in [
            super::interrupts::PIC_1_OFFSET + 7,
            super::interrupts::PIC_1_OFFSET + 15,
            super::apic::SPURIOUS_VECTOR,
        ] {
            (*idt).set_handler(vector as usize, spurious_interrupt_stub as *const () as u64);
        }
        (*idt).set_handler(0xf0, tlb_shootdown_interrupt_stub as *const () as u64);
        (*idt).set_handler(
            crate::sched::reschedule_ipi_vector() as usize,
            reschedule_interrupt_stub as *const () as u64,
        );

        load_idt();
    }

    crate::println!("IDT initialized.");
}

pub fn load() {
    unsafe {
        load_idt();
    }
}

unsafe fn load_idt() {
    let idt = ptr::addr_of!(IDT);
    let pointer = DescriptorTablePointer {
        limit: (mem::size_of::<InterruptDescriptorTable>() - 1) as u16,
        base: idt as u64,
    };

    unsafe {
        asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags));
    }
}

pub fn trigger_breakpoint() {
    unsafe {
        asm!("int3", options(nomem, nostack));
    }
}

pub fn install_syscall_gate() {
    unsafe {
        let idt = ptr::addr_of_mut!(IDT);
        (*idt).set_user_handler(SYSCALL_VECTOR, syscall_interrupt_stub as *const () as u64);
    }
    crate::println!(
        "IDT syscall gate installed at vector {:#x}.",
        SYSCALL_VECTOR
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn breakpoint_dispatch(_frame: &mut CpuExceptionInterruptFrame) {
    crate::println!("breakpoint exception");
}

#[unsafe(no_mangle)]
pub extern "C" fn double_fault_dispatch(frame: &mut CpuExceptionInterruptFrame) -> ! {
    panic!(
        "double fault exception, error code {:#x}, rip {:#x}",
        frame.error_code, frame.rip
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn stack_segment_fault_dispatch(frame: &mut CpuExceptionInterruptFrame) {
    panic!(
        "stack segment fault exception, error code {:#x}, rip {:#x}",
        frame.error_code, frame.rip
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn divide_error_dispatch(frame: &mut CpuExceptionInterruptFrame) {
    if terminate_user_exception(
        frame,
        crate::signal::Signal::Fpe.number(),
        "SIGFPE",
        frame.rip,
    ) {
        return;
    }
    panic!("divide error exception at rip {:#x}", frame.rip);
}

#[unsafe(no_mangle)]
pub extern "C" fn invalid_opcode_dispatch(frame: &mut CpuExceptionInterruptFrame) {
    if terminate_user_exception(
        frame,
        crate::signal::Signal::Ill.number(),
        "SIGILL",
        frame.rip,
    ) {
        return;
    }
    panic!("invalid opcode exception at rip {:#x}", frame.rip);
}

#[unsafe(no_mangle)]
pub extern "C" fn general_protection_fault_dispatch(frame: &mut CpuExceptionInterruptFrame) {
    if terminate_user_exception(
        frame,
        crate::signal::Signal::Segv.number(),
        "SIGSEGV",
        frame.rip,
    ) {
        return;
    }
    panic!(
        "general protection fault exception, error code {:#x}, rip {:#x}",
        frame.error_code, frame.rip
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn page_fault_dispatch(frame: &mut CpuExceptionInterruptFrame) {
    let fault_addr: u64;
    unsafe {
        asm!("mov {}, cr2", out(reg) fault_addr, options(nomem, nostack, preserves_flags));
    }

    if crate::process::handle_page_fault(fault_addr as usize, frame.error_code) {
        return;
    }

    if terminate_user_exception(
        frame,
        crate::signal::Signal::Segv.number(),
        "SIGSEGV",
        fault_addr,
    ) {
        return;
    }

    panic!(
        "page fault exception at {:#x}, error code {:#x}, rip {:#x}",
        fault_addr, frame.error_code, frame.rip
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn timer_interrupt_dispatch(frame: &mut CpuExceptionInterruptFrame) {
    super::interrupts::timer_tick();
    if !frame.is_user() {
        return;
    }

    crate::process::save_current_fpu();
    let mut saved = frame.saved();
    if crate::sched::preempt_current_user_frame(&mut saved) {
        frame.apply_saved(saved);
    }
    crate::process::restore_current_fpu();
}

fn terminate_user_exception(
    frame: &mut CpuExceptionInterruptFrame,
    signal: u8,
    signal_name: &str,
    fault_addr: u64,
) -> bool {
    if !frame.is_user() {
        return false;
    }
    let Some(pid) = crate::process::current_pid() else {
        panic!(
            "user exception {} at {:#x}, error code {:#x}, without a current process",
            signal_name, fault_addr, frame.error_code
        );
    };

    crate::process::kill_current(128 + signal as i32);
    crate::println!(
        "Process pid {} terminated by {} at {:#x}, error code {:#x}",
        pid,
        signal_name,
        fault_addr,
        frame.error_code
    );
    let mut saved = frame.saved();
    let _ = crate::sched::yield_to_runnable_frame(&mut saved);
    frame.apply_saved(saved);
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn keyboard_interrupt_dispatch(_frame: &mut CpuExceptionInterruptFrame) {
    super::interrupts::keyboard_interrupt();
}

#[unsafe(no_mangle)]
pub extern "C" fn tlb_shootdown_interrupt_dispatch(_frame: &mut CpuExceptionInterruptFrame) {
    unsafe {
        let cr3: usize;
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
        asm!("mov cr3, {}", in(reg) cr3, options(nostack, preserves_flags));
        crate::smp::acknowledge_tlb_shootdown();
        super::apic::end_of_interrupt();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn reschedule_interrupt_dispatch(_frame: &mut CpuExceptionInterruptFrame) {
    crate::sched::handle_reschedule_ipi();
    super::apic::end_of_interrupt();
}

const IA32_STAR: u32 = 0xc000_0081;
const IA32_LSTAR: u32 = 0xc000_0082;
const IA32_FMASK: u32 = 0xc000_0084;

global_asm!(
    r#"
.global linux_syscall_entry
linux_syscall_entry:
    cld
    swapgs
    mov gs:[8], rsp                  // save user rsp
    mov rsp, gs:[16]                 // switch to per-cpu kernel stack
    // Build SyscallInterruptFrame on kernel stack so we return via iretq, just
    // like the int 0x80 path. CPU-frame portion first (high addresses):
    push 0x2B                        // ss = USER_DATA_SELECTOR (0x28 | 3)
    push qword ptr gs:[8]            // rsp = saved user rsp
    push r11                         // rflags = saved by syscall in r11
    push 0x33                        // cs = USER_CODE_SELECTOR (0x30 | 3)
    push rcx                         // rip = saved by syscall in rcx
    // General-purpose register portion (matches int 0x80 stub layout):
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax
    mov rdi, rsp
    call linux_syscall_dispatch_frame
    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    swapgs
    iretq
"#
);

unsafe extern "C" {
    fn linux_syscall_entry();
}

pub fn install_linux_syscall() {
    unsafe {
        let entry = linux_syscall_entry as *const () as u64;
        // STAR low 32 bits hold sysret selectors; high 32 hold syscall kernel cs.
        // We don't use sysret anymore (return via iretq), but the CPU still
        // requires STAR be initialized.
        write_msr(
            IA32_STAR,
            ((gdt::kernel_code_selector() as u64) << 32) | 0x0013_0008,
        );
        write_msr(IA32_LSTAR, entry);
        write_msr(IA32_FMASK, 0x200);
        // Enable SYSCALL/SYSRET (set IA32_EFER.SCE).
        const IA32_EFER: u32 = 0xc000_0080;
        let mut efer_lo: u32;
        let mut efer_hi: u32;
        asm!(
            "rdmsr",
            in("ecx") IA32_EFER,
            out("eax") efer_lo,
            out("edx") efer_hi,
            options(nomem, nostack, preserves_flags)
        );
        let efer = ((efer_hi as u64) << 32) | efer_lo as u64;
        write_msr(IA32_EFER, efer | 1);
    }
    crate::println!("Linux x86_64 syscall entry installed via MSR.");
}

fn write_msr(msr: u32, value: u64) {
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nomem, nostack, preserves_flags)
        );
    }
}
