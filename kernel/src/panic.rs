use core::panic::PanicInfo;

use crate::{
    arch::x86_64::instructions,
    drivers::{serial, vga},
    sync::spinlock::start_panic,
};

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    instructions::disable_interrupts();
    let is_first = start_panic();
    // First of all without anything that could fail as well, such as a lock or the data
    // of this CPU.
    serial::write_without_lock(format_args!("\nkernel panic: {info}\n"));
    if is_first {
        crate::sched::halt_others();
        let _ = vga::write_fmt(format_args!("\nkernel panic: {info}\n"));
    }
    crate::halt_loop()
}
