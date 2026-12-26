//! Sums of blocks, and how the sender finds blocks that the other side has already.

use std::collections::HashMap;

/// MD5, which both sides of the protocol compare. It protects against mistakes, not against
/// people, which is the business of SSH.
#[derive(Clone)]
pub struct Md5 {
    state: [u32; 4],
    rest: Vec<u8>,
    len: u64,
}

const SHIFTS: [[u32; 4]; 4] = [
    [7, 12, 17, 22],
    [5, 9, 14, 20],
    [4, 11, 16, 23],
    [6, 10, 15, 21],
];

const TABLE: [u32; 64] = {
    [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ]
};

impl Md5 {
    pub fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            rest: Vec::new(),
            len: 0,
        }
    }

    pub fn of(data: &[u8]) -> [u8; 16] {
        let mut sum = Self::new();
        sum.add(data);
        sum.end()
    }

    fn block(&mut self, block: &[u8]) {
        let mut words = [0u32; 16];
        for (word, bytes) in words.iter_mut().zip(block.chunks_exact(4)) {
            *word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        let [mut a, mut b, mut c, mut d] = self.state;
        for step in 0..64 {
            let (mixed, word) = match step / 16 {
                0 => (d ^ b & (c ^ d), step),
                1 => (c ^ d & (b ^ c), (5 * step + 1) % 16),
                2 => (b ^ c ^ d, (3 * step + 5) % 16),
                _ => (c ^ (b | !d), 7 * step % 16),
            };
            let sum = a.wrapping_add(mixed).wrapping_add(TABLE[step]);
            let sum = sum.wrapping_add(words[word]);
            let turned = sum.rotate_left(SHIFTS[step / 16][step % 4]);
            (a, d, c, b) = (d, c, b, b.wrapping_add(turned));
        }
        for (own, new) in self.state.iter_mut().zip([a, b, c, d]) {
            *own = own.wrapping_add(new);
        }
    }

    pub fn add(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        if !self.rest.is_empty() {
            let (first, others) = data.split_at(data.len().min(64 - self.rest.len()));
            self.rest.extend(first);
            data = others;
            if self.rest.len() < 64 {
                return;
            }
            let block = std::mem::take(&mut self.rest);
            self.block(&block);
        }
        let blocks = data.chunks_exact(64);
        self.rest.extend(blocks.remainder());
        blocks.for_each(|block| self.block(block));
    }

    pub fn end(mut self) -> [u8; 16] {
        let bits = self.len.wrapping_mul(8);
        let used = self.rest.len();
        let zeros = if used < 56 { 55 - used } else { 119 - used };
        self.add(&[0x80]);
        self.add(&vec![0; zeros]);
        self.add(&bits.to_le_bytes());
        let mut sum = [0; 16];
        for (bytes, word) in sum.chunks_exact_mut(4).zip(self.state) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        sum
    }
}

/// A sum that can move along the data without reading a block again.
#[derive(Clone, Copy, Default)]
pub struct Rolling {
    one: u32,
    two: u32,
    len: u32,
}

impl Rolling {
    pub fn of(data: &[u8]) -> Self {
        let mut sum = Self::default();
        for byte in data {
            sum.one = sum.one.wrapping_add(*byte as i8 as u32);
            sum.two = sum.two.wrapping_add(sum.one);
        }
        sum.len = data.len() as u32;
        sum
    }

    pub fn value(self) -> u32 {
        self.one & 0xffff | self.two << 16
    }

    /// Leaves out the first byte, and takes the next one.
    fn step(&mut self, first: u8, next: Option<u8>) {
        let first = first as i8 as u32;
        self.one = self.one.wrapping_sub(first);
        self.two = self.two.wrapping_sub(self.len.wrapping_mul(first));
        if let Some(next) = next {
            self.one = self.one.wrapping_add(next as i8 as u32);
            self.two = self.two.wrapping_add(self.one);
        } else {
            self.len -= 1;
        }
    }
}

/// How a file is cut into blocks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Shape {
    pub count: i32,
    pub block: i32,
    /// How many bytes of MD5 each block has.
    pub strong: i32,
    /// How long the last block is, if it is shorter.
    pub last: i32,
}

pub const LARGEST_BLOCK: i64 = 1 << 17;

