//! Shared objects, such as the procedural macros that the compiler loads.
//!
//! `ristux-ld` makes them. They need no symbols from the program: all that they use is in
//! them. At the end of the file is a table with the places that contain addresses, and with
//! the symbols that others may look up.

use core::{mem::size_of, prelude::rust_2021::*, ptr};

use super::{
    alloc::{free, malloc},
    bytes_of, set_errno,
    users::Text,
};
use crate::*;

const ELF: &[u8] = b"\x7fELF\x02";
const SHARED_OBJECT: u16 = 3;
const LOAD: u32 = 1;
const EXECUTABLE: u32 = 1;
const WRITABLE: u32 = 2;
const PROGRAM_HEADER: usize = 56;
const PAGE: usize = 4096;
const MAX_IMAGE: usize = 512 * 1024 * 1024;

const TABLE_MAGIC: &[u8] = b"RISTDYN1";
/// At the end of the file, after the position of the table.
const FOOTER_MAGIC: &[u8] = b"RISTEND1";
const FOOTER: usize = 16;

/// What `dlopen` returns.
struct Library {
    text: Text,
    /// Where the symbols start in the text, and how many there are.
    symbols: usize,
    symbol_count: usize,
    image: Image,
}

/// Memory with the contents of a shared object.
struct Image {
    start: *mut u8,
    len: usize,
}

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: the memory belongs to this.
        unsafe { syscall!(SYS_munmap, self.start, self.len) };
    }
}

/// The last error, for `dlerror`.
static mut ERROR: *const c_char = ptr::null();

type Message = &'static core::ffi::CStr;

const CANNOT_READ: Message = c"cannot read shared object";
const INVALID: Message = c"invalid shared object";
const NO_MEMORY: Message = c"not enough memory for shared object";
const NO_SYMBOL: Message = c"symbol not found in shared object";

unsafe fn fail(message: Message, error: c_int) -> *mut c_void {
    ERROR = message.as_ptr();
    set_errno(error);
    ptr::null_mut()
}

fn bytes<const LEN: usize>(data: &[u8], at: usize) -> Option<[u8; LEN]> {
    data.get(at..at.checked_add(LEN)?)?.try_into().ok()
}

fn word(data: &[u8], at: usize) -> Option<usize> {
    bytes(data, at).map(|bytes| u64::from_le_bytes(bytes) as usize)
}

fn half(data: &[u8], at: usize) -> Option<u32> {
    bytes(data, at).map(u32::from_le_bytes)
}

fn quarter(data: &[u8], at: usize) -> Option<u16> {
    bytes(data, at).map(u16::from_le_bytes)
}

/// A part of the file that belongs into memory.
struct Segment {
    flags: u32,
    offset: usize,
    address: usize,
    file_len: usize,
    len: usize,
}

fn segments(data: &[u8]) -> Option<impl Iterator<Item = Option<Segment>> + '_> {
    let start = word(data, 32)?;
    let size = usize::from(quarter(data, 54)?);
    let count = usize::from(quarter(data, 56)?);
    if !data.starts_with(ELF) || quarter(data, 16)? != SHARED_OBJECT || size < PROGRAM_HEADER {
        return None;
    }
    let headers = (0..count).map(move |index| start.checked_add(index * size));
    Some(headers.filter_map(move |header| {
        let read = |header: usize| {
            if half(data, header)? != LOAD {
                return Some(None);
            }
            Some(Some(Segment {
                flags: half(data, header + 4)?,
                offset: word(data, header + 8)?,
                address: word(data, header + 16)?,
                file_len: word(data, header + 32)?,
                len: word(data, header + 40)?,
            }))
        };
        match header.and_then(read) {
            Some(segment) => segment.map(Some),
            None => Some(None),
        }
    }))
}

