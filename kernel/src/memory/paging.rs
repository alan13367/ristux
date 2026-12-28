use core::{
    fmt,
    ops::Range,
    ptr,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use super::frame_allocator::{self, FRAME_SIZE, Frame};

const ENTRY_COUNT: usize = 512;
const PRESENT: u64 = 1 << 0;
/// The processor sets this one.
const DIRTY: u64 = 1 << 6;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const WRITE_THROUGH: u64 = 1 << 3;
const CACHE_DISABLE: u64 = 1 << 4;
const HUGE_PAGE: u64 = 1 << 7;
/// The processor ignores this one. The page exists, but nobody can reach it, also not the kernel for
/// the program.
const OUT_OF_REACH: u64 = 1 << 9;
const NX: u64 = 1 << 63;
pub const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
const IA32_EFER: u32 = 0xc000_0080;
const EFER_NXE: u64 = 1 << 11;
pub const KERNEL_HIGH_BASE: usize = 0xffff_ffff_8000_0000;

/// All physical memory is mapped here, so the kernel can reach any frame.
pub const PHYSMAP_BASE: usize = 0xffff_8000_0000_0000;
/// Where the kernel stacks of threads are mapped.
pub const KERNEL_STACKS: usize = 0xffff_a000_0000_0000;
/// Device registers and the framebuffer are mapped from here on.
const MMIO_BASE: usize = 0xffff_9000_0000_0000;
const MMIO_END: usize = MMIO_BASE + (1 << 39);
/// First level-4 slot shared by every address space.
const KERNEL_P4_START: usize = 256;
const GIB: usize = 1 << 30;
/// The boot tables identity-map this much, so page tables built before the
/// physical map exists must come from below it.
const BOOT_IDENTITY_LIMIT: usize = 4 * GIB;

const IA32_PAT: u32 = 0x277;
/// The power-on layout, except that entry 1 (`WRITE_THROUGH` alone) is
/// write-combining instead of write-through.
const PAT_LAYOUT: u64 = 0x0007_0406_0007_0106;

static NEXT_MMIO: AtomicUsize = AtomicUsize::new(MMIO_BASE);

static NX_ENABLED: AtomicBool = AtomicBool::new(false);

#[repr(C, align(4096))]
pub struct PageTable {
    entries: [u64; ENTRY_COUNT],
}

unsafe extern "C" {
    static mut boot_p4_table: PageTable;
    /// What the other CPUs put into `IA32_EFER` when they start.
    static mut ap_efer_bits: u32;
    // Places in the image of the kernel; see `linker.ld`.
    static __kernel_start: u8;
    static __kernel_code_end: u8;
    static __kernel_constants_end: u8;
    static __kernel_end: u8;
    static __entry_code_start: u8;
    static __entry_code_end: u8;
    static __entry_data_start: u8;
    static __entry_data_end: u8;
    static __entry_stacks_start: u8;
    static __entry_stacks_end: u8;
}

/// The entry for the image of the kernel in the page tables of programs, or 0 if these have all
/// of the kernel.
static ENTRY_TABLES: AtomicU64 = AtomicU64::new(0);
/// The place in the first table of a program where the address of the other one is, with which it
/// runs. The processor takes it for something that does not exist.
const USER_ROOT_SLOT: usize = 300;

#[derive(Clone, Copy)]
pub struct PageFlags(u64);

impl PageFlags {
    pub const WRITABLE: Self = Self(PRESENT | WRITABLE);

    /// Data of the kernel, which cannot be run.
    pub fn kernel_data() -> Self {
        Self(PRESENT | WRITABLE | nx_bit(false))
    }

    /// Registers of a device, for `map_page_at`.
    pub fn registers() -> Self {
        Self(PRESENT | WRITABLE | WRITE_THROUGH | CACHE_DISABLE)
    }

    /// Writes are collected, and go to memory.
    pub fn around_caches(self) -> Self {
        match self.0 & PRESENT {
            0 => self,
            _ => Self(self.0 | WRITE_THROUGH),
        }
    }

    pub fn user_no_access() -> Self {
        Self(OUT_OF_REACH)
    }

    pub fn user_readable(executable: bool) -> Self {
        Self(PRESENT | USER | nx_bit(executable))
    }

    pub fn user_writable(executable: bool) -> Self {
        Self(PRESENT | WRITABLE | USER | nx_bit(executable))
    }

    /// The flags that an entry has.
    pub fn of(entry: u64) -> Self {
        Self(entry & !ADDR_MASK)
    }

    /// The entry of a page table that leads to a frame.
    pub fn entry(self, frame: Frame) -> u64 {
        frame.start as u64 | self.0
    }
}

pub const NX_FLAG: u64 = NX;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum PagingError {
    OutOfFrames,
    AlreadyMapped,
    NotMapped,
    HugePage,
    RefcountOverflow,
    RefcountUnavailable,
}

impl fmt::Display for PagingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfFrames => f.write_str("out of physical frames"),
            Self::AlreadyMapped => f.write_str("page is already mapped"),
            Self::NotMapped => f.write_str("page is not mapped"),
            Self::HugePage => f.write_str("encountered an unsupported huge page"),
            Self::RefcountOverflow => f.write_str("frame reference count overflow"),
            Self::RefcountUnavailable => f.write_str("frame reference count unavailable"),
        }
    }
}

