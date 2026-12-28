//! What happens between a keyboard and a program, the same for the console and for
//! pseudoterminals: lines that can be edited, echo, and keys that send signals.

use alloc::{collections::VecDeque, vec::Vec};

use crate::{fs::pipe, process::Pid, signal::Signal};

/// The settings as `struct termios2` of Linux. The C libraries have larger ones of their own.
pub const TERMIOS_SIZE: usize = 44;
/// How much of it `struct termios` has, which is everything but the speeds as numbers.
pub const OLD_TERMIOS_SIZE: usize = 36;
/// Rows, columns, and the size in pixels.
pub const WINDOW_SIZE: usize = 8;
/// Most bytes in the line that is being typed, and in those that wait for a reader.
const CAPACITY: usize = 4096;
const NCCS: usize = 19;

const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VTIME: usize = 5;
const VMIN: usize = 6;
const VSTART: usize = 8;
const VSTOP: usize = 9;
const VSUSP: usize = 10;
const VEOL: usize = 11;
const VREPRINT: usize = 12;
const VDISCARD: usize = 13;
const VWERASE: usize = 14;
const VLNEXT: usize = 15;
const VEOL2: usize = 16;

const INLCR: u32 = 0x40;
const IGNCR: u32 = 0x80;
const ICRNL: u32 = 0x100;
const IXON: u32 = 0x400;
const IXANY: u32 = 0x800;
const OPOST: u32 = 0x1;
const ONLCR: u32 = 0x4;
const CREAD: u32 = 0x80;
const CS8: u32 = 0x30;
/// The speed as a code: an index in `SPEEDS`, or in `HIGH_SPEEDS` with `HIGH_SPEED`.
const CBAUD: u32 = 0x100f;
const HIGH_SPEED: u32 = 0x1000;
const B38400: u32 = 0xf;
const SPEEDS: [u32; 16] = [
    0, 50, 75, 110, 134, 150, 200, 300, 600, 1200, 1800, 2400, 4800, 9600, 19_200, 38_400,
];
/// The first one stands for any other speed.
const HIGH_SPEEDS: [Option<u32>; 16] = [
    None,
    Some(57_600),
    Some(115_200),
    Some(230_400),
    Some(460_800),
    Some(500_000),
    Some(576_000),
    Some(921_600),
    Some(1_000_000),
    Some(1_152_000),
    Some(1_500_000),
    Some(2_000_000),
    Some(2_500_000),
    Some(3_000_000),
    Some(3_500_000),
    Some(4_000_000),
];
const ISIG: u32 = 0x1;
const ICANON: u32 = 0x2;
const ECHO: u32 = 0x8;
const ECHOE: u32 = 0x10;
const ECHOK: u32 = 0x20;
const ECHONL: u32 = 0x40;
const NOFLSH: u32 = 0x80;
const TOSTOP: u32 = 0x100;
const ECHOCTL: u32 = 0x200;
const ECHOKE: u32 = 0x800;
const IEXTEN: u32 = 0x8000;

const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7f;

#[derive(Clone, Copy)]
struct Settings {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    line: u8,
    keys: [u8; NCCS],
    input_speed: u32,
    output_speed: u32,
}

impl Settings {
    const fn new() -> Self {
        const SPEED: u32 = 38_400;
        const fn ctrl(letter: u8) -> u8 {
            letter & 0x1f
        }
        let mut keys = [0; NCCS];
        keys[VINTR] = ctrl(b'C');
        keys[VQUIT] = ctrl(b'\\');
        keys[VERASE] = DELETE;
        keys[VKILL] = ctrl(b'U');
        keys[VEOF] = ctrl(b'D');
        keys[VMIN] = 1;
        keys[VSTART] = ctrl(b'Q');
        keys[VSTOP] = ctrl(b'S');
        keys[VSUSP] = ctrl(b'Z');
        keys[VREPRINT] = ctrl(b'R');
        keys[VDISCARD] = ctrl(b'O');
        keys[VWERASE] = ctrl(b'W');
        keys[VLNEXT] = ctrl(b'V');
        Self {
            iflag: ICRNL | IXON,
            oflag: OPOST | ONLCR,
            cflag: CREAD | CS8 | B38400,
            lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            keys,
            input_speed: SPEED,
            output_speed: SPEED,
        }
    }

