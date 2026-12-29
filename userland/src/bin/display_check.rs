//! Checks `/dev/dri/card0`: buffers, pictures on a console, and who may show them when.
//!
//! `display_check show [WIDTHxHEIGHT@RATE [copied]]` shows a picture until it is stopped, for a test
//! that looks at the screen. `copied` puts it where no chip can read it directly. `display_check sizes` names all sizes.
//! `display_check speed [SIZE]` measures how long pictures take, and how evenly they come.
//! `display_check seat` waits for a device that is plugged in during a session of the desktop.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};
use core::{ffi::CStr, ptr, slice};

use ristux_userland::{
    checks::{Checks, micros, millis, print, sleep, spawn, status_of, wait},
    installer_support::{cstr, read_file},
    sys,
};

const O_RDWR: i32 = 2;
const O_NONBLOCK: i32 = 0o4000;
const POLLIN: i16 = 1;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const PROT_EXEC: i32 = 4;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE: i32 = 2;
const SIGKILL: u8 = 9;

const ENOENT: isize = -2;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const ENODEV: isize = -19;
const EINVAL: isize = -22;
const ENOTTY: isize = -25;
const ENOSPC: isize = -28;
const EOPNOTSUPP: isize = -95;

const VERSION: usize = 0xc040_6400;
const GET_CAP: usize = 0xc010_640c;
const SET_CLIENT_CAP: usize = 0x4010_640d;
const SET_MASTER: usize = 0x641e;
const DROP_MASTER: usize = 0x641f;
const GET_RESOURCES: usize = 0xc040_64a0;
const GET_CRTC: usize = 0xc068_64a1;
const SET_CRTC: usize = 0xc068_64a2;
const GET_ENCODER: usize = 0xc014_64a6;
const GET_CONNECTOR: usize = 0xc050_64a7;
const ADD_FRAMEBUFFER: usize = 0xc01c_64ae;
const ADD_FRAMEBUFFER_2: usize = 0xc068_64b8;
const REMOVE_FRAMEBUFFER: usize = 0xc004_64af;
const FLIP: usize = 0xc018_64b0;
const UPDATE: usize = 0xc018_64b1;
const CREATE_BUFFER: usize = 0xc020_64b2;
const MAP_BUFFER: usize = 0xc010_64b3;
const DESTROY_BUFFER: usize = 0xc004_64b4;
const VT_GETSTATE: usize = 0x5603;
const VT_ACTIVATE: usize = 0x5606;

const XRGB: u32 = u32::from_le_bytes(*b"XR24");

/// A structure of a request, in numbers of 4 bytes.
type Words<const N: usize> = [u32; N];

fn ask<const N: usize>(fd: i32, request: usize, words: &mut Words<N>) -> isize {
    sys::ioctl(fd, request, words.as_mut_ptr() as usize)
}

/// An address in two numbers.
fn address<T>(value: &T) -> [u32; 2] {
    let address = ptr::from_ref(value) as usize;
    [address as u32, (address >> 32) as u32]
}

fn open(flags: i32) -> i32 {
    sys::open(c"/dev/dri/card0".as_ptr().cast(), flags, 0) as i32
}

#[derive(Clone, Copy)]
struct Mode([u32; 17]);

impl Mode {
    fn size(&self) -> (u32, u32) {
        (self.0[1] & 0xffff, self.0[3] >> 16)
    }
}

/// The screen as a program finds it: its parts, and the mode that it has.
fn find(fd: i32) -> Option<(u32, u32, Mode)> {
    let (crtc, connector, modes) = find_all(fd)?;
    Some((crtc, connector, *modes.first()?))
}

/// The same with all modes.
fn find_all(fd: i32) -> Option<(u32, u32, Vec<Mode>)> {
    let mut lists = [[0u32; 4]; 3];
    let mut words: Words<16> = [0; 16];
    for (index, list) in lists.iter_mut().enumerate() {
        let pointer = list.as_mut_ptr() as usize;
        words[2 + index * 2] = pointer as u32;
        words[3 + index * 2] = (pointer >> 32) as u32;
        words[9 + index] = 4;
    }
    if ask(fd, GET_RESOURCES, &mut words) != 0 || words[9..12] != [1, 1, 1] {
        return None;
    }
    let (crtc, connector) = (lists[0][0], lists[1][0]);
    let mut modes = [Mode([0; 17]); 64];
    let mut words: Words<20> = [0; 20];
    [words[2], words[3]] = address(&mut modes);
    words[8] = modes.len() as u32;
    words[12] = connector;
    let is_found = ask(fd, GET_CONNECTOR, &mut words) == 0 && words[15] == 1;
    let count = words[8] as usize;
    (is_found && count <= modes.len()).then(|| (crtc, connector, modes[..count].to_vec()))
}

struct Buffer {
    handle: u32,
    pitch: u32,
    size: usize,
}

fn create(fd: i32, width: u32, height: u32) -> Result<Buffer, isize> {
    let mut words: Words<8> = [height, width, 32, 0, 0, 0, 0, 0];
    match ask(fd, CREATE_BUFFER, &mut words) {
        0 => Ok(Buffer {
            handle: words[4],
            pitch: words[5],
            size: words[6] as usize | (words[7] as usize) << 32,
        }),
        error => Err(error),
    }
}

