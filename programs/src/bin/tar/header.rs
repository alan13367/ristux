//! The blocks of 512 bytes that archives are made of.

use std::io::{self, Read, Write};

pub const BLOCK: usize = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    File,
    /// Another name of a file that is in the archive already.
    HardLink,
    Symlink,
    Character,
    Block,
    Directory,
    Pipe,
}

/// What an archive says about a file.
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub name: Vec<u8>,
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub user: Vec<u8>,
    pub group: Vec<u8>,
    pub size: u64,
    pub time: i64,
    pub target: Vec<u8>,
    pub device: (u32, u32),
}

/// A number, in octal digits, or if it is too large for them in binary.
fn put_number(field: &mut [u8], number: i64) {
    let digits = field.len() - 1;
    let text = format!("{number:0digits$o}");
    if number >= 0 && text.len() <= digits {
        field[..digits].copy_from_slice(text.as_bytes());
        return;
    }
    let bytes = i128::from(number).to_be_bytes();
    let len = field.len();
    for (at, byte) in field.iter_mut().enumerate() {
        *byte = match (len - at).cmp(&bytes.len()) {
            std::cmp::Ordering::Greater => (number >> 63) as u8,
            _ => bytes[bytes.len() - (len - at)],
        };
    }
    field[0] = if number < 0 { 0xff } else { 0x80 };
}

fn number(field: &[u8]) -> i64 {
    if field[0] & 0x80 != 0 {
        let start = i64::from(field[0] & 0x7f) - if field[0] & 0x40 != 0 { 0x80 } else { 0 };
        return field[1..]
            .iter()
            .fold(start, |sum, byte| sum.wrapping_shl(8) | i64::from(*byte));
    }
    let digits = field.iter().skip_while(|byte| **byte == b' ');
    let digits = digits.take_while(|byte| (b'0'..=b'7').contains(byte));
    digits.fold(0_i64, |sum, byte| {
        sum.wrapping_mul(8) + i64::from(byte - b'0')
    })
}

fn text(field: &[u8]) -> Vec<u8> {
    field
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .collect()
}

fn sums(block: &[u8; BLOCK]) -> (i64, i64) {
    let mut sums = (0, 0);
    for (at, byte) in block.iter().enumerate() {
        let byte = if (148..156).contains(&at) {
            b' '
        } else {
            *byte
        };
        sums.0 += i64::from(byte);
        sums.1 += i64::from(byte as i8);
    }
    sums
}

fn block(entry: &Entry, letter: u8) -> [u8; BLOCK] {
    let mut block = [0; BLOCK];
    let mut put = |start: usize, len: usize, text: &[u8]| {
        let len = text.len().min(len);
        block[start..start + len].copy_from_slice(&text[..len]);
    };
    put(0, 100, &entry.name);
    put(157, 100, &entry.target);
    put(257, 8, b"ustar  \0");
    put(265, 31, &entry.user);
    put(297, 31, &entry.group);
    put_number(&mut block[100..108], i64::from(entry.mode));
    put_number(&mut block[108..116], i64::from(entry.uid));
    put_number(&mut block[116..124], i64::from(entry.gid));
    put_number(&mut block[124..136], entry.size as i64);
    put_number(&mut block[136..148], entry.time);
    if matches!(entry.kind, Kind::Character | Kind::Block) {
        put_number(&mut block[329..337], i64::from(entry.device.0));
        put_number(&mut block[337..345], i64::from(entry.device.1));
    }
    block[156] = letter;
    let sum = format!("{:06o}\0 ", sums(&block).0);
    block[148..156].copy_from_slice(sum.as_bytes());
    block
}

/// Fills up the last block of so many bytes.
pub fn pad(out: &mut impl Write, size: u64) -> io::Result<()> {
    let rest = (size % BLOCK as u64) as usize;
    match rest {
        0 => Ok(()),
        _ => out.write_all(&[0; BLOCK][rest..]),
    }
}

