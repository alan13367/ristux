//! The services of UEFI that are still there when a system runs. The kernel uses them only for
//! variables, such as the entries of the boot menu, and only when a program asks for these.
//!
//! The firmware runs with the rights of the kernel, but with page tables of its own, where its
//! memory has the addresses that it expects. Firmware has mistakes: when it uses memory that it
//! did not ask for, the call ends, and there are no more.

use alloc::{vec, vec::Vec};
use core::{
    arch::global_asm,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    arch::x86_64::fpu::FpuState,
    memory::{
        address_space::USER_END,
        frame_allocator::FRAME_SIZE,
        paging::{self, PageFlags, PageTable, PagingError},
    },
    multiboot::BootInfo,
    sched,
    sync::mutex::{Mutex, Rank},
};

/// What the call returns if the firmware caused a fault.
const FAULT: usize = usize::MAX;
const ERROR: usize = 1 << 63;
const BUFFER_TOO_SMALL: usize = ERROR | 5;
const NOT_FOUND: usize = ERROR | 14;
/// No variable is larger than this, nor are there more of them.
const MOST_BYTES: usize = 1 << 20;
const MOST_VARIABLES: usize = 4096;
/// A name of a file has at most 255 bytes.
const NAME_UNITS: usize = 512;
/// That of a kernel stack.
const STACK_SIZE: usize = sched::stack::SIZE;

const SYSTEM_TABLE_SIGNATURE: u64 = u64::from_le_bytes(*b"IBI SYST");
const RUNTIME_SERVICES: usize = 88;
const GET_VARIABLE: usize = 72;
const GET_NEXT_VARIABLE: usize = 80;
const SET_VARIABLE: usize = 88;

global_asm!(
    r#"
.text
.global firmware_call
.global firmware_after_fault
// (function, five arguments), with the arguments in registers as UEFI wants them.
firmware_call:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    pushfq
    mov [rip + FIRMWARE_STACK], rsp
    mov rax, rdi
    mov r10, rsi
    mov rcx, [r10]
    mov rdx, [r10 + 8]
    mov r8, [r10 + 16]
    mov r9, [r10 + 24]
    mov r11, [r10 + 32]
    sub rsp, 48
    and rsp, -16
    mov [rsp + 32], r11
    call rax
firmware_return:
    mov rsp, [rip + FIRMWARE_STACK]
    mov qword ptr [rip + FIRMWARE_STACK], 0
    popfq
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
firmware_after_fault:
    mov rax, -1
    jmp firmware_return
"#
);

/// Where the stack was before the only call that there can be at a time, or 0.
#[unsafe(no_mangle)]
static mut FIRMWARE_STACK: usize = 0;

