//! The numbers and messages between two sides. Both know version 31 of the protocol of rsync, in the
//! form in which it sends the whole list of files at once.

use std::{
    io::{self, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use crate::report;

pub const VERSION: i32 = 31;
/// The end of a part, instead of the number of a file.
pub const DONE: i32 = -1;
/// How much was deleted comes next.
pub const DELETE_STATS: i32 = -3;

/// What a message is about, besides data.
pub mod tag {
    pub const DATA: u8 = 0;
    pub const ERROR_XFER: u8 = 1;
    pub const INFO: u8 = 2;
    pub const ERROR: u8 = 3;
    pub const WARNING: u8 = 4;
    pub const IO_ERROR: u8 = 22;
    pub const ERROR_EXIT: u8 = 86;
    pub const SUCCESS: u8 = 100;
    pub const DELETED: u8 = 101;
    pub const NO_SEND: u8 = 102;
    /// All of them have this added.
    pub const BASE: u8 = 7;
}

const PORTION: usize = 32 << 10;

/// The numbers of files are sent as the distance from the one before.
struct Index {
    positive: i32,
    negative: i32,
}

impl Index {
    const NEW: Self = Self {
        positive: -1,
        negative: 1,
    };
}

pub struct Out {
    file: Box<dyn Write + Send>,
    fd: i32,
    data: Vec<u8>,
    /// Whether data is in messages, so that there can be others in between.
    pub is_split: bool,
    index: Index,
    pub count: u64,
    /// Bytes in a second, and when the first one was written.
    pub limit: Option<(u64, Instant)>,
}

pub type SharedOut = Arc<Mutex<Out>>;

pub fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many bytes a number has besides the first one, which says so with its first bits.
fn extra(first: u8) -> usize {
    first.leading_ones().min(6) as usize
}

impl Out {
    pub fn new(file: impl Write + AsRawFd + Send + 'static) -> Self {
        Self {
            fd: file.as_raw_fd(),
            file: Box::new(file),
            data: Vec::new(),
            is_split: false,
            index: Index::NEW,
            count: 0,
            limit: None,
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut rest = bytes;
        while !rest.is_empty() {
            match self.file.write(rest) {
                Ok(0) => return Err(io::ErrorKind::BrokenPipe.into()),
                Ok(count) => rest = &rest[count..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                // Whoever started this one can have a pipe that does not wait.
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    wait_for(self.fd, libc::POLLOUT, -1)?;
                }
                Err(err) => return Err(err),
            }
        }
        self.count += bytes.len() as u64;
        if let Some((limit, start)) = self.limit {
            let due = Duration::from_secs_f64(self.count as f64 / limit as f64);
            std::thread::sleep(
                due.saturating_sub(start.elapsed())
                    .min(Duration::from_secs(5)),
            );
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        let data = std::mem::take(&mut self.data);
        if self.is_split {
            for part in data.chunks(PORTION) {
                self.frame(tag::DATA, part)?;
            }
        } else if !data.is_empty() {
            self.write(&data)?;
        }
        self.file.flush()
    }

    fn frame(&mut self, tag: u8, data: &[u8]) -> io::Result<()> {
        let head = u32::from(tag + tag::BASE) << 24 | data.len() as u32;
        let bytes = [&head.to_le_bytes(), data].concat();
        self.write(&bytes)
    }

    /// Sends something that is no data. It can come at any time.
    pub fn message(&mut self, tag: u8, data: &[u8]) -> io::Result<()> {
        if !self.is_split {
            return Ok(());
        }
        self.flush()?;
        self.frame(tag, data)
    }

    pub fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.data.extend(bytes);
        if self.data.len() >= PORTION {
            self.flush()?;
        }
        Ok(())
    }

    pub fn byte(&mut self, value: u8) -> io::Result<()> {
        self.put(&[value])
    }

    pub fn short(&mut self, value: u16) -> io::Result<()> {
        self.put(&value.to_le_bytes())
    }

    pub fn int(&mut self, value: i32) -> io::Result<()> {
        self.put(&value.to_le_bytes())
    }

    /// A number with at least so many bytes, and more if it needs them.
    pub fn long(&mut self, value: i64, least: usize) -> io::Result<()> {
        let mut bytes = [0; 10];
        bytes[1..9].copy_from_slice(&value.to_le_bytes());
        self.compact(&mut bytes, 8, least)
    }

    pub fn number(&mut self, value: i32) -> io::Result<()> {
        let mut bytes = [0; 10];
        bytes[1..5].copy_from_slice(&value.to_le_bytes());
        self.compact(&mut bytes, 4, 1)
    }

    fn compact(&mut self, bytes: &mut [u8; 10], most: usize, least: usize) -> io::Result<()> {
        let mut count = most;
        while count > least && bytes[count] == 0 {
            count -= 1;
        }
        // The first byte has the highest one of the number, if there is room besides the bits
        // that say how many bytes there are.
        let bit = 1u32 << (7 + least - count);
        if u32::from(bytes[count]) >= bit {
            count += 1;
            bytes[0] = !(bit - 1) as u8;
        } else if count > least {
            bytes[0] = bytes[count] | !(bit * 2 - 1) as u8;
        } else {
            bytes[0] = bytes[count];
        }
        self.put(&bytes[..count])
    }

    /// The number of a file, or `DONE`.
    pub fn index(&mut self, value: i32) -> io::Result<()> {
        if value == DONE {
            return self.byte(0);
        }
        let is_negative = value < 0;
        let (value, last) = match is_negative {
            true => (-value, &mut self.index.negative),
            false => (value, &mut self.index.positive),
        };
        let distance = value.wrapping_sub(*last);
        *last = value;
        if is_negative {
            self.byte(0xff)?;
        }
        match distance {
            1..0xfe => self.byte(distance as u8),
            0..=0x7fff => self.put(&[0xfe, (distance >> 8) as u8, distance as u8]),
            _ => {
                let [low, second, third, high] = value.to_le_bytes();
                self.put(&[0xfe, high | 0x80, low, second, third])
            }
        }
    }

    /// A text with its length, for names that follow a number of a file.
    pub fn text(&mut self, text: &[u8]) -> io::Result<()> {
        let len = text.len().min(0x7fff);
        if len >= 0x80 {
            self.byte((len >> 8) as u8 | 0x80)?;
        }
        self.byte(len as u8)?;
        self.put(&text[..len])
    }
}

/// Waits until a file can be read or written, for so many milliseconds at most.
fn wait_for(fd: i32, events: i16, time: i32) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        // SAFETY: There is one entry, which is valid during the call.
        match unsafe { libc::poll(&mut poll, 1, time) } {
            0 => return Ok(false),
            1.. => return Ok(true),
            _ => {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
    }
}

/// What the other side says besides data.
pub trait Listener: Send {
    fn hear(&mut self, tag: u8, data: &[u8]) -> io::Result<()>;
}

pub struct In {
    file: Box<dyn Read + Send>,
    fd: i32,
    data: Vec<u8>,
    at: usize,
    /// How much of a message with data has not come yet.
    left: usize,
    pub is_split: bool,
    index: Index,
    pub count: u64,
    pub timeout: Option<Duration>,
    /// Whatever waits here has to be on its way before this waits.
    pub flushes: Option<SharedOut>,
    pub listener: Option<Box<dyn Listener>>,
}

pub fn wrong(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

impl In {
    pub fn new(file: OwnedFd) -> Self {
        let fd = file.as_raw_fd();
        Self {
            file: Box::new(std::fs::File::from(file)),
            fd,
            data: Vec::new(),
            at: 0,
            left: 0,
            is_split: false,
            index: Index::NEW,
            count: 0,
            timeout: None,
            flushes: None,
            listener: None,
        }
    }

    /// Whether something can be read, after so many milliseconds at most.
    fn is_ready(&self, time: i32) -> io::Result<bool> {
        wait_for(self.fd, libc::POLLIN, time)
    }

    fn more(&mut self) -> io::Result<()> {
        if self.at > 0 && self.at == self.data.len() {
            self.data.clear();
            self.at = 0;
        }
        if !self.is_ready(0)? {
            if let Some(out) = &self.flushes {
                locked(out).flush()?;
            }
            let time = self.timeout.map_or(-1, |time| time.as_millis() as i32);
            if !self.is_ready(time)? {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        let old = self.data.len();
        self.data.resize(old + PORTION * 2, 0);
        let result = self.file.read(&mut self.data[old..]);
        self.data.truncate(old + *result.as_ref().unwrap_or(&0));
        match result {
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => {
                self.count += count as u64;
                Ok(())
            }
            Err(err)
                if [io::ErrorKind::Interrupted, io::ErrorKind::WouldBlock]
                    .contains(&err.kind()) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn raw(&mut self, len: usize) -> io::Result<&[u8]> {
        while self.data.len() - self.at < len {
            self.more()?;
        }
        self.at += len;
        Ok(&self.data[self.at - len..self.at])
    }

    /// Reads messages until there is some data.
    fn next_data(&mut self) -> io::Result<()> {
        while self.left == 0 {
            let head = self.raw(4)?;
            let head = u32::from_le_bytes(head.try_into().unwrap_or_default());
            let (tag, len) = ((head >> 24) as u8, (head & 0xff_ffff) as usize);
            match tag.checked_sub(tag::BASE) {
                Some(tag::DATA) => self.left = len,
                Some(tag) => {
                    let data = self.raw(len)?.to_vec();
                    if let Some(listener) = &mut self.listener {
                        listener.hear(tag, &data)?;
                    } else {
                        report::from_other(tag, &data);
                    }
                }
                None => return Err(wrong("unexpected tag")),
            }
        }
        Ok(())
    }

    /// Reads some bytes, at most so many. There is at least one.
    pub fn some(&mut self, most: usize) -> io::Result<&[u8]> {
        if self.is_split {
            self.next_data()?;
        }
        if self.at == self.data.len() {
            self.more()?;
        }
        let mut len = most.min(self.data.len() - self.at);
        if self.is_split {
            len = len.min(self.left);
            self.left -= len;
        }
        self.at += len;
        Ok(&self.data[self.at - len..self.at])
    }

    pub fn exact(&mut self, len: usize) -> io::Result<Vec<u8>> {
        // The other side can say anything, so room comes with the data.
        let mut bytes = Vec::with_capacity(len.min(PORTION));
        while bytes.len() < len {
            let part = self.some(len - bytes.len())?;
            bytes.extend(part);
        }
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let bytes = self.exact(N)?;
        bytes.try_into().map_err(|_| wrong("too short"))
    }

    pub fn byte(&mut self) -> io::Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub fn short(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub fn int(&mut self) -> io::Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    pub fn long(&mut self, least: usize) -> io::Result<i64> {
        let first = self.exact(least)?;
        let mut bytes = [0; 9];
        bytes[..least - 1].copy_from_slice(&first[1..]);
        let more = extra(first[0]);
        if least + more > 9 {
            return Err(wrong("a number is too long"));
        }
        let rest = self.exact(more)?;
        bytes[least - 1..least - 1 + more].copy_from_slice(&rest);
        bytes[least - 1 + more] = first[0] & ((1u32 << (8 - more)) - 1) as u8;
        let [number @ .., _] = bytes;
        Ok(i64::from_le_bytes(number))
    }

    pub fn number(&mut self) -> io::Result<i32> {
        let number = self.long(1)?;
        // Negative numbers have four bytes.
        i32::try_from(number)
            .or_else(|_| u32::try_from(number).map(|number| number as i32))
            .map_err(|_| wrong("a number is too large"))
    }

    pub fn index(&mut self) -> io::Result<i32> {
        let mut first = self.byte()?;
        let is_negative = first == 0xff;
        if is_negative {
            first = self.byte()?;
        } else if first == 0 {
            return Ok(DONE);
        }
        let last = match is_negative {
            true => self.index.negative,
            false => self.index.positive,
        };
        let value = if first == 0xfe {
            let [high, low] = self.array()?;
            if high & 0x80 != 0 {
                let [second, third] = self.array()?;
                i32::from_le_bytes([low, second, third, high & 0x7f])
            } else {
                last.wrapping_add(i32::from(high) << 8 | i32::from(low))
            }
        } else {
            last.wrapping_add(first.into())
        };
        if is_negative {
            self.index.negative = value;
            return Ok(value.wrapping_neg());
        }
        self.index.positive = value;
        Ok(value)
    }

    pub fn text(&mut self) -> io::Result<Vec<u8>> {
        let mut len = usize::from(self.byte()?);
        if len & 0x80 != 0 {
            len = (len & 0x7f) << 8 | usize::from(self.byte()?);
        }
        self.exact(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn pair() -> (Out, In) {
        let (one, other) = UnixStream::pair().unwrap();
        (Out::new(one), In::new(other.into()))
    }

    #[test]
    fn numbers_come_back() {
        let (mut out, mut input) = pair();
        let numbers = [
            0,
            1,
            0x7f,
            0x80,
            0x3fff,
            0x4000,
            0x1f_ffff,
            0x0fff_ffff,
            i32::MAX,
            -1,
            -5000,
        ];
        let longs = [
            0,
            1,
            0xff_ffff,
            0x7f_ffff,
            0x80_0000,
            1 << 32,
            1 << 40,
            i64::MAX,
            1_767_225_600,
        ];
        let indexes = [
            0,
            1,
            2,
            255,
            300,
            299,
            40_000,
            40_001,
            DONE,
            5,
            100_000_000,
            7,
            DELETE_STATS,
            8,
        ];
        for number in numbers {
            out.number(number).unwrap();
        }
        for number in longs {
            out.long(number, 3).unwrap();
            out.long(number, 4).unwrap();
        }
        for index in indexes {
            out.index(index).unwrap();
        }
        out.text(&[7; 300]).unwrap();
        out.text(b"short").unwrap();
        out.flush().unwrap();
        for number in numbers {
            assert_eq!(input.number().unwrap(), number);
        }
        for number in longs {
            assert_eq!(
                (input.long(3).unwrap(), input.long(4).unwrap()),
                (number, number)
            );
        }
        for index in indexes {
            assert_eq!(input.index().unwrap(), index);
        }
        assert_eq!(
            (input.text().unwrap(), input.text().unwrap()),
            (vec![7; 300], b"short".to_vec())
        );
    }

    #[test]
    fn bytes_are_those_of_rsync() {
        let bytes = |put: &dyn Fn(&mut Out) -> io::Result<()>| {
            let (mut out, _input) = pair();
            put(&mut out).unwrap();
            out.data
        };
        assert_eq!(bytes(&|out| out.number(0x7f)), [0x7f]);
        assert_eq!(bytes(&|out| out.number(0x80)), [0x80, 0x80]);
        assert_eq!(bytes(&|out| out.number(0x1234)), [0x92, 0x34]);
        assert_eq!(bytes(&|out| out.long(5, 3)), [0, 5, 0]);
        assert_eq!(
            bytes(&|out| out.long(0x6543_2100, 4)),
            [0x65, 0, 0x21, 0x43]
        );
        assert_eq!(bytes(&|out| out.index(0)), [1]);
        assert_eq!(bytes(&|out| out.index(1000)), [0xfe, 3, 0xe9]);
        assert_eq!(bytes(&|out| out.index(DELETE_STATS)), [0xff, 2]);
    }

    #[test]
    fn messages_do_not_disturb_data() {
        struct Heard(Arc<Mutex<Vec<u8>>>);
        impl Listener for Heard {
            fn hear(&mut self, tag: u8, data: &[u8]) -> io::Result<()> {
                locked(&self.0).push(tag);
                locked(&self.0).extend(data);
                Ok(())
            }
        }
        let (mut out, mut input) = pair();
        (out.is_split, input.is_split) = (true, true);
        let heard = Arc::new(Mutex::new(Vec::new()));
        input.listener = Some(Box::new(Heard(heard.clone())));
        out.put(b"ab").unwrap();
        out.message(tag::INFO, b"hi").unwrap();
        out.put(b"cd").unwrap();
        out.flush().unwrap();
        assert_eq!(input.exact(4).unwrap(), b"abcd");
        assert_eq!(*locked(&heard), b"\x02hi");
        drop(out);
        assert_eq!(
            input.byte().unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}
