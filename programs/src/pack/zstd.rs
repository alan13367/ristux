//! Packs with `zstd`, whose format RFC 8878 describes.

mod entropy;
mod search;

use std::{
    hash::Hasher,
    io::{self, Read, Write},
    num::NonZero,
    thread,
};

use entropy::{Bits, Shares, Table};
use search::{Effort, Search, Sequence};

/// The most that one block can have.
const BLOCK: usize = 128 << 10;

/// The first length for each code, and how many bits tell the exact one.
const LITERAL_CODES: [(u32, u32); 20] = [
    (16, 1),
    (18, 1),
    (20, 1),
    (22, 1),
    (24, 2),
    (28, 2),
    (32, 3),
    (40, 3),
    (48, 4),
    (64, 6),
    (128, 7),
    (256, 8),
    (512, 9),
    (1 << 10, 10),
    (1 << 11, 11),
    (1 << 12, 12),
    (1 << 13, 13),
    (1 << 14, 14),
    (1 << 15, 15),
    (1 << 16, 16),
];

const LEN_CODES: [(u32, u32); 21] = [
    (35, 1),
    (37, 1),
    (39, 1),
    (41, 1),
    (43, 2),
    (47, 2),
    (51, 3),
    (59, 3),
    (67, 4),
    (83, 4),
    (99, 5),
    (131, 7),
    (259, 8),
    (515, 9),
    (1027, 10),
    (2051, 11),
    (4099, 12),
    (8195, 13),
    (16387, 14),
    (32771, 15),
    (65539, 16),
];

