//! The chips of Intel: the file with the firmware that they run, the commands that it takes, and
//! the messages that come back.
//!
//! Intel publishes no manual. The layouts are those that the drivers of Linux and OpenBSD use, and
//! only for the versions that the firmware in the package `wifi-firmware-intel` has.

pub mod command;
pub mod context;
mod firmware;
pub mod join;
pub mod message;

pub use command::Command;
pub use firmware::{Firmware, FirmwareError};