/// How the CPU may cache a device mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceMemory {
    /// Registers: every access reaches the device, in order.
    Uncached,
    /// Framebuffers: writes may be batched, reads are slow.
    WriteCombining,
}

static PHYSICAL_END: AtomicUsize = AtomicUsize::new(0);

/// The end of the physical memory that [`phys_to_virt`] can be used for.
pub fn physical_end() -> usize {
    PHYSICAL_END.load(Ordering::Relaxed)
}

/// Maps physical memory up to `limit` at [`PHYSMAP_BASE`]. Must run before any
/// other use of [`phys_to_virt`].
pub fn init_physmap(limit: usize) {
    let end = align_up(limit.max(BOOT_IDENTITY_LIMIT), GIB);
    PHYSICAL_END.store(end, Ordering::Relaxed);
    let gigabyte_pages = cpu_supports_gigabyte_pages();
    // SAFETY: only one CPU runs, and the tables are below what is mapped already.
    unsafe {
        let p4 = boot_root_table();
        let p3 = boot_table_frame();
        for (index, phys) in (0..end).step_by(GIB).enumerate() {
            (*p3).entries[index] = if gigabyte_pages {
                phys as u64 | PRESENT | WRITABLE | HUGE_PAGE
            } else {
                let p2 = boot_table_frame();
                for (slot, entry) in (*p2).entries.iter_mut().enumerate() {
                    *entry = (phys + slot * (2 << 20)) as u64 | PRESENT | WRITABLE | HUGE_PAGE;
                }
                p2 as u64 | PRESENT | WRITABLE
            };
        }
        (*p4).entries[p4_index(PHYSMAP_BASE)] = p3 as u64 | PRESENT | WRITABLE;
        // Create the device slot now, because address spaces copy the top-level
        // entries once, when they are created.
        (*p4).entries[p4_index(MMIO_BASE)] = boot_table_frame() as u64 | PRESENT | WRITABLE;
    }
    crate::println!(
        "Physical memory map: {} GiB at {:#x} using {} pages.",
        end / GIB,
        PHYSMAP_BASE,
        if gigabyte_pages { "1 GiB" } else { "2 MiB" }
    );
}

/// Lets nobody write to the code and the constants of the kernel, and nobody run anything but the
/// code. Before, all memory allows both. Runs on the first CPU, before there are others.
pub fn protect_kernel() {
    let code = kernel_code();
    let end = ptr::addr_of!(__kernel_constants_end) as usize;
    let fixed = virt_to_phys(code.start)..virt_to_phys(end);
    // The low bits of an address mean something else in an entry, such as not to use the caches.
    assert!(
        fixed.start.is_multiple_of(FRAME_SIZE) && fixed.end.is_multiple_of(FRAME_SIZE),
        "the kernel does not start and end with a page"
    );
    // SAFETY: nothing writes to these, and only the code is run.
    unsafe {
        // The other CPUs start at a low address, whose tables are the same until now.
        let p4 = boot_root_table();
        let p3 = next_table(p4, &mut (*p4).entries[0]).expect("mapped before");
        let shared = next_table(p4, &mut (*p3).entries[0]).expect("mapped before");
        let own = frame_allocator::allocate_frame().expect("memory for page tables");
        ptr::copy_nonoverlapping(shared, phys_to_virt(own.start) as *mut PageTable, 1);
        (*p3).entries[0] = own.start as u64 | PRESENT | WRITABLE;

        restrict_large(KERNEL_HIGH_BASE, 2 * GIB, &fixed);
        restrict_large(PHYSMAP_BASE, physical_end(), &fixed);
        for virt in (code.start..end).step_by(FRAME_SIZE) {
            let flags = if code.contains(&virt) {
                0
            } else {
                nx_bit(false)
            };
            let phys = virt_to_phys(virt);
            for (virt, flags) in [(virt, flags), (phys_to_virt(phys), nx_bit(false))] {
                let entry = get_pte_mut(boot_root_table(), virt).expect("split before");
                *entry = phys as u64 | PRESENT | flags;
            }
        }
    }
    flush_all();
}

/// Makes a range of large pages data, and small pages of those that `fixed` is in.
unsafe fn restrict_large(base: usize, len: usize, fixed: &Range<usize>) {
    const LARGE: usize = 2 << 20;
    let touches = |start: usize, len| start < fixed.end && fixed.start < start + len;
    let p4 = boot_root_table();
    // SAFETY: the tables belong to the kernel, and no other CPU runs.
    unsafe {
        let p3 = next_table(p4, &mut (*p4).entries[p4_index(base)]).expect("mapped before");
        for phys in (0..len).step_by(GIB) {
            let p3_entry = &mut (*p3).entries[p3_index(base + phys)];
            if *p3_entry & HUGE_PAGE != 0 {
                if !touches(phys, GIB) {
                    *p3_entry |= nx_bit(false);
                    continue;
                }
                split_p3_huge_page(p3_entry).expect("memory for page tables");
            }
            let p2 = next_table(p4, p3_entry).expect("mapped before");
            for (slot, p2_entry) in (*p2).entries.iter_mut().enumerate() {
                let start = phys + slot * LARGE;
                if !touches(start, LARGE) {
                    *p2_entry |= nx_bit(false);
                    continue;
                }
                // This code runs in one of these pages, so it may never lose the right to.
                split_p2_huge_page(p2_entry, false).expect("memory for page tables");
                let p1 = next_table(p4, p2_entry).expect("split before");
                for (page, entry) in (*p1).entries.iter_mut().enumerate() {
                    if !fixed.contains(&(start + page * FRAME_SIZE)) {
                        *entry |= nx_bit(false);
                    }
                }
            }
        }
    }
}

