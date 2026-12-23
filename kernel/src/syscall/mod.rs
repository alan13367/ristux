pub mod linux;

pub fn init() {
    crate::arch::x86_64::idt::install_linux_syscall();
    linux::self_test();
    crate::println!("Syscall ABI initialized for the syscall instruction.");
}
