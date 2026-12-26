//! The last messages of the kernel, for `dmesg`: `/dev/kmsg` and the call `syslog`.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    fs::{FsResult, PollReady, VfsError, special::new_id},
    sched::{self, Event},
    sync::spinlock::{self, SpinLock},
    time,
};

/// How many bytes are kept.
pub const SIZE: usize = 128 * 1024;
/// The longest line. The rest of a longer one becomes another message.
const LONGEST: usize = 992;
/// What is in front of each text: its length, the level, and the time.
const HEAD: usize = 2 + 1 + 8;

/// How urgent messages of the kernel are, as `syslog` counts: 6 is for information.
const USUAL_LEVEL: u8 = 6;
/// Messages of programs are of the user, which is 1 above the three bits of the level.
const USER: u8 = 1 << 3;

struct Log {
    bytes: [u8; SIZE],
    /// Where the oldest message starts, and where the next one will. They only grow, and the
    /// place in `bytes` is what is left after dividing by `SIZE`.
    start: u64,
    end: u64,
    /// The numbers of these messages.
    first: u64,
    next: u64,
    /// Up to where `dmesg --clear` has forgotten them.
    cleared: u64,
    /// The line that is not complete yet.
    line: [u8; LONGEST],
    len: usize,
}

static LOG: SpinLock<Log> = SpinLock::new(Log {
    bytes: [0; SIZE],
    start: 0,
    end: 0,
    first: 0,
    next: 0,
    cleared: 0,
    line: [0; LONGEST],
    len: 0,
});

/// Whether there is something that waiting readers do not know of yet.
static HAS_NEW: AtomicBool = AtomicBool::new(false);
/// What readers wait for, or 0 as long as there was none.
static EVENT: AtomicUsize = AtomicUsize::new(0);

pub struct Message {
    pub level: u8,
    /// In nanoseconds after the start.
    pub time: u64,
    pub text: Vec<u8>,
}

impl Log {
    fn put(&mut self, bytes: impl IntoIterator<Item = u8>) {
        for byte in bytes {
            self.bytes[(self.end % SIZE as u64) as usize] = byte;
            self.end += 1;
        }
    }

    fn get<const N: usize>(&self, at: u64) -> [u8; N] {
        core::array::from_fn(|index| self.bytes[((at + index as u64) % SIZE as u64) as usize])
    }

    fn len_at(&self, at: u64) -> u64 {
        u16::from_le_bytes(self.get(at)).into()
    }

    /// Adds what is before a text of this length, which the caller adds then.
    fn start(&mut self, level: u8, len: usize) {
        let needed = (HEAD + len) as u64;
        while self.end + needed - self.start > SIZE as u64 {
            self.start += HEAD as u64 + self.len_at(self.start);
            self.first += 1;
        }
        self.put((len as u16).to_le_bytes());
        self.put([level]);
        self.put(time::uptime_nanos().to_le_bytes());
        self.next += 1;
    }

    fn end_line(&mut self) {
        let len = core::mem::take(&mut self.len);
        if len > 0 {
            self.start(USUAL_LEVEL, len);
            for index in 0..len {
                self.put([self.line[index]]);
            }
        }
    }

    /// The message at a place, and the place of the next one. `text` has room for it already,
    /// because nothing can be allocated with this lock held.
    fn message(&self, at: u64, mut text: Vec<u8>) -> (Message, u64) {
        let len = self.len_at(at);
        text.clear();
        let from = at + HEAD as u64;
        text.extend((from..from + len).map(|at| self.bytes[(at % SIZE as u64) as usize]));
        let [level] = self.get(at + 2);
        let time = u64::from_le_bytes(self.get(at + 3));
        let message = Message { level, time, text };
        (message, from + len)
    }

    /// Finds a message by its number.
    fn place(&self, number: u64) -> u64 {
        let mut at = self.start;
        for _ in self.first..number.min(self.next) {
            at += HEAD as u64 + self.len_at(at);
        }
        at
    }
}

impl Write for Log {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            if byte == b'\n' {
                self.end_line();
                continue;
            }
            if self.len == LONGEST {
                self.end_line();
            }
            self.line[self.len] = byte;
            self.len += 1;
        }
        Ok(())
    }
}

/// Keeps what the kernel says. This may be called with any lock held, so nobody is woken here.
pub fn keep(args: fmt::Arguments<'_>) {
    if spinlock::is_panicking() {
        return;
    }
    let _ = LOG.lock().write_fmt(args);
    HAS_NEW.store(true, Ordering::Release);
}

/// Wakes those who wait for messages. The thread of the console calls this.
pub fn tell() {
    let id = EVENT.load(Ordering::Acquire);
    if id != 0 && HAS_NEW.swap(false, Ordering::AcqRel) {
        sched::notify(Event::Special(id));
    }
}

/// Space for the text of a message.
fn room() -> FsResult<Vec<u8>> {
    let mut room = Vec::new();
    room.try_reserve_exact(LONGEST)
        .map_err(|_| VfsError::OutOfMemory)?;
    Ok(room)
}