/// Writes what comes before the contents of a file.
pub fn write(out: &mut impl Write, entry: &Entry) -> io::Result<()> {
    // Long names come before, as if they were files.
    for (letter, text) in [(b'K', &entry.target), (b'L', &entry.name)] {
        if text.len() > 100 {
            let long = Entry {
                name: b"././@LongLink".to_vec(),
                size: text.len() as u64 + 1,
                mode: 0o644,
                user: b"root".to_vec(),
                group: b"root".to_vec(),
                ..Entry::default()
            };
            out.write_all(&block(&long, letter))?;
            out.write_all(text)?;
            out.write_all(&[0])?;
            pad(out, long.size)?;
        }
    }
    let letter = match entry.kind {
        Kind::File => b'0',
        Kind::HardLink => b'1',
        Kind::Symlink => b'2',
        Kind::Character => b'3',
        Kind::Block => b'4',
        Kind::Directory => b'5',
        Kind::Pipe => b'6',
    };
    out.write_all(&block(entry, letter))
}

/// Values that `pax` puts before a file, because its header has no room for them.
#[derive(Clone, Default)]
struct Extra {
    name: Option<Vec<u8>>,
    target: Option<Vec<u8>>,
    user: Option<Vec<u8>>,
    group: Option<Vec<u8>>,
    size: Option<u64>,
    time: Option<i64>,
    uid: Option<u32>,
    gid: Option<u32>,
}

impl Extra {
    fn read(&mut self, mut text: &[u8]) {
        // Each one is `length key=value`, with a line end.
        while let Some(blank) = text.iter().position(|byte| *byte == b' ') {
            let len = str::from_utf8(&text[..blank])
                .ok()
                .and_then(|len| len.parse::<usize>().ok());
            let Some(len) = len.filter(|len| *len > blank + 1 && *len <= text.len()) else {
                return;
            };
            let (record, rest) = (&text[blank + 1..len - 1], &text[len..]);
            text = rest;
            let Some(equal) = record.iter().position(|byte| *byte == b'=') else {
                continue;
            };
            let value = record[equal + 1..].to_vec();
            let shown = String::from_utf8_lossy(&value).into_owned();
            match &record[..equal] {
                b"path" => self.name = Some(value),
                b"linkpath" => self.target = Some(value),
                b"uname" => self.user = Some(value),
                b"gname" => self.group = Some(value),
                b"size" => self.size = shown.parse().ok(),
                b"uid" => self.uid = shown.parse().ok(),
                b"gid" => self.gid = shown.parse().ok(),
                b"mtime" => {
                    self.time = shown.split('.').next().and_then(|whole| whole.parse().ok())
                }
                _ => {}
            }
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Read(io::Error),
    /// The archive ends in the middle.
    Cut,
    /// This is not the start of a file.
    Broken,
    Unknown(char),
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::UnexpectedEof => Self::Cut,
            _ => Self::Read(err),
        }
    }
}

/// Reads an archive from start to end.
pub struct Reader<R> {
    pub input: R,
    /// How many bytes were read before the next block.
    pub place: u64,
    /// Values that count for all files that follow.
    all: Extra,
    /// Whether files can follow after the end of an archive.
    pub ignores_zeros: bool,
}

impl<R: Read> Reader<R> {
    pub fn new(input: R) -> Self {
        Self {
            input,
            place: 0,
            all: Extra::default(),
            ignores_zeros: false,
        }
    }

    /// Reads the next block, or nothing at the end of the input.
    fn block(&mut self) -> Result<Option<[u8; BLOCK]>, Error> {
        let mut block = [0; BLOCK];
        let mut len = 0;
        while len < BLOCK {
            match self.input.read(&mut block[len..]) {
                Ok(0) if len == 0 => return Ok(None),
                Ok(0) => return Err(Error::Cut),
                Ok(count) => len += count,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(Error::Read(err)),
            }
        }
        self.place += BLOCK as u64;
        Ok(Some(block))
    }

    /// Copies the contents of a file, and skips what fills up its last block.
    pub fn copy(&mut self, size: u64, out: &mut impl Write) -> Result<(), Error> {
        let mut left = size;
        let mut buffer = vec![0; (1 << 16).min(size.max(1) as usize)];
        while left > 0 {
            let len = buffer.len().min(left as usize);
            self.input.read_exact(&mut buffer[..len])?;
            out.write_all(&buffer[..len]).map_err(Error::Read)?;
            left -= len as u64;
        }
        let rest = size.next_multiple_of(BLOCK as u64) - size;
        self.input.read_exact(&mut [0; BLOCK][..rest as usize])?;
        self.place += size + rest;
        Ok(())
    }

