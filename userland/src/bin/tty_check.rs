//! Checks terminals: editing lines, sessions, and who may use a terminal when.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

#[path = "../keyboards.rs"]
#[allow(dead_code)]
mod keyboards;

use alloc::format;

use core::ptr;
use ristux_userland::{
    checks::{Checks, duration, exited, millis, pipe, print, sleep, spawn, wait},
    installer_support::{cstr, keymap, set_keymap},
    sys,
};

const O_RDWR: i32 = 2;
const O_NOCTTY: i32 = 0o400;
const O_NONBLOCK: i32 = 0o4000;
const F_SETFL: i32 = 4;

const TCGETS: usize = 0x5401;
const TCSETS: usize = 0x5402;
const TCSETSF: usize = 0x5404;
const TCXONC: usize = 0x540a;
const TCFLSH: usize = 0x540b;
const TIOCSCTTY: usize = 0x540e;
const TIOCGPGRP: usize = 0x540f;
const TIOCSPGRP: usize = 0x5410;
const TIOCGWINSZ: usize = 0x5413;
const TIOCSWINSZ: usize = 0x5414;
const FIONREAD: usize = 0x541b;
const TIOCNOTTY: usize = 0x5422;
const TIOCGSID: usize = 0x5429;
const TIOCGPTN: usize = 0x8004_5430;
const TIOCSPTLCK: usize = 0x4004_5431;
const TCGETS2: usize = 0x802c_542a;
const TCSETS2: usize = 0x402c_542b;
const TCSETSF2: usize = 0x402c_542d;

const EPERM: isize = -1;
const ESRCH: isize = -3;
const EIO: isize = -5;
const ENXIO: isize = -6;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENOTTY: isize = -25;

const SIGHUP: u8 = 1;
const SIGINT: u8 = 2;
const SIGQUIT: u8 = 3;
const SIGKILL: u8 = 9;
const SIGCONT: u8 = 18;
const SIGTSTP: u8 = 20;
const SIGTTIN: u8 = 21;
const SIGTTOU: u8 = 22;
const SIGWINCH: u8 = 28;
const IGNORE: usize = 1;

const UNTRACED: i32 = 2;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLHUP: i16 = 0x10;

/// What the kernel of Linux has, while the structure of the C libraries is larger.
const TERMIOS_SIZE: usize = 36;
const CFLAG: usize = 8;
const LFLAG: usize = 12;
const KEYS: usize = 17;
const VTIME: usize = KEYS + 5;
const VMIN: usize = KEYS + 6;
const ICANON: u8 = 2;
const ECHO: u8 = 8;
/// In the second byte of the flags.
const TOSTOP: u8 = 1;

/// Both ends of a pseudoterminal.
struct Terminal {
    master: i32,
    number: u32,
}

impl Terminal {
    fn new() -> Self {
        let master = sys::open(b"/dev/ptmx\0".as_ptr(), O_RDWR | O_NOCTTY, 0) as i32;
        let mut number = 0u32;
        let _ = sys::ioctl(master, TIOCGPTN, &raw mut number as usize);
        let _ = sys::ioctl(master, TIOCSPTLCK, &0u32 as *const u32 as usize);
        Self { master, number }
    }

    fn open(&self, flags: i32) -> i32 {
        let path = format!("/dev/pts/{}\0", self.number);
        sys::open(path.as_ptr(), flags, 0) as i32
    }

    /// Types something.
    fn types(&self, text: &[u8]) -> isize {
        sys::write(self.master, text)
    }

    /// Whether the screen shows exactly this next.
    fn shows(&self, expected: &[u8]) -> bool {
        reads(self.master, expected)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = sys::close(self.master);
    }
}

fn reads(fd: i32, expected: &[u8]) -> bool {
    let mut buffer = [0; 8192];
    let len = sys::read(fd, &mut buffer);
    len == expected.len() as isize && buffer[..expected.len()] == *expected
}

fn read_one(fd: i32) -> isize {
    sys::read(fd, &mut [0])
}

fn number(fd: i32, request: usize) -> isize {
    let mut number = 0i32;
    match sys::ioctl(fd, request, &raw mut number as usize) {
        0 => number as isize,
        err => err,
    }
}

fn set_foreground(fd: i32, group: isize) -> isize {
    sys::ioctl(fd, TIOCSPGRP, &(group as i32) as *const i32 as usize)
}

fn settings(fd: i32) -> [u8; TERMIOS_SIZE] {
    let mut termios = [0; TERMIOS_SIZE];
    let _ = sys::ioctl(fd, TCGETS, termios.as_mut_ptr() as usize);
    termios
}

fn set_settings(fd: i32, request: usize, termios: &[u8; TERMIOS_SIZE]) -> isize {
    sys::ioctl(fd, request, termios.as_ptr() as usize)
}

