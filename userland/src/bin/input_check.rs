//! Checks keyboards and mice against what Linux does.
//!
//! `input_check` looks at everything in `/dev/input`. `input_check events` asks for movements
//! and keys, one after the other, which `scripts/quick_fixture.sh` causes from outside.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use ristux_userland::{
    checks::{Checks, millis, print, status_of},
    installer_support::cstr,
    sys::{self, O_NONBLOCK, PollFd},
};

const ENOENT: isize = -2;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const ENODEV: isize = -19;
const EINVAL: isize = -22;
const ENOTTY: isize = -25;

const POLLIN: i16 = 1;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 16;

const GET_VERSION: usize = 0x8004_4501;
const GET_ID: usize = 0x8008_4502;
const GET_REPEAT: usize = 0x8008_4503;
const GRAB: usize = 0x4004_4590;
const REVOKE: usize = 0x4004_4591;
const SET_CLOCK: usize = 0x4004_45a0;
const NAME: usize = 0x06;
const PRESSED: usize = 0x18;
const BITS: usize = 0x20;
const AXIS: usize = 0x40;

const REPORT: u16 = 0;
const KEY: u16 = 1;
const RELATIVE: u16 = 2;
const ABSOLUTE: u16 = 3;
const KEY_A: u16 = 30;
const KEY_B: u16 = 48;
const KEY_C: u16 = 46;
const KEY_CTRL: u16 = 29;
const KEY_ALT: u16 = 56;
const KEY_ENTER: u16 = 28;
const BUTTON_LEFT: u16 = 0x110;
const WHEEL: u16 = 8;

/// A request that asks for up to `len` bytes.
fn get(number: usize, len: usize) -> usize {
    2 << 30 | len << 16 | 0x45 << 8 | number
}

#[derive(Clone, Copy, PartialEq)]
struct Event {
    micros: u64,
    kind: u16,
    code: u16,
    value: i32,
}

struct Input {
    fd: i32,
    name: String,
}

impl Input {
    fn open(number: usize) -> Result<Self, isize> {
        let path = cstr(format!("/dev/input/event{number}").as_bytes());
        let fd = sys::open(path.as_ptr(), O_NONBLOCK, 0);
        if fd < 0 {
            return Err(fd);
        }
        let mut input = Self {
            fd: fd as i32,
            name: String::new(),
        };
        let mut name = [0; 256];
        let len = input.ask(get(NAME, name.len()), &mut name);
        if len > 0 {
            input.name = String::from_utf8_lossy(&name[..len as usize - 1]).into_owned();
        }
        Ok(input)
    }

    /// Everything that is plugged in.
    fn all() -> Vec<Self> {
        (0..32)
            .filter_map(|number| Self::open(number).ok())
            .collect()
    }

    /// The last one whose name ends with a word.
    fn find(word: &str) -> Option<Self> {
        Self::all().into_iter().rfind(|input| {
            let name = input.name.to_ascii_lowercase();
            name.ends_with(word)
        })
    }

    fn ask(&self, request: usize, output: &mut [u8]) -> isize {
        sys::ioctl(self.fd, request, output.as_mut_ptr() as usize)
    }

    fn bits(&self, kind: u16) -> Vec<u8> {
        let mut bits = vec![0; 96];
        let len = self.ask(get(BITS + usize::from(kind), 96), &mut bits);
        bits.truncate(len.max(0) as usize);
        bits
    }

    fn has(&self, kind: u16, code: u16) -> bool {
        is_set(&self.bits(kind), code)
    }

    fn poll(&self, timeout: i32) -> i16 {
        poll(self.fd, timeout)
    }

