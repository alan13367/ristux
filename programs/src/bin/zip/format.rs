//! How archives of `zip` look inside.

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Take, Write},
    os::unix::fs::FileExt,
};

use ristux_programs::{
    dates, letters,
    pack::{self, Format},
};

pub const STORED: u16 = 0;
pub const DEFLATED: u16 = 8;

pub const FLAG_ENCRYPTED: u16 = 1;
pub const FLAG_SIZES_LATER: u16 = 8;
const FLAG_UTF8: u16 = 0x800;

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const END: u32 = 0x0605_4b50;
const END_64: u32 = 0x0606_4b50;
const LOCATOR_64: u32 = 0x0706_4b50;

const EXTRA_64: u16 = 1;
const EXTRA_TIMES: u16 = 0x5455;
const EXTRA_OWNERS: u16 = 0x7875;

/// Sizes that do not fit are written in another place.
const TOO_BIG: u64 = 0xffff_ffff;

/// One file, link, or directory in an archive.
#[derive(Clone, Default)]
pub struct Entry {
    pub name: Vec<u8>,
    /// The version of the format, and in the upper half the system that made it.
    pub made_by: u16,
    pub needed: u16,
    pub flags: u16,
    pub method: u16,
    /// As in MS-DOS, in local time.
    pub time: u16,
    pub date: u16,
    pub crc: u32,
    pub packed: u64,
    pub size: u64,
    pub is_text: bool,
    pub attributes: u32,
    pub offset: u64,
    pub extra: Vec<u8>,
    pub comment: Vec<u8>,
}

#[derive(Default)]
pub struct Archive {
    pub entries: Vec<Entry>,
    pub comment: Vec<u8>,
    pub size: u64,
}

pub enum Broken {
    /// It has no end as an archive has one.
    NotOne,
    Error(io::Error),
}

impl From<io::Error> for Broken {
    fn from(err: io::Error) -> Self {
        Self::Error(err)
    }
}

/// Reads numbers one after the other.
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn take<const LEN: usize>(&mut self) -> Option<[u8; LEN]> {
        let (first, rest) = self.0.split_first_chunk()?;
        self.0 = rest;
        Some(*first)
    }

    fn short(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }

    fn word(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }

    fn long(&mut self) -> Option<u64> {
        self.take().map(u64::from_le_bytes)
    }

    fn bytes(&mut self, len: u16) -> Option<Vec<u8>> {
        let (first, rest) = self.0.split_at_checked(len.into())?;
        self.0 = rest;
        Some(first.to_vec())
    }
}

/// Goes through the extra fields, as numbers with what belongs to them.
fn extras(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let mut fields = Fields(bytes);
        let (kind, len) = (fields.short()?, fields.short()?);
        let (data, rest) = bytes.get(4..)?.split_at_checked(len.into())?;
        bytes = rest;
        Some((kind, data))
    })
}

