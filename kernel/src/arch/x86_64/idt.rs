use core::{
    arch::{asm, global_asm},
    mem, ptr,
};

use super::{
    gdt::{self, OwnStack},
    hardware_errors,
    interrupts::{DEVICE_VECTOR_COUNT, FIRST_DEVICE_VECTOR},
};
use crate::{firmware, memory::uaccess, signal::Signal};

const IDT_ENTRIES: usize = 256;
const INTERRUPT_GATE: u16 = 0x8e00;
/// Programs may use this one with an instruction.
const USER_INTERRUPT_GATE: u16 = 0xee00;
/// Trap, interrupt, direction, I/O privilege, nested task, and alignment check.
const SYSCALL_CLEARED_FLAGS: u64 = 0x4_7700;

// All of this is also in the page tables with which programs run on processors with Meltdown, see
// `paging::isolate`. Until the kernel has loaded its own, it can only use `sched::Cpu`, the stack
// for entries, and what the processor itself needs. Offsets in `gs` are those of `sched::Cpu`.
global_asm!(
    r#"
.section .text.entry, "ax"
.macro push_registers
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
.endm

.macro pop_registers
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
    add rsp, 8                       // the error code
.endm

// Goes from the small stack for entries to the one of the thread, with the page tables of the
// kernel. An error code is on the stack.
.macro leave_entry_stack
    push rax
    mov rax, gs:[24]
    mov cr3, rax
    mov rax, rsp
    mov rsp, gs:[16]
    push qword ptr [rax + 48]        // ss
    push qword ptr [rax + 40]        // rsp
    push qword ptr [rax + 32]        // rflags
    push qword ptr [rax + 24]        // cs
    push qword ptr [rax + 16]        // rip
    push qword ptr [rax + 8]         // error code
    mov rax, [rax]
.endm

// Makes the processor forget where jumps went that the program has done, on those that have to be
// told each time. The registers are saved already.
.macro distrust_jumps
    test byte ptr [rip + distrusts_each_time], 1
    jz 8f
    mov ecx, 0x48                    // IA32_SPEC_CTRL
    mov eax, 1
    xor edx, edx
    wrmsr
8:
.endm

// The stack already holds an error code. The registers on it form a `TrapFrame`.
.macro enter_kernel dispatch
    test byte ptr [rsp + 16], 3      // cs: did this interrupt a program?
    jz 1f
    swapgs
    cmp qword ptr gs:[32], 0
    je 1f
    leave_entry_stack
1:
    lfence                           // no guess about `gs` goes further
    push_registers
    test byte ptr [rsp + 136], 3
    jz 1f
    distrust_jumps
1:
    pushfq                           // clears the direction and alignment flags;
    and dword ptr [rsp], ~0x40400    // the latter would allow access to programs
    popfq
    mov rdi, rsp
    sub rsp, 8
    call \dispatch
    add rsp, 8
    jmp return_from_interrupt
.endm

// For interrupts that can come between any two instructions, also where the kernel has just
// started and still uses `gs` and the stack of the program. They begin on their own stack,
// which holds an error code.
.macro enter_kernel_anywhere dispatch
    push_registers
    cld
    test byte ptr [rsp + 136], 3
    jz 1f
    // A program was interrupted, so its thread can go on on its own kernel stack.
    swapgs
    cmp qword ptr gs:[32], 0
    je 4f
    mov rsi, gs:[24]
    mov cr3, rsi
4:
    lfence
    mov rsi, rsp
    mov rsp, gs:[16]
    sub rsp, 168                     // the size of a `TrapFrame`
    mov rdi, rsp
    mov ecx, 21
    rep movsq
    distrust_jumps
    xor ebx, ebx
    xor r12d, r12d
    jmp 2f
1:  // Addresses of the kernel are in the upper half.
    mov ecx, 0xc0000101
    rdmsr
    xor ebx, ebx
    test edx, edx
    js 5f
    swapgs
    mov ebx, 1
5:
    lfence
    // The page tables can be those of the program as well.
    xor r12d, r12d
    cmp qword ptr gs:[32], 0
    je 2f
    mov r12, cr3
    mov rcx, gs:[24]
    mov cr3, rcx
2:
    pushfq
    and dword ptr [rsp], ~0x40400
    popfq
    mov rdi, rsp
    sub rsp, 8
    call \dispatch
    add rsp, 8
    test byte ptr [rsp + 136], 3
    jnz return_to_user
    test r12, r12
    jz 6f
    mov cr3, r12
6:
    test ebx, ebx
    jz 3f
    swapgs
3:
    pop_registers
    iretq
.endm

return_from_interrupt:
    test byte ptr [rsp + 136], 3
    jnz return_to_user
    pop_registers
    iretq

// Afterwards, only what the program knows may be touched. Leaves the part of a `TrapFrame` on the
// stack that `iretq` takes.
.macro restore_registers
    test byte ptr [rip + distrusts_each_time], 1
    jz 8f
    mov ecx, 0x48
    xor eax, eax
    xor edx, edx
    wrmsr
8:
    pop_registers
    test byte ptr [rip + clears_buffers], 1
    jz 8f
    verw word ptr [rip + buffer_selector]
8:
.endm

// The way back to a program, also for new threads. rsp: a `TrapFrame`.
.global return_to_user
return_to_user:
    cli
    mov rdi, rsp
    sub rsp, 8
    call before_return_to_user
    add rsp, 8
return_with_iretq:
    restore_registers
    cmp qword ptr gs:[32], 0
    jne 3f
    swapgs
    iretq
3:
    mov gs:[40], rax
    mov rax, rsp
    mov rsp, gs:[48]
    push qword ptr [rax + 32]        // ss
    push qword ptr [rax + 24]        // rsp
    push qword ptr [rax + 16]        // rflags
    push qword ptr [rax + 8]         // cs
    push qword ptr [rax]             // rip
    push qword ptr gs:[40]
    mov rax, gs:[32]
    mov cr3, rax
    pop rax
    swapgs
    iretq

.balign 8
buffer_selector:
    .word 0x10                       // any segment that can be written

.global linux_syscall_entry
linux_syscall_entry:
    swapgs
    mov gs:[8], rsp                  // see `sched::Cpu`
    cmp qword ptr gs:[32], 0
    je 1f
    mov rsp, gs:[24]
    mov cr3, rsp
1:
    mov rsp, gs:[16]
    push 0x2b                        // ss
    push qword ptr gs:[8]            // rsp
    push r11                         // rflags
    push 0x33                        // cs
    push rcx                         // rip
    push 0                           // error code
    push_registers
    distrust_jumps
    mov rdi, rsp
    sub rsp, 8
    call linux_syscall_dispatch_frame
    cli
    lea rdi, [rsp + 8]
    call before_return_to_user
    add rsp, 8
    // `sysretq` is the faster way back, but it takes the place from rcx and the flags from r11. A
    // signal, a debugger, or `execve` can want others. Some processors fault in the kernel when
    // the place is no address of a program.
    mov rcx, [rsp + 128]             // rip
    mov r11, [rsp + 144]             // rflags
    cmp rcx, [rsp + 16]
    jne return_with_iretq
    cmp r11, [rsp + 80]
    jne return_with_iretq
    shr rcx, 47
    jnz return_with_iretq
    test r11d, 0x10100               // one step at a time
    jnz return_with_iretq
    cmp dword ptr [rsp + 136], 0x33  // cs
    jne return_with_iretq
    restore_registers
    cmp qword ptr gs:[32], 0
    jne 3f
    mov rsp, [rsp + 24]
    swapgs
    sysretq
3:
    mov gs:[40], rax
    mov rax, gs:[32]
    mov rsp, [rsp + 24]
    mov cr3, rax
    mov rax, gs:[40]
    swapgs
    sysretq

/* A spurious interrupt must not be acknowledged. */
.global spurious_interrupt_stub
spurious_interrupt_stub:
    iretq

.global divide_error_stub
divide_error_stub:
    push 0
    enter_kernel divide_error_dispatch

.global debug_stub
debug_stub:
    push 0
    enter_kernel debug_dispatch

.global breakpoint_stub
breakpoint_stub:
    push 0
    enter_kernel breakpoint_dispatch

.global invalid_opcode_stub
invalid_opcode_stub:
    push 0
    enter_kernel invalid_opcode_dispatch

.global double_fault_stub
double_fault_stub:
    enter_kernel_anywhere double_fault_dispatch

.global unmaskable_stub
unmaskable_stub:
    push 0
    enter_kernel_anywhere unmaskable_dispatch

.global machine_check_stub
machine_check_stub:
    push 0
    enter_kernel_anywhere machine_check_dispatch

// The kernel gives no reason for these. Those with an error code are the second kind.
.global unexpected_stub
unexpected_stub:
    push 0
    enter_kernel unexpected_dispatch

.global unexpected_with_code_stub
unexpected_with_code_stub:
    enter_kernel unexpected_dispatch

.global report_interrupt_stub
report_interrupt_stub:
    push 0
    enter_kernel report_interrupt_dispatch

.global stack_segment_fault_stub
stack_segment_fault_stub:
    enter_kernel stack_segment_fault_dispatch

.global general_protection_fault_stub
general_protection_fault_stub:
    enter_kernel general_protection_fault_dispatch

.global page_fault_stub
page_fault_stub:
    enter_kernel page_fault_dispatch

.global fpu_error_stub
fpu_error_stub:
    push 0
    enter_kernel fpu_error_dispatch

.global alignment_check_stub
alignment_check_stub:
    enter_kernel alignment_check_dispatch

.global simd_error_stub
simd_error_stub:
    push 0
    enter_kernel simd_error_dispatch

.global timer_interrupt_stub
timer_interrupt_stub:
    push 0
    enter_kernel timer_interrupt_dispatch

.global keyboard_interrupt_stub
keyboard_interrupt_stub:
    push 0
    enter_kernel keyboard_interrupt_dispatch

.global serial_interrupt_stub
serial_interrupt_stub:
    push 0
    enter_kernel serial_interrupt_dispatch

// 16 times the same, 16 bytes each. The number of the device is where others have an error
// code.
.balign 16
.global device_interrupt_stubs
device_interrupt_stubs:
.set device_number, 0
.rept 16
    .byte 0x6a, device_number        // push
    jmp device_interrupt_entry
    .balign 16
    .set device_number, device_number + 1
.endr

device_interrupt_entry:
    enter_kernel device_interrupt_dispatch

.global flush_interrupt_stub
flush_interrupt_stub:
    push 0
    enter_kernel flush_interrupt_dispatch

.global reschedule_interrupt_stub
reschedule_interrupt_stub:
    push 0
    enter_kernel reschedule_interrupt_dispatch

.global halt_interrupt_stub
halt_interrupt_stub:
    push 0
    enter_kernel halt_interrupt_dispatch

.text                                // for the assembly code of other modules
"#
);