fn map_offset(fd: i32, handle: u32) -> Result<usize, isize> {
    let mut words: Words<4> = [handle, 0, 0, 0];
    match ask(fd, MAP_BUFFER, &mut words) {
        0 => Ok(words[2] as usize | (words[3] as usize) << 32),
        error => Err(error),
    }
}

fn map(fd: i32, buffer: &Buffer) -> Option<&'static mut [u32]> {
    let offset = map_offset(fd, buffer.handle).ok()?;
    let protection = PROT_READ | PROT_WRITE;
    let address = sys::mmap(0, buffer.size, protection, MAP_SHARED, fd, offset);
    // SAFETY: the kernel has just made this memory, and it stays until the program ends.
    (address > 0)
        .then(|| unsafe { slice::from_raw_parts_mut(address as *mut u32, buffer.size / 4) })
}

fn add_framebuffer(fd: i32, handle: u32, [width, height, pitch, offset]: [u32; 4]) -> isize {
    let mut words: Words<26> = [0; 26];
    words[1..4].copy_from_slice(&[width, height, XRGB]);
    (words[5], words[9], words[13]) = (handle, pitch, offset);
    match ask(fd, ADD_FRAMEBUFFER_2, &mut words) {
        0 => words[0] as isize,
        error => error,
    }
}

fn set_crtc(fd: i32, framebuffer: u32, place: [u32; 2], mode: Option<&Mode>) -> isize {
    let connector = 3u32;
    let mut words: Words<26> = [0; 26];
    words[3] = 1;
    if let Some(mode) = mode {
        [words[0], words[1]] = address(&connector);
        words[2] = 1;
        words[4] = framebuffer;
        [words[5], words[6]] = place;
        words[8] = 1;
        words[9..].copy_from_slice(&mode.0);
    }
    ask(fd, SET_CRTC, &mut words)
}

fn shown(fd: i32) -> Option<u32> {
    let mut words: Words<26> = [0; 26];
    words[3] = 1;
    (ask(fd, GET_CRTC, &mut words) == 0 && words[8] == 1).then_some(words[4])
}

fn flip(fd: i32, framebuffer: u32, user_data: Option<u64>) -> isize {
    let data = user_data.unwrap_or(0);
    let mut words: Words<6> = [
        1,
        framebuffer,
        user_data.is_some().into(),
        0,
        data as u32,
        (data >> 32) as u32,
    ];
    ask(fd, FLIP, &mut words)
}

fn update(fd: i32, framebuffer: u32, areas: &[[u16; 4]]) -> isize {
    let pointer = if areas.is_empty() {
        0
    } else {
        areas.as_ptr() as usize
    };
    let mut words: Words<6> = [
        framebuffer,
        0,
        0,
        areas.len() as u32,
        pointer as u32,
        (pointer >> 32) as u32,
    ];
    ask(fd, UPDATE, &mut words)
}

fn is_readable(fd: i32, millis: i32) -> bool {
    let mut poll = sys::PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    sys::poll(&raw mut poll, 1, millis) == 1 && poll.revents == POLLIN
}

/// The number that a program gave to `flip`, and when it was shown, in microseconds.
fn event(fd: i32) -> Option<(u64, u64)> {
    let mut words = [0u32; 8];
    // SAFETY: any bytes are numbers.
    let bytes = unsafe { slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), 32) };
    let is_event = sys::read(fd, bytes) == 32 && words[..2] == [2, 32] && words[7] == 1;
    is_event.then(|| {
        (
            u64::from(words[2]) | u64::from(words[3]) << 32,
            u64::from(words[4]) * 1_000_000 + u64::from(words[5]),
        )
    })
}

fn number<T>(result: Result<T, isize>) -> isize {
    result.map_or_else(|error| error, |_| 0)
}

fn check_parts(checks: &mut Checks, fd: i32) {
    let mut name = [0u8; 16];
    let mut words: Words<16> = [0; 16];
    (words[4], [words[6], words[7]]) = (16, address(&mut name));
    checks.is("the version", ask(fd, VERSION, &mut words), 0);
    checks.that("the name", words[4] == 6 && name.starts_with(b"ristux\0"));
    for (capability, value) in [(1, 1), (3, 24), (6, 1), (0x12, 1), (5, 1), (0x10, 1)] {
        let mut words: Words<4> = [capability, 0, 9, 9];
        let result = ask(fd, GET_CAP, &mut words);
        checks.that(
            &format!("capability {capability}"),
            result == 0 && words[2..] == [value, 0],
        );
    }
    checks.is(
        "an unknown one",
        ask(fd, GET_CAP, &mut [99, 0, 0, 0]),
        EINVAL,
    );
    checks.is(
        "planes",
        ask(fd, SET_CLIENT_CAP, &mut [2, 0, 1, 0]),
        EOPNOTSUPP,
    );
    checks.is(
        "an unknown encoder",
        ask(fd, GET_ENCODER, &mut [9, 0, 0, 0, 0]),
        ENOENT,
    );
    let mut words = [2, 9, 0, 0, 0];
    checks.is("the encoder", ask(fd, GET_ENCODER, &mut words), 0);
    checks.that("what it belongs to", words[1..] == [0, 1, 1, 1]);
    let mut words: Words<20> = [0; 20];
    words[12] = 9;
    checks.is(
        "an unknown connector",
        ask(fd, GET_CONNECTOR, &mut words),
        ENOENT,
    );
    checks.is("a bad address", sys::ioctl(fd, GET_RESOURCES, 8), EFAULT);
    checks.is("an unknown request", sys::ioctl(fd, 0x64ff, 0), EINVAL);
    checks.is("a request for terminals", sys::ioctl(fd, 0x5401, 0), ENOTTY);
}

