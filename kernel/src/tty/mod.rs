mod keymap;

use alloc::vec::Vec;
use core::str;

pub use keymap::Layout;
use keymap::{Keyboard, Typed};

use crate::{process::Pid, signal::Signal, sync::spinlock::SpinLock};

static TTY: SpinLock<Option<Tty>> = SpinLock::new(None);
static KEYBOARD: SpinLock<Keyboard> = SpinLock::new(Keyboard::new());
static ARROW_REPEAT: SpinLock<ArrowRepeat> = SpinLock::new(ArrowRepeat::new());

const LEFT_ARROW: &[u8] = b"\x1b[D";
const RIGHT_ARROW: &[u8] = b"\x1b[C";
/// Set in a scancode when the key was released.
const RELEASED: u8 = 0x80;
const ARROW_REPEAT_INITIAL_DELAY_MS: u64 = 180;
const ARROW_REPEAT_INTERVAL_MS: u64 = 45;

pub const TERMIOS_SIZE: usize = 60;
const NCCS: usize = 32;
const VINTR: usize = 0;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VTIME: usize = 5;
const VMIN: usize = 6;
const VSUSP: usize = 10;
const VWERASE: usize = 14;
const ASCII_BS: u8 = 0x08;
const CTRL_U: u8 = 0x15;
const CTRL_W: u8 = 0x17;
const ASCII_DEL: u8 = 0x7f;

const IFLAG_ICRNL: u32 = 0x100;
const OFLAG_OPOST: u32 = 0x1;
const OFLAG_ONLCR: u32 = 0x4;
const CFLAG_CREAD: u32 = 0x80;
const CFLAG_CS8: u32 = 0x30;
const LFLAG_ISIG: u32 = 0x1;
const LFLAG_ICANON: u32 = 0x2;
const LFLAG_ECHO: u32 = 0x8;
const LFLAG_ECHOE: u32 = 0x10;
const LFLAG_ECHOK: u32 = 0x20;
const LFLAG_IEXTEN: u32 = 0x8000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TtyMode {
    Canonical,
    Raw,
}

pub enum ReadOutcome {
    Ready(Vec<u8>),
    WouldBlock,
    WaitUntil(u64),
}

enum TtyEcho {
    Bytes([u8; 2], usize),
    /// Removes characters from the end of the line on the screen.
    Erase(usize),
}

#[derive(Clone, Copy)]
struct TtyWaiter {
    pid: Pid,
    deadline_ms: Option<u64>,
}

/// An arrow key that is held, which repeats faster and faster.
struct ArrowRepeat {
    /// Scancode of the key, or 0 for none.
    scancode: u8,
    typed: Option<Typed>,
    repeats: u8,
    next_ms: u64,
}