/// The shares that need not be written.
const USUAL_LITERALS: [i32; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1,
    -1, -1, -1, -1,
];
const USUAL_LENS: [i32; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
];
const USUAL_DISTANCES: [i32; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

/// A code, and the bits that follow it.
#[derive(Clone, Copy)]
struct Code {
    code: u8,
    value: u32,
    bits: u32,
}

/// The code for a length: `direct` is how many have one of their own, beginning with `first`.
fn code(value: u32, first: u32, direct: u32, others: &[(u32, u32)]) -> Code {
    if value < first + direct {
        return Code {
            code: (value - first) as u8,
            value: 0,
            bits: 0,
        };
    }
    let index = others.partition_point(|it| it.0 <= value) - 1;
    let (start, bits) = others[index];
    Code {
        code: (direct + index as u32) as u8,
        value: value - start,
        bits,
    }
}

/// A table for one of the three numbers of sequences, how it is chosen, and what is written.
struct Choice {
    table: Table,
    mode: u8,
    description: Vec<u8>,
}

impl Choice {
    fn new(codes: impl Iterator<Item = u8>, usual: &[i32], usual_log: u32, most: u32) -> Self {
        let mut counts = [0u32; 64];
        for code in codes {
            counts[usize::from(code)] += 1;
        }
        let usual = Shares {
            shares: usual.to_vec(),
            log: usual_log,
        };
        let total: u32 = counts.iter().sum();
        if let Some(single) = counts.iter().position(|it| *it == total) {
            let mut shares = vec![0; single + 1];
            shares[single] = 1;
            let table = Table::new(&Shares { shares, log: 0 });
            return Self {
                table,
                mode: 1,
                description: vec![single as u8],
            };
        }
        let own = Shares::new(&counts, most);
        let description = own.write();
        let cost = own.cost(&counts).unwrap_or(f64::MAX) + 8.0 * description.len() as f64;
        match usual.cost(&counts) {
            Some(other) if other <= cost => Self {
                table: Table::new(&usual),
                mode: 0,
                description: Vec::new(),
            },
            _ => Self {
                table: Table::new(&own),
                mode: 2,
                description,
            },
        }
    }
}

fn write_literals(literals: &[u8], out: &mut Vec<u8>) {
    let len = literals.len() as u32;
    let plain = |kind: u32, out: &mut Vec<u8>| match len {
        ..32 => out.push((kind | len << 3) as u8),
        ..4096 => out.extend_from_slice(&((kind | 1 << 2 | len << 4) as u16).to_le_bytes()),
        _ => out.extend_from_slice(&(kind | 3 << 2 | len << 4).to_le_bytes()[..3]),
    };
    if len > 1 && literals.iter().all(|byte| *byte == literals[0]) {
        plain(1, out);
        out.push(literals[0]);
        return;
    }
    let parts = if len < 256 { 1 } else { 4 };
    let packed = (len >= 32)
        .then(|| entropy::huffman(literals, parts))
        .flatten();
    let Some(packed) = packed.filter(|it| it.len() + 2 < literals.len()) else {
        plain(0, out);
        out.extend_from_slice(literals);
        return;
    };
    let (form, bits) = match len {
        ..256 => (0, 10),
        ..1024 => (1, 10),
        ..16384 => (2, 14),
        _ => (3, 18),
    };
    let header = 2 | form << 2 | u64::from(len) << 4 | (packed.len() as u64) << (4 + bits);
    out.extend_from_slice(&header.to_le_bytes()[..(4 + 2 * bits as usize) / 8]);
    out.extend_from_slice(&packed);
}

fn write_sequences(sequences: &[Sequence], out: &mut Vec<u8>) {
    let count = sequences.len();
    match count {
        ..128 => out.push(count as u8),
        ..0x7f00 => out.extend_from_slice(&[(count >> 8) as u8 + 128, count as u8]),
        _ => {
            out.push(255);
            out.extend_from_slice(&((count - 0x7f00) as u16).to_le_bytes());
        }
    }
    if count == 0 {
        return;
    }
    let codes: Vec<[Code; 3]> = sequences
        .iter()
        .map(|it| {
            let bits = it.distance.ilog2();
            [
                code(it.literals, 0, 16, &LITERAL_CODES),
                Code {
                    code: bits as u8,
                    value: it.distance - (1 << bits),
                    bits,
                },
                code(it.len, 3, 32, &LEN_CODES),
            ]
        })
        .collect();
    let of = |index: usize| codes.iter().map(move |it| it[index].code);
    let choices = [
        Choice::new(of(0), &USUAL_LITERALS, 6, 9),
        Choice::new(of(1), &USUAL_DISTANCES, 5, 8),
        Choice::new(of(2), &USUAL_LENS, 6, 9),
    ];
    let [literals, distances, lens] = &choices;
    out.push(literals.mode << 6 | distances.mode << 4 | lens.mode << 2);
    for choice in &choices {
        out.extend_from_slice(&choice.description);
    }
    // Backwards, so that readers get the first one first.
    let mut bits = Bits::default();
    let mut states: Option<[u32; 3]> = None;
    for now in codes.iter().rev() {
        match &mut states {
            None => states = Some([0, 1, 2].map(|it| choices[it].table.start(now[it].code))),
            Some(states) => {
                for index in [1, 2, 0] {
                    let table = &choices[index].table;
                    table.encode(&mut bits, &mut states[index], now[index].code);
                }
            }
        }
        for index in [0, 2, 1] {
            bits.add(now[index].value, now[index].bits);
        }
    }
    let states = states.unwrap_or_default();
    for index in [2, 1, 0] {
        choices[index].table.end(&mut bits, states[index]);
    }
    out.extend(bits.finish_marked());
}

/// Packs data into one frame.
fn pack(data: &[u8], effort: Effort) -> Vec<u8> {
    const MARK: u32 = 0xfd2f_b528;
    const ONE_SEGMENT: u8 = 1 << 5;
    const CHECKSUM: u8 = 1 << 2;

    let mut out = MARK.to_le_bytes().to_vec();
    let size = data.len() as u32;
    let flags = ONE_SEGMENT | CHECKSUM;
    match size {
        ..256 => out.extend_from_slice(&[flags, size as u8]),
        ..0x1_0100 => {
            out.push(flags | 1 << 6);
            out.extend_from_slice(&((size - 256) as u16).to_le_bytes());
        }
        _ => {
            out.push(flags | 2 << 6);
            out.extend_from_slice(&size.to_le_bytes());
        }
    }
    let mut search = Search::new(data, effort);
    let mut start = 0;
    loop {
        let end = data.len().min(start + BLOCK);
        let block = &data[start..end];
        let mut header = |kind: u32, len: usize| {
            let header = u32::from(end == data.len()) | kind << 1 | (len as u32) << 3;
            out.extend_from_slice(&header.to_le_bytes()[..3]);
        };
        if block.len() > 1 && block.iter().all(|byte| *byte == block[0]) {
            header(1, block.len());
            out.push(block[0]);
            search.skip(end);
        } else {
            let recent = search.recent;
            let (sequences, literals) = search.block(start, end);
            let mut packed = Vec::with_capacity(block.len());
            write_literals(&literals, &mut packed);
            write_sequences(&sequences, &mut packed);
            if packed.len() < block.len() {
                header(2, packed.len());
                out.extend_from_slice(&packed);
            } else {
                // Readers do not learn the distances of this one.
                search.recent = recent;
                header(0, block.len());
                out.extend_from_slice(block);
            }
        }
        start = end;
        if start == data.len() {
            break;
        }
    }
    let mut hasher = twox_hash::XxHash64::with_seed(0);
    hasher.write(data);
    out.extend_from_slice(&(hasher.finish() as u32).to_le_bytes());
    out
}

/// Packs what is written into it, several parts at the same time.
pub struct ZstdWriter<W: Write> {
    out: W,
    effort: Effort,
    threads: usize,
    data: Vec<u8>,
    has_written: bool,
}

impl<W: Write> ZstdWriter<W> {
    /// Without a number of threads, all processors do something.
    pub fn new(out: W, level: u32, threads: Option<usize>) -> Self {
        let all = || {
            thread::available_parallelism()
                .map_or(1, NonZero::get)
                .min(8)
        };
        let threads = threads.unwrap_or_else(all).clamp(1, 64);
        Self {
            out,
            effort: Effort::new(level),
            threads,
            data: Vec::new(),
            has_written: false,
        }
    }

    fn flush_data(&mut self) -> io::Result<()> {
        let effort = self.effort;
        let parts: Vec<Vec<u8>> = thread::scope(|scope| {
            let parts = self.data.chunks(effort.chunk);
            let work: Vec<_> = parts
                .map(|part| scope.spawn(move || pack(part, effort)))
                .collect();
            work.into_iter()
                .map(|it| it.join().unwrap_or_default())
                .collect()
        });
        for part in parts {
            self.out.write_all(&part)?;
        }
        self.data.clear();
        self.has_written = true;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        if self.data.is_empty() && !self.has_written {
            self.out.write_all(&pack(&[], self.effort))?;
        } else if !self.data.is_empty() {
            self.flush_data()?;
        }
        Ok(self.out)
    }
}

impl<W: Write> Write for ZstdWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let most = self.effort.chunk * self.threads;
        let len = data.len().min(most - self.data.len());
        self.data.extend_from_slice(&data[..len]);
        if self.data.len() == most {
            self.flush_data()?;
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Frames that end early would make the result bigger.
        Ok(())
    }
}