fn check_buffers(checks: &mut Checks, fd: i32) {
    for (width, height) in [(0, 5), (5, 0), (8193, 5), (5, u32::MAX)] {
        let result = number(create(fd, width, height));
        checks.is(&format!("a buffer of {width}x{height}"), result, EINVAL);
    }
    let Ok(buffer) = create(fd, 100, 30) else {
        checks.that("a buffer", false);
        return;
    };
    let is_right = buffer.pitch >= 400 && buffer.size >= buffer.pitch as usize * 30;
    checks.that(
        "the size of a buffer",
        is_right && buffer.size.is_multiple_of(4096),
    );
    let offset = map_offset(fd, buffer.handle).unwrap_or(0);
    let both = PROT_READ | PROT_WRITE;
    for (name, len, protection, flags, offset, expected) in [
        (
            "a mapping that is too long",
            buffer.size + 1,
            both,
            MAP_SHARED,
            offset,
            EINVAL,
        ),
        (
            "one behind the end",
            4096,
            both,
            MAP_SHARED,
            offset + buffer.size,
            EINVAL,
        ),
        ("one of no buffer", 4096, both, MAP_SHARED, 0, EINVAL),
        (
            "one that is not shared",
            4096,
            both,
            MAP_PRIVATE,
            offset,
            ENODEV,
        ),
        (
            "one for programs",
            4096,
            PROT_READ | PROT_EXEC,
            MAP_SHARED,
            offset,
            ENODEV,
        ),
    ] {
        checks.is(
            name,
            sys::mmap(0, len, protection, flags, fd, offset),
            expected,
        );
    }
    let (Some(first), Some(second)) = (map(fd, &buffer), map(fd, &buffer)) else {
        checks.that("mappings", false);
        return;
    };
    checks.that("new memory is empty", first.iter().all(|pixel| *pixel == 0));
    first[2000] = 77;
    // SAFETY: both are the same memory, so the compiler must not guess.
    checks.that(
        "both are the same",
        unsafe { (&raw const second[2000]).read_volatile() } == 77,
    );

    let [handle, pitch] = [buffer.handle, buffer.pitch];
    for (name, handle, sizes, expected) in [
        ("a framebuffer of nothing", 999, [100, 30, pitch, 0], ENOENT),
        ("one that is too high", handle, [100, 99, pitch, 0], EINVAL),
        ("one that is too wide", handle, [200, 30, pitch, 0], EINVAL),
        ("one with an odd start", handle, [50, 10, pitch, 2], EINVAL),
        (
            "one that starts too late",
            handle,
            [100, 30, pitch, pitch * 9],
            EINVAL,
        ),
        ("one without a size", handle, [0, 30, pitch, 0], EINVAL),
        (
            "one with huge numbers",
            handle,
            [100, 8192, u32::MAX & !3, 0],
            EINVAL,
        ),
    ] {
        checks.is(name, add_framebuffer(fd, handle, sizes), expected);
    }
    let tiled = |sizes: [u32; 4], flags: u32, order: [u32; 2]| {
        let mut words: Words<26> = [0; 26];
        words[1..5].copy_from_slice(&[sizes[0], sizes[1], XRGB, flags]);
        (words[5], words[9], words[13]) = (handle, sizes[2], sizes[3]);
        words[18..20].copy_from_slice(&order);
        ask(fd, ADD_FRAMEBUFFER_2, &mut words)
    };
    let tiles = [1, 1 << 24];
    for (name, sizes, flags, order, expected) in [
        ("a framebuffer in tiles", [100, 32, 512, 0], 2, tiles, 0),
        ("one that says it is in rows", [100, 30, pitch, 0], 2, [0, 0], 0),
        ("rows that end in a tile", [100, 16, pitch, 0], 2, tiles, EINVAL),
        ("tiles that are not all there", [100, 33, 512, 0], 2, tiles, EINVAL),
        ("a start in a tile", [100, 8, 512, 512], 2, tiles, EINVAL),
        ("tiles that nobody knows", [100, 16, 512, 0], 2, [9, 1 << 24], EINVAL),
        ("other flags", [100, 16, 512, 0], 1, tiles, EINVAL),
    ] {
        checks.is(name, tiled(sizes, flags, order), expected);
    }
    let mut words: Words<7> = [0, 100, 30, pitch, 32, 24, handle];
    checks.is("the old way", ask(fd, ADD_FRAMEBUFFER, &mut words), 0);
    let mut words = [words[0]];
    checks.is("remove it", ask(fd, REMOVE_FRAMEBUFFER, &mut words), 0);
    checks.is("only once", ask(fd, REMOVE_FRAMEBUFFER, &mut words), ENOENT);
    checks.is(
        "give the buffer back",
        ask(fd, DESTROY_BUFFER, &mut [handle]),
        0,
    );
    checks.is("only once", ask(fd, DESTROY_BUFFER, &mut [handle]), EINVAL);
    checks.is("it has no place", number(map_offset(fd, handle)), ENOENT);
    checks.that("mappings stay", first[2000] == 77);
}

