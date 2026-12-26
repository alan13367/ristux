// Programs for Ristux are one file, whose linker says where the code is.

use super::mystd::env;
use super::{Library, LibrarySegment};
use alloc::vec::Vec;

// Programs are below this address, and shared objects, which keep no names, above it.
const END_OF_PROGRAMS: usize = 0x1000_0000_0000;

unsafe extern "C" {
    static __executable_start: u8;
    static __etext: u8;
}

pub(super) fn native_libraries() -> Vec<Library> {
    let mut libraries = Vec::new();
    let start = &raw const __executable_start as usize;
    let end = &raw const __etext as usize;
    if start < END_OF_PROGRAMS {
        libraries.push(Library {
            name: env::current_exe().unwrap_or_default().into_os_string(),
            segments: Vec::from([LibrarySegment {
                stated_virtual_memory_address: start,
                len: end - start,
            }]),
            bias: 0,
        });
    }
    libraries
}
