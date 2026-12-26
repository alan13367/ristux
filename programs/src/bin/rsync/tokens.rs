//! The contents of a file on their way: new data, and the numbers of blocks that are there already.

use std::io;

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::{
    options::Options,
    wire::{In, Out, wrong},
};

const PORTION: usize = 32 << 10;
/// The most compressed data in one piece.
const LARGEST: usize = 0x3fff;

const LONG: u8 = 0x20;
const DEFLATED: u8 = 0x40;
const NEAR: u8 = 0x80;
/// Several blocks one after the other.
const RUN: u8 = 1;
const NEAR_RUN: u8 = 0xc0;

/// The end of compressed data that has all it needs. It is always the same, so nobody sends it.
const MARK: [u8; 4] = [0, 0, 0xff, 0xff];

/// Writes the contents of one file after the other.
pub struct Writer {
    packer: Option<Compress>,
    /// Whether the packer still has data.
    is_pending: bool,
    run: Option<(i32, i32)>,
    last: i32,
}

impl Writer {
    pub fn new(options: &Options) -> Self {
        let level = options
            .compress_level
            .map_or(Compression::default(), Compression::new);
        Self {
            packer: options.compress.then(|| Compress::new(level, false)),
            is_pending: false,
            run: None,
            last: 0,
        }
    }

    fn pack(&mut self, out: &mut Out, mut data: &[u8], is_end: bool) -> io::Result<()> {
        let Some(packer) = &mut self.packer else {
            return Ok(());
        };
        // Blocks that the other side has are not part of what the packer remembers. So it forgets
        // everything before them.
        let flush = if is_end {
            FlushCompress::Full
        } else {
            FlushCompress::None
        };
        let mut packed = Vec::with_capacity(PORTION);
        loop {
            let before = packer.total_in();
            packer
                .compress_vec(data, &mut packed, flush)
                .map_err(io::Error::other)?;
            data = &data[(packer.total_in() - before) as usize..];
            if data.is_empty() && packed.len() < packed.capacity() {
                break;
            }
            packed.reserve(PORTION);
        }
        if is_end && packed.ends_with(&MARK) {
            packed.truncate(packed.len() - MARK.len());
        }
        for part in packed.chunks(LARGEST) {
            out.put(&[DEFLATED | (part.len() >> 8) as u8, part.len() as u8])?;
            out.put(part)?;
        }
        self.is_pending = !is_end;
        Ok(())
    }

    fn end_run(&mut self, out: &mut Out) -> io::Result<()> {
        let Some((first, last)) = self.run.take() else {
            return Ok(());
        };
        let more = last - first;
        match first - self.last {
            distance @ 0..64 => {
                out.byte(if more == 0 { NEAR } else { NEAR_RUN } | distance as u8)?
            }
            _ => {
                out.byte(if more == 0 { LONG } else { LONG | RUN })?;
                out.int(first)?;
            }
        }
        if more != 0 {
            out.short(more as u16)?;
        }
        self.last = last;
        Ok(())
    }

    pub fn data(&mut self, out: &mut Out, data: &[u8]) -> io::Result<()> {
        if self.packer.is_some() {
            self.end_run(out)?;
            return self.pack(out, data, false);
        }
        for part in data.chunks(PORTION) {
            out.int(part.len() as i32)?;
            out.put(part)?;
        }
        Ok(())
    }

    pub fn block(&mut self, out: &mut Out, index: usize) -> io::Result<()> {
        let index = index as i32;
        if self.packer.is_none() {
            return out.int(-1 - index);
        }
        if self.is_pending {
            self.pack(out, &[], true)?;
        }
        match &mut self.run {
            Some((first, last)) if index == *last + 1 && index - *first < 0x10000 => *last = index,
            _ => {
                self.end_run(out)?;
                self.run = Some((index, index));
            }
        }
        Ok(())
    }