unsafe extern "C" {
    fn firmware_call(function: usize, arguments: *const usize) -> usize;
    fn firmware_after_fault();
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirmwareError {
    /// There is no UEFI, or it has stopped working.
    Missing,
    NotFound,
    Failed,
}

struct Runtime {
    /// The physical address of the page tables.
    root: usize,
    get_variable: usize,
    get_next_variable: usize,
    set_variable: usize,
}

static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(Rank::Firmware, None);
static IS_UEFI: AtomicBool = AtomicBool::new(false);
/// The page tables and the function for a kernel that stops, which cannot wait for the lock.
static LAST_CALL: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// It stays when the power goes off, and the firmware and the system can both use it.
const USUAL_ATTRIBUTES: u32 = 7;
const LAST_WORDS: &[u16] = &{
    let text = b"RistuxLastWords\0";
    let mut name = [0; 16];
    let mut index = 0;
    while index < name.len() {
        name[index] = text[index] as u16;
        index += 1;
    }
    name
};
const RISTUX: Vendor = [
    0x36, 0xc0, 0xe0, 0xc0, 0xc1, 0xca, 0x18, 0x4f, 0x85, 0x9b, 0x0f, 0xb0, 0xe1, 0x07, 0xa3, 0xa1,
];

pub type Vendor = [u8; 16];

pub struct VariableName {
    /// In UTF-16, with a zero at the end.
    pub name: Vec<u16>,
    pub vendor: Vendor,
}

/// Whether the computer was started by UEFI, also if its services cannot be used.
pub fn is_uefi() -> bool {
    IS_UEFI.load(Ordering::Relaxed)
}

pub fn init(boot_info: &BootInfo) {
    let Some(table) = boot_info.efi_system_table() else {
        return;
    };
    IS_UEFI.store(true, Ordering::Relaxed);
    match find_services(boot_info, table) {
        Ok(runtime) => {
            LAST_CALL[0].store(runtime.root, Ordering::Relaxed);
            LAST_CALL[1].store(runtime.set_variable, Ordering::Relaxed);
            *RUNTIME.lock() = Some(runtime);
        }
        Err(reason) => crate::println!("WARNING: the firmware cannot be used: {}.", reason),
    }
}

fn find_services(boot_info: &BootInfo, table: usize) -> Result<Runtime, &'static str> {
    let is_mapped = |address: usize| address != 0 && address < paging::physical_end() - FRAME_SIZE;
    let read = |address: usize| {
        // SAFETY: the physical map has it, and the firmware keeps it as it is.
        unsafe { (paging::phys_to_virt(address) as *const u64).read_unaligned() }
    };
    if !is_mapped(table) || read(table) != SYSTEM_TABLE_SIGNATURE {
        return Err("it has no system table");
    }
    let services = read(table + RUNTIME_SERVICES) as usize;
    if !is_mapped(services) {
        return Err("it has no services");
    }
    let root = map_memory(boot_info).map_err(|_| "there is no memory for its page tables")?;
    let function = |offset: usize| read(services + offset) as usize;
    Ok(Runtime {
        root,
        get_variable: function(GET_VARIABLE),
        get_next_variable: function(GET_NEXT_VARIABLE),
        set_variable: function(SET_VARIABLE),
    })
}