/// Gives programs page tables without the kernel from now on, except for the few pages that a
/// processor needs to get there. Some can guess what is in memory that a program may not read, as
/// long as it has an address (Meltdown). Runs before there are programs.
pub fn isolate() {
    let frame = || {
        let frame = frame_allocator::allocate_frame().expect("memory for page tables");
        let table = phys_to_virt(frame.start) as *mut PageTable;
        // SAFETY: the frame is new.
        unsafe { ptr::write_bytes(table as *mut u8, 0, FRAME_SIZE) };
        table
    };
    let range = |start: *const u8, end: *const u8| start as usize..end as usize;
    let data = PageFlags::kernel_data();
    let root = frame();
    for (pages, flags) in [
        (
            range(&raw const __entry_code_start, &raw const __entry_code_end),
            PageFlags(PRESENT),
        ),
        (
            range(&raw const __entry_data_start, &raw const __entry_data_end),
            data,
        ),
        (
            range(
                &raw const __entry_stacks_start,
                &raw const __entry_stacks_end,
            ),
            data,
        ),
    ] {
        for virt in pages.step_by(FRAME_SIZE) {
            // SAFETY: nobody uses these tables yet.
            unsafe { map_page_at(root, virt, virt_to_phys(virt), flags) }
                .expect("cannot map the entry of the kernel");
        }
    }
    // SAFETY: as above.
    let entry = unsafe { (*root).entries[p4_index(KERNEL_HIGH_BASE)] };
    ENTRY_TABLES.store(entry, Ordering::Relaxed);
}

/// Whether programs run with page tables of their own.
pub fn is_isolated() -> bool {
    ENTRY_TABLES.load(Ordering::Relaxed) != 0
}

/// Where the code of the kernel is.
pub fn kernel_code() -> Range<usize> {
    ptr::addr_of!(__kernel_start) as usize..ptr::addr_of!(__kernel_code_end) as usize
}

/// Clears the memory in which the UEFI firmware of virtual machines (OVMF) keeps its first tables.
/// After a restart, it takes what is there for a map of the memory, and stops if it makes no sense.
///
/// # Safety
///
/// This is data of the kernel, so nothing may use any of it afterwards.
pub unsafe fn clear_for_firmware() {
    const TABLES: Range<usize> = 0x80_0000..0x84_0000;
    let data = virt_to_phys(ptr::addr_of!(__kernel_constants_end) as usize)
        ..virt_to_phys(ptr::addr_of!(__kernel_end) as usize);
    if data.start <= TABLES.start && TABLES.end <= data.end {
        // SAFETY: the range is data of the kernel, which the caller has given up.
        unsafe { ptr::write_bytes(phys_to_virt(TABLES.start) as *mut u8, 0, TABLES.len()) };
    }
}

/// Whether no page of the kernel can be both written and run.
pub fn is_protected() -> bool {
    /// `level` is 1 for the tables that lead to pages.
    unsafe fn is_fine(entry: u64, level: usize) -> bool {
        if entry & PRESENT == 0 {
            return true;
        }
        if level == 0 || entry & HUGE_PAGE != 0 {
            return entry & WRITABLE == 0 || entry & NX != 0;
        }
        let table = phys_to_virt((entry & ADDR_MASK) as usize) as *const PageTable;
        // SAFETY: tables of the kernel are never freed.
        unsafe {
            let entries = &(*table).entries;
            entries.iter().all(|entry| is_fine(*entry, level - 1))
        }
    }
    // SAFETY: as above.
    let entries = unsafe { &(&(*boot_root_table()).entries)[KERNEL_P4_START..] };
    // SAFETY: as above.
    !nx_enabled() || entries.iter().all(|entry| unsafe { is_fine(*entry, 3) })
}

/// Whether the caches are used for all memory of the kernel. It works without them, too, but a
/// hundred times slower, and QEMU does not show that.
pub fn is_cached() -> bool {
    unsafe fn is_fine(entry: u64, level: usize) -> bool {
        if entry & PRESENT == 0 {
            return true;
        }
        if entry & (WRITE_THROUGH | CACHE_DISABLE) != 0 {
            return false;
        }
        if level == 0 || entry & HUGE_PAGE != 0 {
            return true;
        }
        let table = phys_to_virt((entry & ADDR_MASK) as usize) as *const PageTable;
        // SAFETY: tables of the kernel are never freed.
        unsafe {
            let entries = &(*table).entries;
            entries.iter().all(|entry| is_fine(*entry, level - 1))
        }
    }
    // Devices have addresses of their own.
    [KERNEL_HIGH_BASE, PHYSMAP_BASE].iter().all(|base| {
        // SAFETY: as above.
        unsafe { is_fine((*boot_root_table()).entries[p4_index(*base)], 3) }
    })
}

