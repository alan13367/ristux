//! Drawing with the GPU, for Intel's processors of the N series (graphics version 12.0).
//!
//! `device` hands work to the kernel, `commands` writes it down for the engine for 3D, `shaders` has
//! the programs that run for each pixel, and `painter` draws the screen of the compositor with them.
//!
//! The numbers are from Intel's "Open Source Programmer's Reference Manual" for Tiger Lake, volumes
//! 2a, 2d, 7, and 9, and are the same that Mesa uses for this GPU.

pub mod commands;
pub mod device;
pub mod film;
pub mod painter;
pub mod shaders;

pub use device::{Buffer, Device};
pub use film::{Colors, Film, FilmPainter};
pub use painter::GpuPainter;
