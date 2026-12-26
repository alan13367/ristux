//! What programs need to know the time without asking the kernel: a page with the state of the clock,
//! and one with functions that read it. The second one looks like a library (`linux-vdso.so.1`), as on
//! Linux, and programs find it with `AT_SYSINFO_EHDR`. Its entry point is `clock_gettime`, for those
//! that do not want to look for names.
//!
//! All programs have the same two pages, as pages of their own that they did not write to yet. The
//! kernel is one more user of them, so whoever changes one always gets a copy.

use core::{
    arch::global_asm,
    slice,
    sync::atomic::{AtomicU64, Ordering, fence},
};

use super::Timekeeper;
use crate::{
    arch::x86_64::tsc,
    memory::{
        frame_allocator::FRAME_SIZE,
        page::{Page, kernel_pointer},
        paging::PagingError,
    },
    sync::spinlock::SpinLock,
};

// The functions have the state one page before the image, at the places that `State` says. They
// calculate exactly like `Timekeeper::now` and `tsc::nanos`, so a program can mix them with calls.
global_asm!(
    r#"
.section .rodata.clock_image, "a", @progbits
.balign 16
.global clock_image_start
.global clock_image_end
clock_image_start:
.set clock_image_state, clock_image_start - 4096
    .byte 0x7f, 0x45, 0x4c, 0x46, 2, 1, 1, 0
    .quad 0
    .short 3, 62
    .long 1
    .quad 50f - clock_image_start
    .quad 20f - clock_image_start
    .quad 0
    .long 0
    .short 64, 56, 2, 64, 0, 0
20: // The segments: everything, and the table for loaders.
    .long 1, 5
    .quad 0, 0, 0, clock_image_end - clock_image_start, clock_image_end - clock_image_start, 4096
    .long 2, 4
    .quad 21f - clock_image_start, 21f - clock_image_start, 21f - clock_image_start
    .quad 22f - 21f, 22f - 21f, 8
21:
    .quad 14, 40f - 30f
    .quad 4, 23f - clock_image_start
    .quad 5, 30f - clock_image_start
    .quad 6, 24f - clock_image_start
    .quad 10, 31f - 30f
    .quad 11, 24
    .quad 0x6ffffff0, 25f - clock_image_start
    .quad 0x6ffffffc, 26f - clock_image_start
    .quad 0x6ffffffd, 2
    .quad 0, 0
22:
24: // The names, each with the place of its function.
    .quad 0, 0, 0
    .long 41f - 30f
    .byte 0x12, 0
    .short 1
    .quad 50f - clock_image_start, 51f - 50f
    .long 42f - 30f
    .byte 0x12, 0
    .short 1
    .quad 51f - clock_image_start, 52f - 51f
    .long 43f - 30f
    .byte 0x12, 0
    .short 1
    .quad 52f - clock_image_start, 53f - 52f
23: // A table with one bucket, in which all are in a row.
    .long 1, 4, 1, 0, 2, 3, 0
25:
    .short 0, 2, 2, 2
    .balign 4
26:
    .short 1, 1, 1, 1
    .long {SONAME_HASH}, 20, 28
    .long 40f - 30f, 0
    .short 1, 0, 2, 1
    .long 0x3ae75f6, 20, 0
    .long 44f - 30f, 0
30:
    .byte 0
40: .asciz "linux-vdso.so.1"
41: .asciz "__vdso_clock_gettime"
42: .asciz "__vdso_gettimeofday"
43: .asciz "__vdso_time"
44: .asciz "LINUX_2.6"
31:
    .balign 16
50: // clock_gettime(edi: clock, rsi: result)
    cmp edi, 7
    ja 61f
    mov eax, {WITHOUT_CPU_TIMES}
    bt eax, edi
    jnc 61f
    mov r10d, {WITH_DATE}
    bt r10d, edi
    sbb r10d, r10d
    call 54f
    jc 61f
    mov [rsi], rax
    mov [rsi + 8], rdx
    xor eax, eax
    ret
61:
    mov eax, 228
    syscall
    ret
    .balign 16
51: // gettimeofday(rdi: result, rsi: zone)
    test rsi, rsi
    jnz 61f
    test rdi, rdi
    jz 61f
    mov r10d, -1
    call 54f
    jc 61f
    mov [rdi], rax
    mov eax, edx
    xor edx, edx
    mov ecx, 1000
    div ecx
    mov [rdi + 8], rax
    xor eax, eax
    ret
61:
    mov eax, 96
    syscall
    ret
    .balign 16
52: // time(rdi: result or 0)
    mov r10d, -1
    call 54f
    jc 61f
    test rdi, rdi
    jz 2f
    mov [rdi], rax
2:
    ret
61:
    mov eax, 201
    syscall
    ret
    .balign 16
53:
54: // Seconds in rax and nanoseconds in rdx, since 1970 if r10d is not 0. Carry if it cannot tell.
    lea r11, [rip + clock_image_state]
61:
    mov r8, [r11]
    test r8b, 1
    jnz 5f
    lfence
    rdtsc
    shl rdx, 32
    or rax, rdx
    xor ecx, ecx
    sub rax, [r11 + 16]
    cmovb rax, rcx
    mov rcx, [r11 + 8]
    test rcx, rcx
    jz 6f
    mul rcx
    shrd rax, rdx, {SHIFT}
    test r10d, r10d
    jz 4f
    mov r9, [r11 + 32]
    test r9, r9
    jnz 7f
2:
    add rax, [r11 + 24]
4:
    cmp r8, [r11]
    jne 61b
    xor edx, edx
    mov ecx, 1000000000
    div rcx
    clc
    ret
5:
    pause
    jmp 61b
6:
    stc
    ret
7: // The clock is moved slowly: add what is done of that.
    push rax
    xor ecx, ecx
    sub rax, [r11 + 40]
    cmovb rax, rcx
    xor edx, edx
    mov ecx, {SLOWLY}
    div rcx
    mov rcx, r9
    neg rcx
    cmovs rcx, r9
    cmp rax, rcx
    cmova rax, rcx
    mov rcx, rax
    neg rcx
    test r9, r9
    cmovs rax, rcx
    pop rcx
    add rax, rcx
    jmp 2b
clock_image_end:
.text
"#,
    SONAME_HASH = const 0xdeebfa1,
    // CLOCK_REALTIME, MONOTONIC, MONOTONIC_RAW, both COARSE, and BOOTTIME.
    WITHOUT_CPU_TIMES = const 0b1111_0011,
    WITH_DATE = const 0b10_0001,
    SHIFT = const tsc::SHIFT,
    SLOWLY = const super::SLOWLY,
);

