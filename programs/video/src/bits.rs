//! Reads numbers of any length from the parts of a stream.

use crate::{Problem, Result};

/// One part of a stream, without the bytes that only keep it from looking like the start of another.
pub struct Bits {
    data: Vec<u8>,
    /// In bits
    at: usize,
}

impl Bits {
    /// Everything after the first byte, which says what kind of part it is
    pub fn new(part: &[u8]) -> Self {
        let mut data = Vec::with_capacity(part.len());
        let mut zeros = 0;
        for &byte in part.get(1..).unwrap_or_default() {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            data.push(byte);
        }
        Self { data, at: 0 }
    }

    /// How many bits were read
    pub fn position(&self) -> usize {
        self.at
    }

    pub fn flag(&mut self) -> Result<bool> {
        let byte = self.data.get(self.at / 8).ok_or(Problem::Damaged)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Ok(bit != 0)
    }

    /// A number with so many bits, 32 at most
    pub fn number(&mut self, bits: u32) -> Result<u32> {
        let mut value = 0;
        for _ in 0..bits {
            value = value << 1 | u32::from(self.flag()?);
        }
        Ok(value)
    }

    /// A number that is shorter the smaller it is
    pub fn short(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err(Problem::Damaged);
            }
        }
        Ok((1 << zeros) - 1 + self.number(zeros)?)
    }

    /// The same up to a limit
    pub fn short_up_to(&mut self, most: u32) -> Result<u32> {
        let value = self.short()?;
        (value <= most).then_some(value).ok_or(Problem::Damaged)
    }

    /// The same with a sign: 0, 1, -1, 2, -2, and so on
    pub fn signed(&mut self) -> Result<i32> {
        let value = self.short()?;
        let half = (value / 2 + value % 2) as i32;
        Ok(if value % 2 == 0 { -half } else { half })
    }

    pub fn signed_in(&mut self, limit: i32) -> Result<i32> {
        let value = self.signed()?;
        let is_right = (-limit..=limit).contains(&value);
        is_right.then_some(value).ok_or(Problem::Damaged)
    }

    /// Whether something comes before the bit that ends each part
    pub fn has_more(&self) -> bool {
        let last = self.data.iter().rposition(|byte| *byte != 0);
        last.is_some_and(|last| {
            let end = last * 8 + 7 - self.data[last].trailing_zeros() as usize;
            self.at < end
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_read() {
        // 1 010 011 00100 00101 1(end)
        let mut bits = Bits::new(&[0x67, 0b1010_0110, 0b0100_0010, 0b1100_0000]);
        assert_eq!(bits.short(), Ok(0));
        assert_eq!(bits.short(), Ok(1));
        assert_eq!(bits.signed(), Ok(-1));
        assert_eq!(bits.short(), Ok(3));
        assert!(bits.has_more());
        assert_eq!(bits.signed(), Ok(-2));
        assert!(!bits.has_more());
        assert_eq!(bits.position(), 17);
    }

    #[test]
    fn bytes_against_false_starts_are_left_out() {
        let mut bits = Bits::new(&[0x67, 0, 0, 3, 1, 0, 0, 3, 0, 0, 3]);
        assert_eq!(bits.number(24), Ok(1));
        assert_eq!(bits.number(32), Ok(0));
        assert_eq!(bits.flag(), Err(Problem::Damaged));
    }

    #[test]
    fn nonsense_is_an_error() {
        assert_eq!(Bits::new(&[0x67]).short(), Err(Problem::Damaged));
        assert_eq!(Bits::new(&[]).flag(), Err(Problem::Damaged));
        let mut bits = Bits::new(&[0x67, 0, 0, 0, 0, 0xff, 0xff]);
        assert_eq!(bits.short(), Err(Problem::Damaged));
        let mut bits = Bits::new(&[0x67, 0b0010_0000]);
        assert_eq!(bits.short_up_to(2), Err(Problem::Damaged));
    }
}