unsafe fn load(path: &core::ffi::CStr) -> Result<Library, (Message, c_int)> {
    let invalid = (INVALID, EINVAL);
    let text = Text::read(path).ok_or((CANNOT_READ, ENOENT))?;
    let data = text.bytes();

    let mut image_len = 0;
    for segment in segments(data).ok_or(invalid)? {
        let segment = segment.ok_or(invalid)?;
        let end = segment.address.checked_add(segment.len).ok_or(invalid)?;
        image_len = image_len.max(end);
    }
    if !(1..=MAX_IMAGE).contains(&image_len) {
        return Err(invalid);
    }
    let len = image_len.next_multiple_of(PAGE);
    let rights = PROT_READ | PROT_WRITE;
    let flags = MAP_PRIVATE | MAP_ANONYMOUS;
    let start = syscall!(SYS_mmap, 0, len, rights, flags, -1isize, 0);
    if super::error_of(start).is_some() {
        return Err((NO_MEMORY, ENOMEM));
    }
    let image = Image {
        start: start as usize as *mut u8,
        len,
    };
    let memory = core::slice::from_raw_parts_mut(image.start, len);
    for segment in segments(data).into_iter().flatten().flatten() {
        let from = segment.offset.checked_add(segment.file_len);
        let from = from.and_then(|end| data.get(segment.offset..end));
        let to = memory.get_mut(segment.address..segment.address + segment.len);
        let (Some(from), Some(to)) = (from, to) else {
            return Err(invalid);
        };
        to.get_mut(..from.len())
            .ok_or(invalid)?
            .copy_from_slice(from);
    }

    let footer = data.len().checked_sub(FOOTER).ok_or(invalid)?;
    let table = word(data, footer).ok_or(invalid)?;
    let has_magic =
        |at: usize, magic: &[u8]| data.get(at..).is_some_and(|found| found.starts_with(magic));
    if !has_magic(footer + 8, FOOTER_MAGIC) || !has_magic(table, TABLE_MAGIC) {
        return Err(invalid);
    }
    let relocation_count = word(data, table + 8).ok_or(invalid)?;
    let symbol_count = word(data, table + 16).ok_or(invalid)?;
    let relocations = table + 24;
    let symbols = relocation_count
        .checked_mul(8)
        .and_then(|len| len.checked_add(relocations))
        .filter(|end| *end <= data.len())
        .ok_or(invalid)?;
    for at in (relocations..symbols).step_by(8) {
        let address = word(data, at).ok_or(invalid)?;
        let old = word(memory, address).ok_or(invalid)?;
        let new = old.wrapping_add(image.start as usize) as u64;
        memory[address..address + 8].copy_from_slice(&new.to_le_bytes());
    }

    for segment in segments(data).into_iter().flatten().flatten() {
        let first = segment.address / PAGE * PAGE;
        let len = (segment.address + segment.len).next_multiple_of(PAGE) - first;
        let rights = if segment.flags & WRITABLE != 0 {
            PROT_READ | PROT_WRITE
        } else if segment.flags & EXECUTABLE != 0 {
            PROT_READ | PROT_EXEC
        } else {
            PROT_READ
        };
        let result = syscall!(SYS_mprotect, image.start.add(first), len, rights);
        if len > 0 && super::error_of(result).is_some() {
            return Err((NO_MEMORY, ENOMEM));
        }
    }
    Ok(Library {
        text,
        symbols,
        symbol_count,
        image,
    })
}

impl Library {
    /// The address of a symbol.
    fn find(&self, name: &[u8]) -> Option<*mut c_void> {
        let data = self.text.bytes();
        let mut at = self.symbols;
        for _ in 0..self.symbol_count {
            let offset = word(data, at)?;
            let start = at + 12;
            let end = start.checked_add(half(data, at + 8)? as usize)?;
            if data.get(start..end)? == name {
                let is_inside = offset < self.image.len;
                return is_inside.then(|| self.image.start.wrapping_add(offset).cast());
            }
            at = end;
        }
        None
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlopen(path: *const c_char, _flags: c_int) -> *mut c_void {
    if path.is_null() {
        // The program itself has no table of its symbols.
        return fail(NO_SYMBOL, EINVAL);
    }
    let library = match load(core::ffi::CStr::from_ptr(path)) {
        Ok(library) => library,
        Err((message, error)) => return fail(message, error),
    };
    let place = malloc(size_of::<Library>()).cast::<Library>();
    if place.is_null() {
        return fail(NO_MEMORY, ENOMEM);
    }
    place.write(library);
    place.cast()
}

/// The last error, once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlerror() -> *mut c_char {
    core::mem::replace(&mut *ptr::addr_of_mut!(ERROR), ptr::null()).cast_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void {
    // `RTLD_DEFAULT` and `RTLD_NEXT` mean the program itself.
    if library.is_null() || library == RTLD_NEXT {
        return fail(NO_SYMBOL, EINVAL);
    }
    match (*library.cast::<Library>()).find(bytes_of(name)) {
        Some(address) => address,
        None => fail(NO_SYMBOL, ENOENT),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dlclose(library: *mut c_void) -> c_int {
    let library = library.cast::<Library>();
    ptr::drop_in_place(library);
    free(library.cast());
    0
}

/// There is no table to look an address up in, so this finds nothing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dladdr(_address: *const c_void, _info: *mut Dl_info) -> c_int {
    0
}
