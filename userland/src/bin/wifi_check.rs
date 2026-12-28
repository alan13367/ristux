//! Checks `/dev/wifi`: who may use it, and requests that are wrong or come at the wrong time. The
//! chip can be the stand-in of the kernel (`wifi=test`) or a real one. Nothing is joined, and no
//! frame is sent. No other program may have the device.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{vec, vec::Vec};

use ristux_userland::{
    checks::{Checks, millis, print, spawn, status_of},
    sys,
};

const DEVICE: &[u8] = b"/dev/wifi\0";
const O_RDWR: i32 = 2;
const O_NONBLOCK: i32 = 0o4000;
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;

const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EBUSY: isize = -16;
const EINVAL: isize = -22;

/// The first byte of a request, and of an event (`wireless/src/control.rs`).
const START: u8 = 0;
const STOP: u8 = 1;
const SEARCH: u8 = 2;
const SEARCH_FOR: u8 = 3;
const CONNECT: u8 = 4;
const JOINED: u8 = 5;
const USE_KEY: u8 = 6;
const OPEN: u8 = 7;
const SEND: u8 = 8;
const SEND_LOGIN: u8 = 9;
const LEAVE: u8 = 10;

const DONE: u8 = 0;
const FAILED: u8 = 1;
const STARTED: u8 = 2;
const FRAME: u8 = 4;
const SEARCH_END: u8 = 6;

const LONGEST: usize = 4096;

fn open(flags: i32) -> isize {
    sys::open(DEVICE.as_ptr(), O_RDWR | flags, 0)
}

/// Writes bytes from an address where nothing is.
fn write_from(fd: i32, address: usize, len: usize) -> isize {
    // SAFETY: only the kernel uses the address.
    unsafe { sys::syscall3(sys::NR_WRITE, fd as usize, address, len) }
}

/// What the file is ready for.
fn ready(fd: i32, events: i16, limit_ms: i32) -> i16 {
    let mut poll = sys::PollFd {
        fd,
        events,
        revents: 0,
    };
    sys::poll(&raw mut poll, 1, limit_ms);
    poll.revents
}

/// The next event, or nothing after some seconds.
fn event(fd: i32) -> Vec<u8> {
    const LIMIT_MS: i32 = 10_000;
    if ready(fd, POLLIN, LIMIT_MS) & POLLIN == 0 {
        return Vec::new();
    }
    let mut bytes = vec![0; LONGEST];
    let len = sys::read(fd, &mut bytes);
    bytes.truncate(len.max(0) as usize);
    bytes
}

/// Sends a request, and returns the first byte of its answer.
fn ask(fd: i32, request: &[u8]) -> Option<u8> {
    if sys::write(fd, request) != request.len() as isize {
        return None;
    }
    loop {
        match event(fd).first().copied() {
            Some(FRAME | STARTED | SEARCH_END) => {}
            answer => return answer,
        }
    }
}

fn check_access(checks: &mut Checks) {
    let user = status_of(|| {
        sys::setgid(1000);
        sys::setuid(1000);
        i32::from(open(0) != EACCES)
    });
    checks.is("a user may not open it", user as isize, 0);
    let first = open(0);
    checks.that("root may open it", first >= 0);
    checks.is("only one program may have it", open(0), EBUSY);
    sys::close(first as i32);
    let second = open(0);
    checks.that("somebody else can have it afterwards", second >= 0);
    sys::close(second as i32);
}

fn check_requests(checks: &mut Checks, fd: i32) {
    let wrong: [(&str, &[u8]); 9] = [
        ("an empty request", &[]),
        ("an unknown request", &[200]),
        ("a start with more", &[START, 0]),
        ("a name that is too long", &[SEARCH_FOR; 34]),
        ("a connection without an address", &[CONNECT, 1, 2, 3]),
        (
            "a channel in the wrong band",
            &[CONNECT, 2, 0, 0, 0, 1, 1, 1, 6, 100, 0, 1],
        ),
        ("a number without its flag", &[JOINED, 1, 0]),
        ("a key that is too short", &[USE_KEY, 0, 0, 1, 2, 3]),
        (
            "a key at a wrong place",
            &[
                USE_KEY, 4, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
            ],
        ),
    ];
    for (name, request) in wrong {
        let found = sys::write(fd, request);
        // Nothing at all is no request.
        let expected = if request.is_empty() {
            [0, EINVAL]
        } else {
            [EINVAL; 2]
        };
        checks.that(name, expected.contains(&found));
    }
    let long = vec![SEND; LONGEST + 1];
    checks.is("a request that is too long", sys::write(fd, &long), EINVAL);
    checks.is("a request from nowhere", write_from(fd, 8, 4), EFAULT);
    checks.is(
        "nothing is there to read",
        sys::read(fd, &mut [0; 64]),
        EAGAIN,
    );
    checks.is(
        "it takes requests",
        ready(fd, POLLIN | POLLOUT, 0) as isize,
        POLLOUT as isize,
    );
}