/// Settings without lines and echo.
fn raw_settings(fd: i32, minimum: u8, tenths: u8) -> [u8; TERMIOS_SIZE] {
    let mut termios = settings(fd);
    termios[LFLAG] &= !(ICANON | ECHO);
    termios[VMIN] = minimum;
    termios[VTIME] = tenths;
    termios
}

fn poll(fd: i32, events: i16, millis: i32) -> i16 {
    let mut entry = sys::PollFd {
        fd,
        events,
        revents: 0,
    };
    let _ = sys::poll(&mut entry, 1, millis);
    entry.revents
}

const fn stopped(signal: u8) -> i32 {
    (signal as i32) << 8 | 0x7f
}

/// Waits up to a second for a signal, which has to be blocked.
fn wait_for_signal(signal: u8) -> isize {
    sys::rt_sigtimedwait(&(1 << (signal - 1)), Some(&duration(1000)))
}

fn block(signals: &[u8]) {
    let mask = signals
        .iter()
        .fold(0, |mask, signal| mask | 1u64 << (signal - 1));
    let _ = sys::rt_sigprocmask(0, &mask, core::ptr::null_mut(), 8);
}

/// Starts a process in a new group of the same session.
fn spawn_group(f: impl FnOnce() -> i32) -> isize {
    let pid = spawn(|| {
        let _ = sys::setpgid(0, 0);
        f()
    });
    let _ = sys::setpgid(pid as usize, pid as usize);
    pid
}

/// Runs `f` as the leader of a new session with a terminal. Its result is 0, or the
/// number of the first thing that is wrong.
fn spawn_session(terminal: &Terminal, f: impl FnOnce(i32) -> i32) -> isize {
    spawn(|| {
        let _ = sys::setsid();
        let slave = terminal.open(O_RDWR);
        let _ = sys::close(terminal.master);
        f(slave)
    })
}

/// The position of the first check that failed, from 1, or 0.
fn first_wrong(results: &[bool]) -> i32 {
    let wrong = results.iter().position(|ok| !ok);
    wrong.map_or(0, |index| index as i32 + 1)
}

fn check_editing(checks: &mut Checks) {
    let terminal = Terminal::new();
    checks.is(
        "nobody has used the slave yet",
        poll(terminal.master, POLLIN | POLLOUT, 0).into(),
        POLLOUT.into(),
    );
    let slave = terminal.open(O_RDWR | O_NOCTTY);
    checks.is("types a line", terminal.types(b"ab\x7fc\r"), 5);
    checks.that("the screen shows it", terminal.shows(b"ab\x08 \x08c\r\n"));
    checks.is("its length", number(slave, FIONREAD), 3);
    checks.that("the program reads it", reads(slave, b"ac\n"));
    let _ = terminal.types(b"two words\x17x\x15y\n");
    checks.that("erases words and lines", reads(slave, b"y\n"));
    let _ = terminal.types(b"end\x04\x04");
    checks.that("ctrl-d ends a line", reads(slave, b"end"));
    checks.that("and alone the input", reads(slave, b""));
    let _ = terminal.types("año\x7f\x7fé\n".as_bytes());
    checks.that("erases whole characters", reads(slave, "aé\n".as_bytes()));
    let _ = terminal.types(b"\x16\x03\x16\x04\n");
    checks.that("ctrl-v takes keys literally", reads(slave, b"\x03\x04\n"));

    let _ = terminal.types(b"first\nsecond\n");
    let mut part = [0; 3];
    let _ = sys::read(slave, &mut part);
    checks.that("reads a part of a line", &part == b"fir");
    checks.that("and then its rest", reads(slave, b"st\n"));
    let _ = sys::ioctl(slave, TCFLSH, 0);
    checks.is("forgets input", poll(slave, POLLIN, 0).into(), 0);
    checks.is("an unknown queue", sys::ioctl(slave, TCFLSH, 9), EINVAL);

    let _ = terminal.types(b"half");
    checks.is("half a line", poll(slave, POLLIN, 0).into(), 0);
    let lines = settings(slave);
    let _ = set_settings(slave, TCSETS, &raw_settings(slave, 1, 0));
    checks.that("is readable without lines", reads(slave, b"half"));
    let _ = terminal.types(b"gone");
    let _ = set_settings(slave, TCSETSF, &lines);
    let _ = terminal.types(b"kept\n");
    checks.that("TCSETSF forgets the input", reads(slave, b"kept\n"));

    let _ = sys::fcntl(slave, F_SETFL, (O_RDWR | O_NONBLOCK) as isize);
    checks.is("does not wait", read_one(slave), EAGAIN);
    let _ = sys::fcntl(slave, F_SETFL, O_RDWR as isize);
    let _ = sys::close(slave);
}