fn front(terminal: i32) -> usize {
    let mut state = [0u16; 3];
    let _ = sys::ioctl(terminal, VT_GETSTATE, state.as_mut_ptr() as usize);
    state[0].into()
}

fn check_pictures(checks: &mut Checks, fd: i32) {
    let Some((_, _, mode)) = find(fd) else {
        checks.that("the screen has a mode", false);
        return;
    };
    let (width, height) = mode.size();
    checks.that("the size of the screen", width >= 320 && height >= 200);
    let make = |width, height, color| {
        let buffer = create(fd, width, height).ok()?;
        map(fd, &buffer)?.fill(color);
        let framebuffer = add_framebuffer(fd, buffer.handle, [width, height, buffer.pitch, 0]);
        (framebuffer > 0).then_some(framebuffer as u32)
    };
    let pictures = (
        make(width, height, 0x20_40_60),
        make(width + 40, height + 20, 0x60_40_20),
        make(width - 1, height, 0),
    );
    let (Some(first), Some(second), Some(small)) = pictures else {
        checks.that("framebuffers", false);
        return;
    };
    checks.is("nothing to flip", flip(fd, first, None), EBUSY);
    checks.is("a change that nobody sees", update(fd, first, &[]), 0);
    checks.that("nothing is shown", shown(fd).is_none());
    let mut wrong = mode;
    wrong.0[1] += 1;
    checks.is(
        "another mode",
        set_crtc(fd, first, [0, 0], Some(&wrong)),
        EINVAL,
    );
    checks.is(
        "a small framebuffer",
        set_crtc(fd, small, [0, 0], Some(&mode)),
        ENOSPC,
    );
    checks.is(
        "a place behind the end",
        set_crtc(fd, second, [41, 0], Some(&mode)),
        ENOSPC,
    );
    checks.is(
        "no framebuffer",
        set_crtc(fd, 999, [0, 0], Some(&mode)),
        ENOENT,
    );
    checks.is(
        "show a picture",
        set_crtc(fd, first, [0, 0], Some(&mode)),
        0,
    );
    checks.that("it is shown", shown(fd) == Some(first));
    checks.is("a change", update(fd, first, &[]), 0);
    let areas = [
        [0, 0, 10, 10],
        [5, 5, 5, 9],
        [9, 9, 3, 3],
        [0, 0, 65535, 65535],
    ];
    checks.is("changes of parts", update(fd, first, &areas), 0);
    checks.is(
        "too many parts",
        update(fd, first, &[[0, 0, 1, 1]; 257]),
        EINVAL,
    );
    checks.is(
        "another part of a picture",
        set_crtc(fd, second, [40, 20], Some(&mode)),
        0,
    );

    checks.is("no event yet", sys::read(fd, &mut [0; 32]), EAGAIN);
    checks.is("flip to a small one", flip(fd, small, None), ENOSPC);
    checks.is("flip without an answer", flip(fd, second, None), 0);
    sleep(60);
    checks.that("there is none", !is_readable(fd, 0));
    let start = millis();
    let mut last = 0;
    let mut is_even = true;
    for round in 0..30 {
        let data = u64::MAX - round;
        is_even &= flip(fd, second, Some(data)) == 0 && is_readable(fd, 1000);
        let Some((answer, time)) = event(fd) else {
            is_even = false;
            break;
        };
        is_even &= answer == data && time >= last;
        last = time;
    }
    let passed = millis() - start;
    checks.that("each flip has an answer", is_even);
    checks.that(
        &format!("60 pictures in a second at most (30 in {passed} ms)"),
        (450..2000).contains(&passed),
    );

    check_turns(checks, fd, [first, second], &mode);
    check_other_console(checks, fd, second);
    check_masters(checks, fd, first, &mode);

    checks.is(
        "remove the one that is shown",
        ask(fd, REMOVE_FRAMEBUFFER, &mut [second]),
        0,
    );
    checks.that("the text is back", shown(fd).is_none());
    checks.is(
        "show one again",
        set_crtc(fd, first, [0, 0], Some(&mode)),
        0,
    );
    checks.is("turn it off", set_crtc(fd, 0, [0, 0], None), 0);
    checks.that("the text is back again", shown(fd).is_none());
}

