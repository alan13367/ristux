//! Bitmaps, in which a bit is set for each block or file that is in use.

use core::ops::Range;

const WORD: usize = 64;

/// Finds up to `wanted` bits that follow each other in a range and are clear in all of the bitmaps.
/// Those after the first may be shorter. Returns the first one, and how many there are.
pub(crate) fn clear_run(
    bitmaps: [&[u8]; 3],
    range: Range<usize>,
    wanted: usize,
) -> Option<(usize, usize)> {
    let word = |index: usize| {
        let place = index * 8..index * 8 + 8;
        let words = bitmaps
            .iter()
            .filter_map(|bitmap| bitmap.get(place.clone()));
        words.fold(0, |all, bytes| {
            all | u64::from_le_bytes(bytes.try_into().unwrap_or_default())
        })
    };
    let next = |from: usize, is_set: bool| {
        let mut bit = from;
        while bit < range.end {
            let word = word(bit / WORD);
            let wanted = if is_set { word } else { !word } >> (bit % WORD);
            if wanted != 0 {
                return (bit + wanted.trailing_zeros() as usize).min(range.end);
            }
            bit = (bit / WORD + 1) * WORD;
        }
        range.end
    };
    let first = next(range.start, false);
    if first >= range.end {
        return None;
    }
    Some((first, (next(first, true) - first).min(wanted.max(1))))
}

pub(crate) fn clear_bits(bitmap: &[u8], count: usize) -> usize {
    (0..count).filter(|bit| !is_set(bitmap, *bit)).count()
}

pub(crate) fn is_set(bitmap: &[u8], bit: usize) -> bool {
    bitmap[bit / 8] & (1 << (bit % 8)) != 0
}

pub(crate) fn set(bitmap: &mut [u8], first: usize, count: usize, used: bool) {
    let mut bit = first;
    while bit < first + count {
        let is_whole = bit.is_multiple_of(8) && first + count - bit >= 8;
        let mask = if is_whole { 0xff } else { 1 << (bit % 8) };
        match used {
            true => bitmap[bit / 8] |= mask,
            false => bitmap[bit / 8] &= !mask,
        }
        bit += if is_whole { 8 } else { 1 };
    }
}