/// Holding output back, with keys and with `tcflow`.
fn check_flow(checks: &mut Checks) {
    let terminal = Terminal::new();
    let slave = terminal.open(O_RDWR | O_NOCTTY);
    let _ = sys::fcntl(slave, F_SETFL, (O_RDWR | O_NONBLOCK) as isize);
    let hold = |action| sys::ioctl(slave, TCXONC, action);
    checks.is("stops output", hold(0), 0);
    checks.is("a program cannot write", sys::write(slave, b"a"), EAGAIN);
    checks.is("poll says so", poll(slave, POLLOUT, 0).into(), 0);
    checks.is("lets it go on", hold(1), 0);
    checks.is("now it can", sys::write(slave, b"b"), 1);
    checks.that("the screen shows it then", terminal.shows(b"b"));
    let _ = terminal.types(b"\x13");
    checks.is("ctrl-s stops it, too", sys::write(slave, b"c"), EAGAIN);
    let _ = sys::fcntl(slave, F_SETFL, O_RDWR as isize);
    let writer = spawn(|| (sys::write(slave, b"d") != 1).into());
    let _ = sys::rt_sigtimedwait(&0, Some(&duration(50)));
    let _ = terminal.types(b"\x11");
    checks.that("ctrl-q wakes who waits", terminal.shows(b"d"));
    checks.is(
        "the writer ends",
        ristux_userland::checks::wait(writer, 0).1 as isize,
        0,
    );
    let _ = terminal.types(b"\x13");
    let raw = raw_settings(slave, 1, 0);
    let mut without = raw;
    without[1] &= !4;
    let _ = set_settings(slave, TCSETS, &without);
    checks.is("without IXON it goes on", sys::write(slave, b"e"), 1);
    checks.that("the screen has it", terminal.shows(b"e"));
    let _ = terminal.types(b"\x13");
    checks.that("and ctrl-s is a key", reads(slave, b"\x13"));
    checks.is("asks the other end to stop", hold(2), 0);
    checks.that("with a byte", terminal.shows(b"\x13"));
    checks.is("and to go on", hold(3), 0);
    checks.that("with another one", terminal.shows(b"\x11"));
    checks.is("an unknown action", hold(4), EINVAL);

    let _ = sys::write(slave, b"old");
    checks.is("forgets output", sys::ioctl(slave, TCFLSH, 1), 0);
    let _ = sys::write(slave, b"new");
    checks.is(
        "the master forgets",
        sys::ioctl(terminal.master, TCFLSH, 0),
        0,
    );
    let _ = sys::write(slave, b"last");
    checks.that("only the last is there", terminal.shows(b"last"));
    let _ = sys::close(slave);
}

/// C libraries for Linux pass exactly the room that the kernel of Linux needs.
fn check_settings(checks: &mut Checks) {
    const FULL: usize = 44;
    const SPEED: usize = 36;
    const UNTOUCHED: u8 = 0xa5;
    let terminal = Terminal::new();
    let slave = terminal.open(O_RDWR | O_NOCTTY);
    let get = |request, len: usize| {
        let mut bytes = [UNTOUCHED; 80];
        let result = sys::ioctl(slave, request, bytes.as_mut_ptr() as usize);
        let is_exact = bytes[len - 1] != UNTOUCHED && bytes[len..] == [UNTOUCHED; 80][len..];
        (bytes, result == 0 && is_exact)
    };
    let (_, is_exact) = get(TCGETS, TERMIOS_SIZE);
    checks.that("the settings have 36 bytes", is_exact);
    let (mut full, is_exact) = get(TCGETS2, FULL);
    checks.that("and 44 with the speeds", is_exact);
    let speeds = || {
        let (bytes, _) = get(TCGETS2, FULL);
        [SPEED, SPEED + 4].map(|at| {
            let number = [0, 1, 2, 3].map(|index| bytes[at + index]);
            u32::from_le_bytes(number)
        })
    };
    checks.that("the speed", speeds() == [38_400; 2]);

    let mut old = settings(slave);
    let mut set_code = |code: u16| {
        old[CFLAG] = old[CFLAG] & 0xf0 | code as u8;
        old[CFLAG + 1] = (code >> 8) as u8;
        set_settings(slave, TCSETS, &old)
    };
    for (code, speed) in [(0xd, 9600), (0x1002, 115_200), (0x100f, 4_000_000)] {
        checks.is("a speed", set_code(code), 0);
        checks.that("is a number, too", speeds() == [speed; 2]);
    }
    // The code for any speed, which only the new request can tell.
    checks.is("no speed", set_code(0x1000), 0);
    checks.that("keeps the last one", speeds() == [4_000_000; 2]);
    full[CFLAG] &= 0xf0;
    full[CFLAG + 1] = 0x10;
    full[SPEED..SPEED + 4].copy_from_slice(&12_345u32.to_le_bytes());
    full[SPEED + 4..FULL].copy_from_slice(&54_321u32.to_le_bytes());
    full[VTIME] = 7;
    for request in [TCSETS2, TCSETSF2] {
        checks.is(
            "set all",
            sys::ioctl(slave, request, full.as_ptr() as usize),
            0,
        );
        checks.that("any speed", speeds() == [12_345, 54_321]);
    }
    checks.that("and the keys", settings(slave)[VTIME] == 7);
    for request in [TCGETS, TCGETS2, TCSETS, TCSETS2] {
        checks.is("no room", sys::ioctl(slave, request, 8), EFAULT);
    }
    let [end, other] = pipe();
    let place = full.as_mut_ptr() as usize;
    checks.is("not a terminal", sys::ioctl(end, TCGETS2, place), ENOTTY);
    for fd in [end, other, slave] {
        let _ = sys::close(fd);
    }
}