/// Two buffers that take turns, with only a part of each reported. If the chip reads them itself,
/// each is seen exactly one picture after the last one.
fn check_turns(checks: &mut Checks, fd: i32, buffers: [u32; 2], mode: &Mode) {
    const COUNT: usize = 20;
    let mut words: Words<4> = [4, 0, 9, 9];
    let is_known = ask(fd, GET_CAP, &mut words) == 0 && words[2] <= 1;
    checks.that("whether pictures are copied", is_known);
    checks.is("the first buffer", set_crtc(fd, buffers[0], [0, 0], Some(mode)), 0);
    let mut times = Vec::new();
    for index in 1..=COUNT {
        let buffer = buffers[index % 2];
        let is_asked = update(fd, buffer, &[[0, 0, 64, 64]]) == 0
            && flip(fd, buffer, Some(index as u64)) == 0
            && is_readable(fd, 1000);
        if let Some((_, time)) = event(fd).filter(|(number, _)| is_asked && *number == index as u64) {
            times.push(time);
        }
    }
    checks.is("answers of buffers that take turns", times.len() as isize, COUNT as isize);
    if words[2] == 0 {
        let usual = 1_000_000 / u64::from(mode.0[6].max(1));
        let is_even = |pair: &[u64]| (pair[1] - pair[0]).abs_diff(usual) < usual / 20;
        let count = times.windows(2).filter(|pair| is_even(pair)).count();
        // Another program can keep the processors busy for once.
        checks.that(&format!("{count} of them come evenly"), count + 3 >= COUNT);
    }
}

/// While another console is in front, a picture waits.
fn check_other_console(checks: &mut Checks, fd: i32, framebuffer: u32) {
    let terminal = sys::open(c"/dev/tty".as_ptr().cast(), O_RDWR, 0) as i32;
    let before = front(terminal);
    if terminal < 0 || before == 0 {
        // Over the network, for example
        return;
    }
    checks.is("another console", sys::ioctl(terminal, VT_ACTIVATE, 6), 0);
    checks.is("flip behind it", flip(fd, framebuffer, Some(5)), 0);
    checks.is("only one at a time", flip(fd, framebuffer, Some(6)), EBUSY);
    checks.that("the answer waits", !is_readable(fd, 150));
    checks.is("a change behind it", update(fd, framebuffer, &[]), 0);
    checks.is(
        "back to the picture",
        sys::ioctl(terminal, VT_ACTIVATE, before),
        0,
    );
    checks.that(
        "the answer comes",
        is_readable(fd, 1000) && event(fd).is_some_and(|it| it.0 == 5),
    );
    let _ = sys::close(terminal);
}

/// Only one program at a time may change the picture of a console.
fn check_masters(checks: &mut Checks, fd: i32, framebuffer: u32, mode: &Mode) {
    let other = open(O_RDWR | O_NONBLOCK);
    checks.that("open it twice", other >= 0);
    checks.is(
        "the second may not show",
        set_crtc(other, framebuffer, [0, 0], Some(mode)),
        EACCES,
    );
    checks.is("nor flip", flip(other, framebuffer, None), EACCES);
    checks.is("nor take over", sys::ioctl(other, SET_MASTER, 0), EBUSY);
    checks.is("nor give up", sys::ioctl(other, DROP_MASTER, 0), EINVAL);
    checks.is("names are its own", number(map_offset(other, 1)), ENOENT);
    checks.is("the first gives up", sys::ioctl(fd, DROP_MASTER, 0), 0);
    checks.is(
        "it may not show now",
        set_crtc(fd, framebuffer, [0, 0], Some(mode)),
        EACCES,
    );
    checks.is("the second takes over", sys::ioctl(other, SET_MASTER, 0), 0);
    let _ = sys::close(other);
    checks.is("the first takes it back", sys::ioctl(fd, SET_MASTER, 0), 0);
    checks.is(
        "and shows its picture",
        set_crtc(fd, framebuffer, [0, 0], Some(mode)),
        0,
    );

    // Who has the file from root can show pictures, but neither keep nor give away the screen.
    let user = spawn(|| {
        let _ = sys::setuid(1000);
        let results = [
            sys::ioctl(fd, DROP_MASTER, 0),
            sys::ioctl(fd, SET_MASTER, 0),
            set_crtc(fd, framebuffer, [0, 0], Some(mode)),
        ];
        i32::from(results != [EACCES, EACCES, 0])
    });
    checks.is("a user with the file", wait(user, 0).1 as isize, 0);

    // A program that is killed leaves nothing behind.
    checks.is("give up again", sys::ioctl(fd, DROP_MASTER, 0), 0);
    let child = spawn(|| {
        let _ = sys::close(fd);
        i32::from(show(false, None, false).is_none())
    });
    sleep(300);
    checks.is(
        "a program shows something",
        sys::ioctl(fd, SET_MASTER, 0),
        EBUSY,
    );
    let _ = sys::kill(child, SIGKILL);
    checks.is(
        "it is stopped",
        (wait(child, 0).1 & 0x7f) as isize,
        SIGKILL.into(),
    );
    checks.is("the screen is free", sys::ioctl(fd, SET_MASTER, 0), 0);
    let refused = spawn(|| {
        let _ = sys::setuid(1000);
        i32::from(open(O_RDWR) as isize != EACCES)
    });
    checks.is("other users", wait(refused, 0).1 as isize, 0);
}

const SEAT: i32 = 3;
const LEFT_BEHIND: &[u8] = b"/tmp/seat-left";

/// The next file from `seat`, and its name.
fn receive_device() -> Option<(Vec<u8>, i32)> {
    let mut name = [0; 64];
    let (len, files, _) = sys::receive_files(SEAT, &mut name, 1, 0);
    let file = *files.first()?;
    Some((name.get(..usize::try_from(len).ok()?)?.to_vec(), file))
}