/// Everything but turning it off fails while it is off.
fn check_off(checks: &mut Checks, fd: i32) {
    let connect = [CONNECT, 2, 0, 0, 0, 1, 1, 0, 6, 100, 0, 1];
    for (name, request) in [
        ("a search while it is off", &[SEARCH][..]),
        ("a connection while it is off", &connect),
        ("a frame while it is off", &[SEND, 1, 2, 3]),
        ("opening while it is off", &[OPEN]),
    ] {
        checks.that(name, ask(fd, request) == Some(FAILED));
    }
    checks.that("turning it off twice", ask(fd, &[STOP]) == Some(DONE));
    checks.that(
        "leaving nothing while it is off",
        ask(fd, &[LEAVE]) == Some(DONE),
    );
}

fn check_on(checks: &mut Checks, fd: i32) {
    sys::write(fd, &[START]);
    let started = event(fd);
    checks.that("it starts", started.first() == Some(&STARTED));
    // An address, a country, and two bytes for each channel.
    checks.that(
        "it knows channels",
        started.len() > 9 && started.len() % 2 == 1,
    );
    checks.that("the start is answered", event(fd).first() == Some(&DONE));
    checks.that("it can start again", ask(fd, &[START]) == Some(DONE));

    let header = [0u8; 24];
    let frame = [&[SEND][..], &header].concat();
    for (name, request) in [
        ("a frame without a network", &frame[..]),
        ("a login without a network", &[SEND_LOGIN, 1]),
        (
            "a key without a network",
            &[&[USE_KEY, 0, 0][..], &[7; 16]].concat(),
        ),
        ("a number without a network", &[JOINED, 1, 0, 0]),
        ("opening without a network", &[OPEN]),
        // Channel 14 is only for Japan, and only for the oldest devices.
        (
            "a channel that is not allowed",
            &[CONNECT, 2, 0, 0, 0, 1, 1, 0, 14, 100, 0, 1],
        ),
    ] {
        checks.that(name, ask(fd, request) == Some(FAILED));
    }
    checks.that("leaving without a network", ask(fd, &[LEAVE]) == Some(DONE));

    checks.that("a search begins", ask(fd, &[SEARCH]) == Some(DONE));
    checks.that(
        "something is found",
        ready(fd, POLLIN, 15_000) & POLLIN != 0,
    );
    checks.is("a small buffer", sys::read(fd, &mut []), 0);
    checks.that("loses nothing", ready(fd, POLLIN, 0) & POLLIN != 0);
    let start = millis();
    let mut has_ended = false;
    while !has_ended && millis() - start < 15_000 {
        match event(fd).first() {
            Some(&SEARCH_END) => has_ended = true,
            Some(_) => {}
            None => break,
        }
    }
    checks.that("the search ends", has_ended);
}

/// The radio goes off with the program, also in the middle of something.
fn check_end(checks: &mut Checks) {
    let child = spawn(|| {
        let fd = open(O_NONBLOCK) as i32;
        let is_on = ask(fd, &[START]) == Some(DONE) && ask(fd, &[SEARCH]) == Some(DONE);
        sys::exit_group(i32::from(!is_on));
    });
    let (_, status) = ristux_userland::checks::wait(child, 0);
    checks.is("a program ends during a search", status as isize, 0);
    let fd = open(O_NONBLOCK) as i32;
    checks.that("the radio is free again", fd >= 0);
    checks.that("it was turned off", ask(fd, &[SEARCH]) == Some(FAILED));
    checks.that(
        "it starts for the next one",
        ask(fd, &[START]) == Some(DONE),
    );
    sys::close(fd);
}

fn main(args: &[&[u8]]) -> i32 {
    let mut checks = Checks::new("wifi_check", args.contains(&&b"-v"[..]));
    check_access(&mut checks);
    let fd = open(O_NONBLOCK);
    if fd < 0 {
        print("wifi_check: /dev/wifi cannot be opened\n");
        return 1;
    }
    let fd = fd as i32;
    check_requests(&mut checks, fd);
    check_off(&mut checks, fd);
    check_on(&mut checks, fd);
    sys::close(fd);
    check_end(&mut checks);
    checks.finish()
}

ristux_userland::program_main!(main);