/// Removes the low addresses, which only the start of the CPUs needs. A null pointer in the kernel
/// is an error from now on, also where no program is.
pub fn forget_low_addresses() {
    // SAFETY: everything else uses the high ones.
    unsafe { (&mut (*boot_root_table()).entries)[..KERNEL_P4_START].fill(0) };
    crate::sched::flush_others(0);
    flush_all();
}

/// Allocates a zeroed page table that is reachable through the boot identity map.
unsafe fn boot_table_frame() -> *mut PageTable {
    // Until the heap starts, all frames come from below 4 GiB.
    let frame = frame_allocator::allocate_frame().expect("no memory for the physical map");
    assert!(
        frame.start < BOOT_IDENTITY_LIMIT,
        "physical map table is above the boot identity map"
    );
    let table = frame.start as *mut PageTable;
    // SAFETY: the frame is mapped, and belongs to nobody else.
    unsafe { ptr::write_bytes(table as *mut u8, 0, FRAME_SIZE) };
    table
}

/// Maps `len` bytes of device memory at `phys` and returns its virtual address.
/// Mappings are permanent and visible in every address space.
pub fn map_device(phys: usize, len: usize, kind: DeviceMemory) -> Result<usize, PagingError> {
    let offset = phys % FRAME_SIZE;
    let size = checked_align_up(offset + len, FRAME_SIZE).ok_or(PagingError::NotMapped)?;
    // Leave an unmapped page between mappings to catch overruns.
    let base = NEXT_MMIO.fetch_add(size + FRAME_SIZE, Ordering::Relaxed);
    if base + size > MMIO_END {
        return Err(PagingError::OutOfFrames);
    }
    let cache = match kind {
        DeviceMemory::Uncached => WRITE_THROUGH | CACHE_DISABLE,
        DeviceMemory::WriteCombining => WRITE_THROUGH,
    };
    let flags = PageFlags(PRESENT | WRITABLE | cache | nx_bit(false));
    for page in (0..size).step_by(FRAME_SIZE) {
        // SAFETY: nobody else has these addresses.
        unsafe { map_page(base + page, phys - offset + page, flags)? };
    }
    Ok(base + offset)
}

/// Keeps addresses for a picture in ordinary memory, whose pages come later.
pub fn reserve_picture(len: usize) -> Result<usize, PagingError> {
    let base = NEXT_MMIO.fetch_add(len + FRAME_SIZE, Ordering::Relaxed);
    if base + len > MMIO_END {
        return Err(PagingError::OutOfFrames);
    }
    Ok(base)
}

/// Writes a frame to memory, and removes it from the caches.
pub fn flush_from_caches(frame: Frame) {
    let start = phys_to_virt(frame.start);
    for line in (start..start + FRAME_SIZE).step_by(64) {
        // SAFETY: the physical map has this frame, and every x86-64 CPU has the instruction.
        unsafe { core::arch::x86_64::_mm_clflush(line as *const u8) };
    }
    // SAFETY: every load and store before this is done, as the caches must be.
    unsafe { core::arch::x86_64::_mm_mfence() };
}

/// Writes lines that were changed in the caches to memory. They can stay in the caches. A fence has
/// to follow.
///
/// # Safety
/// The memory must be mapped.
pub unsafe fn write_back(start: usize, len: usize) {
    use core::{
        arch::{asm, x86_64::__cpuid_count},
        sync::atomic::{AtomicU8, Ordering},
    };
    /// 0 before anybody has asked, 1 if the CPU can only empty the line, and 2 if it can keep it.
    static KIND: AtomicU8 = AtomicU8::new(0);
    if KIND.load(Ordering::Relaxed) == 0 {
        let has_it = __cpuid_count(7, 0).ebx & 1 << 24 != 0;
        KIND.store(1 + u8::from(has_it), Ordering::Relaxed);
    }
    let keeps = KIND.load(Ordering::Relaxed) == 2;
    for line in (start & !63..start + len).step_by(64) {
        // SAFETY: the caller has mapped it, and the CPU has the instruction.
        unsafe {
            if keeps {
                asm!("clwb [{}]", in(reg) line, options(nostack, preserves_flags));
            } else {
                core::arch::x86_64::_mm_clflush(line as *const u8);
            }
        }
    }
}

/// Adds a page there that a graphics chip reads past the caches. It is not zeroed.
///
/// # Safety
/// The address must be from `reserve_picture`, and the frame must stay the picture's for ever.
pub unsafe fn add_to_picture(virt: usize, frame: Frame) -> Result<(), PagingError> {
    // What is in the caches would be written over the picture later.
    flush_from_caches(frame);
    let flags = PageFlags(PRESENT | WRITABLE | WRITE_THROUGH | nx_bit(false));
    // SAFETY: nobody uses this address yet.
    unsafe { map_page(virt, frame.start, flags) }
}

