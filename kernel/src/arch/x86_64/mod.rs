pub mod aes;
pub mod apic;
pub mod fpu;
pub mod gdt;
pub mod hardware_errors;
pub mod idt;
pub mod instructions;
pub mod interrupts;
pub mod port;
pub mod processor;
pub mod speculation;
pub mod speed;
pub mod tsc;

pub fn init() {
    gdt::init();
    idt::init();
    hardware_errors::init_cpu();
}
