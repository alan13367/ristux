//! The format of the image on installation media, which `tools/pack_image.rs` makes: blocks that
//! can be unpacked one by one, each as a block of LZ4. The tool and the kernel share this file, so
//! it uses nothing but `core`.
//!
//! All numbers are little-endian. After the header comes an entry for each block, with its place,
//! its length, and a checksum, so that a stick with errors does not go unnoticed. A block without
//! any bytes is empty, and one that has its full length is not packed.

const MAGIC: [u8; 8] = *b"RISTUXLZ";
/// How many bytes of the image are in one block. Larger ones are smaller together, but take
/// longer when only a few bytes are needed.
pub const BLOCK: usize = 128 * 1024;
/// The magic number, the size of the image, that of a block, the count, and a checksum of the
/// entries.
pub const HEADER: usize = 32;
pub const ENTRY: usize = 16;

/// Part of the format of LZ4: shorter matches are not worth it.
pub const LEAST_MATCH: usize = 4;

#[derive(Clone, Copy)]
pub struct Packed<'a> {
    data: &'a [u8],
    pub size: u64,
    pub count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Broken;

fn number<const LEN: usize>(data: &[u8], at: usize) -> Option<[u8; LEN]> {
    data.get(at..)?.first_chunk().copied()
}

/// What is before the blocks.
#[allow(dead_code, reason = "only the tool writes it")]
pub fn header(size: u64, count: usize, entries: &[u8]) -> [u8; HEADER] {
    let mut header = [0; HEADER];
    header[..8].copy_from_slice(&MAGIC);
    header[8..16].copy_from_slice(&size.to_le_bytes());
    header[16..20].copy_from_slice(&(BLOCK as u32).to_le_bytes());
    header[20..24].copy_from_slice(&(count as u32).to_le_bytes());
    header[24..28].copy_from_slice(&crc32(entries).to_le_bytes());
    header
}

#[allow(dead_code, reason = "only the tool writes it")]
pub fn entry(place: u64, block: &[u8]) -> [u8; ENTRY] {
    let mut entry = [0; ENTRY];
    entry[..8].copy_from_slice(&place.to_le_bytes());
    entry[8..12].copy_from_slice(&(block.len() as u32).to_le_bytes());
    entry[12..].copy_from_slice(&crc32(block).to_le_bytes());
    entry
}

pub fn is_packed(data: &[u8]) -> bool {
    data.starts_with(&MAGIC)
}

impl<'a> Packed<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self, Broken> {
        Self::parse(data).ok_or(Broken)
    }

    fn parse(data: &'a [u8]) -> Option<Self> {
        let size = u64::from_le_bytes(number(data, 8)?);
        let count = u32::from_le_bytes(number(data, 20)?) as usize;
        let entries = data.get(HEADER..HEADER.checked_add(count.checked_mul(ENTRY)?)?)?;
        let is_right = is_packed(data)
            && u32::from_le_bytes(number(data, 16)?) as usize == BLOCK
            && size.div_ceil(BLOCK as u64) == count as u64
            && u32::from_le_bytes(number(data, 24)?) == crc32(entries);
        is_right.then_some(Self { data, size, count })
    }

    /// Unpacks a block. What the last one has after the end of the image is empty.
    pub fn read(&self, block: usize, output: &mut [u8; BLOCK]) -> Result<(), Broken> {
        self.try_read(block, output).ok_or(Broken)
    }

    fn try_read(&self, block: usize, output: &mut [u8; BLOCK]) -> Option<()> {
        if block >= self.count {
            return None;
        }
        let at = HEADER + block * ENTRY;
        let place = usize::try_from(u64::from_le_bytes(number(self.data, at)?)).ok()?;
        let len = u32::from_le_bytes(number(self.data, at + 8)?) as usize;
        let input = self.data.get(place..place.checked_add(len)?)?;
        if crc32(input) != u32::from_le_bytes(number(self.data, at + 12)?) {
            return None;
        }
        match len {
            0 => output.fill(0),
            BLOCK => output.copy_from_slice(input),
            _ => unpack(input, output)?,
        }
        Some(())
    }
}

/// Lengths of 15 and more go on in the next bytes, up to one that is not 255.
fn length(input: &[u8], at: &mut usize, start: u8) -> Option<usize> {
    let mut length = usize::from(start);
    if start == 15 {
        loop {
            let more = *input.get(*at)?;
            *at += 1;
            length = length.checked_add(usize::from(more))?;
            if more != 255 {
                break;
            }
        }
    }
    Some(length)
}

/// Unpacks a block of LZ4, which has to fill the output. Wrong input gives nothing, or wrong bytes,
/// but never reaches anything else.
fn unpack(input: &[u8], output: &mut [u8]) -> Option<()> {
    let (mut at, mut done) = (0usize, 0usize);
    loop {
        let token = *input.get(at)?;
        at += 1;
        let count = length(input, &mut at, token >> 4)?;
        let literals = input.get(at..at.checked_add(count)?)?;
        output
            .get_mut(done..done.checked_add(count)?)?
            .copy_from_slice(literals);
        at += count;
        done += count;
        if at == input.len() {
            return (done == output.len()).then_some(());
        }
        let distance = usize::from(u16::from_le_bytes(number(input, at)?));
        at += 2;
        let mut left = length(input, &mut at, token & 15)?.checked_add(LEAST_MATCH)?;
        let start = done.checked_sub(distance).filter(|_| distance > 0)?;
        if left > output.len() - done {
            return None;
        }
        // It may reach into what it writes itself, which repeats it.
        while left > 0 {
            let count = left.min(done - start);
            output.copy_within(start..start + count, done);
            done += count;
            left -= count;
        }
    }
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = crc >> 1 ^ 0xedb8_8320 * (crc & 1);
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
};

pub fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        crc >> 8 ^ CRC_TABLE[usize::from(crc as u8 ^ byte)]
    })
}