/// Per-CPU paging features. Every CPU must agree on these before it uses the
/// shared page tables.
pub fn init_cpu() {
    enable_nx_if_supported();
    if core::arch::x86_64::__cpuid(1).edx & (1 << 16) != 0 {
        write_msr(IA32_PAT, PAT_LAYOUT);
    }
    // The kernel cannot write to pages without `WRITABLE` either.
    // SAFETY: all that is written has this flag.
    unsafe {
        core::arch::asm!(
            "mov {0}, cr0",
            "or {0}, 1 << 16",
            "mov cr0, {0}",
            out(reg) _,
            options(nostack)
        );
    }
    super::uaccess::init_cpu();
}

fn cpu_supports_gigabyte_pages() -> bool {
    core::arch::x86_64::__cpuid(0x8000_0000).eax >= 0x8000_0001
        && core::arch::x86_64::__cpuid(0x8000_0001).edx & (1 << 26) != 0
}

pub fn init() {
    init_cpu();
    let nx_enabled = nx_enabled();
    crate::println!(
        "Active level-4 page table: {:#x}; NX {}.",
        boot_root_table() as usize,
        if nx_enabled { "enabled" } else { "unsupported" }
    );
    self_test();
}

pub fn nx_enabled() -> bool {
    NX_ENABLED.load(Ordering::Relaxed)
}

fn nx_bit(executable: bool) -> u64 {
    if executable || !nx_enabled() { 0 } else { NX }
}

fn enable_nx_if_supported() -> bool {
    if !cpu_supports_nx() {
        return false;
    }
    let efer = read_msr(IA32_EFER);
    write_msr(IA32_EFER, efer | EFER_NXE);
    NX_ENABLED.store(true, Ordering::Relaxed);
    // SAFETY: all CPUs store the same, and only those that start later read it.
    unsafe {
        let bits = (ptr::addr_of_mut!(ap_efer_bits) as usize + KERNEL_HIGH_BASE) as *mut u32;
        ptr::write_volatile(bits, EFER_NXE as u32);
    }
    true
}

#[cfg(target_arch = "x86_64")]
fn cpu_supports_nx() -> bool {
    let max_extended = core::arch::x86_64::__cpuid(0x8000_0000).eax;
    if max_extended < 0x8000_0001 {
        return false;
    }
    let features = core::arch::x86_64::__cpuid(0x8000_0001);
    features.edx & (1 << 20) != 0
}

#[cfg(not(target_arch = "x86_64"))]
fn cpu_supports_nx() -> bool {
    false
}

pub fn read_msr(msr: u32) -> u64 {
    let low: u32;
    let high: u32;
    // SAFETY: the callers know the register, and that the CPU has it.
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags)
        );
    }
    ((high as u64) << 32) | low as u64
}

pub fn write_msr(msr: u32, value: u64) {
    // SAFETY: as above, and what it does.
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nomem, nostack, preserves_flags)
        );
    }
}

/// The page tables of the kernel alone. They were linked to a low address, where they
/// are only visible until the first program runs.
pub fn boot_root_table() -> *mut PageTable {
    (ptr::addr_of_mut!(boot_p4_table) as usize + KERNEL_HIGH_BASE) as *mut PageTable
}

pub const fn phys_to_virt(phys: usize) -> usize {
    phys + PHYSMAP_BASE
}

/// Physical address of kernel memory: the kernel image, the physical map (which
/// includes the heap), or the low identity map. Not for user or device
/// mappings.
///
/// Panics for kernel stacks. Their pages are anywhere in physical memory, so a device
/// must never get a buffer on a stack.
pub const fn virt_to_phys(virt: usize) -> usize {
    assert!(
        virt < KERNEL_STACKS || virt >= KERNEL_HIGH_BASE,
        "no fixed physical address"
    );
    if virt >= KERNEL_HIGH_BASE {
        virt - KERNEL_HIGH_BASE
    } else if virt >= PHYSMAP_BASE {
        virt - PHYSMAP_BASE
    } else {
        virt
    }
}

pub unsafe fn switch_cr3(p4_phys: usize) {
    // SAFETY: the caller says that these tables have all that the kernel needs.
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) p4_phys, options(nostack, preserves_flags));
    }
}

/// Uses other page tables, unless they are in use already. 0 stands for those of the
/// kernel alone. Returns their address, and that of the tables for the program or 0.
pub unsafe fn load_root(root: usize) -> (usize, usize) {
    let root = match root {
        0 => virt_to_phys(boot_root_table() as usize),
        root => root,
    };
    let current: usize;
    // SAFETY: as above.
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) current, options(nomem, nostack, preserves_flags));
        if current != root {
            switch_cr3(root);
        }
        (root, user_root(phys_to_virt(root) as *const PageTable))
    }
}

/// The address of the tables with which a program runs, or 0 if they are the same.
unsafe fn user_root(p4: *const PageTable) -> usize {
    // SAFETY: the table is valid.
    unsafe { (*p4).entries[USER_ROOT_SLOT] as usize }
}

pub unsafe fn map_page(virt: usize, phys: usize, flags: PageFlags) -> Result<(), PagingError> {
    // SAFETY: the tables of the kernel are valid, and the caller knows the address.
    unsafe { map_page_at(boot_root_table(), virt, phys, flags) }
}