    fn to_bytes(self) -> [u8; TERMIOS_SIZE] {
        let mut out = [0; TERMIOS_SIZE];
        let numbers = [
            (0, self.iflag),
            (4, self.oflag),
            (8, self.cflag),
            (12, self.lflag),
            (36, self.input_speed),
            (40, self.output_speed),
        ];
        for (at, number) in numbers {
            out[at..at + 4].copy_from_slice(&number.to_le_bytes());
        }
        out[16] = self.line;
        out[17..17 + NCCS].copy_from_slice(&self.keys);
        out
    }

    fn from_bytes(bytes: &[u8; TERMIOS_SIZE]) -> Self {
        let number = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let mut keys = [0; NCCS];
        keys.copy_from_slice(&bytes[17..17 + NCCS]);
        let cflag = number(8);
        let code = (cflag & CBAUD & !HIGH_SPEED) as usize;
        let speed = if cflag & HIGH_SPEED == 0 {
            Some(SPEEDS[code])
        } else {
            HIGH_SPEEDS[code]
        };
        Self {
            iflag: number(0),
            oflag: number(4),
            cflag,
            lflag: number(12),
            line: bytes[16],
            keys,
            input_speed: speed.unwrap_or(number(36)),
            output_speed: speed.unwrap_or(number(40)),
        }
    }
}

/// What became of a key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input {
    Taken,
    /// There is no room until a program has read something.
    Full,
    /// For the group in the foreground.
    Signal(Signal),
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReadOutcome {
    Ready(Vec<u8>),
    WouldBlock,
    /// Nothing yet, but at this time, in milliseconds, the call is over.
    WaitUntil(u64),
}

pub struct Discipline {
    settings: Settings,
    pub window: [u8; WINDOW_SIZE],
    /// The session whose terminal this is, and its group that may use it.
    pub session: Option<Pid>,
    pub foreground: Option<Pid>,
    /// The line that is being typed.
    line: Vec<u8>,
    /// Input that programs may read.
    ready: VecDeque<u8>,
    /// With lines: how long those in `ready` are. An empty one is an end of input.
    lines: VecDeque<usize>,
    /// The next key is only a character, whatever it means otherwise.
    is_literal: bool,
    /// Whether output waits because of a key, or because of a program.
    is_held_by_key: bool,
    is_held_by_program: bool,
    last_input_ms: u64,
}

impl Discipline {
    pub fn new(rows: u16, columns: u16) -> Self {
        let mut window = [0; WINDOW_SIZE];
        window[..2].copy_from_slice(&rows.to_le_bytes());
        window[2..4].copy_from_slice(&columns.to_le_bytes());
        Self {
            settings: Settings::new(),
            window,
            session: None,
            foreground: None,
            // Keys arrive in interrupts, where it is better not to need memory.
            line: Vec::with_capacity(CAPACITY),
            ready: VecDeque::with_capacity(CAPACITY),
            lines: VecDeque::with_capacity(64),
            is_literal: false,
            is_held_by_key: false,
            is_held_by_program: false,
            last_input_ms: 0,
        }
    }

    pub fn set_size(&mut self, rows: u16, columns: u16) {
        self.window[..2].copy_from_slice(&rows.to_le_bytes());
        self.window[2..4].copy_from_slice(&columns.to_le_bytes());
    }

    /// The size of the screen in pixels, for programs that ask.
    pub fn set_pixels(&mut self, width: u16, height: u16) {
        self.window[4..6].copy_from_slice(&width.to_le_bytes());
        self.window[6..].copy_from_slice(&height.to_le_bytes());
    }

    pub fn termios(&self) -> [u8; TERMIOS_SIZE] {
        self.settings.to_bytes()
    }

    /// Input that is already there stays readable.
    pub fn set_termios(&mut self, bytes: &[u8; TERMIOS_SIZE]) {
        let had_lines = self.has_lines();
        self.settings = Settings::from_bytes(bytes);
        if self.settings.iflag & IXON == 0 {
            self.is_held_by_key = false;
        }
        if had_lines && !self.has_lines() {
            self.lines.clear();
            self.ready.extend(self.line.drain(..));
        } else if !had_lines && self.has_lines() {
            let typed: Vec<u8> = self.ready.drain(..).collect();
            self.line.clear();
            for part in typed.split_inclusive(|byte| *byte == b'\n') {
                self.line.extend(part);
                if part.ends_with(b"\n") {
                    self.finish_line();
                }
            }
            // The end of the line must still fit.
            self.line.truncate(CAPACITY - 1);
        }
    }

