pub mod apic;
pub mod fpu;
pub mod gdt;
pub mod idt;
pub mod instructions;
pub mod interrupts;
pub mod port;
pub mod tsc;

pub fn init() {
    gdt::init();
    idt::init();
}
