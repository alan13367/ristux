//! Networks without a cable (Wi-Fi): the frames that stations send each other, and the files and
//! commands of the chips of Intel.
//!
//! Nothing here touches hardware. The kernel and the program that joins networks both use it.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod bytes;
mod channel;
pub mod control;
pub mod data;
pub mod frame;
pub mod intel;
mod security;

pub use bytes::{Reader, Writer};
pub use channel::{Band, Channel};
pub use security::{Cipher, Login, Security, password_element};