    /// Whether output has to wait, after Ctrl+S or `tcflow`.
    pub fn is_held(&self) -> bool {
        self.is_held_by_key || self.is_held_by_program
    }

    pub fn hold(&mut self, is_held: bool) {
        self.is_held_by_program = is_held;
    }

    /// The byte that tells the other end to stop sending, or to go on.
    pub fn flow_key(&self, stops: bool) -> u8 {
        self.settings.keys[if stops { VSTOP } else { VSTART }]
    }

    fn does(&self, flag: u32) -> bool {
        self.settings.lflag & flag != 0
    }

    pub fn has_lines(&self) -> bool {
        self.does(ICANON)
    }

    pub fn echoes(&self) -> bool {
        self.does(ECHO)
    }

    /// Whether groups in the background may not even write.
    pub fn stops_output(&self) -> bool {
        self.does(TOSTOP)
    }

    /// Whether a carriage return has to go before each newline of the output.
    pub fn adds_returns(&self) -> bool {
        self.settings.oflag & (OPOST | ONLCR) == OPOST | ONLCR
    }

    fn is_key(&self, byte: u8, key: usize) -> bool {
        byte != 0 && self.settings.keys[key] == byte
    }

    /// Takes a key. `echo` gets what to show for it.
    pub fn input(&mut self, byte: u8, mut echo: impl FnMut(&[u8])) -> Input {
        self.last_input_ms = crate::time::uptime_millis();
        if core::mem::take(&mut self.is_literal) {
            return self.add(byte, &mut echo);
        }
        let byte = match byte {
            b'\r' if self.settings.iflag & IGNCR != 0 => return Input::Taken,
            b'\r' if self.settings.iflag & ICRNL != 0 => b'\n',
            b'\n' if self.settings.iflag & INLCR != 0 => b'\r',
            byte => byte,
        };
        if self.settings.iflag & IXON != 0 {
            if self.is_key(byte, VSTART) {
                self.is_held_by_key = false;
                return Input::Taken;
            }
            if self.is_key(byte, VSTOP) {
                self.is_held_by_key = true;
                return Input::Taken;
            }
            if self.settings.iflag & IXANY != 0 {
                self.is_held_by_key = false;
            }
        }
        if self.does(ISIG) {
            let signals = [
                (VINTR, Signal::Int),
                (VQUIT, Signal::Quit),
                (VSUSP, Signal::Tstp),
            ];
            let signal = signals.iter().find(|(key, _)| self.is_key(byte, *key));
            if let Some((_, signal)) = signal {
                if !self.does(NOFLSH) {
                    self.flush();
                }
                self.is_held_by_key = false;
                self.show(byte, &mut echo);
                return Input::Signal(*signal);
            }
        }
        if self.does(IEXTEN) && self.is_key(byte, VLNEXT) {
            self.is_literal = true;
            if self.does(ECHO) && self.does(ECHOCTL) {
                echo(b"^\x08");
            }
            return Input::Taken;
        }
        if !self.has_lines() {
            return self.add(byte, &mut echo);
        }
        if let Some(kept) = self.kept_len(byte) {
            self.erase(kept, &mut echo);
            return Input::Taken;
        }
        let is_end = self.is_key(byte, VEOF);
        if is_end || byte == b'\n' || self.is_key(byte, VEOL) || self.is_key(byte, VEOL2) {
            let len = self.line.len() + usize::from(!is_end);
            if self.ready.len() + len > CAPACITY || self.lines.len() == CAPACITY {
                return Input::Full;
            }
            if !is_end {
                self.line.push(byte);
                if byte == b'\n' && self.does(ECHO | ECHONL) {
                    echo(b"\n");
                } else {
                    self.show(byte, &mut echo);
                }
            }
            self.finish_line();
            return Input::Taken;
        }
        self.add(byte, &mut echo)
    }

    /// Adds a character to the line, or to the input if there are no lines.
    fn add(&mut self, byte: u8, echo: &mut impl FnMut(&[u8])) -> Input {
        if self.has_lines() {
            // The end of the line must still fit. Like Linux, forget what is too much.
            if self.line.len() + 1 >= CAPACITY {
                return Input::Taken;
            }
            self.line.push(byte);
        } else {
            if self.ready.len() >= CAPACITY {
                return Input::Full;
            }
            self.ready.push_back(byte);
        }
        self.show(byte, echo);
        Input::Taken
    }

    fn finish_line(&mut self) {
        self.lines.push_back(self.line.len());
        self.ready.extend(self.line.drain(..));
    }