/// What the start of a frame says.
pub struct Frame {
    /// Nothing for a part that readers leave out.
    pub size: Option<u64>,
    pub is_skipped: bool,
    pub has_checksum: bool,
}

/// Reads numbers and counts the bytes.
struct Reader<'a, R>(&'a mut R, u64);

impl<R: Read> Reader<'_, R> {
    fn number(&mut self, len: usize) -> io::Result<u64> {
        let mut bytes = [0; 8];
        self.0.read_exact(&mut bytes[..len])?;
        self.1 += len as u64;
        Ok(u64::from_le_bytes(bytes))
    }

    fn skip(&mut self, len: u64) -> io::Result<()> {
        self.1 += len;
        match io::copy(&mut self.0.take(len), &mut io::sink())? == len {
            true => Ok(()),
            false => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

/// Goes over one frame without unpacking it, and tells how long it is. Returns nothing at the end.
pub fn next_frame(input: &mut impl Read) -> io::Result<Option<(Frame, u64)>> {
    let mut start = [0; 1];
    if input.read(&mut start)? == 0 {
        return Ok(None);
    }
    let mut input = Reader(input, 1);
    let mark = u64::from(start[0]) | input.number(3)? << 8;
    if mark & 0xffff_fff0 == 0x184d_2a50 {
        let len = input.number(4)?;
        input.skip(len)?;
        let frame = Frame {
            size: None,
            is_skipped: true,
            has_checksum: false,
        };
        return Ok(Some((frame, input.1)));
    }
    if mark != 0xfd2f_b528 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let flags = input.number(1)?;
    let is_single = flags & 32 != 0;
    if !is_single {
        input.number(1)?;
    }
    input.number([0, 1, 2, 4][(flags & 3) as usize])?;
    let size = match (flags >> 6, is_single) {
        (0, false) => None,
        (0, true) => Some(input.number(1)?),
        (1, _) => Some(input.number(2)? + 256),
        (2, _) => Some(input.number(4)?),
        _ => Some(input.number(8)?),
    };
    loop {
        let block = input.number(3)?;
        input.skip(if block >> 1 & 3 == 1 { 1 } else { block >> 3 })?;
        if block & 1 != 0 {
            break;
        }
    }
    let has_checksum = flags & 4 != 0;
    if has_checksum {
        input.number(4)?;
    }
    Ok(Some((
        Frame {
            size,
            is_skipped: false,
            has_checksum,
        },
        input.1,
    )))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::ZstdWriter;

    fn round(data: &[u8], level: u32, threads: Option<usize>) {
        let mut writer = ZstdWriter::new(Vec::new(), level, threads);
        // Parts of odd sizes, as programs write them.
        for part in data.chunks(77_777) {
            writer.write_all(part).unwrap();
        }
        let packed = writer.finish().unwrap();
        let mut result = Vec::new();
        crate::pack::unpack_any(&packed[..])
            .unwrap()
            .read_to_end(&mut result)
            .unwrap();
        assert!(result == data, "{} bytes with level {level}", data.len());
    }

    /// Bytes that look random, of which only the lower `bits` are used.
    fn noise(len: usize, bits: u32, mut state: u64) -> Vec<u8> {
        let next = |_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as u8 & ((1u16 << bits) - 1) as u8
        };
        (0..len).map(next).collect()
    }

    #[test]
    fn everything_comes_back() {
        let numbers: String = (0..60_000).map(|it| format!("{it} ")).collect();
        let mut mixed = numbers.clone().into_bytes();
        mixed.extend(noise(200_000, 8, 5));
        mixed.extend(numbers.bytes());
        let samples = [
            Vec::new(),
            b"a".to_vec(),
            vec![0; 300_000],
            numbers.into_bytes(),
            noise(150_000, 8, 1),
            noise(150_000, 3, 2),
            noise(70, 6, 3),
            mixed,
        ];
        for data in &samples {
            for level in [1, 3, 7, 19] {
                round(data, level, None);
            }
            round(data, 3, Some(3));
        }
    }
}
