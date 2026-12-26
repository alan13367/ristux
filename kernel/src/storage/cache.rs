//! Read cache for a disk. A miss reads a whole line, so sequential reads
//! need few disk requests. Larger reads go past it: whoever wants so much at once rarely
//! wants it again. Writes go straight to the disk as well.

use alloc::{boxed::Box, vec, vec::Vec};

use super::block::{BlockError, SECTOR};

const LINE_SECTORS: u64 = 128;
const LINE_BYTES: usize = LINE_SECTORS as usize * SECTOR;
const SETS: usize = 128;
const WAYS: usize = 4;
const EMPTY: u64 = u64::MAX;

#[derive(Clone)]
struct Line {
    /// Disk address divided by the line size, or `EMPTY`.
    number: u64,
    last_used: u64,
    /// Empty until the line is used for the first time.
    data: Box<[u8]>,
}

pub struct Cache {
    lines: Vec<Line>,
    clock: u64,
}

impl Cache {
    pub fn new() -> Self {
        let empty = Line {
            number: EMPTY,
            last_used: 0,
            data: Box::default(),
        };
        Self {
            lines: vec![empty; SETS * WAYS],
            clock: 0,
        }
    }

    /// Copies sectors into `output`, calling `fill(sector, buffer)` for
    /// what is not cached.
    pub fn read(
        &mut self,
        sector: u64,
        output: &mut [u8],
        disk_sectors: u64,
        mut fill: impl FnMut(u64, &mut [u8]) -> Result<(), BlockError>,
    ) -> Result<(), BlockError> {
        let end = sector + (output.len() / SECTOR) as u64;
        if end > disk_sectors {
            return Err(BlockError::IoError);
        }
        let mut next = sector;
        while next < end {
            let number = next / LINE_SECTORS;
            let first = number * LINE_SECTORS;
            let missing = match next == first {
                true => (number..end / LINE_SECTORS)
                    .take_while(|number| self.find(*number).is_none())
                    .count(),
                false => 0,
            };
            if missing > 1 {
                let to = (next - sector) as usize * SECTOR;
                fill(next, &mut output[to..to + missing * LINE_BYTES])?;
                next += missing as u64 * LINE_SECTORS;
                continue;
            }
            let slot = match self.find(number) {
                Some(slot) => slot,
                None => {
                    let slot = self.oldest(number);
                    let count = LINE_SECTORS.min(disk_sectors - first) as usize;
                    let line = &mut self.lines[slot];
                    if line.data.is_empty() {
                        line.data = vec![0; LINE_BYTES].into();
                    }
                    // The slot stays empty if the disk fails.
                    line.number = EMPTY;
                    fill(first, &mut line.data[..count * SECTOR])?;
                    line.number = number;
                    slot
                }
            };
            self.clock += 1;
            self.lines[slot].last_used = self.clock;

            let count = (first + LINE_SECTORS).min(end) - next;
            let bytes = count as usize * SECTOR;
            let from = (next - first) as usize * SECTOR;
            let to = (next - sector) as usize * SECTOR;
            output[to..to + bytes].copy_from_slice(&self.lines[slot].data[from..from + bytes]);
            next += count;
        }
        Ok(())
    }

    /// Updates cached copies of sectors that were written to the disk.
    pub fn wrote(&mut self, sector: u64, input: &[u8]) {
        for (index, bytes) in input.chunks_exact(SECTOR).enumerate() {
            let sector = sector + index as u64;
            if let Some(slot) = self.find(sector / LINE_SECTORS) {
                let at = (sector % LINE_SECTORS) as usize * SECTOR;
                self.lines[slot].data[at..at + SECTOR].copy_from_slice(bytes);
            }
        }
    }

    /// Forgets sectors whose content on the disk is unknown.
    pub fn discard(&mut self, sector: u64, count: usize) {
        for sector in sector..sector + count as u64 {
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
            .min_by_key(|slot| match &self.lines[*slot] {
                line if line.number == EMPTY => 0,
                line => line.last_used,
            })
            .unwrap_or(0)
    }
}