fn check_limits(checks: &mut Checks) {
    let terminal = Terminal::new();
    let slave = terminal.open(O_RDWR | O_NOCTTY);
    let mut quiet = settings(slave);
    quiet[LFLAG] &= !ECHO;
    let _ = set_settings(slave, TCSETS, &quiet);
    let _ = sys::fcntl(terminal.master, F_SETFL, (O_RDWR | O_NONBLOCK) as isize);
    let mut typed = 0;
    while let len @ 1.. = terminal.types(&[b'x'; 1000]) {
        typed += len;
        if typed > 100_000 {
            break;
        }
    }
    let _ = terminal.types(b"\n");
    let mut line = [0; 8192];
    checks.is("a line has a limit", sys::read(slave, &mut line), 4096);
    checks.that("but still ends", line[4095] == b'\n');
    while terminal.types(b"1234567\n") == 8 {}
    checks.is(
        "many lines have one",
        poll(terminal.master, POLLOUT, 0).into(),
        0,
    );
    checks.is("a full terminal", terminal.types(b"\n"), EAGAIN);
    checks.that("after reading", reads(slave, b"1234567\n"));
    checks.is(
        "there is room",
        poll(terminal.master, POLLOUT, 0).into(),
        POLLOUT.into(),
    );
    checks.is("for the end of the line", terminal.types(b"\n"), 1);

    let _ = sys::fcntl(slave, F_SETFL, (O_RDWR | O_NONBLOCK) as isize);
    let mut shown = 0;
    while let len @ 1.. = sys::write(slave, &[b'\n'; 1000]) {
        shown += len;
    }
    checks.is("a full screen", shown, 2048);
    checks.is("has no room", poll(slave, POLLOUT, 0).into(), 0);
    let _ = sys::close(slave);
}

fn check_times(checks: &mut Checks) {
    let terminal = Terminal::new();
    let slave = terminal.open(O_RDWR | O_NOCTTY);
    let types_later = |text: &'static [u8], pause: u64| {
        spawn(|| {
            for byte in text.chunks(1) {
                let _ = sleep(pause);
                let _ = terminal.types(byte);
            }
            0
        })
    };
    let _ = set_settings(slave, TCSETS, &raw_settings(slave, 0, 0));
    checks.is("neither minimum nor time", read_one(slave), 0);
    let _ = set_settings(slave, TCSETS, &raw_settings(slave, 0, 2));
    let start = millis();
    checks.is("only a time", read_one(slave), 0);
    checks.takes("passes", millis() - start, 200);
    let _ = set_settings(slave, TCSETS, &raw_settings(slave, 3, 0));
    let child = types_later(b"abc", 30);
    let start = millis();
    checks.that("a minimum", reads(slave, b"abc"));
    checks.takes("waits for all", millis() - start, 90);
    let _ = wait(child, 0);
    let _ = set_settings(slave, TCSETS, &raw_settings(slave, 9, 2));
    let child = types_later(b"abc", 100);
    let start = millis();
    checks.that("a time between bytes", reads(slave, b"abc"));
    checks.takes("begins again with each", millis() - start, 500);
    let _ = wait(child, 0);
    let _ = sys::close(slave);
}

