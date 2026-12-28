//! Buffers for what goes through the kernel, such as from a file to a program.
//!
//! Some stay for the next one, and are not cleared then: programs ask for 64 KiB to read a file of 2, and clearing
//! that takes longer than all the rest. So there can be something of other programs in them. Only what somebody has
//! written into a buffer may leave the kernel.

use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};

use super::uaccess::{self, UserResult};
use crate::sync::spinlock::SpinLock;

/// As much as most programs ask for. More is better done in pieces, which stay in the caches of the processor.
pub const SIZE: usize = 64 * 1024;
/// Less than this gets memory of its own, because a program can wait for long with a buffer.
const SMALL: usize = 4 * 1024;
/// How many stay when nobody needs them.
const MOST: usize = 8;

static SPARE: SpinLock<[Option<Vec<u8>>; MOST]> = SpinLock::new([const { None }; MOST]);

pub struct Scratch {
    /// With `SIZE` bytes, it can be one for all.
    memory: Vec<u8>,
    len: usize,
}

impl Scratch {
    pub fn new(len: usize) -> UserResult<Self> {
        let is_common = len > SMALL && len <= SIZE;
        let spare = is_common.then(|| SPARE.lock().iter_mut().find_map(Option::take));
        let memory = match spare.flatten() {
            Some(memory) => memory,
            None => uaccess::zeroed(if is_common { SIZE } else { len })?,
        };
        let mut scratch = Self { memory, len };
        // So that the checks find it when somebody counts more than there is.
        if cfg!(debug_assertions) {
            scratch.fill(0xa5);
        }
        Ok(scratch)
    }
}

impl Deref for Scratch {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.memory[..self.len]
    }
}

impl DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.memory[..self.len]
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.memory.len() != SIZE {
            return;
        }
        let mut spare = SPARE.lock();
        if let Some(place) = spare.iter_mut().find(|place| place.is_none()) {
            // What does not find a place is freed after this, without the lock.
            *place = Some(core::mem::take(&mut self.memory));
        }
    }
}