fn broken(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

impl Entry {
    fn parse(fields: &mut Fields) -> Option<Self> {
        (fields.word()? == CENTRAL).then_some(())?;
        let mut entry = Self {
            made_by: fields.short()?,
            needed: fields.short()?,
            flags: fields.short()?,
            method: fields.short()?,
            time: fields.short()?,
            date: fields.short()?,
            crc: fields.word()?,
            packed: fields.word()?.into(),
            size: fields.word()?.into(),
            ..Self::default()
        };
        let lens = [fields.short()?, fields.short()?, fields.short()?];
        let _disk = fields.short()?;
        entry.is_text = fields.short()? & 1 != 0;
        entry.attributes = fields.word()?;
        entry.offset = fields.word()?.into();
        entry.name = fields.bytes(lens[0])?;
        let extra = fields.bytes(lens[1])?;
        entry.comment = fields.bytes(lens[2])?;
        for (kind, data) in extras(&extra) {
            if kind == EXTRA_64 {
                // Only what does not fit elsewhere is here.
                let mut data = Fields(data);
                for value in [&mut entry.size, &mut entry.packed, &mut entry.offset] {
                    if *value == TOO_BIG {
                        *value = data.long()?;
                    }
                }
            } else {
                entry.extra.extend_from_slice(&kind.to_le_bytes());
                entry
                    .extra
                    .extend_from_slice(&(data.len() as u16).to_le_bytes());
                entry.extra.extend_from_slice(data);
            }
        }
        Some(entry)
    }

    pub fn shown_name(&self) -> String {
        match std::str::from_utf8(&self.name) {
            Ok(name) => name.to_owned(),
            // Archives that others have made can have names in the letters of MS-DOS.
            Err(_) if self.flags & FLAG_UTF8 == 0 => self
                .name
                .iter()
                .map(|it| letters::letter(*it, letters::CP437))
                .collect(),
            Err(_) => String::from_utf8_lossy(&self.name).into_owned(),
        }
    }

    pub fn is_directory(&self) -> bool {
        self.name.ends_with(b"/")
    }

    /// The type and rights as on Unix, if a system like that made it.
    pub fn mode(&self) -> Option<u32> {
        let mode = self.attributes >> 16;
        (matches!(self.made_by >> 8, 3 | 19) && mode != 0).then_some(mode)
    }

    pub fn is_link(&self) -> bool {
        self.mode()
            .is_some_and(|mode| mode & 0o170_000 == 0o120_000)
    }

    /// The time of the last change, in seconds since 1970.
    pub fn modified(&self) -> i64 {
        for (kind, data) in extras(&self.extra) {
            if kind == EXTRA_TIMES
                && data.first().is_some_and(|flags| flags & 1 != 0)
                && let Some(time) = Fields(&data[1..]).word()
            {
                return (time as i32).into();
            }
        }
        // SAFETY: Zeros are fine for this structure.
        let mut parts: libc::tm = unsafe { std::mem::zeroed() };
        let (date, time) = (i32::from(self.date), i32::from(self.time));
        parts.tm_year = (date >> 9) + 80;
        parts.tm_mon = (date >> 5 & 15) - 1;
        parts.tm_mday = date & 31;
        parts.tm_hour = time >> 11;
        parts.tm_min = time >> 5 & 63;
        parts.tm_sec = (time & 31) * 2;
        parts.tm_isdst = -1;
        dates::time(&mut parts, false)
    }

    /// Sets the time and the owners.
    pub fn set_times(&mut self, modified: i64, owners: Option<(u32, u32)>) {
        let parts = dates::parts(modified + modified % 2, false);
        let year = (parts.tm_year - 80).clamp(0, 127);
        self.date = (year << 9 | (parts.tm_mon + 1) << 5 | parts.tm_mday) as u16;
        self.time = (parts.tm_hour << 11 | parts.tm_min << 5 | parts.tm_sec / 2) as u16;
        self.extra.clear();
        let Some((user, group)) = owners else {
            return;
        };
        let mut add = |kind: u16, data: &[u8]| {
            self.extra.extend_from_slice(&kind.to_le_bytes());
            self.extra
                .extend_from_slice(&(data.len() as u16).to_le_bytes());
            self.extra.extend_from_slice(data);
        };
        let mut times = vec![1];
        times.extend_from_slice(&(modified as i32).to_le_bytes());
        add(EXTRA_TIMES, &times);
        let mut owners = vec![1, 4];
        owners.extend_from_slice(&user.to_le_bytes());
        owners.push(4);
        owners.extend_from_slice(&group.to_le_bytes());
        add(EXTRA_OWNERS, &owners);
    }

    pub fn owners(&self) -> Option<(u32, u32)> {
        let (_, data) = extras(&self.extra).find(|(kind, _)| *kind == EXTRA_OWNERS)?;
        let number = |data: &[u8]| {
            let mut bytes = [0; 4];
            bytes.get_mut(..data.len())?.copy_from_slice(data);
            Some(u32::from_le_bytes(bytes))
        };
        let len = usize::from(*data.get(1)?);
        let user = number(data.get(2..2 + len)?)?;
        let rest = data.get(2 + len..)?;
        let len = usize::from(*rest.first()?);
        Some((user, number(rest.get(1..1 + len)?)?))
    }

    fn is_big(&self) -> bool {
        self.size >= TOO_BIG || self.packed >= TOO_BIG
    }

    /// The part before the data. `is_big` makes room for sizes that do not fit.
    pub fn write_start(&self, out: &mut impl Write, is_big: bool) -> io::Result<()> {
        let mut extra = Vec::new();
        if is_big {
            extra.extend_from_slice(&EXTRA_64.to_le_bytes());
            extra.extend_from_slice(&16u16.to_le_bytes());
            extra.extend_from_slice(&self.size.to_le_bytes());
            extra.extend_from_slice(&self.packed.to_le_bytes());
        }
        extra.extend_from_slice(&self.extra);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&LOCAL.to_le_bytes());
        let needed = if is_big { 45 } else { self.needed };
        for value in [needed, self.flags, self.method, self.time, self.date] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let size = |size: u64| if is_big { u32::MAX } else { size as u32 };
        for value in [self.crc, size(self.packed), size(self.size)] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&self.name);
        bytes.extend_from_slice(&extra);
        out.write_all(&bytes)
    }

    fn write_central(&self, bytes: &mut Vec<u8>) {
        let mut big = Vec::new();
        let mut small = |value: u64| match value >= TOO_BIG {
            true => {
                big.extend_from_slice(&value.to_le_bytes());
                u32::MAX
            }
            false => value as u32,
        };
        let sizes = [small(self.size), small(self.packed), small(self.offset)];
        let mut extra = Vec::new();
        if !big.is_empty() {
            extra.extend_from_slice(&EXTRA_64.to_le_bytes());
            extra.extend_from_slice(&(big.len() as u16).to_le_bytes());
            extra.extend_from_slice(&big);
        }
        extra.extend_from_slice(&self.extra);
        bytes.extend_from_slice(&CENTRAL.to_le_bytes());
        let needed = if big.is_empty() { self.needed } else { 45 };
        for value in [
            self.made_by,
            needed,
            self.flags,
            self.method,
            self.time,
            self.date,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for value in [self.crc, sizes[1], sizes[0]] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let lens = [
            self.name.len(),
            extra.len(),
            self.comment.len(),
            0,
            self.is_text.into(),
        ];
        for value in lens {
            bytes.extend_from_slice(&(value as u16).to_le_bytes());
        }
        bytes.extend_from_slice(&self.attributes.to_le_bytes());
        bytes.extend_from_slice(&sizes[2].to_le_bytes());
        for part in [&self.name, &extra, &self.comment] {
            bytes.extend_from_slice(part);
        }
    }
}