fn check_sessions(checks: &mut Checks) {
    let terminal = Terminal::new();
    let other = Terminal::new();
    let child = spawn(|| {
        let own = || {
            let fd = sys::open(b"/dev/tty\0".as_ptr(), O_RDWR, 0);
            if fd >= 0 {
                let _ = sys::close(fd as i32);
                return 0;
            }
            fd
        };
        let _ = sys::setsid();
        let pid = sys::getpid();
        let slave = terminal.open(O_RDWR | O_NOCTTY);
        let without = own() == ENXIO
            && number(slave, TIOCGPGRP) == ENOTTY
            && set_foreground(slave, pid) == ENOTTY
            && sys::ioctl(slave, TIOCNOTTY, 0) == ENOTTY;
        let second = terminal.open(O_RDWR);
        let with = own() == 0
            && number(slave, TIOCGPGRP) == pid
            && number(slave, TIOCGSID) == pid
            && sys::ioctl(second, TIOCSCTTY, 0) == 0;
        let _ = other.open(O_RDWR);
        let only_one = number(other.master, TIOCGSID) == ENOTTY
            && sys::ioctl(other.open(O_RDWR), TIOCSCTTY, 0) == EPERM;
        let member = wait(
            spawn(|| {
                let inherits = own() == 0 && sys::ioctl(slave, TIOCSCTTY, 0) == EPERM;
                let gives_up = sys::ioctl(slave, TIOCNOTTY, 0) == 0 && own() == ENXIO;
                let _ = sys::setsid();
                let is_taken = sys::ioctl(slave, TIOCSCTTY, 0) == EPERM;
                first_wrong(&[inherits, gives_up, is_taken])
            }),
            0,
        );
        let keeps = own() == 0 && number(terminal.master, TIOCGSID) == pid;
        let _ = sys::rt_sigaction(SIGHUP.into(), IGNORE);
        let gives_up = sys::ioctl(slave, TIOCNOTTY, 0) == 0
            && own() == ENXIO
            && number(terminal.master, TIOCGSID) == ENOTTY
            && sys::ioctl(slave, TIOCSCTTY, 0) == 0;
        first_wrong(&[without, with, only_one, member.1 == 0, keeps, gives_up])
    });
    checks.is("a session and its terminal", wait(child, 0).1 as isize, 0);

    let child = spawn_session(&terminal, |slave| {
        let group = sys::getpgrp();
        let mut stranger = [0; 8];
        let ends = pipe();
        let child = spawn(|| {
            let _ = sys::setsid();
            let _ = sys::write(ends[1], &sys::getpid().to_le_bytes());
            let _ = sleep(1000);
            0
        });
        let _ = sys::read(ends[0], &mut stranger);
        let results = [
            set_foreground(slave, -1) == EINVAL,
            set_foreground(slave, 0x7fff_fff0) == ESRCH,
            set_foreground(slave, isize::from_le_bytes(stranger)) == EPERM,
            set_foreground(slave, group) == 0,
            number(slave, TIOCGPGRP) == group,
        ];
        let _ = sys::kill(child, SIGKILL);
        first_wrong(&results)
    });
    checks.is("a group for the foreground", wait(child, 0).1 as isize, 0);
}

fn check_background(checks: &mut Checks) {
    let terminal = Terminal::new();
    let child = spawn_session(&terminal, |slave| {
        let _ = sys::rt_sigaction(SIGTTOU.into(), IGNORE);
        let own = sys::getpgrp();
        let reader = spawn_group(|| i32::from(!reads(slave, b"for the job\n")) + 1);
        let stops = wait(reader, UNTRACED).1 == stopped(SIGTTIN);
        let _ = set_foreground(slave, reader);
        let _ = sys::kill(-reader, SIGCONT);
        let _ = sys::write(slave, b"ready\n");
        let reads_then = wait(reader, UNTRACED).1 == exited(1);
        let returns = set_foreground(slave, own) == 0;

        let ignores = spawn_group(|| {
            let _ = sys::rt_sigaction(SIGTTIN.into(), IGNORE);
            i32::from(read_one(slave) != EIO)
        });
        let fails = wait(ignores, UNTRACED).1 == 0;

        let default_output = |f: &dyn Fn() -> isize| {
            let child = spawn_group(|| {
                let _ = sys::rt_sigaction(SIGTTOU.into(), 0);
                i32::from(f() < 0)
            });
            let status = wait(child, UNTRACED).1;
            if status & 0xff == 0x7f {
                let _ = sys::kill(-child, SIGKILL);
                let _ = wait(child, 0);
            }
            status
        };
        let mut termios = settings(slave);
        let writes = default_output(&|| sys::write(slave, b"x")) == 0;
        let settings_stop =
            default_output(&|| set_settings(slave, TCSETS, &termios)) == stopped(SIGTTOU);
        let foreground_stops =
            default_output(&|| set_foreground(slave, sys::getpgrp())) == stopped(SIGTTOU);
        termios[LFLAG + 1] |= TOSTOP;
        let _ = set_settings(slave, TCSETS, &termios);
        let output_stops = default_output(&|| sys::write(slave, b"x")) == stopped(SIGTTOU);
        first_wrong(&[
            stops,
            reads_then,
            returns,
            fails,
            writes,
            settings_stop,
            foreground_stops,
            output_stops,
        ])
    });
    checks.that(
        "a job comes to the foreground",
        terminal.shows(b"ready\r\n"),
    );
    let _ = terminal.types(b"for the job\n");
    checks.is("groups in the background", wait(child, 0).1 as isize, 0);

    // Nobody could continue a group whose leader has gone.
    let terminal = Terminal::new();
    let results = pipe();
    let child = spawn_session(&terminal, |slave| {
        let middle = spawn_group(|| {
            let _ = spawn(|| {
                let _ = sleep(50);
                let result = read_one(slave);
                let _ = sys::write(results[1], &result.to_le_bytes());
                0
            });
            0
        });
        let _ = wait(middle, 0);
        let _ = sleep(200);
        0
    });
    let mut result = [0; 8];
    let _ = sys::read(results[0], &mut result);
    checks.is("an orphaned group", isize::from_le_bytes(result), EIO);
    let _ = wait(child, 0);
}

