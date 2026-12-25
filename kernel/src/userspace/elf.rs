//! Reads the headers of programs: 64-bit ELF files for x86-64.

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
/// A program that has fixed addresses.
const ET_EXEC: u16 = 2;
/// One that can be anywhere, or a library, which looks the same.
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 0x3e;

/// Bytes at the start of the file that `Header::parse` needs.
pub const HEADER_LEN: usize = 64;
/// The least that an entry of the table of segments has.
pub const SEGMENT_LEN: usize = 56;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct InvalidElf;

/// Where the program starts, and where the table of its segments is.
#[derive(Clone, Copy)]
pub struct Header {
    pub entry: usize,
    pub table_offset: u64,
    pub table_len: usize,
    pub entry_len: usize,
    /// All addresses count from wherever the program is put.
    pub is_movable: bool,
}

/// A part of the file that belongs into memory.
#[derive(Clone, Copy)]
pub struct Segment {
    pub addr: usize,
    pub mem_len: usize,
    pub file_offset: usize,
    pub file_len: usize,
    pub is_writable: bool,
    pub is_executable: bool,
}

impl Header {
    pub fn parse(data: &[u8]) -> Result<Self, InvalidElf> {
        let is_known = data.starts_with(b"\x7fELF")
            && data.get(4..6) == Some(&[2, 1])
            && read_u16(data, 18)? == EM_X86_64;
        let kind = read_u16(data, 16)?;
        let entry_len = usize::from(read_u16(data, 54)?);
        if !is_known || !matches!(kind, ET_EXEC | ET_DYN) || entry_len < SEGMENT_LEN {
            return Err(InvalidElf);
        }
        Ok(Self {
            entry: read_usize(data, 24)?,
            table_offset: read_u64(data, 32)?,
            table_len: entry_len * usize::from(read_u16(data, 56)?),
            entry_len,
            is_movable: kind == ET_DYN,
        })
    }

    /// Where in the file the name of the program is that has to load this one, and its length.
    pub fn interpreter(&self, table: &[u8]) -> Option<(u64, usize)> {
        let entry = table
            .chunks_exact(self.entry_len)
            .find(|entry| read_u32(entry, 0) == Ok(PT_INTERP))?;
        Some((read_u64(entry, 8).ok()?, read_usize(entry, 32).ok()?))
    }

    /// The segments to load, from the table that the header describes.
    pub fn segments(&self, table: &[u8]) -> impl Iterator<Item = Result<Segment, InvalidElf>> {
        table
            .chunks_exact(self.entry_len)
            .filter(|entry| read_u32(entry, 0) == Ok(PT_LOAD))
            .map(Segment::parse)
    }
}

impl Segment {
    /// The same segment in a program that is `base` further up.
    pub fn moved(self, base: usize) -> Result<Self, InvalidElf> {
        let addr = self.addr.checked_add(base).ok_or(InvalidElf)?;
        addr.checked_add(self.mem_len).ok_or(InvalidElf)?;
        Ok(Self { addr, ..self })
    }

    fn parse(entry: &[u8]) -> Result<Self, InvalidElf> {
        const EXECUTE: u32 = 1;
        const WRITE: u32 = 2;

        let flags = read_u32(entry, 4)?;
        let segment = Self {
            addr: read_usize(entry, 16)?,
            mem_len: read_usize(entry, 40)?,
            file_offset: read_usize(entry, 8)?,
            file_len: read_usize(entry, 32)?,
            is_writable: flags & WRITE != 0,
            is_executable: flags & EXECUTE != 0,
        };
        let is_valid = segment.file_len <= segment.mem_len
            && segment.addr.checked_add(segment.mem_len).is_some()
            && segment.file_offset.checked_add(segment.file_len).is_some();
        if is_valid {
            Ok(segment)
        } else {
            Err(InvalidElf)
        }
    }
}

fn read<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N], InvalidElf> {
    data.get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(InvalidElf)
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16, InvalidElf> {
    read(data, offset).map(u16::from_le_bytes)
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, InvalidElf> {
    read(data, offset).map(u32::from_le_bytes)
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64, InvalidElf> {
    read(data, offset).map(u64::from_le_bytes)
}

fn read_usize(data: &[u8], offset: usize) -> Result<usize, InvalidElf> {
    read(data, offset).map(usize::from_le_bytes)
}
