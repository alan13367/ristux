//! A page of memory that is freed when nobody has it any more.

use core::{mem, ptr};

use super::{
    frame_allocator::{self, FRAME_SIZE, Frame},
    paging::{self, PagingError},
    refcount,
};
use crate::security::sandbox::Place;

/// One reference to a frame. Programs can change what is in it at any time, so there are
/// no Rust references to the contents, only copies.
pub struct Page(Frame);

impl Page {
    /// A page full of zeros.
    pub fn new() -> Result<Self, PagingError> {
        let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        // SAFETY: nobody else knows this frame.
        unsafe { kernel_pointer(frame).write_bytes(0, FRAME_SIZE) };
        Ok(Self(frame))
    }

    /// A page that somebody else has used. All of it must be written before anybody can read it.
    pub fn with_old_contents() -> Result<Self, PagingError> {
        let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        Ok(Self(frame))
    }

    /// Another page with the same contents.
    pub fn copy(&self) -> Result<Self, PagingError> {
        let frame = frame_allocator::allocate_frame().ok_or(PagingError::OutOfFrames)?;
        // SAFETY: both are whole frames, and nobody else knows the new one.
        unsafe {
            ptr::copy_nonoverlapping(kernel_pointer(self.0), kernel_pointer(frame), FRAME_SIZE);
        }
        Ok(Self(frame))
    }

    /// Another reference to this page.
    pub fn share(&self) -> Result<Self, PagingError> {
        refcount::try_increment(self.0.start).map_err(|err| match err {
            refcount::RefcountError::Overflow => PagingError::RefcountOverflow,
            refcount::RefcountError::OutOfMemory | refcount::RefcountError::UntrackedFrame => {
                PagingError::RefcountUnavailable
            }
        })?;
        Ok(Self(self.0))
    }

    /// Whether nobody else has this page.
    pub fn is_only_one(&self) -> bool {
        refcount::get(self.0.start) <= 1
    }

    /// Counts it for the sandbox at a place, until it is freed.
    pub fn assign(self, sandbox: Place) -> Self {
        refcount::assign(self.0.start, sandbox);
        self
    }

    pub fn frame(&self) -> Frame {
        self.0
    }

    /// The caller takes over the reference, for example into a page table.
    pub fn into_frame(self) -> Frame {
        let frame = self.0;
        mem::forget(self);
        frame
    }

    /// Takes a reference back.
    ///
    /// # Safety
    ///
    /// It came from `into_frame`, and is not used any more in any other way.
    pub unsafe fn from_frame(frame: Frame) -> Self {
        Self(frame)
    }

    pub fn read(&self, offset: usize, output: &mut [u8]) {
        assert!(offset + output.len() <= FRAME_SIZE);
        // SAFETY: the range was checked, and the frame stays while `self` does.
        unsafe {
            let source = kernel_pointer(self.0).add(offset);
            ptr::copy_nonoverlapping(source, output.as_mut_ptr(), output.len());
        }
    }

    pub fn write(&self, offset: usize, input: &[u8]) {
        assert!(offset + input.len() <= FRAME_SIZE);
        // SAFETY: as in `read`.
        unsafe {
            let target = kernel_pointer(self.0).add(offset);
            ptr::copy_nonoverlapping(input.as_ptr(), target, input.len());
        }
    }

    /// Fills a part of the page with zeros.
    pub fn clear(&self, offset: usize, len: usize) {
        assert!(offset + len <= FRAME_SIZE);
        // SAFETY: as in `read`.
        unsafe { kernel_pointer(self.0).add(offset).write_bytes(0, len) };
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        if refcount::decrement(self.0.start) == 0 {
            frame_allocator::free_frame(self.0);
        }
    }
}

pub fn kernel_pointer(frame: Frame) -> *mut u8 {
    paging::phys_to_virt(frame.start) as *mut u8
}
