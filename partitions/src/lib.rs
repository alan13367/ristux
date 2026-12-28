//! Partition tables, for the kernel and for programs.

#![no_std]

extern crate alloc;

mod table;

pub use table::*;