    /// Shows a character. Those that cannot be seen look like `^C`.
    fn show(&self, byte: u8, echo: &mut impl FnMut(&[u8])) {
        if !self.does(ECHO) {
            return;
        }
        if self.is_shown_as_two(byte) {
            echo(&[b'^', byte ^ 0x40]);
        } else {
            echo(&[byte]);
        }
    }

    fn is_shown_as_two(&self, byte: u8) -> bool {
        self.does(ECHOCTL) && byte.is_ascii_control() && !matches!(byte, b'\n' | b'\t')
    }

    /// How much of the line is left after a key that erases something.
    fn kept_len(&self, byte: u8) -> Option<usize> {
        let is_space = |byte: &u8| matches!(byte, b' ' | b'\t');
        let line = &self.line;
        if self.is_key(byte, VERASE) || matches!(byte, BACKSPACE | DELETE) {
            let start = line.iter().rposition(|byte| !is_continuation(*byte));
            Some(start.unwrap_or(0))
        } else if self.is_key(byte, VKILL) {
            Some(0)
        } else if self.does(IEXTEN) && self.is_key(byte, VWERASE) {
            let word_end = line.iter().rposition(|byte| !is_space(byte)).unwrap_or(0);
            let space = line[..word_end].iter().rposition(is_space);
            Some(space.map_or(0, |space| space + 1))
        } else {
            None
        }
    }

    fn erase(&mut self, kept: usize, echo: &mut impl FnMut(&[u8])) {
        if self.does(ECHO) && self.does(ECHOE) {
            for byte in &self.line[kept..] {
                let width = if is_continuation(*byte) {
                    0
                } else if self.is_shown_as_two(*byte) {
                    2
                } else {
                    1
                };
                for _ in 0..width {
                    echo(b"\x08 \x08");
                }
            }
        }
        self.line.truncate(kept);
    }

    /// Forgets the input that nobody has read yet.
    pub fn flush(&mut self) {
        self.line.clear();
        self.ready.clear();
        self.lines.clear();
        self.is_literal = false;
    }

    /// The line that was finished last, if nobody has read it.
    pub fn last_line(&self) -> impl Iterator<Item = u8> + '_ {
        let len = self.lines.back().copied().unwrap_or(0);
        self.ready.range(self.ready.len() - len..).copied()
    }

    /// Number of bytes that a program can read at once.
    pub fn available(&self) -> usize {
        if self.has_lines() {
            self.lines.front().copied().unwrap_or(0)
        } else {
            self.ready.len()
        }
    }

    pub fn has_input(&self) -> bool {
        if self.has_lines() {
            return !self.lines.is_empty();
        }
        // With a time limit, the first byte is already worth a call.
        let minimum = match self.settings.keys[VTIME] {
            0 => usize::from(self.settings.keys[VMIN]).max(1),
            _ => 1,
        };
        self.ready.len() >= minimum
    }

    pub fn has_room(&self) -> bool {
        // With lines, the end of the one that is being typed has to fit as well.
        let line = if self.has_lines() { self.line.len() } else { 0 };
        self.ready.len() + line < CAPACITY && self.lines.len() < CAPACITY
    }

    /// Reads for a call that began at `start`. Both times are in milliseconds.
    pub fn read(&mut self, len: usize, start: u64, now: u64) -> ReadOutcome {
        if len == 0 {
            return ReadOutcome::Ready(Vec::new());
        }
        if self.has_lines() {
            let Some(line) = self.lines.front_mut() else {
                return ReadOutcome::WouldBlock;
            };
            let count = len.min(*line);
            *line -= count;
            if *line == 0 {
                self.lines.pop_front();
            }
            return ReadOutcome::Ready(self.take(count));
        }
        let minimum = usize::from(self.settings.keys[VMIN]).min(len);
        let patience = u64::from(self.settings.keys[VTIME]) * 100;
        let count = self.ready.len().min(len);
        if count > 0 && count >= minimum {
            return ReadOutcome::Ready(self.take(count));
        }
        // Without a minimum the time is for the call, and otherwise for the next byte.
        let since = if minimum == 0 {
            start
        } else {
            self.last_input_ms.max(start)
        };
        let is_limited = minimum == 0 || patience > 0 && count > 0;
        if !is_limited {
            ReadOutcome::WouldBlock
        } else if now >= since + patience {
            ReadOutcome::Ready(self.take(count))
        } else {
            ReadOutcome::WaitUntil(since + patience)
        }
    }

    /// Reads what is there, even if it is less than programs asked to wait for.
    pub fn read_now(&mut self, len: usize) -> Vec<u8> {
        let count = self.available().min(len);
        if self.has_lines() || count == 0 {
            return Vec::new();
        }
        self.take(count)
    }

    /// Returns to the settings of a new terminal, for the next session.
    pub fn end_session(&mut self) -> Option<Pid> {
        // The next user does not know what the last one has stopped.
        self.is_held_by_key = false;
        self.is_held_by_program = false;
        self.set_termios(&Settings::new().to_bytes());
        self.session = None;
        self.foreground.take()
    }

    fn take(&mut self, count: usize) -> Vec<u8> {
        let mut output = alloc::vec![0; count];
        pipe::take(&mut self.ready, &mut output);
        output
    }
}