impl ArrowRepeat {
    const fn new() -> Self {
        Self {
            scancode: 0,
            typed: None,
            repeats: 0,
            next_ms: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Termios {
    iflag: u32,
    oflag: u32,
    cflag: u32,
    lflag: u32,
    line: u8,
    cc: [u8; NCCS],
    ispeed: u32,
    ospeed: u32,
}

impl Termios {
    const fn default() -> Self {
        let mut cc = [0u8; NCCS];
        cc[VINTR] = 0x03;
        cc[VERASE] = ASCII_DEL;
        cc[VKILL] = CTRL_U;
        cc[VWERASE] = CTRL_W;
        cc[VEOF] = 0x04;
        cc[VMIN] = 1;
        cc[VTIME] = 0;
        cc[VSUSP] = 0x1a;
        Self {
            iflag: IFLAG_ICRNL,
            oflag: OFLAG_OPOST | OFLAG_ONLCR,
            cflag: CFLAG_CREAD | CFLAG_CS8,
            lflag: LFLAG_ISIG
                | LFLAG_ICANON
                | LFLAG_ECHO
                | LFLAG_ECHOE
                | LFLAG_ECHOK
                | LFLAG_IEXTEN,
            line: 0,
            cc,
            ispeed: 38_400,
            ospeed: 38_400,
        }
    }

    fn to_bytes(self) -> [u8; TERMIOS_SIZE] {
        let mut out = [0u8; TERMIOS_SIZE];
        put_u32(&mut out, 0, self.iflag);
        put_u32(&mut out, 4, self.oflag);
        put_u32(&mut out, 8, self.cflag);
        put_u32(&mut out, 12, self.lflag);
        out[16] = self.line;
        out[17..17 + NCCS].copy_from_slice(&self.cc);
        put_u32(&mut out, 52, self.ispeed);
        put_u32(&mut out, 56, self.ospeed);
        out
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < TERMIOS_SIZE {
            return None;
        }
        let mut cc = [0u8; NCCS];
        cc.copy_from_slice(&bytes[17..17 + NCCS]);
        Some(Self {
            iflag: read_u32(bytes, 0),
            oflag: read_u32(bytes, 4),
            cflag: read_u32(bytes, 8),
            lflag: read_u32(bytes, 12),
            line: bytes[16],
            cc,
            ispeed: read_u32(bytes, 52),
            ospeed: read_u32(bytes, 56),
        })
    }
}

pub struct Tty {
    termios: Termios,
    line: Vec<u8>,
    /// Lines committed by a newline that are ready to be consumed by readers.
    ready: Vec<Vec<u8>>,
    eof: bool,
    /// Processes parked inside `read()` waiting for input.
    waiters: Vec<TtyWaiter>,
    raw_first_byte_ms: Option<u64>,
    foreground_pgrp: Pid,
}

impl Tty {
    pub fn new() -> Self {
        Self {
            termios: Termios::default(),
            line: Vec::new(),
            ready: Vec::new(),
            eof: false,
            waiters: Vec::new(),
            raw_first_byte_ms: None,
            foreground_pgrp: 1,
        }
    }

    pub fn set_mode(&mut self, mode: TtyMode) {
        match mode {
            TtyMode::Canonical => {
                self.termios.lflag |= LFLAG_ISIG | LFLAG_ICANON | LFLAG_ECHO;
                self.termios.cc[VMIN] = 1;
                self.termios.cc[VTIME] = 0;
            }
            TtyMode::Raw => {
                self.termios.lflag &= !(LFLAG_ISIG | LFLAG_ICANON | LFLAG_ECHO | LFLAG_IEXTEN);
                self.termios.iflag &= !IFLAG_ICRNL;
                self.termios.oflag &= !OFLAG_OPOST;
                self.termios.cc[VMIN] = 1;
                self.termios.cc[VTIME] = 0;
            }
        }
    }

    /// How many bytes a control character removes from the end of the line.
    fn erased_len(&self, byte: u8) -> Option<usize> {
        if !self.canonical_enabled() {
            return None;
        }
        let line = &self.line;
        let kept = if self.is_erase_byte(byte) {
            start_of_last_char(line)
        } else if self.control_char(VKILL) == Some(byte) {
            0
        } else if self.control_char(VWERASE) == Some(byte) {
            let is_space = |byte: &u8| *byte == b' ' || *byte == b'\t';
            let word_end = line.iter().rposition(|byte| !is_space(byte));
            word_end.map_or(0, |end| {
                line[..end]
                    .iter()
                    .rposition(is_space)
                    .map_or(0, |space| space + 1)
            })
        } else {
            return None;
        };
        Some(line.len() - kept)
    }

    /// Enter arrives as a carriage return, and programs expect a newline.
    fn translate(&self, byte: u8) -> u8 {
        if byte == b'\r' && self.termios.iflag & IFLAG_ICRNL != 0 {
            b'\n'
        } else {
            byte
        }
    }

    pub fn input(&mut self, byte: u8) -> Option<Signal> {
        let byte = self.translate(byte);
        if self.signal_chars_enabled() {
            if self.control_char(VINTR) == Some(byte) {
                return Some(Signal::Int);
            }
            if self.control_char(VSUSP) == Some(byte) {
                return Some(Signal::Tstp);
            }
        }
        if !self.canonical_enabled() {
            if self.line.is_empty() {
                self.raw_first_byte_ms = Some(crate::time::uptime_millis());
            }
            self.line.push(byte);
            return None;
        }
        if let Some(erased) = self.erased_len(byte) {
            self.line.truncate(self.line.len() - erased);
            return None;
        }
        match byte {
            byte if self.control_char(VEOF) == Some(byte) => {
                self.eof = true;
                None
            }
            b'\n' => {
                let mut line = core::mem::take(&mut self.line);
                line.push(b'\n');
                self.ready.push(line);
                None
            }
            byte => {
                self.line.push(byte);
                None
            }
        }
    }

    fn pending_line(&self) -> Option<&[u8]> {
        self.ready.last().map(|v| v.as_slice())
    }

    pub fn read_available(&mut self) -> Option<Vec<u8>> {
        self.read_available_limited(usize::MAX)
    }

    fn read_available_limited(&mut self, max_len: usize) -> Option<Vec<u8>> {
        self.read_available_at(crate::time::uptime_millis(), false, max_len)
    }

    fn read_available_at(
        &mut self,
        now_ms: u64,
        timeout_expired: bool,
        max_len: usize,
    ) -> Option<Vec<u8>> {
        if max_len == 0 {
            return Some(Vec::new());
        }
        if !self.canonical_enabled() {
            let min = self.termios.cc[VMIN] as usize;
            let time_ds = self.termios.cc[VTIME] as u64;
            if self.line.is_empty() {
                return if min == 0 && (time_ds == 0 || timeout_expired) {
                    Some(Vec::new())
                } else {
                    None
                };
            }
            let interbyte_expired = time_ds != 0
                && self
                    .raw_first_byte_ms
                    .map(|first| now_ms >= first.saturating_add(time_ds.saturating_mul(100)))
                    .unwrap_or(false);
            if min != 0 && self.line.len() < min && !interbyte_expired {
                return None;
            }
            let out = drain_prefix(&mut self.line, max_len);
            if self.line.is_empty() {
                self.raw_first_byte_ms = None;
            }
            return Some(out);
        }
        if !self.ready.is_empty() {
            let out = drain_prefix(&mut self.ready[0], max_len);
            if self.ready[0].is_empty() {
                self.ready.remove(0);
            }
            return Some(out);
        }
        if self.eof {
            self.eof = false;
            return Some(Vec::new());
        }
        // Legacy single-line buffer fallback (canonical text without newline).
        if let Some(newline) = self.line.iter().position(|byte| *byte == b'\n') {
            let count = (newline + 1).min(max_len);
            let mut line: Vec<u8> = self.line.drain(..count).collect();
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            return Some(line);
        }
        None
    }

    fn canonical_enabled(&self) -> bool {
        self.termios.lflag & LFLAG_ICANON != 0
    }

    fn signal_chars_enabled(&self) -> bool {
        self.termios.lflag & LFLAG_ISIG != 0
    }

    fn echo_enabled(&self) -> bool {
        self.termios.lflag & LFLAG_ECHO != 0
    }

    fn erase_echo_enabled(&self) -> bool {
        self.termios.lflag & LFLAG_ECHOE != 0
    }

    fn control_char(&self, index: usize) -> Option<u8> {
        let byte = self.termios.cc.get(index).copied().unwrap_or(0);
        if byte == 0 { None } else { Some(byte) }
    }

    fn is_erase_byte(&self, byte: u8) -> bool {
        self.control_char(VERASE) == Some(byte) || byte == ASCII_BS || byte == ASCII_DEL
    }

    fn termios(&self) -> Termios {
        self.termios
    }

    fn set_termios(&mut self, termios: Termios) {
        let was_canonical = self.canonical_enabled();
        self.termios = termios;
        // Input that arrived before the switch stays readable after it.
        if was_canonical && !self.canonical_enabled() {
            let mut typed = self.ready.concat();
            self.ready.clear();
            typed.append(&mut self.line);
            self.line = typed;
        } else if !was_canonical && self.canonical_enabled() {
            while let Some(end) = self.line.iter().position(|byte| *byte == b'\n') {
                let line = drain_prefix(&mut self.line, end + 1);
                self.ready.push(line);
            }
        }
        if self.canonical_enabled() || self.line.is_empty() {
            self.raw_first_byte_ms = None;
        } else if self.raw_first_byte_ms.is_none() {
            self.raw_first_byte_ms = Some(crate::time::uptime_millis());
        }
    }

    fn park(&mut self, pid: Pid, deadline_ms: Option<u64>) {
        if let Some(waiter) = self.waiters.iter_mut().find(|waiter| waiter.pid == pid) {
            waiter.deadline_ms = deadline_ms;
        } else {
            self.waiters.push(TtyWaiter { pid, deadline_ms });
        }
    }

    fn drain_waiters(&mut self) -> Vec<Pid> {
        core::mem::take(&mut self.waiters)
            .into_iter()
            .map(|waiter| waiter.pid)
            .collect()
    }

    fn expired_waiter(&mut self, pid: Pid, now_ms: u64) -> bool {
        let Some(index) = self.waiters.iter().position(|waiter| {
            waiter.pid == pid
                && waiter
                    .deadline_ms
                    .is_some_and(|deadline| now_ms >= deadline)
        }) else {
            return false;
        };
        self.waiters.swap_remove(index);
        true
    }

    fn clear_waiter(&mut self, pid: Pid) {
        if let Some(index) = self.waiters.iter().position(|waiter| waiter.pid == pid) {
            self.waiters.swap_remove(index);
        }
    }

    fn read_deadline_ms(&self, now_ms: u64) -> Option<u64> {
        if self.canonical_enabled() {
            return None;
        }
        let min = self.termios.cc[VMIN] as usize;
        let time_ds = self.termios.cc[VTIME] as u64;
        if time_ds == 0 {
            return None;
        }
        let timeout_ms = time_ds.saturating_mul(100);
        if self.line.is_empty() {
            return (min == 0).then_some(now_ms.saturating_add(timeout_ms));
        }
        if min != 0 && self.line.len() < min {
            return self
                .raw_first_byte_ms
                .map(|first| first.saturating_add(timeout_ms));
        }
        None
    }

    fn has_data(&self) -> bool {
        if self.canonical_enabled() {
            !self.ready.is_empty() || self.eof
        } else {
            let min = self.termios.cc[VMIN] as usize;
            !self.line.is_empty() && (min == 0 || self.line.len() >= min)
        }
    }

    fn foreground_pgrp(&self) -> Pid {
        self.foreground_pgrp
    }

    fn set_foreground_pgrp(&mut self, pgrp: Pid) {
        self.foreground_pgrp = pgrp;
    }
}

fn drain_prefix(bytes: &mut Vec<u8>, max_len: usize) -> Vec<u8> {
    let count = bytes.len().min(max_len);
    bytes.drain(..count).collect()
}

pub fn init() {
    *TTY.lock() = Some(Tty::new());
    self_test();
}

pub fn input_scancode(scancode: u8) {
    let layout = Layout::current();
    let typed = KEYBOARD.lock().scancode(scancode, layout);
    if scancode & RELEASED != 0 {
        let mut repeat = ARROW_REPEAT.lock();
        if repeat.scancode == scancode & !RELEASED {
            *repeat = ArrowRepeat::new();
        }
    }
    let Some(typed) = typed else {
        return;
    };
    if start_repeat(scancode, typed, crate::time::uptime_millis()) {
        input_bytes(typed.as_bytes());
    }
}

/// Input from a terminal on the serial port.
pub fn input_serial(bytes: &[u8]) {
    input_bytes(bytes);
}

pub fn poll_key_repeats() {
    let raw_mode = {
        let guard = TTY.lock();
        guard
            .as_ref()
            .map(|tty| !tty.canonical_enabled())
            .unwrap_or(false)
    };
    let Some((typed, repeat)) = arrow_repeat_due(crate::time::uptime_millis(), raw_mode) else {
        return;
    };
    for _ in 0..repeat {
        input_bytes(typed.as_bytes());
    }
}

fn input_bytes(bytes: &[u8]) {
    for &byte in bytes {
        input_byte(byte);
    }
}

fn input_byte(byte: u8) {
    let (waiters, signal_target, echo) = {
        let mut guard = TTY.lock();
        let tty = guard.as_mut().expect("TTY used before initialization");
        let echo = tty_echo_for_input(tty, byte);
        if let Some(signal) = tty.input(byte) {
            (Vec::new(), Some((tty.foreground_pgrp(), signal)), None)
        } else {
            let ends_line = tty.translate(byte) == b'\n' && tty.canonical_enabled();
            // What is typed without an echo is secret.
            if ends_line && tty.echo_enabled() && logs_input() {
                let line = tty.pending_line().unwrap_or(&[]);
                let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
                match str::from_utf8(trimmed) {
                    Ok(text) => crate::serial_println!("TTY canonical line ready: {}", text),
                    Err(_) => crate::serial_println!("TTY canonical line ready: <binary>"),
                }
            }

            let waiters = if tty.has_data() {
                tty.drain_waiters()
            } else {
                Vec::new()
            };
            (waiters, None, echo)
        }
    };

    match echo {
        Some(TtyEcho::Bytes(bytes, len)) => crate::log::write_bytes(&bytes[..len]),
        Some(TtyEcho::Erase(count)) => {
            for _ in 0..count {
                crate::log::write_str("\x08 \x08");
            }
        }
        None => {}
    }

    if let Some((pgrp, signal)) = signal_target {
        crate::serial_println!(
            "TTY delivered signal {} to foreground pgrp {}.",
            signal.number(),
            pgrp
        );
        crate::process::signal_pgrp(pgrp, signal.default_status());
        return;
    }

    for pid in waiters {
        crate::process::wake_io_waiters_for(pid);
    }
}

/// Where the last character of a line begins.
fn start_of_last_char(line: &[u8]) -> usize {
    line.iter()
        .rposition(|byte| !is_continuation(*byte))
        .unwrap_or(0)
}

/// Whether a byte belongs to the character before it, in UTF-8.
fn is_continuation(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

/// Whether to copy all input to the serial log, for tests that need to see it.
pub fn logs_input() -> bool {
    crate::boot_config::value("log") == Some("input")
}

fn tty_echo_for_input(tty: &Tty, byte: u8) -> Option<TtyEcho> {
    if !tty.echo_enabled() {
        return None;
    }
    let byte = tty.translate(byte);
    if tty.signal_chars_enabled()
        && (tty.control_char(VINTR) == Some(byte) || tty.control_char(VSUSP) == Some(byte))
    {
        return Some(TtyEcho::Bytes([b'^', byte ^ 0x40], 2));
    }
    if tty.canonical_enabled() && tty.control_char(VEOF) == Some(byte) {
        return None;
    }
    if let Some(erased) = tty.erased_len(byte) {
        let erased = &tty.line[tty.line.len() - erased..];
        let count = erased.iter().filter(|byte| !is_continuation(**byte));
        return tty
            .erase_echo_enabled()
            .then_some(TtyEcho::Erase(count.count()));
    }
    match byte {
        b'\n' | b'\t' | 0x20..=0x7e | 0x80.. => Some(TtyEcho::Bytes([byte, 0], 1)),
        _ => None,
    }
}

/// Compatibility shim for callers that read bytes synchronously. Returns 0 when
/// no full line is ready (callers should fall back to parking via
/// [`park_current`] + the syscall yield mechanism).
pub fn read(output: &mut [u8]) -> usize {
    let line = {
        let mut guard = TTY.lock();
        let tty = guard.as_mut().expect("TTY used before initialization");
        tty.read_available_limited(output.len())
    };
    let Some(line) = line else {
        return 0;
    };
    output[..line.len()].copy_from_slice(&line);
    line.len()
}

pub fn try_read_for_current(max_len: usize) -> ReadOutcome {
    let now_ms = crate::time::uptime_millis();
    let pid = crate::process::current_pid();
    let mut guard = TTY.lock();
    let tty = guard.as_mut().expect("TTY used before initialization");
    let timeout_expired = pid
        .map(|pid| tty.expired_waiter(pid, now_ms))
        .unwrap_or(false);
    if let Some(line) = tty.read_available_at(now_ms, timeout_expired, max_len) {
        if let Some(pid) = pid {
            tty.clear_waiter(pid);
        }
        return ReadOutcome::Ready(line);
    }
    match tty.read_deadline_ms(now_ms) {
        Some(deadline_ms) => ReadOutcome::WaitUntil(deadline_ms),
        None => ReadOutcome::WouldBlock,
    }
}

pub fn termios_bytes() -> [u8; TERMIOS_SIZE] {
    let guard = TTY.lock();
    guard
        .as_ref()
        .expect("TTY used before initialization")
        .termios()
        .to_bytes()
}

pub fn default_termios_bytes() -> [u8; TERMIOS_SIZE] {
    Termios::default().to_bytes()
}

pub fn set_termios_bytes(bytes: &[u8]) -> Result<(), ()> {
    let termios = Termios::from_bytes(bytes).ok_or(())?;
    let mut guard = TTY.lock();
    let tty = guard.as_mut().expect("TTY used before initialization");
    tty.set_termios(termios);
    Ok(())
}

pub fn has_data() -> bool {
    let guard = TTY.lock();
    guard.as_ref().map(|tty| tty.has_data()).unwrap_or(false)
}

/// Park the current process on the TTY wait-queue.
pub fn park_current() {
    park_current_until(None);
}

pub fn park_current_until(deadline_ms: Option<u64>) {
    let Some(pid) = crate::process::current_pid() else {
        return;
    };
    {
        let mut guard = TTY.lock();
        let tty = guard.as_mut().expect("TTY used before initialization");
        tty.park(pid, deadline_ms);
    }
    match deadline_ms {
        Some(deadline_ms) => {
            crate::process::block_current(crate::process::BlockReason::WaitIoUntil(deadline_ms))
        }
        None => crate::process::block_current(crate::process::BlockReason::WaitIo),
    }
}

pub fn foreground_pgrp() -> Pid {
    let guard = TTY.lock();
    guard.as_ref().map(|tty| tty.foreground_pgrp()).unwrap_or(1)
}

pub fn set_foreground_pgrp(pgrp: Pid) {
    let mut guard = TTY.lock();
    let tty = guard.as_mut().expect("TTY used before initialization");
    tty.set_foreground_pgrp(pgrp);
}

/// `kbd=` or `keyboard=` on the kernel command line choose the first layout.
pub fn configure_keyboard_layout() {
    let name = crate::boot_config::value("kbd").or_else(|| crate::boot_config::value("keyboard"));
    match name.map(|name| (name, Layout::from_name(name))) {
        Some((_, Some(layout))) => layout.select(),
        Some((name, None)) => crate::println!("WARNING: unknown keyboard layout {}.", name),
        None => {}
    }
    crate::println!("Keyboard layout: {}.", Layout::current().name());
}

/// Remembers an arrow key to repeat it. Returns false if it is held already, so
/// that the repetition of the keyboard itself is not added.
fn start_repeat(scancode: u8, typed: Typed, now_ms: u64) -> bool {
    let mut state = ARROW_REPEAT.lock();
    if !matches!(typed.as_bytes(), LEFT_ARROW | RIGHT_ARROW) {
        *state = ArrowRepeat::new();
        return true;
    }
    if state.typed == Some(typed) {
        return false;
    }
    *state = ArrowRepeat {
        scancode,
        typed: Some(typed),
        repeats: 0,
        next_ms: now_ms.saturating_add(ARROW_REPEAT_INITIAL_DELAY_MS),
    };
    true
}

fn arrow_repeat_due(now_ms: u64, raw_mode: bool) -> Option<(Typed, usize)> {
    if !raw_mode {
        return None;
    }
    let mut state = ARROW_REPEAT.lock();
    let typed = state.typed.filter(|_| now_ms >= state.next_ms)?;
    state.repeats = state.repeats.saturating_add(1).min(20);
    state.next_ms = now_ms.saturating_add(ARROW_REPEAT_INTERVAL_MS);
    let repeat = match state.repeats {
        0..=2 => 1,
        3..=5 => 2,
        6..=9 => 3,
        _ => 4,
    };
    Some((typed, repeat))
}

fn self_test() {
    let mut tty = Tty::new();
    if tty.termios.cc[VERASE] != ASCII_DEL {
        panic!("tty erase default self-test failed");
    }
    tty.input(b'a');
    tty.input(b'b');
    tty.input(ASCII_BS);
    tty.input(b'c');
    tty.input(ASCII_DEL);
    tty.input(b'd');
    tty.input(b'\n');
    let line = tty.read_available().expect("tty canonical read failed");
    if line != b"ad\n" && line != b"ad" {
        panic!("tty backspace self-test failed");
    }
    tty.input(b'p');
    tty.input(b'a');
    tty.input(b's');
    tty.input(b's');
    tty.input(b'\n');
    if tty.read_available_limited(1) != Some(alloc::vec![b'p'])
        || tty.read_available_limited(2) != Some(alloc::vec![b'a', b's'])
        || tty.read_available_limited(8) != Some(alloc::vec![b's', b'\n'])
    {
        panic!("tty partial canonical read self-test failed");
    }
    let canonical = tty.termios();
    let mut raw = canonical;
    raw.lflag &= !LFLAG_ICANON;
    b"one\ntwo".iter().for_each(|byte| {
        tty.input(*byte);
    });
    tty.set_termios(raw);
    if tty.read_available_limited(2) != Some(b"on".to_vec()) {
        panic!("tty type-ahead self-test failed");
    }
    tty.set_termios(canonical);
    if tty.read_available() != Some(b"e\n".to_vec()) || tty.read_available().is_some() {
        panic!("tty type-ahead self-test failed");
    }
    tty.line.clear();
    if tty.input(0x03) != Some(Signal::Int) {
        panic!("tty ctrl-c self-test failed");
    }
    "un café año".bytes().for_each(|byte| {
        tty.input(byte);
    });
    [
        ASCII_DEL, ASCII_DEL, CTRL_W, ASCII_DEL, ASCII_DEL, b'e', b'\r',
    ]
    .iter()
    .for_each(|byte| {
        tty.input(*byte);
    });
    if tty.read_available() != Some(b"un cafe\n".to_vec()) {
        panic!("tty UTF-8 editing self-test failed");
    }
    if !keymap::self_test() {
        panic!("tty keymap self-test failed");
    }
    let mut keyboard = Keyboard::new();
    keyboard.scancode(0xe0, Layout::Us);
    let arrow = keyboard.scancode(0x4b, Layout::Us);
    let Some(arrow) = arrow.filter(|arrow| start_repeat(0x4b, *arrow, 1000)) else {
        panic!("tty arrow self-test failed");
    };
    let due = 1000 + ARROW_REPEAT_INITIAL_DELAY_MS;
    let is_steady = !start_repeat(0x4b, arrow, 1001)
        && arrow_repeat_due(due - 1, true).is_none()
        && arrow_repeat_due(due, true) == Some((arrow, 1));
    let faster = (1..6).filter_map(|count| {
        arrow_repeat_due(due + count * ARROW_REPEAT_INTERVAL_MS, true).map(|due| due.1)
    });
    if !is_steady || faster.max() < Some(2) {
        panic!("tty arrow repeat self-test failed");
    }
    *ARROW_REPEAT.lock() = ArrowRepeat::new();
    tty.input(0x04);
    if tty.read_available() != Some(Vec::new()) {
        panic!("tty ctrl-d self-test failed");
    }
    tty.set_mode(TtyMode::Raw);
    tty.input(0x7f);
    tty.input(0x04);
    if tty.read_available() != Some(alloc::vec![0x7f, 0x04]) {
        panic!("tty raw read self-test failed");
    }
    tty.set_mode(TtyMode::Canonical);
    crate::println!("TTY self-test passed.");
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
