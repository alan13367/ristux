//! The compression of files in NTFS.

use alloc::vec::Vec;

use crate::{Error, Result, buffer, number, part};

/// So much is compressed at once.
const CHUNK: usize = 4096;

/// Decompresses some clusters. What is missing at the end is zeros.
pub fn decompress(input: &[u8], len: usize) -> Result<Vec<u8>> {
    const IS_COMPRESSED: u64 = 0x8000;
    let mut output = buffer(len)?;
    let mut at = 0;
    for chunk in output.chunks_mut(CHUNK) {
        if at + 2 > input.len() {
            break;
        }
        let header = number(input, at, 2)?;
        if header == 0 {
            break;
        }
        let size = (header & 0xfff) as usize + 1;
        let data = part(input, at + 2, size)?;
        at += 2 + size;
        match header & IS_COMPRESSED {
            0 => {
                let len = size.min(chunk.len());
                chunk[..len].copy_from_slice(&data[..len]);
            }
            _ => decompress_chunk(data, chunk)?,
        }
    }
    Ok(output)
}

fn decompress_chunk(data: &[u8], output: &mut [u8]) -> Result<()> {
    let (mut at, mut done) = (0, 0);
    while at < data.len() {
        let flags = data[at];
        at += 1;
        for bit in 0..8 {
            if at >= data.len() || done >= output.len() {
                break;
            }
            if flags >> bit & 1 == 0 {
                output[done] = data[at];
                (at, done) = (at + 1, done + 1);
                continue;
            }
            let pair = number(data, at, 2)? as usize;
            at += 2;
            // The further it is, the more bits the distance needs, and the length has the rest.
            let last = done.checked_sub(1).ok_or(Error::Damaged)?;
            let bits = (usize::BITS - last.leading_zeros()).max(4);
            let distance = (pair >> (16 - bits)) + 1;
            let len = (pair & (0xffff >> bits)) + 3;
            let from = done.checked_sub(distance).ok_or(Error::Damaged)?;
            for index in 0..len.min(output.len() - done) {
                output[done + index] = output[from + index];
            }
            done = (done + len).min(output.len());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text() {
        // From the description of the format by Microsoft
        let input = [
            0x38, 0xb0, 0x88, 0x46, 0x23, 0x20, 0x00, 0x20, 0x47, 0x20, 0x41, 0x00, 0x10, 0xa2,
            0x47, 0x01, 0xa0, 0x45, 0x20, 0x44, 0x00, 0x08, 0x45, 0x01, 0x50, 0x79, 0x00, 0xc0,
            0x45, 0x20, 0x05, 0x24, 0x13, 0x88, 0x05, 0xb4, 0x02, 0x4a, 0x44, 0xef, 0x03, 0x58,
            0x02, 0x8c, 0x09, 0x16, 0x01, 0x48, 0x45, 0x00, 0xbe, 0x00, 0x9e, 0x00, 0x04, 0x01,
            0x18, 0x90, 0x00,
        ];
        let wanted = b"F# F# G A A G F# E D D E F# F# E E F# F# G A A G F# E D D E F# E D D E E \
            F# D E F# G F# D E F# G F# E D E A F# F# G A A G F# E D D E F# E D D\0";
        assert_eq!(decompress(&input, wanted.len()).unwrap(), wanted);
    }

    #[test]
    fn mistakes() {
        assert!(decompress(&[0x05, 0xb0, 0x01, 0, 0, 0, 0, 0], 100).is_err());
        assert!(decompress(&[0xff, 0xbf, 1, 2], 100).is_err());
        assert_eq!(decompress(&[], 3).unwrap(), [0; 3]);
    }
}
