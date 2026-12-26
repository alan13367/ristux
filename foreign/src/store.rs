//! The disk, and what was read from it last.

use alloc::{boxed::Box, collections::BTreeMap};
use core::cell::RefCell;

use crate::{Disk, Error, Result, buffer};

const BLOCK: usize = 4096;
/// 4 MiB
const MOST_BLOCKS: usize = 1024;

pub struct Store {
    disk: Box<dyn Disk + Send>,
    blocks: RefCell<BTreeMap<u64, Box<[u8]>>>,
}

impl Store {
    pub fn new(disk: impl Disk + Send + 'static) -> Self {
        Self {
            disk: Box::new(disk),
            blocks: RefCell::default(),
        }
    }

    pub fn len(&self) -> u64 {
        self.disk.len()
    }

    fn check(&self, place: u64, len: usize) -> Result<()> {
        match place.checked_add(len as u64) {
            Some(end) if end <= self.len() => Ok(()),
            _ => Err(Error::Damaged),
        }
    }

    /// The contents of files, which others keep.
    pub fn read(&self, place: u64, output: &mut [u8]) -> Result<()> {
        self.check(place, output.len())?;
        self.disk.read(place, output)
    }

    /// What describes files. It is often needed again.
    pub fn read_kept(&self, place: u64, output: &mut [u8]) -> Result<()> {
        self.check(place, output.len())?;
        let mut done = 0;
        while done < output.len() {
            let at = place + done as u64;
            let (block, start) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
            let count = (BLOCK - start).min(output.len() - done);
            self.with_block(block, |bytes| {
                output[done..done + count].copy_from_slice(&bytes[start..start + count]);
            })?;
            done += count;
        }
        Ok(())
    }

    fn with_block(&self, block: u64, run: impl FnOnce(&[u8])) -> Result<()> {
        if let Some(bytes) = self.blocks.borrow().get(&block) {
            run(bytes);
            return Ok(());
        }
        let place = block * BLOCK as u64;
        // The last one can be shorter.
        let mut bytes = buffer(BLOCK)?;
        let len = (self.len() - place).min(BLOCK as u64) as usize;
        self.disk.read(place, &mut bytes[..len])?;
        run(&bytes);
        let mut blocks = self.blocks.borrow_mut();
        if blocks.len() >= MOST_BLOCKS {
            // What is needed again comes back soon.
            blocks.clear();
        }
        blocks.insert(block, bytes.into_boxed_slice());
        Ok(())
    }
}