unsafe extern "C" {
    fn linux_syscall_entry();
    fn spurious_interrupt_stub();
    fn divide_error_stub();
    fn debug_stub();
    fn breakpoint_stub();
    fn invalid_opcode_stub();
    fn double_fault_stub();
    fn unmaskable_stub();
    fn machine_check_stub();
    fn unexpected_stub();
    fn unexpected_with_code_stub();
    fn report_interrupt_stub();
    fn stack_segment_fault_stub();
    fn general_protection_fault_stub();
    fn page_fault_stub();
    fn fpu_error_stub();
    fn alignment_check_stub();
    fn simd_error_stub();
    fn timer_interrupt_stub();
    fn keyboard_interrupt_stub();
    fn serial_interrupt_stub();
    fn device_interrupt_stubs();
    fn flush_interrupt_stub();
    fn reschedule_interrupt_stub();
    fn halt_interrupt_stub();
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
}

#[repr(C, packed)]
struct DescriptorTablePointer {
    limit: u16,
    base: u64,
}

/// All registers of whatever was interrupted. The entry code builds it on the stack.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TrapFrame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl TrapFrame {
    /// Registers with which a program starts.
    pub fn for_program(rip: u64, rsp: u64) -> Self {
        /// Interrupts are on, and one bit is always set.
        const RFLAGS: u64 = 0x202;
        Self {
            rax: 0,
            rbx: 0,
            rcx: 0,
            rdx: 0,
            rsi: 0,
            rdi: 0,
            rbp: 0,
            r8: 0,
            r9: 0,
            r10: 0,
            r11: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            error_code: 0,
            rip,
            cs: gdt::user_code_selector().into(),
            rflags: RFLAGS,
            rsp,
            ss: gdt::user_data_selector().into(),
        }
    }

    pub fn is_user(&self) -> bool {
        self.cs & 3 == 3
    }
}