impl Archive {
    pub fn read(file: &File) -> Result<Self, Broken> {
        const LEAST: u64 = 22;

        let size = file.metadata()?.len();
        // The end can be followed by a comment, which has at most 64 KiB.
        let len = size.min(LEAST + 0xffff);
        let start = size - len;
        let mut tail = vec![0; len as usize];
        file.read_exact_at(&mut tail, start)?;
        let mark = END.to_le_bytes();
        let last = tail
            .len()
            .checked_sub(LEAST as usize)
            .ok_or(Broken::NotOne)?;
        let found = (0..=last).rev().find(|at| tail[*at..].starts_with(&mark));
        let at = found.ok_or(Broken::NotOne)?;
        let mut fields = Fields(&tail[at + 4..]);
        let mut parse = || {
            let _disks = [fields.short()?, fields.short()?, fields.short()?];
            let count = u64::from(fields.short()?);
            let (len, place) = (fields.word()?.into(), fields.word()?.into());
            let comment = fields.short()?;
            let comment = comment.min(fields.0.len() as u16);
            Some((count, len, place, fields.bytes(comment)?))
        };
        let (mut count, mut len, mut place, comment): (u64, u64, u64, _) =
            parse().ok_or(Broken::NotOne)?;
        let mut end = start + at as u64;
        if let Some(before) = end.checked_sub(20)
            && (count == 0xffff || len == TOO_BIG || place == TOO_BIG)
        {
            let mut locator = [0; 20];
            file.read_exact_at(&mut locator, before)?;
            let mut fields = Fields(&locator);
            if fields.word() == Some(LOCATOR_64) {
                let _disk = fields.word();
                let at = fields.long().unwrap_or(0);
                let mut bytes = [0; 56];
                file.read_exact_at(&mut bytes, at)?;
                let mut fields = Fields(&bytes);
                if fields.word() != Some(END_64) {
                    return Err(Broken::NotOne);
                }
                let mut fields = Fields(&bytes[32..]);
                let mut next = || fields.long().unwrap_or(0);
                (count, len, place) = (next(), next(), next());
                end = at;
            }
        }
        // Something can stand before the archive, such as a program that unpacks it.
        let begin = end.checked_sub(len).ok_or(Broken::NotOne)?;
        let moved = begin.checked_sub(place).ok_or(Broken::NotOne)?;
        let mut bytes = vec![0; len as usize];
        file.read_exact_at(&mut bytes, begin)?;
        let mut fields = Fields(&bytes);
        let mut entries = Vec::new();
        for _ in 0..count {
            let entry = Entry::parse(&mut fields);
            let mut entry = entry.ok_or_else(|| broken("the list of files is broken"))?;
            entry.offset = entry.offset.saturating_add(moved);
            entries.push(entry);
        }
        Ok(Self {
            entries,
            comment,
            size,
        })
    }