    fn contents(&mut self, size: u64) -> Result<Vec<u8>, Error> {
        // Nobody needs names of this length.
        if size > 1 << 20 {
            return Err(Error::Broken);
        }
        let mut text = Vec::new();
        self.copy(size, &mut text)?;
        Ok(text)
    }

    pub fn next(&mut self) -> Result<Option<Entry>, Error> {
        let mut extra = self.all.clone();
        loop {
            let Some(block) = self.block()? else {
                return Ok(None);
            };
            if block.iter().all(|byte| *byte == 0) {
                if self.ignores_zeros {
                    continue;
                }
                return Ok(None);
            }
            let sum = number(&block[148..156]);
            let (sum_now, signed) = sums(&block);
            if sum != sum_now && sum != signed {
                return Err(Error::Broken);
            }
            let size = number(&block[124..136]).max(0) as u64;
            let mut name = text(&block[..100]);
            let is_new = &block[257..262] == b"ustar";
            if is_new && block[262] == 0 && block[345] != 0 {
                name = [text(&block[345..500]), name].join(&b'/');
            }
            let kind = match block[156] {
                b'L' => {
                    extra.name = Some(text(&self.contents(size)?));
                    continue;
                }
                b'K' => {
                    extra.target = Some(text(&self.contents(size)?));
                    continue;
                }
                b'x' => {
                    let text = self.contents(size)?;
                    extra.read(&text);
                    continue;
                }
                b'g' => {
                    let text = self.contents(size)?;
                    self.all.read(&text);
                    extra.read(&text);
                    continue;
                }
                b'0' | b'7' | 0 if name.ends_with(b"/") => Kind::Directory,
                b'0' | b'7' | 0 => Kind::File,
                b'1' => Kind::HardLink,
                b'2' => Kind::Symlink,
                b'3' => Kind::Character,
                b'4' => Kind::Block,
                b'5' => Kind::Directory,
                b'6' => Kind::Pipe,
                other => return Err(Error::Unknown(char::from(other))),
            };
            let size = extra.size.unwrap_or(size);
            let (user, group) = match is_new {
                true => (text(&block[265..297]), text(&block[297..329])),
                false => Default::default(),
            };
            return Ok(Some(Entry {
                name: extra.name.unwrap_or(name),
                kind,
                mode: number(&block[100..108]) as u32 & 0o7777,
                uid: extra.uid.unwrap_or(number(&block[108..116]) as u32),
                gid: extra.gid.unwrap_or(number(&block[116..124]) as u32),
                user: extra.user.unwrap_or(user),
                group: extra.group.unwrap_or(group),
                // Links have no contents, whatever they say.
                size: if kind == Kind::File { size } else { 0 },
                time: extra.time.unwrap_or(number(&block[136..148])),
                target: extra.target.unwrap_or_else(|| text(&block[157..257])),
                device: (
                    number(&block[329..337]) as u32,
                    number(&block[337..345]) as u32,
                ),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_come_back() {
        for (name, target, size, time, uid) in [
            ("a", "", 3, 5, 0),
            (&*"long/".repeat(60), "x", 0, 1_800_000_000, 1000),
            ("b", &*"target/".repeat(40), 0, -5, 3_000_000),
            ("c", "", 9 << 33, 1 << 40, 70000),
        ] {
            let entry = Entry {
                name: name.into(),
                target: target.into(),
                size,
                time,
                uid,
                kind: if target.is_empty() {
                    Kind::File
                } else {
                    Kind::Symlink
                },
                mode: 0o4755,
                user: b"me".to_vec(),
                ..Entry::default()
            };
            let mut text = Vec::new();
            write(&mut text, &entry).unwrap();
            assert_eq!(text.len() % BLOCK, 0);
            let mut reader = Reader::new(text.as_slice());
            let found = reader.next().unwrap().unwrap();
            let wanted_size = if name.ends_with('/') { 0 } else { size };
            assert_eq!((&found.name, &found.target), (&entry.name, &entry.target));
            assert_eq!(
                (found.size, found.time, found.uid),
                (wanted_size, time, uid)
            );
            assert_eq!((found.mode, found.user), (0o4755, entry.user));
        }
    }
}