    /// Events until one of them is the last that is expected, or for some seconds.
    fn wait_for(&self, kind: u16, code: u16, value: i32) -> Vec<Event> {
        let end = millis() + 8000;
        let mut events: Vec<Event> = Vec::new();
        while millis() < end {
            let _ = self.poll(200);
            let mut bytes = [0; 24 * 8];
            let len = sys::read(self.fd, &mut bytes);
            if len == ENODEV {
                break;
            }
            let (found, _) = bytes[..len.max(0) as usize].as_chunks::<24>();
            events.extend(found.iter().map(decode));
            let is_last =
                |event: &Event| (event.kind, event.code, event.value) == (kind, code, value);
            // With the end of its report.
            if events.iter().any(is_last) && events.last().is_some_and(|it| it.kind == REPORT) {
                break;
            }
        }
        events
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let _ = sys::close(self.fd);
    }
}

fn decode(bytes: &[u8; 24]) -> Event {
    let long = |at: usize| {
        let mut word = [0; 8];
        word.copy_from_slice(&bytes[at..at + 8]);
        u64::from_le_bytes(word)
    };
    let last = long(16);
    Event {
        micros: long(0) * 1_000_000 + long(8),
        kind: last as u16,
        code: (last >> 16) as u16,
        value: (last >> 32) as i32,
    }
}

fn is_set(bits: &[u8], code: u16) -> bool {
    let byte = bits.get(usize::from(code) / 8);
    byte.is_some_and(|byte| byte & 1 << (code % 8) != 0)
}

fn poll(fd: i32, timeout: i32) -> i16 {
    let mut entry = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    let _ = sys::poll(&mut entry, 1, timeout);
    entry.revents
}

/// The changes of keys, axes, and so on, without the ends of reports.
fn changes(events: &[Event]) -> Vec<(u16, u16, i32)> {
    let changes = events.iter().filter(|event| event.kind != REPORT);
    changes.map(|it| (it.kind, it.code, it.value)).collect()
}

fn check_requests(checks: &mut Checks) {
    let inputs = Input::all();
    checks.that("there is a keyboard", {
        let mut inputs = inputs.iter();
        inputs.any(|input| input.has(KEY, KEY_A) && input.has(KEY, KEY_ENTER))
    });
    for input in &inputs {
        let name = &input.name;
        let mut number = [0; 4];
        checks.is(
            &format!("{name}: version"),
            input.ask(GET_VERSION, &mut number),
            0,
        );
        checks.that("its value", number == [1, 0, 1, 0]);
        let mut id = [0; 8];
        checks.is(&format!("{name}: numbers"), input.ask(GET_ID, &mut id), 0);
        checks.that("the bus", matches!(id[0], 0x03 | 0x11) && id[1] == 0);
        let kinds = input.bits(0);
        checks.that(
            &format!("{name}: says something"),
            kinds.len() == 8 && kinds[0] > 1,
        );
    }
    let Some(input) = inputs.first() else {
        return;
    };
    let mut name = [b'x'; 8];
    checks.is(
        "a name in little space",
        input.ask(get(NAME, 4), &mut name),
        4,
    );
    checks.that(
        "is cut",
        name.ends_with(b"xxxx") && name[..4] == input.name.as_bytes()[..4],
    );
    checks.is(
        "nothing is pressed",
        input.ask(get(PRESSED, 96), &mut [0; 96]),
        96,
    );
    checks.is(
        "numbers of the wrong size",
        input.ask(get(2, 4), &mut [0; 8]),
        EINVAL,
    );
    checks.is(
        "an unknown request",
        input.ask(get(0x15, 8), &mut [0; 8]),
        EINVAL,
    );
    checks.is(
        "a request for terminals",
        input.ask(0x5401, &mut [0; 64]),
        ENOTTY,
    );
    checks.is(
        "a bad address",
        sys::ioctl(input.fd, GET_VERSION, 8),
        EFAULT,
    );
    checks.is("times of repeats", input.ask(GET_REPEAT, &mut [0; 8]), 0);
    let mut clock = 1i32.to_le_bytes();
    checks.is("another clock", input.ask(SET_CLOCK, &mut clock), 0);
    clock[0] = 9;
    checks.is(
        "a clock that does not exist",
        input.ask(SET_CLOCK, &mut clock),
        EINVAL,
    );

    checks.is(
        "little space for events",
        sys::read(input.fd, &mut [0; 23]),
        EINVAL,
    );
    checks.is("no events", sys::read(input.fd, &mut [0; 48]), EAGAIN);
    checks.is("nothing to wait for", input.poll(0).into(), 0);
    checks.that("writing", sys::write(input.fd, &[0; 24]) < 0);

    let Ok(other) = Input::open(0) else {
        return;
    };
    checks.is(
        "releasing what is free",
        sys::ioctl(input.fd, GRAB, 0),
        EINVAL,
    );
    checks.is("taking it alone", sys::ioctl(input.fd, GRAB, 1), 0);
    checks.is("another one too", sys::ioctl(other.fd, GRAB, 1), EBUSY);
    checks.is(
        "releasing that of another",
        sys::ioctl(other.fd, GRAB, 0),
        EINVAL,
    );
    checks.is("releasing it", sys::ioctl(input.fd, GRAB, 0), 0);
    checks.is("then the other", sys::ioctl(other.fd, GRAB, 1), 0);
    drop(other);
    checks.is("closing releases it", sys::ioctl(input.fd, GRAB, 1), 0);
    let _ = sys::ioctl(input.fd, GRAB, 0);
    check_revoking(checks, &input);

    checks.that(
        "one that does not exist",
        Input::open(99).is_err_and(|error| error == ENOENT),
    );
    let status = status_of(|| {
        let _ = sys::setuid(1000);
        i32::from(!Input::open(0).is_err_and(|error| error == EACCES))
    });
    checks.is("the keyboard as somebody else", status as isize, 0);
}