impl Shape {
    /// The shape for a file of this size. Large files have large blocks, and longer sums, because
    /// there are more blocks that could be the same by chance.
    pub fn of(len: u64, block: Option<u32>, is_careful: bool) -> Self {
        const LEAST: i64 = 700;
        let len = len as i64;
        let block = match block {
            Some(block) => i64::from(block),
            None if len <= LEAST * LEAST => LEAST,
            None => ((len as f64).sqrt() as i64 / 8 * 8).clamp(LEAST, LARGEST_BLOCK),
        };
        let log = |value: i64| 63 - i64::from(value.max(1).leading_zeros());
        // Text often has blocks whose short sums are the same, so there are at least four bytes.
        let bits = 10 + 2 * log(len) - log(block);
        let strong = if is_careful {
            16
        } else {
            ((bits + 1 - 32 + 7) / 8).clamp(4, 16)
        };
        Self {
            count: ((len + block - 1) / block) as i32,
            block: block as i32,
            strong: strong as i32,
            last: (len % block) as i32,
        }
    }

    pub fn len_of(&self, index: usize) -> usize {
        let is_last = index + 1 == self.count as usize && self.last != 0;
        (if is_last { self.last } else { self.block }) as usize
    }

    pub fn total(&self) -> u64 {
        let all = self.count as u64 * self.block as u64;
        if self.last == 0 {
            all
        } else {
            all - self.block as u64 + self.last as u64
        }
    }
}

/// How the blocks get their strong sums. The number is different each time.
#[derive(Clone, Copy)]
pub struct Seed {
    pub number: i32,
    /// Whether it comes before the data, as it should.
    pub is_first: bool,
}

impl Seed {
    pub fn sum(self, data: &[u8]) -> [u8; 16] {
        let mut sum = Md5::new();
        let number = self.number.to_le_bytes();
        if self.number != 0 && self.is_first {
            sum.add(&number);
        }
        sum.add(data);
        if self.number != 0 && !self.is_first {
            sum.add(&number);
        }
        sum.end()
    }
}

/// The blocks that the other side has.
#[derive(Default)]
pub struct Blocks {
    pub shape: Shape,
    pub sums: Vec<(u32, [u8; 16])>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Piece {
    /// From here to there of the new file, which the other side does not have.
    Data(usize, usize),
    Block(usize),
}

/// Finds what the other side has, in a file that comes in portions.
pub struct Search<'a> {
    blocks: &'a Blocks,
    seed: Seed,
    /// Only blocks that the other side has not overwritten yet count.
    is_in_place: bool,
    places: HashMap<u32, Vec<u32>>,
    /// The block after the last one that fitted, which is the most likely one.
    next: usize,
}

impl<'a> Search<'a> {
    pub fn new(blocks: &'a Blocks, seed: Seed, is_in_place: bool) -> Self {
        let mut places: HashMap<u32, Vec<u32>> = HashMap::with_capacity(blocks.sums.len());
        for (index, (sum, _)) in blocks.sums.iter().enumerate() {
            places.entry(*sum).or_default().push(index as u32);
        }
        Self {
            blocks,
            seed,
            is_in_place,
            places,
            next: 0,
        }
    }

    /// Which block is the same as `data`, whose place in the file is `at`.
    fn find(&self, sum: u32, data: &[u8], at: u64) -> Option<usize> {
        // Files often have parts that are the same in many places. Some of them are enough.
        const MOST_TRIES: usize = 64;
        let candidates = self.places.get(&sum)?;
        let shape = &self.blocks.shape;
        let fits = |index: &usize| {
            let start = *index as u64 * shape.block as u64;
            shape.len_of(*index) == data.len() && !(self.is_in_place && start < at)
        };
        let expected = self.blocks.sums.get(self.next).filter(|own| own.0 == sum);
        let expected = expected.map(|_| self.next);
        let others = candidates.iter().map(|index| *index as usize);
        let mut fitting = expected
            .into_iter()
            .chain(others.take(MOST_TRIES))
            .filter(fits)
            .peekable();
        fitting.peek()?;
        let strong = shape.strong as usize;
        let own = self.seed.sum(data);
        fitting.find(|index| self.blocks.sums[*index].1[..strong] == own[..strong])
    }

