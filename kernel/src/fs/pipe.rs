//! Pipes.

use alloc::collections::VecDeque;

use super::node::{FsResult, VfsError};

const CAPACITY: usize = 64 * 1024;
/// Up to this size, a write never mixes with those of other processes.
pub const ATOMIC: usize = 4096;

pub struct Pipe {
    buffer: VecDeque<u8>,
    pub readers: usize,
    pub writers: usize,
    /// How often each end was ever opened, for named pipes.
    pub reader_count: u64,
    pub writer_count: u64,
}

impl Pipe {
    /// Without open ends.
    pub fn new() -> Self {
        Self {
            buffer: VecDeque::new(),
            readers: 0,
            writers: 0,
            reader_count: 0,
            writer_count: 0,
        }
    }

    pub fn open(&mut self, read: bool, write: bool) {
        self.readers += usize::from(read);
        self.writers += usize::from(write);
        self.reader_count += u64::from(read);
        self.writer_count += u64::from(write);
    }

    /// Returns whether nobody uses it any more.
    pub fn close(&mut self, read: bool, write: bool) -> bool {
        self.readers -= usize::from(read);
        self.writers -= usize::from(write);
        self.readers + self.writers == 0
    }

    pub fn read(&mut self, output: &mut [u8]) -> FsResult<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.buffer.is_empty() && self.writers > 0 {
            return Err(VfsError::WouldBlock);
        }
        Ok(take(&mut self.buffer, output))
    }

    pub fn write(&mut self, input: &[u8]) -> FsResult<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        if self.readers == 0 {
            return Err(VfsError::BrokenPipe);
        }
        let free = CAPACITY - self.buffer.len();
        if free == 0 || (input.len() <= ATOMIC && free < input.len()) {
            return Err(VfsError::WouldBlock);
        }
        let count = free.min(input.len());
        self.buffer
            .try_reserve(count)
            .map_err(|_| VfsError::OutOfMemory)?;
        self.buffer.extend(&input[..count]);
        Ok(count)
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn has_space(&self) -> bool {
        CAPACITY - self.buffer.len() >= ATOMIC
    }
}

/// Moves bytes from the front of a queue, and returns how many.
pub fn take(queue: &mut VecDeque<u8>, output: &mut [u8]) -> usize {
    let count = output.len().min(queue.len());
    let (first, second) = queue.as_slices();
    let from_first = count.min(first.len());
    output[..from_first].copy_from_slice(&first[..from_first]);
    output[from_first..count].copy_from_slice(&second[..count - from_first]);
    queue.drain(..count);
    count
}
