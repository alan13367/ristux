//! Read cache for the system disk. A miss reads a whole line, so sequential reads
//! need few disk requests. Writes go straight to the disk as well.

use alloc::{vec, vec::Vec};

use crate::drivers::virtio_blk::BlockError;

const SECTOR: usize = 512;
const LINE_SECTORS: u64 = 128;
const LINE_BYTES: usize = LINE_SECTORS as usize * SECTOR;
const SETS: usize = 128;
const WAYS: usize = 4;
const EMPTY: u64 = u64::MAX;

#[derive(Clone, Copy)]
struct Line {
    /// Disk address divided by the line size, or `EMPTY`.
    number: u64,
    last_used: u64,
}

pub struct Cache {
    lines: Vec<Line>,
    data: Vec<u8>,
    clock: u64,
}

impl Cache {
    pub fn new() -> Self {
        let empty = Line {
            number: EMPTY,
            last_used: 0,
        };
        Self {
            lines: vec![empty; SETS * WAYS],
            data: vec![0; SETS * WAYS * LINE_BYTES],
            clock: 0,
        }
    }

    /// Copies sectors into `output`, calling `fill(sector, count, buffer)` for
    /// what is not cached.
    pub fn read(
        &mut self,
        sector: u64,
        output: &mut [u8],
        disk_sectors: u64,
        mut fill: impl FnMut(u64, u32, &mut [u8]) -> Result<(), BlockError>,
    ) -> Result<(), BlockError> {
        let end = sector + (output.len() / SECTOR) as u64;
        if end > disk_sectors {
            return Err(BlockError::IoError);
        }
        let mut next = sector;
        while next < end {
            let number = next / LINE_SECTORS;
            let first = number * LINE_SECTORS;
            let slot = match self.find(number) {
                Some(slot) => slot,
                None => {
                    let slot = self.oldest(number);
                    let count = LINE_SECTORS.min(disk_sectors - first) as u32;
                    // The slot stays empty if the disk fails.
                    self.lines[slot].number = EMPTY;
                    fill(
                        first,
                        count,
                        &mut self.data[slot * LINE_BYTES..][..LINE_BYTES],
                    )?;
                    self.lines[slot].number = number;
                    slot
                }
            };
            self.clock += 1;
            self.lines[slot].last_used = self.clock;

            let count = (first + LINE_SECTORS).min(end) - next;
            let bytes = count as usize * SECTOR;
            let from = slot * LINE_BYTES + (next - first) as usize * SECTOR;
            let to = (next - sector) as usize * SECTOR;
            output[to..to + bytes].copy_from_slice(&self.data[from..from + bytes]);
            next += count;
        }
        Ok(())
    }

    /// Updates cached copies of sectors that were written to the disk.
    pub fn wrote(&mut self, sector: u64, input: &[u8]) {
        for (index, bytes) in input.chunks_exact(SECTOR).enumerate() {
            let sector = sector + index as u64;
            if let Some(slot) = self.find(sector / LINE_SECTORS) {
                let at = slot * LINE_BYTES + (sector % LINE_SECTORS) as usize * SECTOR;
                self.data[at..at + SECTOR].copy_from_slice(bytes);
            }
        }
    }

    /// Forgets sectors whose content on the disk is unknown.
    pub fn discard(&mut self, sector: u64, count: u32) {
        for sector in sector..sector + u64::from(count) {
            if let Some(slot) = self.find(sector / LINE_SECTORS) {
                self.lines[slot].number = EMPTY;
            }
        }
    }

    fn ways(number: u64) -> core::ops::Range<usize> {
        let set = (number % SETS as u64) as usize;
        set * WAYS..(set + 1) * WAYS
    }

    fn find(&self, number: u64) -> Option<usize> {
        Self::ways(number).find(|slot| self.lines[*slot].number == number)
    }

    fn oldest(&self, number: u64) -> usize {
        Self::ways(number)
            .min_by_key(|slot| match self.lines[*slot] {
                line if line.number == EMPTY => 0,
                line => line.last_used,
            })
            .unwrap_or(0)
    }
}
