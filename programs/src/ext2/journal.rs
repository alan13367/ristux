//! Brings what is in a journal to its place, after the volume was not unmounted.

use std::{
    collections::{BTreeMap, HashMap},
    io,
};

use super::Disk;

const MAGIC: u32 = 0xc03b_3998;
const DESCRIPTOR: u32 = 1;
const COMMIT: u32 = 2;
const SUPERBLOCK_2: u32 = 4;
const REVOKE: u32 = 5;
const INCOMPAT_REVOKE: u32 = 1;
const TAG_ESCAPED: u32 = 1;
const TAG_SAME_UUID: u32 = 2;
const TAG_LAST: u32 = 8;

fn big(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Whether a journal could be read, and how many blocks went to their places.
pub enum Replay {
    Done(usize),
    /// Nothing can be taken from it.
    Damaged,
}

/// `blocks` are those of the journal, and `size` is that of a block. Blocks of the volume from
/// `end` on do not exist. Without `writes`, this only looks whether the journal is right.
pub fn replay(
    disk: &Disk,
    blocks: &[u32],
    size: usize,
    end: u32,
    writes: bool,
) -> io::Result<Replay> {
    let read = |index: u32| disk.read(u64::from(blocks[index as usize]) * size as u64, size);
    if blocks.is_empty() {
        return Ok(Replay::Damaged);
    }
    let mut superblock = read(0)?;
    let (count, first) = (big(&superblock, 16), big(&superblock, 20));
    let is_known = big(&superblock, 0) == MAGIC
        && big(&superblock, 4) == SUPERBLOCK_2
        && big(&superblock, 12) as usize == size
        && big(&superblock, 40) & !INCOMPAT_REVOKE == 0
        && count as usize <= blocks.len()
        && (1..count).contains(&first);
    if !is_known {
        return Ok(Replay::Damaged);
    }
    let (mut sequence, start) = (big(&superblock, 24), big(&superblock, 28));
    if start == 0 {
        return Ok(Replay::Done(0));
    }
    if !(first..count).contains(&start) {
        return Ok(Replay::Damaged);
    }
    let after = |index: u32| if index + 1 == count { first } else { index + 1 };
    // Where the last contents of each block are, and with which transaction they came.
    let mut wanted: BTreeMap<u32, (u32, bool, u32)> = BTreeMap::new();
    let mut revoked: HashMap<u32, u32> = HashMap::new();
    let mut found: Vec<(u32, u32, bool)> = Vec::new();
    let mut taken_back: Vec<u32> = Vec::new();
    let mut at = start;
    for _ in 0..count {
        let data = read(at)?;
        if big(&data, 0) != MAGIC || big(&data, 8) != sequence {
            break;
        }
        at = after(at);
        match big(&data, 4) {
            DESCRIPTOR => {
                let mut tag = 12;
                while tag + 8 <= size {
                    let (block, flags) = (big(&data, tag), big(&data, tag + 4));
                    found.push((block, at, flags & TAG_ESCAPED != 0));
                    at = after(at);
                    tag += if flags & TAG_SAME_UUID != 0 { 8 } else { 24 };
                    if flags & TAG_LAST != 0 {
                        break;
                    }
                }
            }
            REVOKE => {
                let len = (big(&data, 12) as usize).min(size);
                taken_back.extend((16..len).step_by(4).map(|at| big(&data, at)));
            }
            COMMIT => {
                for (block, place, is_escaped) in found.drain(..) {
                    wanted.insert(block, (place, is_escaped, sequence));
                }
                for block in taken_back.drain(..) {
                    revoked.insert(block, sequence);
                }
                sequence = sequence.wrapping_add(1);
            }
            _ => break,
        }
    }
    let mut done = 0;
    for (block, (place, is_escaped, sequence)) in wanted {
        let is_revoked = revoked
            .get(&block)
            .is_some_and(|last| last.wrapping_sub(sequence) as i32 >= 0);
        if is_revoked || block >= end {
            continue;
        }
        done += 1;
        if writes {
            let mut data = read(place)?;
            if is_escaped {
                data[..4].copy_from_slice(&MAGIC.to_be_bytes());
            }
            disk.write(u64::from(block) * size as u64, &data)?;
        }
    }
    if writes {
        disk.file.sync_all()?;
        superblock[24..28].copy_from_slice(&sequence.wrapping_add(1).to_be_bytes());
        superblock[28..32].fill(0);
        disk.write(u64::from(blocks[0]) * size as u64, &superblock)?;
        disk.file.sync_all()?;
    }
    Ok(Replay::Done(done))
}