/// Runs a part of this program as a user who has the devices from `seat`.
fn in_seat(part: &CStr) -> i32 {
    let words = [c"seat", c"-f", c"alice", c"/bin/display_check", part];
    let status = status_of(|| {
        let mut argv = [ptr::null(); 6];
        for (place, word) in argv.iter_mut().zip(words) {
            *place = word.as_ptr().cast();
        }
        let envp = [ptr::null()];
        let _ = sys::execve(c"/bin/seat".as_ptr().cast(), argv.as_ptr(), envp.as_ptr());
        127
    });
    sys::exit_code(status)
}

/// The session of a user gets the screen and the input, but only as long as it lasts.
fn check_seat(checks: &mut Checks) {
    let _ = sys::unlink(cstr(LEFT_BEHIND).as_ptr());
    checks.is("a session of a user", in_seat(c"inside") as isize, 42);
    let end = millis() + 3000;
    let result = loop {
        let text = read_file(LEFT_BEHIND).unwrap_or_default();
        if !text.is_empty() || millis() > end {
            break text;
        }
        let _ = sleep(50);
    };
    checks.that("a program that it left has nothing", result == b"nothing");
    let _ = sys::unlink(cstr(LEFT_BEHIND).as_ptr());
    let refused = status_of(|| {
        let _ = sys::setuid(1000);
        in_seat(c"inside")
    });
    checks.is(
        "a user cannot start one",
        sys::exit_code(refused) as isize,
        1,
    );
}

/// What runs in that session. The status says what is wrong, and 42 that all is well.
fn inside() -> i32 {
    let variable = |name: &[u8]| {
        let entries = ristux_userland::environment();
        let mut values = entries.into_iter().filter_map(|it| it.strip_prefix(name));
        values.next().map(alloc::vec::Vec::from)
    };
    let uid = sys::getuid();
    let runtime = format!("/run/user/{uid}");
    if uid == 0 || variable(b"RISTUX_SEAT=").as_deref() != Some(b"3") {
        return 2;
    }
    if variable(b"XDG_RUNTIME_DIR=").as_deref() != Some(runtime.as_bytes()) {
        return 3;
    }
    let file = cstr(format!("{runtime}/test").as_bytes());
    if sys::mkdir(file.as_ptr(), 0o700) < 0 || sys::rmdir(file.as_ptr()) < 0 {
        return 4;
    }
    let Some((name, screen)) = receive_device().filter(|(name, _)| name == b"screen") else {
        return 5;
    };
    drop(name);
    let Some((_, keyboard)) = receive_device().filter(|(name, _)| name.starts_with(b"input event"))
    else {
        return 6;
    };
    let opened = [c"/dev/dri/card0", c"/dev/input/event0"]
        .map(|path| sys::open(path.as_ptr().cast(), O_RDWR, 0));
    if opened != [EACCES; 2] {
        return 7;
    }
    let show = || {
        let (_, _, mode) = find(screen)?;
        let (width, height) = mode.size();
        let buffer = create(screen, width, height).ok()?;
        let sizes = [width, height, buffer.pitch, 0];
        let framebuffer = add_framebuffer(screen, buffer.handle, sizes) as u32;
        Some(set_crtc(screen, framebuffer, [0, 0], Some(&mode)))
    };
    if show() != Some(0) || sys::read(keyboard, &mut [0; 24]) != EAGAIN {
        return 8;
    }
    let _ = spawn(|| {
        let _ = sys::setsid();
        let _ = sleep(500);
        let has_nothing = sys::read(keyboard, &mut [0; 24]) == ENODEV && show() == Some(EACCES);
        let text: &[u8] = if has_nothing {
            b"nothing"
        } else {
            b"something"
        };
        let _ = ristux_userland::installer_support::write_file(LEFT_BEHIND, text, 0o644);
        0
    });
    42
}

/// Waits for a device that somebody plugs in during the session.
fn plugging() -> i32 {
    let mut count = 0;
    while is_readable(SEAT, 500) {
        count += i32::from(receive_device().is_some());
    }
    print("display_check wants: a new device\n");
    let is_new = is_readable(SEAT, 8000)
        && receive_device().is_some_and(|(name, file)| {
            name.starts_with(b"input event") && sys::read(file, &mut [0; 24]) == EAGAIN
        });
    if count < 2 || !is_new {
        return 1;
    }
    print("display_check: the session has the new device\n");
    0
}

fn free_memory() -> usize {
    let text = read_file(b"/proc/meminfo").unwrap_or_default();
    let line = text
        .split(|byte| *byte == b'\n')
        .find(|line| line.starts_with(b"MemFree:"));
    let digits = line
        .unwrap_or_default()
        .iter()
        .filter(|byte| byte.is_ascii_digit());
    digits.fold(0, |sum, digit| sum * 10 + usize::from(digit - b'0'))
}