unsafe extern "C" {
    static clock_image_start: u8;
    static clock_image_end: u8;
}

/// The first page. The code above knows where each number is.
#[repr(C)]
struct State {
    /// Odd while the others change.
    changes: AtomicU64,
    /// See `tsc::nanos`. 0 if programs have to ask the kernel.
    factor: AtomicU64,
    first_tick: AtomicU64,
    clock_start: AtomicU64,
    correction: AtomicU64,
    corrected_since: AtomicU64,
}

/// The state, and the functions.
static PAGES: SpinLock<Option<[Page; 2]>> = SpinLock::new(None);

/// Makes the pages. The clock has started.
pub fn init() {
    // SAFETY: the linker has put the image between these two.
    let image = unsafe {
        let start = &raw const clock_image_start;
        let len = (&raw const clock_image_end).offset_from_unsigned(start);
        slice::from_raw_parts(start, len)
    };
    assert!(image.len() <= FRAME_SIZE);
    let new = || Page::new().expect("memory for the clock");
    let pages = [new(), new()];
    pages[1].write(0, image);
    *PAGES.lock() = Some(pages);
}

/// Tells programs about a change of the clock. The caller has it locked.
pub(super) fn publish(keeper: &Timekeeper) {
    let pages = PAGES.lock();
    let Some([page, _]) = &*pages else {
        return;
    };
    // SAFETY: the page is there for good, and has only such numbers.
    let state = unsafe { &*kernel_pointer(page.frame()).cast::<State>() };
    let (first_tick, factor) = tsc::scale();
    let changes = state.changes.load(Ordering::Relaxed);
    state.changes.store(changes + 1, Ordering::Relaxed);
    fence(Ordering::Release);
    state.factor.store(factor, Ordering::Relaxed);
    state.first_tick.store(first_tick, Ordering::Relaxed);
    let start = keeper.clock_start;
    state.clock_start.store(start, Ordering::Relaxed);
    let correction = keeper.correction as u64;
    state.correction.store(correction, Ordering::Relaxed);
    let since = keeper.corrected_since;
    state.corrected_since.store(since, Ordering::Relaxed);
    state.changes.store(changes + 2, Ordering::Release);
}

/// Both pages for one more program, in this order.
pub fn pages() -> Result<[Page; 2], PagingError> {
    let pages = PAGES.lock();
    let [state, functions] = pages.as_ref().ok_or(PagingError::NotMapped)?;
    Ok([state.share()?, functions.share()?])
}