fn check_keys(checks: &mut Checks) {
    let terminal = Terminal::new();
    let child = spawn_session(&terminal, |slave| {
        let _ = sys::rt_sigaction(SIGTTOU.into(), IGNORE);
        let own = sys::getpgrp();
        let mut results = [false; 5];
        for (index, signal) in [SIGINT, SIGQUIT, SIGTSTP].into_iter().enumerate() {
            let job = spawn_group(|| {
                let _ = sleep(5000);
                0
            });
            let _ = set_foreground(slave, job);
            let _ = sys::write(slave, b"!");
            let status = wait(job, UNTRACED).1;
            results[index] = match signal {
                SIGTSTP => status == stopped(signal),
                _ => status & 0x7f == signal.into(),
            };
            let _ = sys::kill(job, SIGKILL);
            let _ = set_foreground(slave, own);
        }
        block(&[SIGWINCH]);
        let _ = sys::write(slave, b"!");
        results[3] = wait_for_signal(SIGWINCH) == SIGWINCH.into();
        let mut window = [0u16; 4];
        let _ = sys::ioctl(slave, TIOCGWINSZ, window.as_mut_ptr() as usize);
        results[4] = window == [50, 132, 0, 0];
        first_wrong(&results)
    });
    for key in [3, 0x1c, 0x1a] {
        // The echo of the key before this comes first.
        while read_byte(terminal.master) != Some(b'!') {}
        let _ = terminal.types(&[key]);
    }
    while read_byte(terminal.master) != Some(b'!') {}
    let window = [50u16, 132, 0, 0];
    let _ = sys::ioctl(terminal.master, TIOCSWINSZ, window.as_ptr() as usize);
    checks.is("keys and sizes send signals", wait(child, 0).1 as isize, 0);
}

fn read_byte(fd: i32) -> Option<u8> {
    let mut byte = [0];
    match sys::read(fd, &mut byte) {
        1 => Some(byte[0]),
        // Stop looking for more.
        _ => Some(b'!'),
    }
}

/// Programs that let others in give them the terminal.
fn check_owners(checks: &mut Checks) {
    let terminal = Terminal::new();
    let program = terminal.open(O_RDWR | O_NOCTTY);
    let mut stat = [0u32; 36];
    let is_changed = sys::fchown(program, 1234, 1235) == 0 && sys::fchmod(program, 0o600) == 0;
    let is_seen = sys::fstat(program, stat.as_mut_ptr().cast()) == 0;
    // The mode, the user, and the group come after three numbers of 64 bits.
    let is_right = stat[6] & 0o777 == 0o600 && stat[7] == 1234 && stat[8] == 1235;
    checks.that(
        "a terminal can be given away by its descriptor",
        sys::geteuid() != 0 || is_changed && is_seen && is_right,
    );
    let _ = sys::close(program);
}

fn check_ends(checks: &mut Checks) {
    // The window is closed.
    let terminal = Terminal::new();
    let ready = pipe();
    let child = spawn_session(&terminal, |slave| {
        block(&[SIGHUP]);
        let job = spawn_group(|| {
            let mask = 1u64 << (SIGHUP - 1);
            let _ = sys::rt_sigprocmask(1, &mask, core::ptr::null_mut(), 8);
            let _ = sys::write(ready[1], b"x");
            let _ = sleep(5000);
            0
        });
        let _ = set_foreground(slave, job);
        let hears = wait_for_signal(SIGHUP) == SIGHUP.into();
        let job_ends = wait(job, 0).1 == SIGHUP.into();
        let is_gone = sys::open(b"/dev/tty\0".as_ptr(), O_RDWR, 0) == ENXIO;
        let is_dead = read_one(slave) == 0
            && sys::write(slave, b"x") == EIO
            && poll(slave, POLLIN, 0) & POLLHUP != 0;
        first_wrong(&[hears, job_ends, is_gone, is_dead])
    });
    let _ = read_one(ready[0]);
    drop(terminal);
    checks.is("closing the master", wait(child, 0).1 as isize, 0);

    // The shell ends.
    let terminal = Terminal::new();
    let statuses = pipe();
    let child = spawn_session(&terminal, |slave| {
        for is_foreground in [true, false] {
            let job = spawn_group(|| {
                let _ = sys::write(ready[1], b"x");
                block(&[SIGHUP]);
                let signal = sys::rt_sigtimedwait(&(1 << (SIGHUP - 1)), Some(&duration(300)));
                let has_signal = signal == SIGHUP.into();
                let _ = sys::write(statuses[1], &[u8::from(has_signal == is_foreground)]);
                0
            });
            if is_foreground {
                let _ = set_foreground(slave, job);
            }
            let _ = read_one(ready[0]);
        }
        let _ = sleep(50);
        0
    });
    let _ = wait(child, 0);
    checks.is(
        "a terminal without a session",
        number(terminal.master, TIOCGSID),
        ENOTTY,
    );
    let mut ends = [0; 2];
    let _ = sys::read(statuses[0], &mut ends[..1]);
    let _ = sys::read(statuses[0], &mut ends[1..]);
    checks.that("the end of a session", ends == [1, 1]);
    let _ = sleep(50);
    checks.is("a deserted terminal", read_one(terminal.master), EIO);
    checks.is("hears nothing", terminal.types(b"x"), EIO);
}