/// Makes page tables in which the memory of the firmware has its physical addresses. They stay.
fn map_memory(boot_info: &BootInfo) -> Result<usize, PagingError> {
    // SAFETY: the physical map is there, and nobody else has the new tables.
    unsafe {
        let root = paging::create_p4_table()?.start;
        let table = paging::phys_to_virt(root) as *mut PageTable;
        for region in boot_info
            .efi_memory_map()
            .filter(|region| region.is_runtime)
        {
            let flags = match region.is_device {
                true => PageFlags::registers(),
                false => PageFlags::WRITABLE,
            };
            let start = region.start as usize;
            let end = start.saturating_add(region.bytes as usize).min(USER_END);
            for page in (start..end).step_by(FRAME_SIZE) {
                match paging::map_page_at(table, page, page, flags) {
                    Ok(()) | Err(PagingError::AlreadyMapped) => {}
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(root)
    }
}

/// Whether a fault of the kernel, at this instruction and with this stack, is one of the
/// firmware. Nothing else of the kernel runs at such addresses.
pub fn is_running(rip: u64, stack_pointer: u64) -> bool {
    // SAFETY: only the thread that calls the firmware changes it, and others have other stacks.
    let start = unsafe { (&raw const FIRMWARE_STACK).read_volatile() };
    let used = start.wrapping_sub(stack_pointer as usize);
    (rip as usize) < USER_END && start != 0 && used < STACK_SIZE
}

/// Where the kernel goes on after that.
pub fn after_fault() -> u64 {
    firmware_after_fault as *const () as u64
}

/// Calls a function of the firmware. The caller has the lock.
fn call(root: usize, function: usize, arguments: [usize; 5]) -> usize {
    // The firmware may use the registers of the program that asked.
    let registers = FpuState::of_program();
    // SAFETY: `root` has the kernel and the firmware, and the arguments are right for the
    // function. Only one call runs at a time.
    let status =
        unsafe { sched::with_tables(root, || firmware_call(function, arguments.as_ptr())) };
    registers.load();
    status
}

fn use_services<T>(work: impl FnOnce(&Runtime) -> Result<T, usize>) -> Result<T, FirmwareError> {
    let mut runtime = RUNTIME.lock();
    let result = work(runtime.as_ref().ok_or(FirmwareError::Missing)?);
    result.map_err(|status| match status {
        FAULT => {
            *runtime = None;
            crate::println!("WARNING: the firmware caused a fault and is not used any more.");
            FirmwareError::Missing
        }
        NOT_FOUND => FirmwareError::NotFound,
        _ => FirmwareError::Failed,
    })
}

fn check(status: usize) -> Result<(), usize> {
    match status & ERROR {
        // Warnings do not matter.
        0 => Ok(()),
        _ => Err(status),
    }
}

/// The names of all variables.
pub fn variables() -> Result<Vec<VariableName>, FirmwareError> {
    use_services(|runtime| {
        let mut found = Vec::new();
        let mut name = vec![0u16; NAME_UNITS];
        let mut vendor = Vendor::default();
        while found.len() < MOST_VARIABLES {
            let mut bytes = size_of_val(&*name);
            let arguments = [
                &raw mut bytes as usize,
                name.as_mut_ptr() as usize,
                vendor.as_mut_ptr() as usize,
                0,
                0,
            ];
            match call(runtime.root, runtime.get_next_variable, arguments) {
                NOT_FOUND => break,
                status => check(status)?,
            }
            let end = name.iter().position(|unit| *unit == 0).unwrap_or(0);
            found.push(VariableName {
                name: name[..=end].to_vec(),
                vendor,
            });
        }
        Ok(found)
    })
}

/// The attributes and the contents of a variable.
pub fn variable(name: &VariableName) -> Result<(u32, Vec<u8>), FirmwareError> {
    use_services(|runtime| {
        let mut data = vec![0u8; 1024];
        loop {
            let (mut attributes, mut bytes) = (0u32, data.len());
            let arguments = [
                name.name.as_ptr() as usize,
                name.vendor.as_ptr() as usize,
                &raw mut attributes as usize,
                &raw mut bytes as usize,
                data.as_mut_ptr() as usize,
            ];
            match call(runtime.root, runtime.get_variable, arguments) {
                BUFFER_TOO_SMALL if bytes > data.len() && bytes <= MOST_BYTES => {
                    data.resize(bytes, 0);
                }
                status => {
                    check(status)?;
                    data.truncate(bytes);
                    return Ok((attributes, data));
                }
            }
        }
    })
}

/// Replaces a variable, or removes it if there is no data.
pub fn set_variable(
    name: &VariableName,
    attributes: u32,
    data: &[u8],
) -> Result<(), FirmwareError> {
    use_services(|runtime| {
        let arguments = [
            name.name.as_ptr() as usize,
            name.vendor.as_ptr() as usize,
            attributes as usize,
            data.len(),
            data.as_ptr() as usize,
        ];
        check(call(runtime.root, runtime.set_variable, arguments))
    })
}

/// Keeps a text for the next start, when the kernel stops with an error. No other CPU runs then.
pub fn keep_last_words(text: &[u8]) {
    let [root, function] = [0, 1].map(|index: usize| LAST_CALL[index].load(Ordering::Relaxed));
    // SAFETY: only this CPU runs.
    let is_running = unsafe { (&raw const FIRMWARE_STACK).read_volatile() } != 0;
    if function == 0 || is_running {
        return;
    }
    let arguments = [
        LAST_WORDS.as_ptr() as usize,
        RISTUX.as_ptr() as usize,
        USUAL_ATTRIBUTES as usize,
        text.len(),
        text.as_ptr() as usize,
    ];
    // SAFETY: as in `call`. No program runs any more that could miss its registers.
    unsafe { sched::with_tables(root, || firmware_call(function, arguments.as_ptr())) };
}

/// The text that a kernel left which stopped with an error. The firmware forgets it.
pub fn take_last_words() -> Option<Vec<u8>> {
    let name = VariableName {
        name: LAST_WORDS.to_vec(),
        vendor: RISTUX,
    };
    let (attributes, text) = variable(&name).ok()?;
    if set_variable(&name, attributes, &[]).is_err() {
        crate::println!("WARNING: the firmware does not forget the last error.");
    }
    Some(text)
}

/// Whether a fault in the firmware only ends the call.
pub fn self_test() -> bool {
    let _lock = RUNTIME.lock();
    // SAFETY: the physical map is there.
    let Ok(root) = (unsafe { paging::create_p4_table() }) else {
        return false;
    };
    // Nothing is there, so this cannot run.
    let is_ended = call(root.start, 0x1000, [0; 5]) == FAULT;
    crate::memory::frame_allocator::free_frame(root);
    is_ended
}