pub unsafe fn map_page_at(
    p4: *mut PageTable,
    virt: usize,
    phys: usize,
    flags: PageFlags,
) -> Result<(), PagingError> {
    let is_user = p4_index(virt) < KERNEL_P4_START;
    // SAFETY: the caller says that the tables are valid.
    let p3 = unsafe { next_table_or_create(p4, &mut (*p4).entries[p4_index(virt)], is_user)? };
    if is_user {
        // Both share all other tables.
        // SAFETY: the tables of the program are valid.
        unsafe {
            let user = user_root(p4);
            if user != 0 {
                let user = phys_to_virt(user) as *mut PageTable;
                (*user).entries[p4_index(virt)] = (*p4).entries[p4_index(virt)];
            }
        }
    }
    // SAFETY: as above.
    let p2 = unsafe { next_table_or_create(p4, &mut (*p3).entries[p3_index(virt)], is_user)? };
    // SAFETY: as above.
    let p2_entry = unsafe { &mut (*p2).entries[p2_index(virt)] };
    if *p2_entry & HUGE_PAGE != 0 {
        // SAFETY: as above.
        unsafe {
            split_p2_huge_page(p2_entry, is_user)?;
        }
    }
    // SAFETY: as above.
    let p1 = unsafe { next_table_or_create(p4, p2_entry, is_user)? };
    // SAFETY: as above.
    let entry = unsafe { &mut (*p1).entries[p1_index(virt)] };

    if is_page(*entry) {
        if (*entry & ADDR_MASK) as usize == phys {
            return Err(PagingError::AlreadyMapped);
        }
        *entry = phys as u64 & ADDR_MASK | flags.0;
        flush(virt);
        return Ok(());
    }

    *entry = phys as u64 & ADDR_MASK | flags.0;
    flush(virt);
    Ok(())
}

pub unsafe fn unmap_page(virt: usize) -> Result<usize, PagingError> {
    // SAFETY: the tables of the kernel are valid.
    unsafe { unmap_page_at(boot_root_table(), virt) }
}

unsafe fn unmap_page_at(p4: *mut PageTable, virt: usize) -> Result<usize, PagingError> {
    // SAFETY: the caller says that the tables are valid.
    let p3 = unsafe { next_table(p4, &mut (*p4).entries[p4_index(virt)])? };
    // SAFETY: as above.
    let p2 = unsafe { next_table(p4, &mut (*p3).entries[p3_index(virt)])? };
    // SAFETY: as above.
    let p1 = unsafe { next_table(p4, &mut (*p2).entries[p2_index(virt)])? };
    // SAFETY: as above.
    let entry = unsafe { &mut (*p1).entries[p1_index(virt)] };

    if !is_page(*entry) {
        return Err(PagingError::NotMapped);
    }

    if *entry & HUGE_PAGE != 0 {
        return Err(PagingError::HugePage);
    }

    let phys = (*entry & ADDR_MASK) as usize;
    *entry = 0;
    flush(virt);
    Ok(phys)
}

pub unsafe fn get_pte_mut(p4: *mut PageTable, virt: usize) -> Option<&'static mut u64> {
    // SAFETY: the caller says that the tables are valid.
    unsafe {
        let p3_entry = &mut (*p4).entries[p4_index(virt)];
        if *p3_entry & PRESENT == 0 || *p3_entry & HUGE_PAGE != 0 {
            return None;
        }
        let p3 = phys_to_virt((*p3_entry & ADDR_MASK) as usize) as *mut PageTable;
        let p2_entry = &mut (*p3).entries[p3_index(virt)];
        if *p2_entry & PRESENT == 0 || *p2_entry & HUGE_PAGE != 0 {
            return None;
        }
        let p2 = phys_to_virt((*p2_entry & ADDR_MASK) as usize) as *mut PageTable;
        let p1_entry = &mut (*p2).entries[p2_index(virt)];
        if *p1_entry & PRESENT == 0 || *p1_entry & HUGE_PAGE != 0 {
            return None;
        }
        let p1 = phys_to_virt((*p1_entry & ADDR_MASK) as usize) as *mut PageTable;
        Some(&mut (*p1).entries[p1_index(virt)])
    }
}

/// Page tables for a program, which has nothing yet.
///
/// # Safety
///
/// The physical map must be there.
pub unsafe fn create_p4_table() -> Result<Frame, PagingError> {
    // SAFETY: the physical map is there, and the new frame belongs to nobody else.
    unsafe {
        let p4_frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        let p4 = phys_to_virt(p4_frame.start) as *mut PageTable;
        ptr::write_bytes(p4 as *mut u8, 0, FRAME_SIZE);

        let boot = boot_root_table();
        // Share the kernel image, physical map, and device mappings. The low addresses
        // belong to the program alone.
        for index in KERNEL_P4_START..ENTRY_COUNT {
            (*p4).entries[index] = (*boot).entries[index];
        }
        let entry_tables = ENTRY_TABLES.load(Ordering::Relaxed);
        if entry_tables != 0 {
            let Some(frame) = frame_allocator::allocate_frame() else {
                frame_allocator::free_frame(p4_frame);
                return Err(PagingError::OutOfFrames);
            };
            let user = phys_to_virt(frame.start) as *mut PageTable;
            ptr::write_bytes(user as *mut u8, 0, FRAME_SIZE);
            (*user).entries[p4_index(KERNEL_HIGH_BASE)] = entry_tables;
            (*p4).entries[USER_ROOT_SLOT] = frame.start as u64;
        }

        Ok(p4_frame)
    }
}