/// Stays after the session has ended, and says what then becomes of the console.
fn stay() -> i32 {
    let _ = spawn(|| {
        let _ = sys::rt_sigaction(SIGHUP.into(), IGNORE);
        let old = sys::fcntl(0, 0, 10) as i32;
        while sys::write(old, b"") == 0 && poll(old, POLLIN, 100) & POLLHUP == 0 {}
        let is_dead = read_one(old) == 0 && sys::write(old, b"x") == EIO;
        let result: &[u8] = if is_dead { b"dead\n" } else { b"alive\n" };
        let path = b"/tmp/old-console\0";
        let fd = sys::open(path.as_ptr(), 0o1101, 0o644) as i32;
        let _ = sys::write(fd, result);
        0
    });
    0
}

/// The kernel must have all layouts that the setup and `loadkeys` offer.
fn check_layouts(checks: &mut Checks) {
    let Some(before) = keymap() else {
        checks.that("the console has a layout", false);
        return;
    };
    for keyboard in &keyboards::KEYBOARDS {
        let name = keyboard.name.as_bytes();
        let is_used = set_keymap(name) == 0 && keymap().as_deref() == Some(name);
        checks.that(&format!("the layout {}", keyboard.name), is_used);
    }
    checks.is("an unknown layout", set_keymap(b"xx"), EINVAL);
    checks.is("a layout without a name", set_keymap(b""), EINVAL);
    checks.is("the layout from before", set_keymap(&before), 0);
}

