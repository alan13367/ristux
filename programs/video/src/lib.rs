//! Decodes videos in H.264 with the GPU, for Intel's processors of the N series.
//!
//! The processor only reads what is in front of the blocks of a picture: `bits`, `parameters`, and
//! `slice`. `memory` knows to which pictures others refer, and `engine` tells the GPU all of that,
//! which decodes the blocks. `decoder` has all of it together, and `reader` gives it the parts of a file.

mod bits;
pub mod decoder;
mod engine;
mod memory;
mod parameters;
mod reader;
mod slice;

pub use decoder::{Decoder, Frame};
pub use reader::{Reader, open, size};

#[derive(Debug)]
pub enum Problem {
    /// The stream contradicts itself, or ends too early.
    Damaged,
    /// This is allowed, but no decoder is here for it.
    Unknown,
    Gpu(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Problem>;

impl PartialEq for Problem {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Damaged, Self::Damaged) | (Self::Unknown, Self::Unknown)
        )
    }
}

impl From<std::io::Error> for Problem {
    fn from(error: std::io::Error) -> Self {
        Self::Gpu(error)
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Damaged => f.write_str("the video is damaged"),
            Self::Unknown => f.write_str("there is no decoder for this kind of video"),
            Self::Gpu(error) => write!(f, "the GPU does not decode: {error}"),
        }
    }
}

impl std::error::Error for Problem {}
