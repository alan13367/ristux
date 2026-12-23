pub mod elf;

pub fn init() {
    crate::arch::x86_64::gdt::init_user_segments();
    crate::syscall::init();
}