#[unsafe(link_section = ".data.entry")]
static mut IDT: InterruptDescriptorTable = InterruptDescriptorTable::new();

pub fn init() {
    // SAFETY: only the first CPU runs, with interrupts off, and the table stays.
    unsafe {
        let idt = ptr::addr_of_mut!(IDT);
        (*idt).set_handler(0, divide_error_stub as *const () as u64);
        (*idt).set_handler(1, debug_stub as *const () as u64);
        (*idt).entries[3].set_handler_addr_with_options(
            breakpoint_stub as *const () as u64,
            0,
            USER_INTERRUPT_GATE,
        );
        (*idt).set_handler(6, invalid_opcode_stub as *const () as u64);
        for (index, stub, stack) in [
            (2, unmaskable_stub as *const (), OwnStack::Unmaskable),
            (8, double_fault_stub as *const (), OwnStack::DoubleFault),
            (18, machine_check_stub as *const (), OwnStack::MachineCheck),
        ] {
            (*idt).set_handler_with_ist(index, stub as u64, stack as u16);
        }
        for index in [4, 5, 7, 9, 20, 28] {
            (*idt).set_handler(index, unexpected_stub as *const () as u64);
        }
        for index in [10, 11, 21, 29, 30] {
            (*idt).set_handler(index, unexpected_with_code_stub as *const () as u64);
        }
        (*idt).set_handler(
            hardware_errors::REPORT_VECTOR.into(),
            report_interrupt_stub as *const () as u64,
        );
        (*idt).set_handler(12, stack_segment_fault_stub as *const () as u64);
        (*idt).set_handler(13, general_protection_fault_stub as *const () as u64);
        (*idt).set_handler(14, page_fault_stub as *const () as u64);
        (*idt).set_handler(16, fpu_error_stub as *const () as u64);
        (*idt).set_handler(17, alignment_check_stub as *const () as u64);
        (*idt).set_handler(19, simd_error_stub as *const () as u64);
        (*idt).set_handler(
            super::interrupts::TIMER_VECTOR as usize,
            timer_interrupt_stub as *const () as u64,
        );
        (*idt).set_handler(
            super::interrupts::KEYBOARD_VECTOR as usize,
            keyboard_interrupt_stub as *const () as u64,
        );
        (*idt).set_handler(
            super::interrupts::SERIAL_VECTOR as usize,
            serial_interrupt_stub as *const () as u64,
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
        for index in 0..DEVICE_VECTOR_COUNT {
            let stub = device_interrupt_stubs as *const () as usize + 16 * index;
            (*idt).set_handler(usize::from(FIRST_DEVICE_VECTOR) + index, stub as u64);
        }
        (*idt).set_handler(
            crate::sched::FLUSH_VECTOR.into(),
            flush_interrupt_stub as *const () as u64,
        );
        (*idt).set_handler(
            crate::sched::HALT_VECTOR.into(),
            halt_interrupt_stub as *const () as u64,
        );
        (*idt).set_handler(
            crate::sched::RESCHEDULE_VECTOR.into(),
            reschedule_interrupt_stub as *const () as u64,
        );

        load_idt();
    }

    crate::println!("IDT initialized.");
}

/// Prepares another CPU. The first one has filled the table.
pub fn init_cpu() {
    // SAFETY: the first CPU has filled the table.
    unsafe {
        load_idt();
    }
    hardware_errors::init_cpu();
    install_linux_syscall();
}

unsafe fn load_idt() {
    let idt = ptr::addr_of!(IDT);
    let pointer = DescriptorTablePointer {
        limit: (mem::size_of::<InterruptDescriptorTable>() - 1) as u16,
        base: idt as u64,
    };

    // SAFETY: the table is never freed, and the CPU copies the pointer to it.
    unsafe {
        asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags));
    }
}

