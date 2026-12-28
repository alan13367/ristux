//! Memory in one piece that a device and the kernel both use.

use core::{
    ptr,
    sync::atomic::{Ordering, compiler_fence},
};

use super::{
    frame_allocator::{self, FRAME_SIZE},
    paging,
};

/// Some frames that follow each other, below 4 GiB. The device can change them at any time, so there
/// are no references to what is in them.
pub struct Block {
    start: usize,
    order: usize,
}

impl Block {
    /// At least this many bytes, all zero, which begin at a multiple of their size.
    pub fn new(len: usize) -> Option<Self> {
        let frames = len.div_ceil(FRAME_SIZE).next_power_of_two();
        let order = frames.ilog2() as usize;
        let start = frame_allocator::take_block(order)? * FRAME_SIZE;
        let block = Self { start, order };
        block.clear();
        Some(block)
    }

    pub fn with(contents: &[u8]) -> Option<Self> {
        let block = Self::new(contents.len())?;
        block.write(0, contents);
        Some(block)
    }

    pub fn len(&self) -> usize {
        FRAME_SIZE << self.order
    }

    /// For the device.
    pub fn physical(&self) -> u64 {
        self.start as u64
    }

    pub fn clear(&self) {
        // SAFETY: the frames belong to this block.
        unsafe { self.pointer(0, self.len()).write_bytes(0, self.len()) };
    }

    pub fn write(&self, offset: usize, input: &[u8]) {
        let target = self.pointer(offset, input.len());
        // SAFETY: `pointer` has checked the range.
        unsafe { ptr::copy_nonoverlapping(input.as_ptr(), target, input.len()) };
        // The device is told about it afterwards. x86 keeps the order of writes.
        compiler_fence(Ordering::Release);
    }

    pub fn read(&self, offset: usize, output: &mut [u8]) {
        compiler_fence(Ordering::Acquire);
        let source = self.pointer(offset, output.len());
        // SAFETY: as in `write`.
        unsafe { ptr::copy_nonoverlapping(source, output.as_mut_ptr(), output.len()) };
    }

    /// A number that the device changes.
    pub fn read_u16(&self, offset: usize) -> u16 {
        assert!(offset.is_multiple_of(2));
        let source = self.pointer(offset, 2);
        // SAFETY: as in `write`, and it is aligned.
        let number = unsafe { ptr::read_volatile(source.cast()) };
        compiler_fence(Ordering::Acquire);
        number
    }

    fn pointer(&self, offset: usize, len: usize) -> *mut u8 {
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len()));
        (paging::phys_to_virt(self.start) + offset) as *mut u8
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        frame_allocator::free_block(self.start / FRAME_SIZE, self.order);
    }
}