/// Whether a byte belongs to the character before it, in UTF-8.
fn is_continuation(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

pub fn self_test() -> bool {
    fn typed(terminal: &mut Discipline, text: &[u8]) -> Vec<u8> {
        let mut shown = Vec::new();
        for byte in text {
            terminal.input(*byte, |bytes| shown.extend(bytes));
        }
        shown
    }
    fn gets(terminal: &mut Discipline, len: usize, expected: &[u8]) -> bool {
        terminal.read(len, 0, 0) == ReadOutcome::Ready(expected.to_vec())
    }

    let mut terminal = Discipline::new(24, 80);
    let shown = typed(&mut terminal, b"ab\x7fc\r");
    let edits = shown == b"ab\x08 \x08c\n" && gets(&mut terminal, 1, b"a");
    let edits = edits && gets(&mut terminal, 9, b"c\n");

    typed(&mut terminal, "un café año".as_bytes());
    typed(&mut terminal, b"\x7f\x7f\x17\x7f\x7fe\r");
    let edits_words = gets(&mut terminal, 99, b"un cafe\n");

    typed(&mut terminal, b"ab\x04\x04\x16\x03\n");
    let has_ends = gets(&mut terminal, 9, b"ab")
        && gets(&mut terminal, 9, b"")
        && gets(&mut terminal, 9, b"\x03\n")
        && terminal.read(9, 0, 0) == ReadOutcome::WouldBlock;

    typed(&mut terminal, b"lost\nlost");
    let mut shown: Vec<u8> = Vec::new();
    let signals = terminal.input(0x03, |bytes| shown.extend(bytes)) == Input::Signal(Signal::Int)
        && shown == b"^C"
        && !terminal.has_input();

    // Changing the settings keeps what was typed.
    let lines = terminal.termios();
    let mut raw = lines;
    raw[12] &= !(ICANON as u8);
    typed(&mut terminal, b"one\ntwo");
    terminal.set_termios(&raw);
    let keeps = gets(&mut terminal, 2, b"on") && {
        terminal.set_termios(&lines);
        gets(&mut terminal, 9, b"e\n") && !terminal.has_input()
    };
    let keeps = keeps && {
        typed(&mut terminal, b"\n");
        gets(&mut terminal, 9, b"two\n")
    };

    // At least three bytes, or 0.1 s after the last one.
    raw[17 + VMIN] = 3;
    raw[17 + VTIME] = 1;
    terminal.set_termios(&raw);
    let waits = terminal.read(9, 0, 0) == ReadOutcome::WouldBlock;
    typed(&mut terminal, b"x");
    let last = terminal.last_input_ms;
    let waits = waits
        && terminal.read(9, 0, last) == ReadOutcome::WaitUntil(last + 100)
        && terminal.read(9, 0, last + 100) == ReadOutcome::Ready(b"x".to_vec());
    raw[17 + VMIN] = 0;
    terminal.set_termios(&raw);
    let waits = waits
        && terminal.read(9, 50, 60) == ReadOutcome::WaitUntil(150)
        && terminal.read(9, 50, 150) == ReadOutcome::Ready(Vec::new());

    // Neither a long line nor many of them can use up the memory.
    terminal.set_termios(&lines);
    typed(&mut terminal, &[b'x'; CAPACITY + 10]);
    let is_limited = terminal.input(b'\n', |_| ()) == Input::Taken
        && terminal.available() == CAPACITY
        && terminal.input(b'\n', |_| ()) == Input::Full;

    edits && edits_words && has_ends && signals && keeps && waits && is_limited
}