    /// Writes the list of the files and the end.
    pub fn write_end(&self, out: &mut impl Write, place: u64) -> io::Result<()> {
        let mut bytes = Vec::new();
        for entry in &self.entries {
            entry.write_central(&mut bytes);
        }
        let (count, len) = (self.entries.len() as u64, bytes.len() as u64);
        if count >= 0xffff || len >= TOO_BIG || place >= TOO_BIG {
            bytes.extend_from_slice(&END_64.to_le_bytes());
            bytes.extend_from_slice(&44u64.to_le_bytes());
            bytes.extend_from_slice(&0x031e_u16.to_le_bytes());
            bytes.extend_from_slice(&45u16.to_le_bytes());
            bytes.extend_from_slice(&[0; 8]);
            for value in [count, count, len, place] {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&LOCATOR_64.to_le_bytes());
            bytes.extend_from_slice(&[0; 4]);
            bytes.extend_from_slice(&(place + len).to_le_bytes());
            bytes.extend_from_slice(&1u32.to_le_bytes());
        }
        bytes.extend_from_slice(&END.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        for _ in 0..2 {
            bytes.extend_from_slice(&(count.min(0xffff) as u16).to_le_bytes());
        }
        for value in [len, place] {
            bytes.extend_from_slice(&(value.min(TOO_BIG) as u32).to_le_bytes());
        }
        bytes.extend_from_slice(&(self.comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&self.comment);
        out.write_all(&bytes)
    }
}

/// Where the data of an entry begins.
fn data_start(file: &File, entry: &Entry) -> io::Result<u64> {
    let mut start = [0; 30];
    file.read_exact_at(&mut start, entry.offset)?;
    if !start.starts_with(&LOCAL.to_le_bytes()) {
        return Err(broken("the file does not begin where the list says"));
    }
    let mut fields = Fields(&start[26..]);
    let lens = [fields.short(), fields.short()].map(|it| u64::from(it.unwrap_or(0)));
    Ok(entry.offset + 30 + lens[0] + lens[1])
}

/// The data of an entry as it is in the archive.
pub fn packed(file: &File, entry: &Entry) -> io::Result<Take<File>> {
    let start = data_start(file, entry)?;
    // An own position, because several can be read in turns.
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(start))?;
    Ok(file.take(entry.packed))
}

/// The old encryption, which is weak. It is only undone here.
struct Decrypting<R> {
    input: R,
    keys: Keys,
}

struct Keys([u32; 3]);

impl Keys {
    fn new(password: &[u8]) -> Self {
        let mut keys = Self([0x1234_5678, 0x2345_6789, 0x3456_7890]);
        for byte in password {
            keys.add(*byte);
        }
        keys
    }

    fn crc(old: u32, byte: u8) -> u32 {
        let mut value = (old ^ u32::from(byte)) & 0xff;
        for _ in 0..8 {
            value = value >> 1 ^ if value & 1 != 0 { 0xedb8_8320 } else { 0 };
        }
        value ^ old >> 8
    }

    fn add(&mut self, byte: u8) {
        let [a, b, c] = &mut self.0;
        *a = Self::crc(*a, byte);
        *b = b
            .wrapping_add(*a & 0xff)
            .wrapping_mul(134_775_813)
            .wrapping_add(1);
        *c = Self::crc(*c, (*b >> 24) as u8);
    }

    fn decrypt(&mut self, byte: u8) -> u8 {
        let value = self.0[2] & 0xffff | 2;
        let plain = byte ^ (value.wrapping_mul(value ^ 1) >> 8) as u8;
        self.add(plain);
        plain
    }
}

impl<R: Read> Read for Decrypting<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = self.input.read(buffer)?;
        for byte in &mut buffer[..len] {
            *byte = self.keys.decrypt(*byte);
        }
        Ok(len)
    }
}

/// Whether a password fits, as far as one can tell from one byte.
pub fn is_password(file: &File, entry: &Entry, password: &[u8]) -> io::Result<bool> {
    let mut start = [0; 12];
    packed(file, entry)?.read_exact(&mut start)?;
    let mut keys = Keys::new(password);
    let last = start.map(|byte| keys.decrypt(byte))[11];
    let expected = match entry.flags & FLAG_SIZES_LATER != 0 {
        true => entry.time >> 8,
        false => (entry.crc >> 24) as u16,
    };
    Ok(u16::from(last) == expected)
}

/// Whether this program can unpack it.
pub fn is_known(entry: &Entry) -> bool {
    matches!(entry.method, STORED | DEFLATED | 12 | 93 | 95)
}

/// Unpacks an entry. The checksum is not compared.
pub fn unpacked(file: &File, entry: &Entry, password: Option<&[u8]>) -> io::Result<Box<dyn Read>> {
    let data = packed(file, entry)?;
    let data: Box<dyn Read> = match password.filter(|_| entry.flags & FLAG_ENCRYPTED != 0) {
        Some(password) => {
            let mut input = Decrypting {
                input: data,
                keys: Keys::new(password),
            };
            input.read_exact(&mut [0; 12])?;
            Box::new(input)
        }
        None => Box::new(data),
    };
    let data = BufReader::with_capacity(1 << 16, data);
    Ok(match entry.method {
        STORED => Box::new(data),
        DEFLATED => Box::new(flate2::bufread::DeflateDecoder::new(data)),
        12 => pack::unpack(Format::Bzip2, data)?,
        93 => pack::unpack(Format::Zstd, data)?,
        95 => pack::unpack(Format::Xz, data)?,
        other => return Err(broken(&format!("unsupported compression method {other}"))),
    })
}

/// Whether the entry needs the bigger form.
pub fn needs_big(entry: &Entry) -> bool {
    entry.is_big()
}