    pub fn end(&mut self, out: &mut Out) -> io::Result<()> {
        if self.packer.is_none() {
            return out.int(0);
        }
        if self.is_pending {
            self.pack(out, &[], true)?;
        }
        self.end_run(out)?;
        self.last = 0;
        if let Some(packer) = &mut self.packer {
            packer.reset();
        }
        out.byte(0)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Token {
    Data(Vec<u8>),
    Block(usize),
    End,
}

pub struct Reader {
    unpacker: Option<Decompress>,
    /// Whether the end of the compressed data is missing.
    is_open: bool,
    /// Whether the other side counts blocks as part of the compressed data.
    needs_blocks: bool,
    last: i32,
    run: u16,
}

impl Reader {
    pub fn new(options: &Options) -> Self {
        Self {
            unpacker: options.compress.then(|| Decompress::new(false)),
            is_open: false,
            needs_blocks: options.compress && !options.compress_apart,
            last: 0,
            run: 0,
        }
    }

    fn unpack(&mut self, mut data: &[u8]) -> io::Result<Vec<u8>> {
        let mut plain = Vec::with_capacity(PORTION * 2);
        let Some(unpacker) = &mut self.unpacker else {
            return Ok(plain);
        };
        loop {
            let before = unpacker.total_in();
            let state = unpacker.decompress_vec(data, &mut plain, FlushDecompress::None);
            let state = state.map_err(|_| wrong("the compressed data is damaged"))?;
            data = &data[(unpacker.total_in() - before) as usize..];
            if data.is_empty() && plain.len() < plain.capacity() {
                return Ok(plain);
            }
            if state == Status::StreamEnd
                || state == Status::BufError && plain.len() < plain.capacity()
            {
                return Err(wrong("the compressed data is damaged"));
            }
            plain.reserve(PORTION * 2);
        }
    }

    pub fn next(&mut self, input: &mut In) -> io::Result<Token> {
        if self.unpacker.is_none() {
            return Ok(match input.int()? {
                0 => Token::End,
                len @ 1.. => Token::Data(input.some(len.min(PORTION as i32) as usize)?.to_vec())
                    .rest(input, len)?,
                index => Token::Block((-1 - index) as usize),
            });
        }
        if self.run > 0 {
            self.run -= 1;
            self.last += 1;
            return Ok(Token::Block(self.last as usize));
        }
        let flag = input.byte()?;
        if flag & 0xc0 == DEFLATED {
            let len = usize::from(flag & 0x3f) << 8 | usize::from(input.byte()?);
            let packed = input.exact(len)?;
            self.is_open = true;
            return Ok(Token::Data(self.unpack(&packed)?));
        }
        if self.is_open {
            self.unpack(&MARK)?;
            self.is_open = false;
        }
        if flag == 0 {
            self.last = 0;
            if let Some(unpacker) = &mut self.unpacker {
                unpacker.reset(false);
            }
            return Ok(Token::End);
        }
        let is_run = if flag & NEAR != 0 {
            self.last = self.last.saturating_add(i32::from(flag & 0x3f));
            flag & 0x40 != 0
        } else if flag & !RUN == LONG {
            self.last = input.int()?;
            flag & RUN != 0
        } else {
            return Err(wrong("unexpected token"));
        };
        if is_run {
            self.run = input.short()?;
        }
        let last = usize::try_from(self.last)
            .ok()
            .filter(|_| self.last < i32::MAX - 0x10000);
        Ok(Token::Block(
            last.ok_or_else(|| wrong("a block that does not exist"))?,
        ))
    }

    /// Tells what was in a block that came from here.
    pub fn saw(&mut self, block: &[u8]) -> io::Result<()> {
        if !self.needs_blocks {
            return Ok(());
        }
        for part in block.chunks(0xffff) {
            let len = part.len() as u16;
            let mut stored = vec![0];
            stored.extend(len.to_le_bytes());
            stored.extend((!len).to_le_bytes());
            stored.extend(part);
            self.unpack(&stored)?;
        }
        Ok(())
    }
}

impl Token {
    /// Reads what is missing of data with this length.
    fn rest(self, input: &mut In, len: i32) -> io::Result<Self> {
        let Self::Data(mut data) = self else {
            return Ok(self);
        };
        let len = len as usize;
        if len > 1 << 20 {
            return Err(wrong("a piece of data is too long"));
        }
        let missing = len - data.len();
        data.extend(input.exact(missing)?);
        Ok(Self::Data(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn files_come_back() {
        let text: Vec<u8> = (0..200_000u32)
            .flat_map(|value| (value / 7).to_string().into_bytes())
            .collect();
        let block = vec![b'x'; 70_000];
        for (compress, compress_apart) in [(false, false), (true, false), (true, true)] {
            let options = Options {
                compress,
                compress_apart,
                ..Options::default()
            };
            let (one, other) = UnixStream::pair().unwrap();
            let sent = text.clone();
            let sending = options.clone();
            let thread = std::thread::spawn(move || {
                let mut out = Out::new(one);
                let mut writer = Writer::new(&sending);
                for _ in 0..2 {
                    writer.data(&mut out, &sent[..100_000]).unwrap();
                    writer.data(&mut out, &sent[100_000..300_000]).unwrap();
                    for index in [5, 6, 7, 100, 3] {
                        writer.block(&mut out, index).unwrap();
                    }
                    writer.data(&mut out, &sent[300_000..]).unwrap();
                    writer.block(&mut out, 70_000).unwrap();
                    writer.end(&mut out).unwrap();
                }
                out.flush().unwrap();
                out.count
            });
            let mut input = In::new(other.into());
            let mut reader = Reader::new(&options);
            for _ in 0..2 {
                let (mut data, mut blocks) = (Vec::new(), Vec::new());
                loop {
                    match reader.next(&mut input).unwrap() {
                        Token::Data(part) => data.extend(part),
                        Token::Block(index) => {
                            blocks.push((index, data.len()));
                            reader.saw(&block).unwrap();
                        }
                        Token::End => break,
                    }
                }
                assert!(data == text, "{compress} {compress_apart}");
                let half = [5, 6, 7, 100, 3].map(|index| (index, 300_000));
                assert_eq!(blocks[..5], half);
                assert_eq!(blocks[5..], [(70_000, text.len())]);
            }
            let count = thread.join().unwrap();
            assert_eq!(compress, count < text.len() as u64);
        }
    }
}