/// All memory comes back when the file is closed.
fn check_memory(checks: &mut Checks) {
    let round = || {
        let child = spawn(|| {
            let fd = open(O_RDWR);
            let full = (0..4).all(|_| {
                let buffer = create(fd, 1000, 1000).ok();
                buffer
                    .and_then(|buffer| map(fd, &buffer))
                    .map(|pixels| pixels.fill(1))
                    .is_some()
            });
            i32::from(!full)
        });
        wait(child, 0).1 == 0
    };
    let _ = round();
    let before = free_memory();
    checks.that("large buffers", (0..5).all(|_| round()));
    let lost = before.saturating_sub(free_memory());
    checks.that(
        &format!("the memory comes back ({lost} KiB lost)"),
        lost < 4000,
    );
}

/// Shows a picture that a test can recognize: a frame of one pixel, and squares in the basic
/// colors. With `is_verbose` it says so and goes on until somebody stops it.
/// Rows, columns, and pixels of the terminal.
fn terminal_size() -> [u16; 4] {
    const TIOCGWINSZ: usize = 0x5413;
    let mut size = [0u16; 4];
    sys::ioctl(1, TIOCGWINSZ, size.as_mut_ptr() as usize);
    size
}

/// Gives the screen another size and the old one again, if it has more than one.
fn check_sizes(checks: &mut Checks, fd: i32) {
    let Some((_, _, modes)) = find_all(fd) else {
        checks.that("the screen has modes", false);
        return;
    };
    let first = modes[0];
    let are_there_all = {
        let mut words: Words<20> = [0; 20];
        words[12] = 3;
        // Without room for all there is only the count, as on Linux.
        ask(fd, GET_CONNECTOR, &mut words) == 0 && words[8] as usize == modes.len()
    };
    checks.that("the count of the modes", are_there_all);
    let Some(other) = modes.iter().find(|mode| mode.size() != first.size()) else {
        return;
    };
    let picture = |mode: &Mode| {
        let (width, height) = mode.size();
        let buffer = create(fd, width, height).ok()?;
        map(fd, &buffer)?.fill(0x40_60_20);
        let sizes = [width, height, buffer.pitch, 0];
        u32::try_from(add_framebuffer(fd, buffer.handle, sizes)).ok()
    };
    let (Some(of_first), Some(of_other)) = (picture(&first), picture(other)) else {
        checks.that("framebuffers for both sizes", false);
        return;
    };
    let before = terminal_size();
    checks.is("another size", set_crtc(fd, of_other, [0, 0], Some(other)), 0);
    checks.that("it comes first now", find(fd).is_some_and(|it| it.2.0[..8] == other.0[..8]));
    // Without one, as over the network, there is no size.
    let pixels = terminal_size();
    let is_same = (u32::from(pixels[2]), u32::from(pixels[3])) == other.size();
    checks.that("the terminal has it, too", is_same || before == [0; 4]);
    checks.is("a picture in it", update(fd, of_other, &[]), 0);
    let mut unknown = *other;
    unknown.0[6] = 13;
    checks.is("an unknown rate", set_crtc(fd, of_other, [0, 0], Some(&unknown)), EINVAL);
    checks.is("the old size", set_crtc(fd, of_first, [0, 0], Some(&first)), 0);
    checks.that("the terminal as before", terminal_size() == before);
    checks.is("no picture", set_crtc(fd, 0, [0, 0], None), 0);
}

/// `wanted` is a size such as `1920x1080@60`, and otherwise it stays as it is.
fn show(is_verbose: bool, wanted: Option<&[u8]>, is_copied: bool) -> Option<()> {
    let fd = open(O_RDWR);
    let (_, _, modes) = find_all(fd)?;
    let name = |mode: &Mode| format!("{}x{}@{}", mode.size().0, mode.size().1, mode.0[6]);
    let is_it = |mode: &&Mode| wanted.is_none_or(|wanted| name(mode).as_bytes() == wanted);
    let mode = *modes.iter().find(is_it)?;
    let (width, height) = mode.size();
    let buffer = create(fd, width, height + u32::from(is_copied)).ok()?;
    let row = buffer.pitch as usize / 4;
    let pixels = &mut map(fd, &buffer)?[if is_copied { row } else { 0 }..];
    let (width, height) = (width as usize, height as usize);
    for y in 0..height {
        for x in 0..width {
            let is_frame = x == 0 || y == 0 || x == width - 1 || y == height - 1;
            let square = (x / 50)
                .checked_sub(1)
                .filter(|square| *square < 3 && y / 50 == 1);
            pixels[y * row + x] = match square {
                _ if is_frame => 0xff_ff_ff,
                Some(square) => 0xff_00_00 >> (8 * square),
                None => 0x20_40_60,
            };
        }
    }
    let offset = if is_copied { buffer.pitch } else { 0 };
    let sizes = [mode.size().0, mode.size().1, buffer.pitch, offset];
    let framebuffer = add_framebuffer(fd, buffer.handle, sizes);
    if framebuffer <= 0 || set_crtc(fd, framebuffer as u32, [0, 0], Some(&mode)) != 0 {
        return None;
    }
    if is_verbose {
        print("display_check: a picture\n");
    }
    loop {
        let _ = sleep(10_000);
    }
}

/// How long all processors have worked, and how long there was time, in hundredths of a second.
fn work() -> Option<(u64, u64)> {
    let text = read_file(b"/proc/stat")?;
    let line = text.split(|byte| *byte == b'\n').next()?;
    let numbers = str::from_utf8(line).ok()?.split_whitespace().skip(1);
    let numbers: Vec<u64> = numbers.filter_map(|number| number.parse().ok()).collect();
    let all = numbers.iter().take(8).sum::<u64>();
    Some((all - numbers.get(3)?, all))
}