/// What a session had is of no use after it, also for programs that got the open file.
fn check_revoking(checks: &mut Checks, input: &Input) {
    let Ok(other) = Input::open(0) else {
        return;
    };
    let copy = sys::dup(other.fd) as i32;
    checks.is("take it alone", sys::ioctl(copy, GRAB, 1), 0);
    checks.is("a wrong number", sys::ioctl(other.fd, REVOKE, 1), EINVAL);
    checks.is("give it up for good", sys::ioctl(other.fd, REVOKE, 0), 0);
    checks.is(
        "a copy hears nothing",
        sys::read(copy, &mut [0; 24]),
        ENODEV,
    );
    let expected = (POLLIN | POLLERR | POLLHUP).into();
    checks.is("and is told so", poll(copy, 0).into(), expected);
    checks.is("it cannot take it", sys::ioctl(copy, GRAB, 1), ENODEV);
    checks.is("others can", sys::ioctl(input.fd, GRAB, 1), 0);
    let _ = sys::ioctl(input.fd, GRAB, 0);
    let _ = sys::close(copy);
}

fn ask_for(what: &str) {
    print(&format!("input_check wants: {what}\n"));
}

fn check_events(checks: &mut Checks) {
    if let Some(tablet) = Input::find("tablet") {
        checks.that(
            "a tablet has axes",
            tablet.has(ABSOLUTE, 0) && tablet.has(ABSOLUTE, 1),
        );
        let mut axis = [0; 24];
        checks.is("one of them", tablet.ask(get(AXIS, 24), &mut axis), 24);
        checks.that("its limits", axis[4..12] == [0, 0, 0, 0, 0xff, 0x7f, 0, 0]);
        ask_for("a position");
        let events = tablet.wait_for(ABSOLUTE, 1, 2000);
        checks.that(
            &format!("the position {:?}", changes(&events)),
            changes(&events) == [(ABSOLUTE, 0, 1000), (ABSOLUTE, 1, 2000)],
        );
        let _ = tablet.ask(get(AXIS + 1, 24), &mut axis);
        checks.that("is kept", axis[..4] == 2000i32.to_le_bytes());
        ask_for("no tablet");
        let hangup = tablet.poll(8000);
        checks.is(
            "poll after unplugging",
            hangup.into(),
            (POLLIN | POLLERR | POLLHUP).into(),
        );
        checks.is(
            "read after unplugging",
            sys::read(tablet.fd, &mut [0; 24]),
            ENODEV,
        );
        checks.is(
            "a request after it",
            tablet.ask(GET_ID, &mut [0; 8]),
            ENODEV,
        );
        checks.that("its file is gone", Input::find("tablet").is_none());
    }

    let Some(mouse) = Input::find("mouse") else {
        checks.that("there is a mouse", false);
        return;
    };
    checks.that(
        "a mouse moves",
        mouse.has(RELATIVE, 0) && mouse.has(RELATIVE, WHEEL),
    );
    let mut clock = 1i32.to_le_bytes();
    let _ = mouse.ask(SET_CLOCK, &mut clock);
    ask_for("a movement");
    let events = mouse.wait_for(RELATIVE, WHEEL, 1);
    let sum = |axis: u16| -> i32 {
        let on_axis = events
            .iter()
            .filter(|it| (it.kind, it.code) == (RELATIVE, axis));
        on_axis.map(|it| it.value).sum()
    };
    let found = [sum(0), sum(1), sum(WHEEL)];
    checks.that(&format!("the movement {found:?}"), found == [5, -3, 1]);
    let age = events
        .last()
        .map(|event| millis().abs_diff(event.micros / 1000));
    checks.that(
        &format!("its time {age:?}"),
        age.is_some_and(|age| age < 1000),
    );
    ask_for("a click");
    let events = changes(&mouse.wait_for(KEY, BUTTON_LEFT, 0));
    checks.that(
        &format!("the click {events:?}"),
        events == [(KEY, BUTTON_LEFT, 1), (KEY, BUTTON_LEFT, 0)],
    );

    let Some(keyboard) = Input::find("keyboard") else {
        checks.that("there is a keyboard", false);
        return;
    };
    // Whatever the shell needed is over.
    let _ = keyboard.wait_for(KEY, KEY_ENTER, 0);
    let _ = sys::ioctl(keyboard.fd, GRAB, 1);
    ask_for("keys");
    let events = changes(&keyboard.wait_for(KEY, KEY_ENTER, 0));
    let expected = [
        (KEY, KEY_A, 1),
        (KEY, KEY_A, 0),
        (KEY, KEY_ENTER, 1),
        (KEY, KEY_ENTER, 0),
    ];
    checks.that(&format!("the keys {events:?}"), events == expected);
    checks.is("the console does not get them", poll(0, 100).into(), 0);
    // Those of old PCs repeat keys themselves, which QEMU does not do.
    let mut id = [0; 8];
    let _ = keyboard.ask(GET_ID, &mut id);
    let is_usb = id[0] == 3;
    ask_for("a long key");
    let events = changes(&keyboard.wait_for(KEY, KEY_B, 0));
    let repeats = events
        .iter()
        .filter(|event| **event == (KEY, KEY_B, 2))
        .count();
    checks.that(
        &format!("it repeats {repeats} times"),
        !is_usb || (5..40).contains(&repeats),
    );

    // Nobody can keep the keyboard from switching, and what is typed elsewhere stays there.
    ask_for("another console");
    let events = changes(&keyboard.wait_for(KEY, KEY_C, 0));
    let last = |code: u16| {
        let mut of_key = events.iter().rev().filter(|event| event.1 == code);
        of_key.next().map(|event| event.2)
    };
    checks.that(
        &format!("nothing from another console {events:?}"),
        last(KEY_A).is_none()
            && [KEY_CTRL, KEY_ALT].map(last) == [Some(0); 2]
            && events.contains(&(KEY, KEY_C, 1)),
    );
}

fn main(args: &[&[u8]]) -> i32 {
    let has_events = args.get(1) == Some(&b"events".as_slice());
    let name = if has_events {
        "input_check events"
    } else {
        "input_check"
    };
    let checks = &mut Checks::new(name, args.last() == Some(&b"verbose".as_slice()));
    match args.get(1).copied() {
        None | Some(b"verbose") => check_requests(checks),
        Some(b"events") => check_events(checks),
        Some(_) => {
            print("usage: input_check [events] [verbose]\n");
            return 2;
        }
    }
    checks.finish()
}

ristux_userland::program_main!(main);