pub fn trigger_breakpoint() {
    // SAFETY: there is a handler, which goes on after it.
    unsafe {
        asm!("int3", options(nomem, nostack));
    }
}

#[unsafe(no_mangle)]
extern "C" fn breakpoint_dispatch(frame: &mut TrapFrame) {
    if frame.is_user() {
        crate::process::raise_error(Signal::Trap, SI_KERNEL, 0);
    } else {
        crate::println!("breakpoint exception");
    }
}

#[unsafe(no_mangle)]
extern "C" fn double_fault_dispatch(frame: &mut TrapFrame) -> ! {
    panic!("double fault, rip {:#x}, rsp {:#x}", frame.rip, frame.rsp);
}

/// Allows interrupts again, unless the interrupted code did not.
fn restore_interrupts(frame: &TrapFrame) {
    const INTERRUPTS: u64 = 1 << 9;
    if frame.rflags & INTERRUPTS != 0 {
        super::instructions::enable_interrupts();
    }
}

/// The reasons for a signal in `siginfo_t`.
const SI_KERNEL: i32 = 0x80;
const ILL_ILLOPN: i32 = 2;
const FPE_INTDIV: i32 = 1;
const FPE_FLTINV: i32 = 7;
const SEGV_MAPERR: i32 = 1;
const SEGV_ACCERR: i32 = 2;
const BUS_ADRALN: i32 = 1;
const BUS_ADRERR: i32 = 2;
const BUS_MCEERR_AR: i32 = 4;
const TRAP_TRACE: i32 = 2;