/// Frees the page tables for the low addresses, but not the pages in them.
///
/// # Safety
///
/// No CPU uses the tables any more.
pub unsafe fn free_user_page_tables(p4: *mut PageTable) {
    // SAFETY: the tables belong to one program, which has ended.
    unsafe {
        for entry in &mut (&mut (*p4).entries)[..KERNEL_P4_START] {
            free_tables(entry, 3);
        }
        let user = core::mem::take(&mut (*p4).entries[USER_ROOT_SLOT]);
        if user != 0 {
            frame_allocator::free_frame(Frame {
                start: user as usize,
            });
        }
    }
}

/// Frees the table behind an entry, and those behind its entries. `level` is 1 for the
/// tables that lead to pages.
unsafe fn free_tables(entry: &mut u64, level: usize) {
    let entry = core::mem::take(entry);
    if entry & PRESENT == 0 {
        return;
    }
    let frame = frame_of(entry);
    if level > 1 {
        let table = phys_to_virt(frame.start) as *mut PageTable;
        // SAFETY: as for the caller.
        unsafe {
            for entry in &mut (*table).entries {
                free_tables(entry, level - 1);
            }
        }
    }
    frame_allocator::free_frame(frame);
}

/// Calls `visit` with the address and the entry of each existing page of a program, until
/// it returns false. Returns the address after the last page.
///
/// # Safety
///
/// The tables belong to the caller, and the range is in the low half.
pub unsafe fn for_each_page(
    p4: *mut PageTable,
    range: Range<usize>,
    mut visit: impl FnMut(usize, &mut u64) -> bool,
) -> usize {
    let mut virt = range.start;
    'next: while virt < range.end {
        let mut table = p4;
        // Without a table, all addresses that it would cover are skipped.
        for shift in [39, 30, 21] {
            // SAFETY: the tables are valid, and nobody else changes them.
            let entry = unsafe { (*table).entries[(virt >> shift) % ENTRY_COUNT] };
            if entry & PRESENT == 0 {
                virt = ((virt >> shift) + 1) << shift;
                continue 'next;
            }
            table = phys_to_virt((entry & ADDR_MASK) as usize) as *mut PageTable;
        }
        // SAFETY: as above.
        for entry in unsafe { &mut (&mut (*table).entries)[p1_index(virt)..] } {
            if virt >= range.end {
                break;
            }
            let goes_on = !is_page(*entry) || visit(virt, entry);
            virt += FRAME_SIZE;
            if !goes_on {
                return virt;
            }
        }
    }
    range.end
}

pub const fn frame_of(entry: u64) -> Frame {
    Frame {
        start: (entry & ADDR_MASK) as usize,
    }
}

/// Whether an entry of the last level leads to a page.
pub const fn is_page(entry: u64) -> bool {
    entry & (PRESENT | OUT_OF_REACH) != 0
}

/// Whether something was written there since the page exists.
pub const fn is_dirty(entry: u64) -> bool {
    entry & DIRTY != 0
}

pub const fn is_writable(entry: u64) -> bool {
    entry & WRITABLE != 0
}

fn self_test() {
    const TEST_VIRT: usize = 0x4000_0000;
    const TEST_VALUE: u64 = 0xfeed_face_cafe_beef;

    let frame =
        frame_allocator::allocate_frame().expect("paging self-test frame allocation failed");

    // SAFETY: nothing else is at this address.
    unsafe {
        map_page(TEST_VIRT, frame.start, PageFlags::WRITABLE)
            .unwrap_or_else(|err| panic!("paging map self-test failed: {}", err));

        let ptr = TEST_VIRT as *mut u64;
        ptr::write_volatile(ptr, TEST_VALUE);
        let read_back = ptr::read_volatile(ptr);
        if read_back != TEST_VALUE {
            panic!("paging self-test read back {:#x}", read_back);
        }

        let unmapped = unmap_page(TEST_VIRT)
            .unwrap_or_else(|err| panic!("paging unmap self-test failed: {}", err));
        if unmapped != frame.start {
            panic!("paging self-test unmapped unexpected frame {:#x}", unmapped);
        }
    }

    frame_allocator::free_frame(frame);
    let user_frame =
        frame_allocator::allocate_frame().expect("user paging self-test frame allocation failed");
    // SAFETY: as above.
    unsafe {
        map_page(
            0x4010_0000,
            user_frame.start,
            PageFlags::user_writable(false),
        )
        .unwrap_or_else(|err| panic!("user paging map self-test failed: {}", err));
        let unmapped = unmap_page(0x4010_0000)
            .unwrap_or_else(|err| panic!("user paging unmap self-test failed: {}", err));
        if unmapped != user_frame.start {
            panic!(
                "user paging self-test unmapped unexpected frame {:#x}",
                unmapped
            );
        }
    }
    frame_allocator::free_frame(user_frame);
    physmap_self_test();
    crate::println!("Paging map/unmap self-test passed.");
}