/// The virtual consoles. `init` waits on all but the first, so these belong to its sessions, but
/// nobody reads from them.
fn check_consoles(checks: &mut Checks) {
    const VT_OPENQRY: usize = 0x5600;
    const VT_GETSTATE: usize = 0x5603;
    const VT_ACTIVATE: usize = 0x5606;
    const VT_WAITACTIVE: usize = 0x5607;
    const FLAGS: i32 = O_RDWR | O_NOCTTY | O_NONBLOCK;
    let [first, fourth, fifth, sixth] = [c"/dev/tty1", c"/dev/tty4", c"/dev/tty5", c"/dev/tty6"]
        .map(|path| sys::open(path.as_ptr().cast(), FLAGS, 0) as i32);
    let state = || {
        let mut state = [0u16; 3];
        let result = sys::ioctl(first, VT_GETSTATE, state.as_mut_ptr() as usize);
        (result == 0).then_some(state)
    };
    let front = || state().map_or(0, |state| state[0]);
    let before = usize::from(front());
    checks.that("a console is in front", (1..=8).contains(&before));
    checks.that(
        "the consoles in use",
        state().is_some_and(|state| state[2] & 1 == 1 && state[2] >> 5 == 0b1111),
    );

    // What is written to one in the background, and what it answers, stays there.
    let settings_before = settings(sixth);
    let raw = raw_settings(fifth, 1, 0);
    let _ = set_settings(fifth, TCSETS, &raw);
    checks.that(
        "each has its own settings",
        settings(sixth) == settings_before,
    );
    let _ = sys::write(fifth, b"\x1b[2J\x1b[3;7Hab\x1b[6n");
    let _ = sys::write(sixth, b"\x1b[2J\x1b[1;1H");
    checks.that("one in the background answers", reads(fifth, b"\x1b[3;9R"));
    checks.is("the others get nothing of it", read_one(sixth), EAGAIN);
    let _ = sys::write(fifth, b"\x1b[6n");
    checks.that("each has its own cursor", reads(fifth, b"\x1b[3;9R"));
    let _ = sys::write(fifth, b"\xc3");
    let _ = sys::write(sixth, b"\xa9");
    let _ = sys::write(fifth, b"\xa9\x1b[6n");
    checks.that("halves of characters", reads(fifth, b"\x1b[3;10R"));
    let _ = sys::write(fifth, b"\x1bc");
    let _ = sys::write(sixth, b"\x1bc");
    let _ = set_settings(fifth, TCSETS, &settings_before);

    // A login starts on a console that was in front, so this is another one.
    let fourth_before = settings(fourth);
    let waiting = spawn(|| sys::ioctl(fourth, VT_WAITACTIVE, 4) as i32);
    sleep(30);
    checks.is(
        "somebody waits for the fourth",
        sys::wait4(waiting, ptr::null_mut(), 1, 0),
        0,
    );
    checks.is(
        "bring the fourth to the front",
        sys::ioctl(first, VT_ACTIVATE, 4),
        0,
    );
    checks.that("it is in front", front() == 4);
    checks.is("the wait is over", wait(waiting, 0).1 as isize, 0);
    let current = sys::open(c"/dev/tty0".as_ptr().cast(), FLAGS, 0) as i32;
    let _ = set_settings(fourth, TCSETS, &raw);
    checks.that("`/dev/tty0` is the one in front", settings(current) == raw);
    let _ = set_settings(fourth, TCSETS, &fourth_before);
    checks.is("back again", sys::ioctl(first, VT_ACTIVATE, before), 0);
    checks.is(
        "wait for the one in front",
        sys::ioctl(first, VT_WAITACTIVE, before),
        0,
    );
    for number in [0, 9, usize::MAX] {
        checks.is(
            "a console that does not exist",
            sys::ioctl(first, VT_ACTIVATE, number),
            ENXIO,
        );
        checks.is(
            "waiting for it",
            sys::ioctl(first, VT_WAITACTIVE, number),
            ENXIO,
        );
    }
    let mut free = 0i32;
    checks.is(
        "ask for a free one",
        sys::ioctl(first, VT_OPENQRY, &raw mut free as usize),
        0,
    );
    checks.that(
        "it has no session",
        free == -1 || number(free_console(free), TIOCGSID) == ENOTTY,
    );
    checks.is("a bad address", sys::ioctl(first, VT_GETSTATE, 8), EFAULT);
    let terminal = Terminal::new();
    checks.is(
        "not on others",
        sys::ioctl(terminal.master, VT_ACTIVATE, 1),
        ENOTTY,
    );
    let refused = spawn(|| {
        let _ = sys::setsid();
        let _ = sys::setuid(1000);
        first_wrong(&[
            sys::ioctl(first, VT_ACTIVATE, 4) == EPERM,
            sys::ioctl(first, VT_WAITACTIVE, 4) == EPERM,
            sys::open(c"/dev/tty5".as_ptr().cast(), FLAGS, 0) == EACCES,
            sys::open(c"/dev/tty0".as_ptr().cast(), FLAGS, 0) == EACCES,
        ])
    });
    checks.is("other users", wait(refused, 0).1 as isize, 0);
    // What somebody types on one must not go to a program on another.
    let switches = spawn(|| {
        let own = sys::open(c"/dev/tty".as_ptr().cast(), FLAGS, 0) as i32;
        if own < 0 {
            // Another check has started this one without a terminal.
            return 0;
        }
        let _ = sys::setuid(1000);
        first_wrong(&[
            sys::ioctl(own, VT_ACTIVATE, 4) == 0,
            front() == 4,
            sys::ioctl(own, VT_ACTIVATE, before) == EPERM,
            front() == 4,
        ])
    });
    checks.is(
        "only from the one in front",
        wait(switches, 0).1 as isize,
        0,
    );
    let _ = sys::ioctl(first, VT_ACTIVATE, before);
    checks.that("nothing has changed", usize::from(front()) == before);
    for fd in [first, fourth, fifth, sixth, current] {
        let _ = sys::close(fd);
    }
}

fn free_console(number: i32) -> i32 {
    let path = cstr(format!("/dev/tty{number}").as_bytes());
    sys::open(path.as_ptr(), O_RDWR | O_NOCTTY, 0) as i32
}

fn main(args: &[&[u8]]) -> i32 {
    match args.get(1).copied() {
        Some(b"stay") => return stay(),
        None | Some(b"verbose") => {}
        Some(_) => {
            print("usage: tty_check [verbose|stay]\n");
            return 2;
        }
    }
    let checks = &mut Checks::new("tty_check", args.len() > 1);
    check_editing(checks);
    check_flow(checks);
    check_settings(checks);
    check_limits(checks);
    check_times(checks);
    check_sessions(checks);
    check_background(checks);
    check_keys(checks);
    check_ends(checks);
    check_owners(checks);
    check_layouts(checks);
    check_consoles(checks);
    checks.finish()
}

ristux_userland::program_main!(main);