/// Gives a program a signal for an exception. The kernel itself must not cause any.
fn raise_or_panic(frame: &TrapFrame, exception: &str, signal: Signal, code: i32, addr: u64) {
    if !frame.is_user() {
        panic!(
            "{} at {:#x}, error code {:#x}, rip {:#x}",
            exception, addr, frame.error_code, frame.rip
        );
    }
    if crate::process::must_end() {
        return;
    }
    crate::process::raise_error(signal, code, addr);
    let has_handler =
        crate::process::signal_action(signal).handler != crate::signal::DEFAULT_HANDLER;
    if !has_handler && !crate::process::is_watched() {
        crate::println!(
            "Process pid {} terminated by {} at {:#x}, error code {:#x}",
            crate::process::current_pid().unwrap_or(0),
            signal.name(),
            addr,
            frame.error_code
        );
    }
}

/// The program wanted to use memory that has lost its contents.
pub fn raise_for_broken_memory(frame: &TrapFrame) {
    raise_or_panic(frame, "broken memory", Signal::Bus, BUS_MCEERR_AR, 0);
}

#[unsafe(no_mangle)]
extern "C" fn unexpected_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(
        frame,
        "unexpected exception",
        Signal::Segv,
        SI_KERNEL,
        frame.rip,
    );
}

/// Follows an interrupt that cannot report by itself what is wrong with the hardware.
#[unsafe(no_mangle)]
extern "C" fn report_interrupt_dispatch(_frame: &mut TrapFrame) {
    crate::sched::in_interrupt(hardware_errors::report);
    super::apic::end_of_interrupt();
}

#[unsafe(no_mangle)]
extern "C" fn divide_error_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(frame, "divide error", Signal::Fpe, FPE_INTDIV, frame.rip);
}

#[unsafe(no_mangle)]
extern "C" fn debug_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(
        frame,
        "debug exception",
        Signal::Trap,
        TRAP_TRACE,
        frame.rip,
    );
}

#[unsafe(no_mangle)]
extern "C" fn invalid_opcode_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(frame, "invalid opcode", Signal::Ill, ILL_ILLOPN, frame.rip);
}

#[unsafe(no_mangle)]
extern "C" fn stack_segment_fault_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(
        frame,
        "stack segment fault",
        Signal::Bus,
        SI_KERNEL,
        frame.rip,
    );
}

#[unsafe(no_mangle)]
extern "C" fn general_protection_fault_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(
        frame,
        "general protection fault",
        Signal::Segv,
        SI_KERNEL,
        frame.rip,
    );
}

#[unsafe(no_mangle)]
extern "C" fn fpu_error_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(frame, "x87 error", Signal::Fpe, FPE_FLTINV, frame.rip);
}

#[unsafe(no_mangle)]
extern "C" fn alignment_check_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(frame, "alignment check", Signal::Bus, BUS_ADRALN, frame.rip);
}

#[unsafe(no_mangle)]
extern "C" fn simd_error_dispatch(frame: &mut TrapFrame) {
    raise_or_panic(frame, "SIMD error", Signal::Fpe, FPE_FLTINV, frame.rip);
}