/// Checks that the highest usable frame can be reached and is not an alias of
/// low memory.
fn physmap_self_test() {
    let Some(frame) = frame_allocator::allocate_highest_frame() else {
        panic!("physical map self-test found no free frame");
    };
    let low = frame_allocator::allocate_frame().expect("physical map self-test frame");
    // SAFETY: both frames belong to nobody else.
    unsafe {
        let high_ptr = phys_to_virt(frame.start) as *mut u64;
        let low_ptr = phys_to_virt(low.start) as *mut u64;
        ptr::write_volatile(high_ptr, 0x1111_2222_3333_4444);
        ptr::write_volatile(low_ptr, 0x5555_6666_7777_8888);
        if ptr::read_volatile(high_ptr) != 0x1111_2222_3333_4444
            || ptr::read_volatile(low_ptr) != 0x5555_6666_7777_8888
        {
            panic!("physical map self-test failed at {:#x}", frame.start);
        }
    }
    crate::println!(
        "Physical memory reachable up to {:#x}.",
        frame.start + FRAME_SIZE
    );
    frame_allocator::free_frame(low);
    frame_allocator::free_frame(frame);
}

/// What an entry that leads to another table needs in addition. The last table alone says
/// what a program may do.
const fn table_flags(is_user: bool) -> u64 {
    if is_user { USER } else { 0 }
}

unsafe fn split_p3_huge_page(entry: &mut u64) -> Result<(), PagingError> {
    let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
    let start = *entry & ADDR_MASK;
    let flags = *entry & !ADDR_MASK;
    // SAFETY: the frame is new, and means the same as the entry before.
    unsafe {
        let p2 = phys_to_virt(frame.start) as *mut PageTable;
        for (index, entry) in (*p2).entries.iter_mut().enumerate() {
            *entry = start + (index << 21) as u64 | flags;
        }
    }
    *entry = frame.start as u64 | PRESENT | WRITABLE;
    Ok(())
}

unsafe fn split_p2_huge_page(entry: &mut u64, is_user: bool) -> Result<(), PagingError> {
    // SAFETY: the caller has the entry alone, and the new frame belongs to nobody else.
    unsafe {
        if *entry & HUGE_PAGE == 0 {
            return Ok(());
        }

        let huge_phys = (*entry & ADDR_MASK) as usize;
        let leaf_flags = (*entry & !ADDR_MASK) & !HUGE_PAGE;

        let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        let p1 = phys_to_virt(frame.start) as *mut PageTable;

        for i in 0..512 {
            let page_phys = huge_phys + i * FRAME_SIZE;
            (*p1).entries[i] = page_phys as u64 | leaf_flags;
        }

        *entry = frame.start as u64 | PRESENT | WRITABLE | table_flags(is_user);
        Ok(())
    }
}

unsafe fn next_table_or_create(
    _p4: *mut PageTable,
    entry: &mut u64,
    is_user: bool,
) -> Result<*mut PageTable, PagingError> {
    if *entry & HUGE_PAGE != 0 {
        return Err(PagingError::HugePage);
    }

    if *entry & PRESENT == 0 {
        let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        // SAFETY: the new frame belongs to nobody else.
        unsafe {
            ptr::write_bytes(phys_to_virt(frame.start) as *mut u8, 0, FRAME_SIZE);
        }
        *entry = frame.start as u64 | PRESENT | WRITABLE | table_flags(is_user);
    } else {
        *entry |= table_flags(is_user);
    }

    Ok(phys_to_virt((*entry & ADDR_MASK) as usize) as *mut PageTable)
}

unsafe fn next_table(_p4: *mut PageTable, entry: &mut u64) -> Result<*mut PageTable, PagingError> {
    if *entry & PRESENT == 0 {
        return Err(PagingError::NotMapped);
    }

    if *entry & HUGE_PAGE != 0 {
        return Err(PagingError::HugePage);
    }

    Ok(phys_to_virt((*entry & ADDR_MASK) as usize) as *mut PageTable)
}

/// Makes this CPU forget all addresses of programs.
pub fn flush_all() {
    // SAFETY: the same page tables stay in use.
    unsafe {
        core::arch::asm!(
            "mov {0}, cr3",
            "mov cr3, {0}",
            out(reg) _,
            options(nostack, preserves_flags)
        );
    }
}

/// Makes this CPU forget one address.
pub fn flush(virt: usize) {
    // SAFETY: this only makes the CPU read the page tables again.
    unsafe {
        core::arch::asm!("invlpg [{}]", in(reg) virt, options(nostack, preserves_flags));
    }
}

const fn p4_index(addr: usize) -> usize {
    (addr >> 39) & 0x1ff
}

const fn p3_index(addr: usize) -> usize {
    (addr >> 30) & 0x1ff
}

const fn p2_index(addr: usize) -> usize {
    (addr >> 21) & 0x1ff
}

const fn p1_index(addr: usize) -> usize {
    (addr >> 12) & 0x1ff
}

pub const fn align_down(addr: usize, align: usize) -> usize {
    addr & !(align - 1)
}

pub const fn align_up(addr: usize, align: usize) -> usize {
    (addr + align - 1) & !(align - 1)
}

pub fn checked_align_up(addr: usize, align: usize) -> Option<usize> {
    addr.checked_add(align - 1)
        .map(|value| value & !(align - 1))
}