/// Passes on all messages with their times. This is for a kernel that stops, so it takes no memory.
pub fn for_each_kept(mut use_message: impl FnMut(u64, &[u8])) {
    let log = LOG.lock();
    let mut at = log.start;
    let mut text = [0; LONGEST];
    for _ in log.first..log.next {
        let len = (log.len_at(at) as usize).min(LONGEST);
        let from = at + HEAD as u64;
        for (index, byte) in text[..len].iter_mut().enumerate() {
            *byte = log.bytes[((from + index as u64) % SIZE as u64) as usize];
        }
        use_message(u64::from_le_bytes(log.get(at + 3)), &text[..len]);
        at = from + len as u64;
    }
}

/// How many bytes are new since `clear`.
pub fn unread() -> usize {
    let log = LOG.lock();
    (log.end - log.place(log.cleared.max(log.first))) as usize
}

pub fn clear() {
    let mut log = LOG.lock();
    log.cleared = log.next;
}

/// The end of the messages since the last `clear` that fits into so many bytes, as text.
pub fn text(size: usize) -> FsResult<String> {
    let (mut number, mut at, next) = {
        let log = LOG.lock();
        let number = log.cleared.max(log.first);
        (number, log.place(number), log.next)
    };
    let mut lines = Vec::new();
    while number < next {
        let room = room()?;
        let log = LOG.lock();
        if number < log.first {
            (number, at) = (log.first, log.start);
        }
        let (message, after) = log.message(at, room);
        drop(log);
        (number, at) = (number + 1, after);
        let mut line = String::new();
        let (seconds, rest) = (message.time / 1_000_000_000, message.time % 1_000_000_000);
        let text = String::from_utf8_lossy(&message.text);
        let _ = writeln!(
            line,
            "<{}>[{seconds:5}.{:06}] {text}",
            message.level,
            rest / 1000
        );
        lines.push(line);
    }
    let mut left = size;
    let mut from = lines.len();
    while from > 0 && lines[from - 1].len() <= left {
        from -= 1;
        left -= lines[from].len();
    }
    Ok(lines[from..].concat())
}

/// `/dev/kmsg`, opened by somebody. Each read gives one message.
pub struct Reader {
    /// The number of the next message, and its place, which is right as long as it is there.
    next: SpinLock<(u64, u64)>,
    pub id: usize,
}

pub fn open() -> Arc<Reader> {
    let new = new_id();
    let old = EVENT.compare_exchange(0, new, Ordering::AcqRel, Ordering::Acquire);
    let log = LOG.lock();
    Arc::new(Reader {
        next: SpinLock::new((log.first, log.start)),
        id: old.err().unwrap_or(new),
    })
}

impl Reader {
    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        let room = room()?;
        let mut next = self.next.lock();
        let (number, at) = *next;
        let message = {
            let log = LOG.lock();
            if number < log.first {
                // Some are lost, and the reader should know.
                *next = (log.first, log.start);
                return Err(VfsError::BrokenPipe);
            }
            if number >= log.next {
                return Err(VfsError::WouldBlock);
            }
            let (message, after) = log.message(at, room);
            *next = (number + 1, after);
            message
        };
        drop(next);
        let mut line = String::new();
        let micros = message.time / 1000;
        let _ = write!(line, "{},{number},{micros},-;", message.level);
        for char in String::from_utf8_lossy(&message.text).chars() {
            // Nobody can make a message look like two.
            if char.is_control() || char == '\\' {
                let _ = write!(line, "\\x{:02x}", u32::from(char));
            } else {
                line.push(char);
            }
        }
        line.push('\n');
        let output = output
            .get_mut(..line.len())
            .ok_or(VfsError::Invalid)
            .inspect_err(|_| *self.next.lock() = (number, at))?;
        output.copy_from_slice(line.as_bytes());
        Ok(line.len())
    }

    /// Adds a message, which can begin with its level, as in `<4>text`.
    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        if input.len() > LONGEST {
            return Err(VfsError::Invalid);
        }
        let (mut level, mut text) = (USER | 4, input);
        if let Some(rest) = input.strip_prefix(b"<")
            && let Some(end) = rest.iter().position(|byte| *byte == b'>')
            && let Some(number) = str::from_utf8(&rest[..end])
                .ok()
                .and_then(|it| it.parse().ok())
        {
            // Nobody but the kernel can speak for the kernel.
            level = if number < 8 { USER | number } else { number };
            text = &rest[end + 1..];
        }
        let text = text.strip_suffix(b"\n").unwrap_or(text);
        {
            let mut log = LOG.lock();
            log.start(level, text.len());
            log.put(text.iter().copied());
        }
        HAS_NEW.store(true, Ordering::Release);
        tell();
        Ok(input.len())
    }

    /// Goes to the first message, to the first one after `clear`, or behind the last one.
    pub fn seek(&self, offset: i64, whence: u32) -> FsResult<u64> {
        if offset != 0 {
            return Err(VfsError::NotSeekable);
        }
        let mut next = self.next.lock();
        let log = LOG.lock();
        *next = match whence {
            0 => (log.first, log.start),
            2 => (log.next, log.end),
            3 => {
                let number = log.cleared.max(log.first);
                (number, log.place(number))
            }
            _ => return Err(VfsError::Invalid),
        };
        Ok(0)
    }

    pub fn poll(&self) -> PollReady {
        let number = self.next.lock().0;
        PollReady {
            read: number < LOG.lock().next,
            write: true,
            ..PollReady::default()
        }
    }
}
