use core::arch::asm;

#[inline(always)]
pub fn halt() {
    // SAFETY: it only waits.
    unsafe {
        asm!("hlt", options(nomem, nostack, preserves_flags));
    }
}

#[inline(always)]
pub fn halt_until_interrupt() {
    // SAFETY: the kernel is ready for interrupts wherever it waits.
    unsafe {
        asm!("sti; hlt; cli", options(nomem, nostack));
    }
}

#[inline(always)]
pub fn disable_interrupts() {
    // SAFETY: interrupts only come later.
    unsafe {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }
}

#[inline(always)]
pub fn enable_interrupts() {
    // SAFETY: the callers are ready for them, and hold no spin lock.
    unsafe {
        asm!("sti", options(nomem, nostack, preserves_flags));
    }
}

#[inline(always)]
pub fn interrupts_enabled() -> bool {
    let flags: u64;
    // SAFETY: it uses the stack only for a moment.
    unsafe {
        asm!("pushfq; pop {}", out(reg) flags, options(nomem, preserves_flags));
    }
    flags & (1 << 9) != 0
}

pub fn without_interrupts<T>(f: impl FnOnce() -> T) -> T {
    let was_enabled = interrupts_enabled();
    disable_interrupts();
    let value = f();
    if was_enabled {
        enable_interrupts();
    }
    value
}

/// Without this, an error of the hardware restarts the computer.
pub fn allow_machine_checks() {
    const CR4_MCE: u64 = 1 << 6;
    // SAFETY: the interrupt table has a handler.
    unsafe {
        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
        cr4 |= CR4_MCE;
        asm!("mov cr4, {}", in(reg) cr4, options(nostack, preserves_flags));
    }
}
