//! What a monitor or TV says about itself (EDID), the sizes of its picture, and the numbers that
//! graphics chips need to send one of them.
//!
//! Nothing here touches hardware, so that all of it can be tested with the data of real ones.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod edid;
pub mod intel;
mod message;
mod mode;

pub use edid::Edid;
pub use message::{about_picture, about_ultra_hd};
pub use mode::{Mode, Times};