#[unsafe(no_mangle)]
extern "C" fn page_fault_dispatch(frame: &mut TrapFrame) {
    let fault_addr: u64;
    // SAFETY: this only reads a register.
    unsafe {
        asm!("mov {}, cr2", out(reg) fault_addr, options(nomem, nostack, preserves_flags));
    }
    restore_interrupts(frame);
    // The kernel touches memory of programs only in one place.
    let is_copy = uaccess::is_copy(frame.rip);
    let mut signal = Signal::Segv;
    if frame.is_user() || is_copy {
        match crate::process::handle_page_fault(fault_addr as usize, frame.error_code) {
            Ok(()) => return,
            Err(reason) => signal = reason.signal(),
        }
    }
    if is_copy {
        frame.rip = uaccess::after_fault();
        return;
    }
    if !frame.is_user() && firmware::is_running(frame.rip, frame.rsp) {
        frame.rip = firmware::after_fault();
        return;
    }
    let code = match signal {
        Signal::Bus => BUS_ADRERR,
        _ if frame.is_user() && crate::process::is_mapped(fault_addr as usize) => SEGV_ACCERR,
        _ => SEGV_MAPERR,
    };
    raise_or_panic(frame, "page fault", signal, code, fault_addr);
}

/// Lets others run and handles signals, until there is no reason left to stay in the
/// kernel. Interrupts are off, so that nothing is missed.
#[unsafe(no_mangle)]
extern "C" fn before_return_to_user(frame: &mut TrapFrame) {
    loop {
        super::instructions::disable_interrupts();
        if crate::sched::needs_schedule() {
            crate::sched::schedule();
        } else if crate::sched::current().is_some_and(|thread| thread.is_interrupted()) {
            crate::syscall::linux::handle_signals(frame, None);
        } else {
            return;
        }
    }
}

/// Lets a more urgent thread run although the kernel was interrupted, and not a program.
/// That one is taken care of on the way back to it.
fn switch_if_needed(frame: &TrapFrame) {
    if !frame.is_user() {
        crate::sched::preempt();
    }
}

#[unsafe(no_mangle)]
extern "C" fn timer_interrupt_dispatch(frame: &mut TrapFrame) {
    let is_in_kernel = !frame.is_user();
    crate::sched::in_interrupt(|| super::interrupts::timer_interrupt(is_in_kernel));
    switch_if_needed(frame);
}

#[unsafe(no_mangle)]
extern "C" fn keyboard_interrupt_dispatch(frame: &mut TrapFrame) {
    crate::sched::in_interrupt(super::interrupts::keyboard_interrupt);
    switch_if_needed(frame);
}

#[unsafe(no_mangle)]
extern "C" fn device_interrupt_dispatch(frame: &mut TrapFrame) {
    let index = frame.error_code as usize;
    crate::sched::in_interrupt(|| super::interrupts::device_interrupt(index));
    switch_if_needed(frame);
}

#[unsafe(no_mangle)]
extern "C" fn serial_interrupt_dispatch(frame: &mut TrapFrame) {
    crate::sched::in_interrupt(super::interrupts::serial_interrupt);
    switch_if_needed(frame);
}

/// Another CPU has changed page tables that this one uses.
#[unsafe(no_mangle)]
extern "C" fn flush_interrupt_dispatch(_frame: &mut TrapFrame) {
    super::interrupts::note(super::interrupts::Source::Flush);
    crate::sched::flush_if_wanted();
    super::apic::end_of_interrupt();
}

/// Another CPU wants this one to enter the kernel. What it should do there is noted
/// elsewhere, and found on the way back to the program.
#[unsafe(no_mangle)]
extern "C" fn reschedule_interrupt_dispatch(frame: &mut TrapFrame) {
    super::interrupts::note(super::interrupts::Source::Choice);
    super::apic::end_of_interrupt();
    switch_if_needed(frame);
}

#[unsafe(no_mangle)]
extern "C" fn halt_interrupt_dispatch(_frame: &mut TrapFrame) -> ! {
    super::instructions::disable_interrupts();
    loop {
        super::instructions::halt();
    }
}

const IA32_STAR: u32 = 0xc000_0081;
const IA32_LSTAR: u32 = 0xc000_0082;
const IA32_FMASK: u32 = 0xc000_0084;

pub fn install_linux_syscall() {
    // SAFETY: these registers only say where calls of programs enter the kernel.
    unsafe {
        let entry = linux_syscall_entry as *const () as u64;
        // `syscall` takes the first selector, and `sysretq` finds those of programs behind the second.
        let selectors = [gdt::kernel_code_selector(), gdt::user_data_selector() - 8];
        let [enter, leave] = selectors.map(u64::from);
        write_msr(IA32_STAR, leave << 48 | enter << 32);
        write_msr(IA32_LSTAR, entry);
        // Interrupts and all flags that change how the kernel would run.
        write_msr(IA32_FMASK, SYSCALL_CLEARED_FLAGS);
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
    // SAFETY: the callers know the register, and what it does.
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