/// Shows many pictures, one after the other, as a desktop does: whole ones that are new each time,
/// then a small part that moves, in one buffer, and in two that take turns.
fn measure(wanted: Option<&[u8]>) -> Option<()> {
    const COUNT: u64 = 180;
    const SIDE: usize = 200;
    let fd = open(O_RDWR);
    let (_, _, modes) = find_all(fd)?;
    let name = |mode: &Mode| format!("{}x{}@{}", mode.size().0, mode.size().1, mode.0[6]);
    let is_it = |mode: &&Mode| wanted.is_none_or(|wanted| name(mode).as_bytes() == wanted);
    let mode = *modes.iter().find(is_it)?;
    let (width, height) = mode.size();
    let mut buffers = Vec::new();
    for _ in 0..2 {
        let buffer = create(fd, width, height).ok()?;
        let pixels = map(fd, &buffer)?;
        pixels.fill(0x20_40_60);
        let framebuffer = add_framebuffer(fd, buffer.handle, [width, height, buffer.pitch, 0]);
        buffers.push((u32::try_from(framebuffer).ok()?, pixels, buffer.pitch as usize / 4));
    }
    if set_crtc(fd, buffers[0].0, [0, 0], Some(&mode)) != 0 {
        return None;
    }
    let mut lines = alloc::vec![format!("display_check: {}\n", name(&mode))];
    let cases = [("whole pictures", true, 2), ("a part, one buffer", false, 1), ("a part, two", false, 2)];
    for (what, is_whole, turns) in cases {
        let (mut drawing, mut waiting, mut longest) = (0, 0, 0);
        let mut times = Vec::new();
        let before = work()?;
        for index in 0..COUNT {
            let (framebuffer, pixels, row) = &mut buffers[index as usize % turns];
            let start = micros();
            let left = index as usize * 7 % (width as usize - SIDE);
            if is_whole {
                pixels.fill(index as u32 * 0x01_02_03);
            } else {
                for line in pixels.chunks_exact_mut(*row).take(SIDE) {
                    line[left..left + SIDE].fill(index as u32 * 0x01_02_03);
                }
                let area = [left, 0, left + SIDE, SIDE].map(|side| side as u16);
                update(fd, *framebuffer, &[area]);
            }
            let drawn = micros();
            if flip(fd, *framebuffer, Some(index)) != 0 {
                return None;
            }
            times.push(event(fd)?.1);
            let passed = micros() - drawn;
            drawing += drawn - start;
            waiting += passed;
            longest = longest.max(passed);
        }
        let after = work()?;
        let gaps: Vec<u64> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
        let usual = 1_000_000 / u64::from(mode.0[6]);
        lines.push(format!(
            "  {what}: drawn in {} us, shown {} us later (at most {longest}), {} us from one to the \
             next ({} to {}), {} late, {}% of the processors\n",
            drawing / COUNT,
            waiting / COUNT,
            gaps.iter().sum::<u64>() / gaps.len() as u64,
            gaps.iter().min()?,
            gaps.iter().max()?,
            gaps.iter().filter(|gap| **gap > usual * 3 / 2).count(),
            (after.0 - before.0) * 100 / (after.1 - before.1).max(1),
        ));
    }
    let _ = set_crtc(fd, 0, [0, 0], None);
    lines.iter().for_each(|line| print(line));
    Some(())
}

fn main(args: &[&[u8]]) -> i32 {
    match args.get(1).copied() {
        Some(b"show") => {
            let is_copied = args.get(3).copied() == Some(b"copied".as_slice());
            let _ = show(true, args.get(2).copied(), is_copied);
            print("display_check: cannot show a picture\n");
            return 1;
        }
        Some(b"sizes") => {
            let modes = find_all(open(O_RDWR)).map_or(Vec::new(), |found| found.2);
            for mode in &modes {
                let (width, height) = mode.size();
                print(&format!("{width}x{height}@{}\n", mode.0[6]));
            }
            return i32::from(modes.is_empty());
        }
        Some(b"speed") => {
            let is_done = measure(args.get(2).copied()).is_some();
            if !is_done {
                print("display_check: cannot show a picture\n");
            }
            return i32::from(!is_done);
        }
        Some(b"inside") => return inside(),
        Some(b"plugging") => return plugging(),
        Some(b"seat") => return in_seat(c"plugging"),
        None | Some(b"verbose") => {}
        Some(_) => {
            print("usage: display_check [verbose|show [SIZE]|sizes|speed [SIZE]|seat]\n");
            return 2;
        }
    }
    let checks = &mut Checks::new("display_check", args.len() > 1);
    let fd = open(O_RDWR | O_NONBLOCK);
    checks.that("open the screen", fd >= 0);
    if fd >= 0 {
        check_parts(checks, fd);
        check_buffers(checks, fd);
        check_pictures(checks, fd);
        check_sizes(checks, fd);
        let _ = sys::close(fd);
        check_memory(checks);
        check_seat(checks);
    }
    checks.finish()
}

ristux_userland::program_main!(main);