    /// Looks through a portion that begins at `base` in the file. Gives how much of it is done: the
    /// rest has to come again with the next portion.
    pub fn look(
        &mut self,
        data: &[u8],
        base: u64,
        is_last: bool,
        mut found: impl FnMut(Piece) -> std::io::Result<()>,
    ) -> std::io::Result<usize> {
        let size = self.blocks.shape.block.max(1) as usize;
        let last = self.blocks.sums.len().checked_sub(1);
        let last = last.map_or(usize::MAX, |last| self.blocks.shape.len_of(last));
        let (mut start, mut at) = (0, 0);
        let mut sum = Rolling::of(&data[..size.min(data.len())]);
        while at < data.len() {
            let len = size.min(data.len() - at);
            // Only the last block of the other file can be shorter.
            if len < size && (!is_last || len < last) {
                break;
            }
            if let Some(index) = self.find(sum.value(), &data[at..at + len], base + at as u64) {
                if start < at {
                    found(Piece::Data(start, at))?;
                }
                found(Piece::Block(index))?;
                self.next = index + 1;
                at += len;
                start = at;
                sum = Rolling::of(&data[at..data.len().min(at + size)]);
            } else {
                sum.step(data[at], data.get(at + size).copied());
                at += 1;
            }
        }
        let end = if is_last { data.len() } else { at };
        if start < end {
            found(Piece::Data(start, end))?;
        }
        Ok(end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5() {
        let hex = |data: &[u8]| {
            Md5::of(data)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        assert_eq!(hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(&[b'a'; 1000]), "cabe45dcc9ae5b66ba86600cca6b8ba8");
        let data: Vec<u8> = (0..500u32).map(|number| number as u8).collect();
        for cut in [0, 1, 55, 56, 63, 64, 65, 200, 500] {
            let mut sum = Md5::new();
            sum.add(&data[..cut]);
            sum.add(&data[cut..]);
            assert_eq!(sum.end(), Md5::of(&data), "{cut}");
        }
    }

    #[test]
    fn rolling() {
        let data: Vec<u8> = (0..3000u32)
            .map(|number| (number * number >> 3) as u8)
            .collect();
        let mut sum = Rolling::of(&data[..700]);
        for at in 0..2300 {
            assert_eq!(sum.value(), Rolling::of(&data[at..at + 700]).value());
            sum.step(data[at], data.get(at + 700).copied());
        }
        sum.step(data[2300], None);
        assert_eq!(sum.value(), Rolling::of(&data[2301..]).value());
    }

    fn blocks(old: &[u8], seed: Seed) -> Blocks {
        let shape = Shape::of(old.len() as u64, None, false);
        let sums = old.chunks(shape.block as usize);
        let sums = sums
            .map(|part| (Rolling::of(part).value(), seed.sum(part)))
            .collect();
        Blocks { shape, sums }
    }

    #[test]
    fn moved_parts_are_found() {
        let seed = Seed {
            number: 7,
            is_first: true,
        };
        let mut state = 1u32;
        let mut random = |len: usize| -> Vec<u8> {
            let next = |_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            };
            (0..len).map(next).collect()
        };
        let old = random(10_000);
        let new = random(500);
        for (data, most) in [
            (old.clone(), 0),
            ([&new, &old[..]].concat(), 500),
            ([&old[..5000], &new, &old[5000..]].concat(), 1300),
            ([&old[7000..], &old[..7000]].concat(), 700),
            (old[..9000].to_vec(), 700),
            (Vec::new(), 0),
        ] {
            for (is_in_place, portion) in [(false, usize::MAX), (false, 4000), (true, usize::MAX)] {
                let known = blocks(&old, seed);
                let (mut built, mut literal) = (Vec::<u8>::new(), 0);
                let mut search = Search::new(&known, seed, is_in_place);
                let mut done = 0;
                // In portions of any size, it finds nearly the same.
                for end in [portion, usize::MAX] {
                    let end = end.min(data.len());
                    let part = &data[done..end.max(done)];
                    let is_last = end == data.len();
                    let base = done;
                    done += search
                        .look(part, base as u64, is_last, |piece| {
                            match piece {
                                Piece::Data(from, to) => {
                                    literal += to - from;
                                    built.extend(&part[from..to]);
                                }
                                Piece::Block(index) => {
                                    let start = index * known.shape.block as usize;
                                    assert!(!is_in_place || start >= built.len());
                                    built.extend(&old[start..start + known.shape.len_of(index)]);
                                }
                            }
                            Ok(())
                        })
                        .unwrap();
                    if is_last {
                        break;
                    }
                }
                assert_eq!(built, data);
                assert!(is_in_place || literal <= most, "{literal} of {most}");
            }
        }
    }

    #[test]
    fn shapes() {
        for (len, block, count, last) in [
            (0, 700, 0, 0),
            (1, 700, 1, 1),
            (1400, 700, 2, 0),
            (10_000_000, 3160, 3165, 1760),
        ] {
            let shape = Shape::of(len, None, false);
            assert_eq!((shape.block, shape.count, shape.last), (block, count, last));
            assert_eq!(shape.total(), len);
        }
        assert_eq!(Shape::of(5, None, true).strong, 16);
    }
}
