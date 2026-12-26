//! Checks internet sockets against what Linux does.
//!
//! `net_check` runs all checks within this computer, and `net_check verbose` also shows
//! those that pass. `net_check outside HOST PORT [verbose]` sends a lot through the network card to
//! a server that sends everything back.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use ristux_userland::{
    checks::{Checks, micros, millis, print, sleep, spawn, status_of, wait},
    installer_support::read_file,
    net,
    sys::{self, EpollEvent, SockAddrIn},
};

const EPERM: isize = -1;
const EINTR: isize = -4;
const EAGAIN: isize = -11;
const E2BIG: isize = -7;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const EPIPE: isize = -32;
const EDESTADDRREQ: isize = -89;
const EMSGSIZE: isize = -90;
const EADDRINUSE: isize = -98;
const EADDRNOTAVAIL: isize = -99;
const ECONNRESET: isize = -104;
const EISCONN: isize = -106;
const ENOTCONN: isize = -107;
const ECONNREFUSED: isize = -111;
const EALREADY: isize = -114;
const EINPROGRESS: isize = -115;

const INET: i32 = 2;
const STREAM: i32 = 1;
const DATAGRAM: i32 = 2;
const RAW: i32 = 3;
const NONBLOCK: i32 = 0o4000;

const IP: i32 = 0;
const TTL: i32 = 2;
const RECEIVE_TTL: i32 = 12;
const ICMP: i32 = 1;

const PEEK: i32 = 2;
const TRUNCATED: i32 = 0x20;
const DONTWAIT: i32 = 0x40;
const WAITALL: i32 = 0x100;
const NOSIGNAL: i32 = 0x4000;

const SOCKET: i32 = 1;
const REUSE: i32 = 2;
const ERROR: i32 = 4;
const RECEIVE_TIMEOUT: i32 = 20;
const TCP: i32 = 6;
const NODELAY: i32 = 1;

const IN: i16 = 1;
const OUT: i16 = 4;
const ERR: i16 = 8;
const HUP: i16 = 0x10;
const EDGE: u32 = 1 << 31;

const SIGKILL: u8 = 9;

const HERE: [u8; 4] = [127, 0, 0, 1];
const EVERYWHERE: [u8; 4] = [0; 4];

fn socket(kind: i32) -> i32 {
    sys::socket(INET, kind, 0) as i32
}

fn at(ip: [u8; 4], port: u16) -> SockAddrIn {
    SockAddrIn::new(ip, port)
}

fn close(fds: impl IntoIterator<Item = i32>) {
    for fd in fds {
        let _ = sys::close(fd);
    }
}

fn bound(kind: i32, ip: [u8; 4], port: u16) -> (i32, isize) {
    let fd = socket(kind);
    (fd, sys::bind(fd, &at(ip, port)))
}

/// A listener on a free port of this computer, and the port.
fn listener(backlog: i32) -> (i32, u16) {
    let (fd, _) = bound(STREAM, HERE, 0);
    let _ = sys::listen(fd, backlog);
    (fd, port_of(fd))
}

fn port_of(fd: i32) -> u16 {
    own_address(fd).1
}

fn own_address(fd: i32) -> ([u8; 4], u16) {
    let mut address = at(EVERYWHERE, 0);
    let mut len = 16;
    let _ = sys::getsockname(fd, &mut address, &mut len);
    (address.addr, u16::from_be(address.port))
}

fn connected(port: u16) -> i32 {
    let fd = socket(STREAM);
    let _ = sys::connect(fd, &at(HERE, port));
    fd
}

/// Both ends of a connection within this computer.
fn pair() -> [i32; 2] {
    let (listener, port) = listener(1);
    let client = connected(port);
    let server = sys::accept4(listener, 0) as i32;
    close([listener]);
    [client, server]
}

fn set_option(fd: i32, level: i32, name: i32, value: i32) -> isize {
    sys::setsockopt(fd, level, name, value.to_le_bytes().as_ptr(), 4)
}

fn error_of(fd: i32) -> i32 {
    let mut value = [0; 4];
    let _ = sys::getsockopt(fd, SOCKET, ERROR, value.as_mut_ptr(), &mut 4);
    i32::from_le_bytes(value)
}

fn ready(fd: i32, timeout: i32) -> i16 {
    let mut poll = sys::PollFd {
        fd,
        events: IN | OUT,
        revents: 0,
    };
    let _ = sys::poll(&mut poll, 1, timeout);
    poll.revents
}

fn gets(fd: i32, expected: &[u8]) -> bool {
    let mut data = [0; 64];
    let len = sys::recvfrom(fd, &mut data, 0);
    len == expected.len() as isize && data.starts_with(expected)
}

fn receive(fd: i32, flags: i32) -> isize {
    sys::recvfrom(fd, &mut [0; 64], flags)
}

fn send_to(fd: i32, data: &[u8], to: &SockAddrIn) -> isize {
    let to = core::ptr::from_ref(to) as usize;
    // SAFETY: the pointers and lengths belong to live values.
    unsafe {
        let data_ptr = data.as_ptr() as usize;
        sys::syscall6(sys::NR_SENDTO, fd as usize, data_ptr, data.len(), 0, to, 16)
    }
}

fn receive_from(fd: i32, buffer: &mut [u8], from: &mut SockAddrIn) -> isize {
    let mut from_len = 16u32;
    let from = core::ptr::from_mut(from) as usize;
    // SAFETY: the pointers and lengths belong to live values.
    unsafe {
        let from_len = &raw mut from_len as usize;
        let data = buffer.as_mut_ptr() as usize;
        let len = buffer.len();
        sys::syscall6(sys::NR_RECVFROM, fd as usize, data, len, 0, from, from_len)
    }
}

/// The states of all TCP sockets with these ports, as the kernel lists them.
fn states(ports: &[u16]) -> Vec<String> {
    let fd = sys::open(c"/proc/net/sockets".as_ptr().cast(), 0, 0) as i32;
    let mut text = Vec::new();
    let mut buffer = vec![0; 65536];
    while let Ok(len @ 1..) = usize::try_from(sys::read(fd, &mut buffer)) {
        text.extend_from_slice(&buffer[..len]);
    }
    close([fd]);
    let endings: Vec<String> = ports.iter().map(|port| format!(":{port}")).collect();
    String::from_utf8_lossy(&text)
        .lines()
        .filter(|line| {
            endings
                .iter()
                .all(|ending| line.split(' ').take(2).any(|end| end.ends_with(ending)))
        })
        .filter_map(|line| line.split(' ').nth(2).map(String::from))
        .collect()
}

fn check_addresses(checks: &mut Checks) {
    let (fd, result) = bound(STREAM, HERE, 0);
    checks.is("any port", result, 0);
    let port = port_of(fd);
    checks.that("a high one", port >= 1024);
    checks.is("only once", sys::bind(fd, &at(HERE, 0)), EINVAL);
    for (name, ip) in [("the same address", HERE), ("all addresses", EVERYWHERE)] {
        let (other, result) = bound(STREAM, ip, port);
        checks.is(name, result, EADDRINUSE);
        close([other]);
    }
    let (other, result) = bound(STREAM, [127, 0, 0, 2], port);
    checks.is("another address", result, 0);
    let (datagram, result) = bound(DATAGRAM, HERE, port);
    checks.is("another protocol", result, 0);
    let (foreign, result) = bound(STREAM, [8, 8, 8, 8], 0);
    checks.is("a foreign address", result, EADDRNOTAVAIL);
    close([fd, other, datagram, foreign]);
    let (again, result) = bound(STREAM, HERE, port);
    checks.is("free after closing", result, 0);
    close([again]);
    let status = status_of(|| {
        let _ = sys::setuid(1000);
        i32::from(bound(STREAM, HERE, 80).1 != EACCES)
    });
    checks.is("a system port", status as isize, 0);

    // A listener for one address must not answer for the others.
    let (narrow, port) = listener(1);
    let wrong = socket(STREAM);
    checks.is(
        "a listener for another address",
        sys::connect(wrong, &at([127, 0, 0, 2], port)),
        ECONNREFUSED,
    );
    close([narrow, wrong]);

    let (wide, _) = bound(STREAM, EVERYWHERE, 0);
    let port = port_of(wide);
    let _ = sys::listen(wide, 2);
    let client = socket(STREAM);
    checks.is(
        "connect to 0.0.0.0",
        sys::connect(client, &at(EVERYWHERE, port)),
        0,
    );
    let mut peer = at(EVERYWHERE, 0);
    let server = sys::accept(wide, &mut peer, &mut 16) as i32;
    checks.that(
        "accept tells who it is",
        (peer.addr, u16::from_be(peer.port)) == own_address(client),
    );
    checks.that("the address in use", own_address(server) == (HERE, port));

    // While a connection is left, only a program that asks for it gets the port.
    close([wide, server]);
    let _ = receive(client, 0);
    let (other, result) = bound(STREAM, HERE, port);
    checks.is("a port with an old connection", result, EADDRINUSE);
    let _ = set_option(other, SOCKET, REUSE, 1);
    checks.is(
        "and with SO_REUSEADDR",
        sys::bind(other, &at(HERE, port)),
        0,
    );
    checks.is("it can listen", sys::listen(other, 1), 0);
    close([other, client]);
}

/// `struct ifreq`: a name, and room for an answer.
fn asked(name: &[u8]) -> [u8; 40] {
    let mut request = [0; 40];
    request[..name.len()].copy_from_slice(name);
    request
}

/// Root can change the address of a card. In the end, DHCP decides again.
fn check_settings(checks: &mut Checks) {
    const ADD_ROUTE: usize = 0x890b;
    const REMOVE_ROUTE: usize = 0x890c;
    const FLAGS: usize = 0x8913;
    const SET_FLAGS: usize = 0x8914;
    const ADDRESS: usize = 0x8915;
    const SET_ADDRESS: usize = 0x8916;
    const MASK: usize = 0x891b;
    const SET_MASK: usize = 0x891c;
    const AUTOMATIC: usize = 0x89f0;
    const NAMES: usize = 0x89f1;
    const EPERM: isize = -1;
    const ESRCH: isize = -3;
    const EFAULT: isize = -14;
    const EEXIST: isize = -17;
    const ENODEV: isize = -19;
    const EINVAL: isize = -22;
    const EOPNOTSUPP: isize = -95;
    const EAFNOSUPPORT: isize = -97;
    const EADDRNOTAVAIL: isize = -99;
    const ENETUNREACH: isize = -101;

    let fd = socket(DATAGRAM);
    let with = |request: usize, name: &[u8], value: &[u8]| {
        let mut data = asked(name);
        data[16..16 + value.len()].copy_from_slice(value);
        let result = sys::ioctl(fd, request, data.as_mut_ptr() as usize);
        (result, data)
    };
    let address = |[a, b, c, d]: [u8; 4]| [2, 0, 0, 0, a, b, c, d];
    let get = |request: usize| {
        let (result, data) = with(request, b"eth0", &[]);
        (result == 0).then_some([data[20], data[21], data[22], data[23]])
    };
    let set = |request: usize, ip: [u8; 4]| with(request, b"eth0", &address(ip)).0;
    let route = |request: usize, to: [u8; 4], gateway: [u8; 4], card: *const u8| {
        let mut data = [0u8; 120];
        data[8..16].copy_from_slice(&address(to));
        data[24..32].copy_from_slice(&address(gateway));
        data[88..96].copy_from_slice(&(card as usize).to_le_bytes());
        sys::ioctl(fd, request, data.as_mut_ptr() as usize)
    };
    let any = core::ptr::null();
    let has_line = |file: &[u8], line: &[u8]| {
        let text = ristux_userland::installer_support::read_file(file).unwrap_or_default();
        text.split(|byte| *byte == b'\n')
            .any(|it| it.starts_with(line))
    };

    checks.is(
        "lo keeps its address",
        with(SET_ADDRESS, b"lo", &address([10, 0, 0, 1])).0,
        EOPNOTSUPP,
    );
    checks.is("lo stays on", with(SET_FLAGS, b"lo", &[0]).0, EOPNOTSUPP);
    checks.is(
        "a card that is not there",
        with(SET_ADDRESS, b"nosuch0", &address([10, 0, 0, 1])).0,
        ENODEV,
    );
    checks.is(
        "settings at a bad address",
        sys::ioctl(fd, SET_ADDRESS, 16),
        EFAULT,
    );
    checks.is(
        "a route at a bad address",
        sys::ioctl(fd, ADD_ROUTE, 16),
        EFAULT,
    );
    if with(FLAGS, b"eth0", &[]).0 != 0 {
        close([fd]);
        return;
    }

    let child = sys::fork();
    if child == 0 {
        let _ = sys::setuid(1000);
        let requests = [SET_FLAGS, SET_ADDRESS, SET_MASK, AUTOMATIC, NAMES];
        let is_refused = requests
            .iter()
            .all(|request| set(*request, [10, 9, 8, 7]) == EPERM)
            && route(ADD_ROUTE, [0; 4], [10, 9, 8, 1], any) == EPERM
            && route(REMOVE_ROUTE, [0; 4], [0; 4], any) == EPERM;
        sys::exit(i32::from(!is_refused));
    }
    let mut status = -1;
    let _ = sys::wait4(child, &raw mut status, 0, 0);
    checks.is("only root changes a card", status as isize, 0);

    checks.is("no address", set(SET_ADDRESS, [0; 4]), 0);
    checks.is(
        "then there is none",
        with(ADDRESS, b"eth0", &[]).0,
        EADDRNOTAVAIL,
    );
    checks.is(
        "a mask without an address",
        set(SET_MASK, [255, 255, 255, 0]),
        EADDRNOTAVAIL,
    );
    checks.is(
        "a route without an address",
        route(ADD_ROUTE, [0; 4], [10, 9, 8, 1], any),
        ENETUNREACH,
    );
    checks.is("an address", set(SET_ADDRESS, [10, 9, 8, 7]), 0);
    checks.that("it is there", get(ADDRESS) == Some([10, 9, 8, 7]));
    checks.that("the usual mask", get(MASK) == Some([255, 0, 0, 0]));
    checks.is("another mask", set(SET_MASK, [255, 255, 255, 0]), 0);
    checks.that("the mask is there", get(MASK) == Some([255, 255, 255, 0]));
    checks.is("a mask with holes", set(SET_MASK, [255, 0, 255, 0]), EINVAL);
    checks.is("an address for all", set(SET_ADDRESS, [255; 4]), EINVAL);
    checks.is(
        "an address of a group",
        set(SET_ADDRESS, [224, 0, 0, 1]),
        EINVAL,
    );
    checks.is(
        "another family",
        with(SET_ADDRESS, b"eth0", &[10, 0, 0, 0, 1, 2, 3, 4]).0,
        EAFNOSUPPORT,
    );
    checks.is(
        "no router yet",
        route(REMOVE_ROUTE, [0; 4], [0; 4], any),
        ESRCH,
    );
    checks.is(
        "a router far away",
        route(ADD_ROUTE, [0; 4], [10, 9, 7, 1], c"eth0".as_ptr().cast()),
        ENETUNREACH,
    );
    checks.is("a router", route(ADD_ROUTE, [0; 4], [10, 9, 8, 1], any), 0);
    checks.that(
        "it is used",
        has_line(b"/proc/net/route", b"eth0\t00000000\t0108090A\t"),
    );
    checks.is(
        "a second router",
        route(ADD_ROUTE, [0; 4], [10, 9, 8, 2], any),
        EEXIST,
    );
    checks.is(
        "a route without its mask",
        route(ADD_ROUTE, [10, 1, 0, 0], [10, 9, 8, 2], any),
        EINVAL,
    );
    checks.is("who looks up names", set(NAMES, [10, 9, 8, 3]), 0);
    checks.that(
        "it is in the list",
        has_line(b"/proc/net/pnp", b"nameserver 10.9.8.3"),
    );
    checks.is("a neighbor address", set(SET_ADDRESS, [10, 9, 8, 6]), 0);
    checks.that(
        "the router stays",
        has_line(b"/proc/net/route", b"eth0\t00000000\t0108090A\t"),
    );
    checks.is(
        "the wrong router",
        route(REMOVE_ROUTE, [0; 4], [10, 9, 8, 2], any),
        ESRCH,
    );
    checks.is("off", with(SET_FLAGS, b"eth0", &[0]).0, 0);
    checks.is(
        "it is off",
        (with(FLAGS, b"eth0", &[]).1[16] & 0x41) as isize,
        0,
    );
    checks.that("no routes", !has_line(b"/proc/net/route", b"eth0"));
    checks.that("the address stays", get(ADDRESS) == Some([10, 9, 8, 6]));
    let client = socket(DATAGRAM);
    checks.is(
        "nothing goes out",
        sys::connect(client, &SockAddrIn::new([10, 9, 8, 1], 9)),
        ENETUNREACH,
    );
    close([client]);
    checks.is("on", with(SET_FLAGS, b"eth0", &[1]).0, 0);
    checks.is(
        "it is on",
        (with(FLAGS, b"eth0", &[]).1[16] & 1) as isize,
        1,
    );
    checks.is(
        "no router again",
        route(REMOVE_ROUTE, [0; 4], [10, 9, 8, 1], any),
        0,
    );
    checks.is("DHCP", set(AUTOMATIC, [0; 4]), 0);
    let mut is_back = false;
    for _ in 0..100 {
        is_back = get(ADDRESS).is_some_and(|ip| ip[1] != 9);
        if is_back {
            break;
        }
        let _ = sys::nanosleep(&sys::Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        });
    }
    checks.that("it finds an address", is_back);
    close([fd]);
}

fn check_interfaces(checks: &mut Checks) {
    const NAME: usize = 0x8910;
    const LIST: usize = 0x8912;
    const FLAGS: usize = 0x8913;
    const ADDRESS: usize = 0x8915;
    const MASK: usize = 0x891b;
    const LARGEST: usize = 0x8921;
    const HARDWARE: usize = 0x8927;
    const INDEX: usize = 0x8933;
    const ENODEV: isize = -19;
    const ENOTTY: isize = -25;
    const EFAULT: isize = -14;

    let fd = socket(DATAGRAM);
    let ask = |request: usize, name: &[u8]| {
        let mut data = asked(name);
        let result = sys::ioctl(fd, request, data.as_mut_ptr() as usize);
        (result, data)
    };
    let (result, data) = ask(ADDRESS, b"lo");
    checks.is("the address of lo", result, 0);
    checks.that(
        "it is this computer",
        data[16..24] == [2, 0, 0, 0, 127, 0, 0, 1],
    );
    checks.that(
        "the mask of lo",
        ask(MASK, b"lo").1[20..24] == [255, 0, 0, 0],
    );
    checks.that("the flags of lo", ask(FLAGS, b"lo").1[16..18] == [0x49, 0]);
    checks.that(
        "the number of lo",
        ask(INDEX, b"lo").1[16..20] == [1, 0, 0, 0],
    );
    checks.that(
        "the packets of lo",
        ask(LARGEST, b"lo").1[16..20] == [0, 0, 1, 0],
    );
    checks.that(
        "the hardware of lo",
        ask(HARDWARE, b"lo").1[16..18] == [4, 3],
    );
    checks.is("no such interface", ask(ADDRESS, b"nosuch0").0, ENODEV);
    checks.is("a name without an end", ask(ADDRESS, &[b'x'; 16]).0, ENODEV);
    checks.is("a bad address", sys::ioctl(fd, ADDRESS, 16), EFAULT);

    let mut data = asked(b"");
    data[16] = 1;
    let result = sys::ioctl(fd, NAME, data.as_mut_ptr() as usize);
    checks.that("the name of number 1", result == 0 && &data[..3] == b"lo\0");
    data[16] = 99;
    let result = sys::ioctl(fd, NAME, data.as_mut_ptr() as usize);
    checks.is("the name of number 99", result, ENODEV);

    // `struct ifconf`: the size of the room, and where it is.
    let list = |room: usize, place: usize| {
        let mut head = [room, place];
        let result = sys::ioctl(fd, LIST, head.as_mut_ptr() as usize);
        (result, head[0] & 0xffff_ffff)
    };
    let (result, size) = list(0, 0);
    checks.that(
        "the size of the list",
        result == 0 && size >= 40 && size % 40 == 0,
    );
    let mut room = [0u8; 400];
    let place = room.as_mut_ptr() as usize;
    checks.that("the list", list(400, place) == (0, size));
    checks.that("it begins with lo", &room[..3] == b"lo\0");
    checks.that(
        "with its address",
        room[16..24] == [2, 0, 0, 0, 127, 0, 0, 1],
    );
    checks.that("room for one", list(79, place) == (0, 40));
    checks.that("room for none", list(39, place) == (0, 0));
    checks.is("a list at a bad address", list(400, 16).0, EFAULT);
    close([fd]);

    let mut pipe = [0; 2];
    let _ = sys::pipe(pipe.as_mut_ptr());
    let mut data = asked(b"lo");
    let result = sys::ioctl(pipe[0], ADDRESS, data.as_mut_ptr() as usize);
    checks.is("only for sockets", result, ENOTTY);
    close(pipe);
}

/// Asks with a netlink socket, and returns the kind and contents of each answer until the last
/// one.
fn ask(fd: i32, kind: u16, flags: u16, body: &[u8]) -> Vec<(u16, Vec<u8>)> {
    const ERROR: u16 = 2;
    const DONE: u16 = 3;
    let mut question = Vec::new();
    question.extend(((16 + body.len()) as u32).to_le_bytes());
    question.extend(kind.to_le_bytes());
    question.extend(flags.to_le_bytes());
    question.extend(77_u32.to_le_bytes());
    question.extend(0_u32.to_le_bytes());
    question.extend(body);
    let _ = sys::write(fd, &question);
    let mut answers = Vec::new();
    loop {
        let mut buffer = [0; 4096];
        let len = sys::recvfrom(fd, &mut buffer, DONTWAIT);
        let Ok(len) = usize::try_from(len) else {
            return answers;
        };
        let is_ours = buffer[8..12] == 77_u32.to_le_bytes();
        let kind = u16::from_le_bytes([buffer[4], buffer[5]]);
        let size = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
        if !is_ours || size != len {
            return Vec::new();
        }
        answers.push((kind, buffer[16..len].to_vec()));
        if matches!(kind, ERROR | DONE) {
            return answers;
        }
    }
}

/// Questions about the network with netlink sockets, as `getifaddrs` asks them.
fn check_questions(checks: &mut Checks) {
    const NETLINK: i32 = 16;
    const RAW: i32 = 3;
    const REQUEST: u16 = 1;
    const LIST: u16 = 0x301;
    const NO_DEVICE: [u8; 4] = (-19_i32).to_le_bytes();
    let fd = sys::socket(NETLINK, RAW, 0) as i32;
    checks.that("a socket for questions", fd >= 0);
    let mut address = SockAddrIn {
        family: NETLINK as u16,
        ..at([0; 4], 0)
    };
    checks.is("bind", sys::bind(fd, &address), 0);
    let mut len = 16;
    let _ = sys::getsockname(fd, &mut address, &mut len);
    let own = u32::from_ne_bytes(address.addr);
    checks.that(
        &format!("it has our number ({own})"),
        len == 12 && own as isize == sys::getpid(),
    );
    checks.is("nothing to read", receive(fd, DONTWAIT), EAGAIN);

    let links = ask(fd, 18, LIST, &[0; 16]);
    checks.that("a list of interfaces", links.len() >= 2);
    checks.that("ends", links.last().is_some_and(|(kind, _)| *kind == 3));
    let has = |bytes: &[u8], part: &[u8]| bytes.windows(part.len()).any(|found| found == part);
    checks.that(
        "lo comes first",
        links.first().is_some_and(|(kind, link)| {
            *kind == 16 && link[4..8] == [1, 0, 0, 0] && has(link, b"\x07\0\x03\0lo\0")
        }),
    );
    let addresses = ask(fd, 22, LIST, &[2, 0, 0, 0, 0, 0, 0, 0]);
    checks.that(
        "its address",
        addresses.first().is_some_and(|(kind, address)| {
            *kind == 20
                && address[..8] == [2, 8, 0x80, 254, 1, 0, 0, 0]
                && has(address, &[8, 0, 2, 0, 127, 0, 0, 1])
        }),
    );
    let other = ask(fd, 22, LIST, &[10, 0, 0, 0, 0, 0, 0, 0]);
    checks.that(
        "those of IPv6",
        other.first().is_some_and(|(kind, address)| {
            *kind == 20 && address[..8] == [10, 128, 0x80, 254, 1, 0, 0, 0]
        }),
    );
    let routes = ask(fd, 26, LIST, &[2; 12]);
    checks.that(
        "routes",
        routes.iter().all(|(kind, _)| matches!(kind, 24 | 3)) && !routes.is_empty(),
    );
    let mut first = [0; 16];
    first[4] = 1;
    let one = ask(fd, 18, REQUEST, &first);
    checks.that("one interface", one.len() == 1 && one[0].0 == 16);
    first[4] = 99;
    let one = ask(fd, 18, REQUEST, &first);
    checks.that(
        "one that is missing",
        one.len() == 1 && one[0].0 == 2 && one[0].1[..4] == NO_DEVICE,
    );
    let change = ask(fd, 16, REQUEST, &first);
    checks.that("no changes", change.len() == 1 && change[0].0 == 2);
    checks.is("a part of a question", sys::write(fd, &[9; 7]), 7);
    checks.is("has no answer", receive(fd, DONTWAIT), EAGAIN);
    close([fd]);
    let other = sys::socket(NETLINK, RAW, 9);
    checks.is("other protocols", other, -93);
}

fn check_connecting(checks: &mut Checks) {
    let (listener, port) = listener(8);
    let client = socket(STREAM);
    checks.is("not connected", receive(client, 0), ENOTCONN);
    checks.is("connect", sys::connect(client, &at(HERE, port)), 0);
    checks.is("again", sys::connect(client, &at(HERE, port)), EISCONN);
    checks.is("listen on it", sys::listen(client, 1), EINVAL);
    checks.is("a listener cannot read", receive(listener, 0), ENOTCONN);
    let server = sys::accept4(listener, NONBLOCK) as i32;
    checks.is("nothing to read yet", receive(server, 0), EAGAIN);
    let _ = sys::fcntl(listener, 4, NONBLOCK as isize);
    checks.is("nobody else", sys::accept4(listener, 0), EAGAIN);
    close([client, server]);

    // Without waiting
    let fd = sys::socket(INET, STREAM | NONBLOCK, 0) as i32;
    let result = sys::connect(fd, &at(HERE, port));
    checks.that(
        "connect at once or later",
        [0, EINPROGRESS].contains(&result),
    );
    checks.is("then it can write", ready(fd, 1000).into(), OUT.into());
    checks.is("no error", error_of(fd) as isize, 0);
    close([fd]);

    let fd = sys::socket(INET, STREAM | NONBLOCK, 0) as i32;
    let result = sys::connect(fd, &at(HERE, 1));
    checks.that(
        "nobody listens",
        [ECONNREFUSED, EINPROGRESS].contains(&result),
    );
    if result == EINPROGRESS {
        checks.that("poll shows it", ready(fd, 1000) & ERR != 0);
        checks.is("SO_ERROR", error_of(fd) as isize, -ECONNREFUSED);
    }
    checks.is("only once", error_of(fd) as isize, 0);
    let _ = sys::fcntl(fd, 4, 0);
    checks.is("another attempt", sys::connect(fd, &at(HERE, port)), 0);
    close([fd]);

    // Nobody answers at this address, which belongs to no network.
    let fd = sys::socket(INET, STREAM | NONBLOCK, 0) as i32;
    let silent = at([192, 0, 2, 1], 80);
    if sys::connect(fd, &silent) == EINPROGRESS {
        checks.is("still trying", sys::connect(fd, &silent), EALREADY);
        checks.is("not writable", ready(fd, 0).into(), 0);
    }
    close([fd]);

    // Connecting to itself is odd, but allowed.
    let (own, _) = bound(STREAM, HERE, 0);
    let address = at(HERE, port_of(own));
    checks.is("to itself", sys::connect(own, &address), 0);
    let _ = sys::write(own, b"echo");
    checks.that("and gets it", gets(own, b"echo"));
    close([own]);

    // When a listener goes, those who wait there learn it.
    let waiting = connected(port);
    checks.is("before accept", sys::write(waiting, b"hello"), 5);
    close([listener]);
    checks.is("the listener is gone", receive(waiting, 0), ECONNRESET);
    checks.is("the error is over", receive(waiting, 0), 0);
    checks.is(
        "and it cannot write",
        sys::sendto(waiting, b"x", NOSIGNAL),
        EPIPE,
    );
    close([waiting]);
}

fn check_backlog(checks: &mut Checks) {
    let (listener, port) = listener(2);
    let clients: Vec<i32> = (0..5)
        .map(|_| {
            let fd = sys::socket(INET, STREAM | NONBLOCK, 0) as i32;
            let _ = sys::connect(fd, &at(HERE, port));
            fd
        })
        .collect();
    let count = clients.iter().filter(|fd| ready(**fd, 0) == OUT).count();
    checks.is("only some fit", count as isize, 2);
    // The others get through when there is room, because they ask again.
    let servers: Vec<i32> = (0..5).map(|_| sys::accept4(listener, 0) as i32).collect();
    checks.that("all get through", servers.iter().all(|fd| *fd >= 0));
    checks.that(
        "all are connected",
        clients.iter().all(|fd| ready(*fd, 1000) == OUT),
    );
    close(servers.into_iter().chain(clients).chain([listener]));
}

fn check_ending(checks: &mut Checks) {
    let [client, server] = pair();
    let _ = sys::write(client, b"question");
    checks.is("shut down one direction", sys::shutdown(client, 1), 0);
    checks.is(
        "no more writing",
        sys::sendto(client, b"x", NOSIGNAL),
        EPIPE,
    );
    checks.that("the data comes first", gets(server, b"question"));
    checks.is("then the end", receive(server, 0), 0);
    checks.is("again", receive(server, 0), 0);
    checks.is(
        "the other direction works",
        sys::write(server, b"answer"),
        6,
    );
    checks.that("and arrives", gets(client, b"answer"));
    checks.is("poll before the end", ready(client, 0).into(), 0);
    close([server]);
    checks.that(
        "poll after the end",
        ready(client, 0) & (IN | HUP) == IN | HUP,
    );
    checks.is("the end", receive(client, 0), 0);
    close([client]);

    let [client, server] = pair();
    let _ = sys::shutdown(client, 0);
    checks.is("reading is shut", receive(client, 0), 0);
    checks.is("writing is not", sys::write(client, b"still"), 5);
    checks.that("and arrives", gets(server, b"still"));
    close([client, server]);

    // Closing with data that nobody has read tells the other end about the loss.
    let [client, server] = pair();
    let _ = sys::write(client, b"unread");
    close([server]);
    checks.is("a reset", receive(client, 0), ECONNRESET);
    close([client]);

    // It does not take away what came before.
    let [client, server] = pair();
    let _ = sys::write(client, b"unread");
    let _ = sys::write(server, b"answer");
    close([server]);
    checks.that("the data before a reset", gets(client, b"answer"));
    checks.is("then the reset", receive(client, 0), ECONNRESET);
    checks.is("then the end", receive(client, 0), 0);
    close([client]);

    // Writing to somebody who is gone
    let [client, server] = pair();
    close([server]);
    checks.is("the first write", sys::write(client, b"x"), 1);
    let status = status_of(|| {
        let _ = error_of(client);
        let _ = sys::write(client, b"x");
        0
    });
    checks.is("then a signal", status as isize, 13);
    close([client]);

    // A read ends when the other end does.
    let [client, server] = pair();
    let start = millis();
    let child = spawn(|| {
        let _ = sleep(30);
        0
    });
    close([client]);
    checks.is("the last copy is closed", receive(server, 0), 0);
    checks.takes("when the child ends", millis() - start, 30);
    let _ = wait(child, 0);
    close([server]);

    let [client, server] = pair();
    let limit = [0i64, 50_000];
    let _ = sys::setsockopt(client, SOCKET, RECEIVE_TIMEOUT, limit.as_ptr().cast(), 16);
    let start = millis();
    checks.is("a time limit", receive(client, 0), EAGAIN);
    checks.takes("a time limit", millis() - start, 50);
    close([client, server]);
    let fresh = socket(STREAM);
    checks.is(
        "shut down without a connection",
        sys::shutdown(fresh, 2),
        ENOTCONN,
    );
    close([fresh]);
}

fn pattern(position: usize) -> u8 {
    (position * 7 + position / 251) as u8
}

/// Sends so many bytes in uneven pieces.
fn send_pattern(fd: i32, amount: usize) -> bool {
    let data: Vec<u8> = (0..amount.min(251 * 256 * 4)).map(pattern).collect();
    let mut sent = 0;
    let mut size = 1;
    while sent < amount {
        size = size * 5 % 99_991 + 1;
        // The pattern repeats after this many bytes.
        let start = sent % data.len();
        let end = data.len().min(start + size).min(start + amount - sent);
        let Ok(count @ 1..) = usize::try_from(sys::write(fd, &data[start..end])) else {
            return false;
        };
        sent += count;
    }
    true
}

/// Reads until the end or the amount, and says whether all of it is right.
fn check_pattern(fd: i32, amount: usize) -> bool {
    let expected: Vec<u8> = (0..amount.min(251 * 256 * 4)).map(pattern).collect();
    let mut buffer = vec![0; 70_001];
    let mut read = 0;
    while read < amount {
        let len = buffer.len().min(amount - read);
        let Ok(count @ 1..) = usize::try_from(sys::read(fd, &mut buffer[..len])) else {
            return false;
        };
        let mut bytes = &buffer[..count];
        while !bytes.is_empty() {
            let start = read % expected.len();
            let len = bytes.len().min(expected.len() - start);
            if bytes[..len] != expected[start..start + len] {
                return false;
            }
            read += len;
            bytes = &bytes[len..];
        }
    }
    true
}

/// Sends a lot from the first to the second, which may be the same. Returns MiB/s.
fn transfer(from: i32, to: i32, amount: usize) -> Option<u64> {
    let start = micros();
    let child = spawn(|| i32::from(!send_pattern(from, amount)));
    let is_right = check_pattern(to, amount);
    let time = (micros() - start).max(1);
    let has_sent = wait(child, 0).1 == 0;
    (is_right && has_sent).then_some(amount as u64 * 1_000_000 / time >> 20)
}

fn check_amounts(checks: &mut Checks) {
    let [client, server] = pair();
    let speed = transfer(client, server, 40 << 20);
    checks.that(
        &format!("40 MiB ({} MiB/s)", speed.unwrap_or(0)),
        speed.is_some(),
    );
    // Both directions at once
    let other = spawn(|| i32::from(transfer(server, client, 8 << 20).is_none()));
    checks.that("one way", transfer(client, server, 8 << 20).is_some());
    checks.is("the other way", wait(other, 0).1 as isize, 0);

    // One call takes everything, however much it is.
    let child = spawn(|| {
        let data: Vec<u8> = (0..3 << 20).map(pattern).collect();
        i32::from(sys::write(client, &data) != data.len() as isize)
    });
    let _ = sleep(20);
    let mut data = vec![0; 3 << 20];
    checks.is(
        "MSG_WAITALL",
        sys::recvfrom(server, &mut data[..200_000], WAITALL),
        200_000,
    );
    let mut read = 200_000;
    while read < data.len() {
        read += sys::read(server, &mut data[read..]).max(0) as usize;
    }
    checks.that(
        "a big write",
        data.iter().zip(0..).all(|(byte, at)| *byte == pattern(at)),
    );
    checks.is("a big write", wait(child, 0).1 as isize, 0);

    // Without a reader there is room for some, and then none. Both ends have more after so much
    // work: up to 4 MiB each.
    let _ = sys::fcntl(client, 4, NONBLOCK as isize);
    let data = vec![7; 100_000];
    let mut total = 0;
    let result = loop {
        let result = sys::write(client, &data);
        if result <= 0 {
            break result;
        }
        total += result as usize;
    };
    checks.is("full", result, EAGAIN);
    checks.that(
        &format!("a sensible amount ({total})"),
        (100_000..9_000_000).contains(&total),
    );
    checks.is("not writable", ready(client, 0).into(), 0);
    let child = spawn(|| {
        let _ = sleep(30);
        let mut left = total;
        let mut buffer = vec![0; 50_000];
        while left > 0 {
            left -= sys::read(server, &mut buffer).max(1) as usize;
        }
        0
    });
    checks.is("writable later", ready(client, 3000).into(), OUT.into());
    checks.is("everything arrives", wait(child, 0).1 as isize, 0);
    close([client, server]);
}

fn check_latency(checks: &mut Checks) {
    const ROUNDS: u64 = 5000;
    let [client, server] = pair();
    let echo = spawn(|| {
        close([client]);
        let mut byte = [0; 1];
        while sys::read(server, &mut byte) == 1 {
            let _ = sys::write(server, &byte);
        }
        0
    });
    let start = micros();
    let is_right = (0..ROUNDS).all(|round| {
        let mut byte = [0; 1];
        sys::write(client, &[round as u8]) == 1
            && sys::read(client, &mut byte) == 1
            && byte[0] == round as u8
    });
    let time = (micros() - start) / ROUNDS;
    checks.that(
        &format!("questions and answers ({time} us each)"),
        is_right && time < 2000,
    );

    // Two small writes: the second must not wait long for an answer to the first.
    let mut worst = 0;
    for fd in [client, server] {
        let _ = set_option(fd, TCP, NODELAY, 1);
    }
    for _ in 0..50 {
        let start = millis();
        let _ = sys::write(client, b"a");
        let _ = sys::write(client, b"b");
        let _ = sys::recvfrom(client, &mut [0; 2], WAITALL);
        worst = worst.max(millis() - start);
    }
    checks.that(&format!("TCP_NODELAY (at most {worst} ms)"), worst < 30);
    close([client, server]);
    let _ = wait(echo, 0);
}

fn check_readiness(checks: &mut Checks) {
    let epoll = sys::epoll_create(0) as i32;
    let [client, server] = pair();
    let [other, noise] = pair();
    let _ = sys::epoll_ctl(epoll, 1, server, IN as u32 | EDGE, 1);
    let mut events = [EpollEvent::default(); 4];
    let mut count = |timeout| sys::epoll_wait(epoll, &mut events, timeout);
    checks.is("nothing yet", count(0), 0);
    let _ = sys::write(client, b"one");
    checks.is("new data", count(1000), 1);
    checks.is("only once", count(0), 0);
    let _ = sys::write(other, b"for somebody else");
    checks.is("not for another socket", count(0), 0);
    let _ = sys::write(client, b"two");
    checks.is("more data", count(1000), 1);
    close([client]);
    checks.is("the end", count(1000), 1);
    checks.that("all of it is there", gets(server, b"onetwo"));
    close([server, other, noise, epoll]);

    let (listener, port) = listener(4);
    checks.is("a listener without anybody", ready(listener, 0).into(), 0);
    let client = connected(port);
    checks.is("somebody", ready(listener, 0).into(), IN.into());
    close([client, listener]);
}

fn check_datagrams(checks: &mut Checks) {
    let (server, _) = bound(DATAGRAM, HERE, 0);
    let to = at(HERE, port_of(server));
    let client = socket(DATAGRAM);
    checks.is("without a target", sys::write(client, b"x"), EDESTADDRREQ);
    for text in [b"first".as_slice(), b"", b"third"] {
        checks.is("send", send_to(client, text, &to), text.len() as isize);
    }
    checks.that("it has a port now", port_of(client) != 0);
    checks.is("peek", receive(server, PEEK), 5);
    checks.that("one by one", gets(server, b"first"));
    checks.is("an empty one", receive(server, 0), 0);
    let mut start = [0; 2];
    checks.is(
        "a part, with the length of all",
        sys::recvfrom(server, &mut start, TRUNCATED),
        5,
    );
    checks.that("the rest is lost", &start == b"th");
    checks.is("nothing left", receive(server, DONTWAIT), EAGAIN);

    let big = vec![9; 65_507];
    checks.is("the biggest", send_to(client, &big, &to), 65_507);
    let mut data = vec![0; 65_536];
    checks.is("the biggest", sys::recvfrom(server, &mut data, 0), 65_507);
    checks.is("too big", send_to(client, &vec![0; 65_508], &to), EMSGSIZE);

    // A connected one only hears its partner.
    let stranger = socket(DATAGRAM);
    checks.is("connect", sys::connect(client, &to), 0);
    let client_address = at(HERE, port_of(client));
    let _ = send_to(stranger, b"spam", &client_address);
    let _ = send_to(server, b"reply", &client_address);
    checks.that("only the partner", gets(client, b"reply"));
    checks.is("nothing else", receive(client, DONTWAIT), EAGAIN);
    checks.is("without an address", sys::write(client, b"direct"), 6);
    checks.that("arrives", gets(server, b"direct"));

    // A flood is lost at some point, but does no harm.
    let mut arrived = 0;
    for _ in 0..5000 {
        let _ = sys::write(client, &[1; 1000]);
    }
    while receive(server, DONTWAIT) > 0 {
        arrived += 1;
    }
    checks.that(
        &format!("a flood ({arrived} of 5000)"),
        (50..5000).contains(&arrived),
    );
    checks.is("a wait with a signal", interrupted_read(server), EINTR);
    close([server, client, stranger]);
}

/// A number in `/proc/net/snmp`, whose lines come in pairs of names and values.
fn counted(kind: &str, name: &str) -> i64 {
    let text =
        String::from_utf8(read_file(b"/proc/net/snmp").unwrap_or_default()).unwrap_or_default();
    let mut lines = text.lines().filter_map(|line| line.split_once(':'));
    let mut next = || lines.find(|line| line.0 == kind).map_or("", |line| line.1);
    let (names, values) = (next(), next());
    let mut pairs = names.split_whitespace().zip(values.split_whitespace());
    let value = pairs.find(|pair| pair.0 == name).map(|pair| pair.1);
    value.and_then(|value| value.parse().ok()).unwrap_or(-1)
}

fn check_counters(checks: &mut Checks) {
    const COUNTED: [(&str, &str); 9] = [
        ("Udp", "InDatagrams"),
        ("Udp", "OutDatagrams"),
        ("Udp", "NoPorts"),
        ("Tcp", "ActiveOpens"),
        ("Tcp", "PassiveOpens"),
        ("Tcp", "AttemptFails"),
        ("Tcp", "OutRsts"),
        ("Ip", "InReceives"),
        ("Icmp", "OutMsgs"),
    ];
    let all = || COUNTED.map(|(kind, name)| counted(kind, name));
    let before = all();
    checks.that(
        "all of them are there",
        before.iter().all(|value| *value >= 0),
    );
    let (server, _) = bound(DATAGRAM, HERE, 0);
    let client = socket(DATAGRAM);
    let _ = send_to(client, b"x", &at(HERE, port_of(server)));
    let _ = send_to(client, b"x", &at(HERE, 1));
    let established = counted("Tcp", "CurrEstab");
    let both = pair();
    // Something else may connect or end at the same time.
    let now = counted("Tcp", "CurrEstab");
    checks.that("a connection from both ends", now >= established + 2);
    let refused = socket(STREAM);
    let _ = sys::connect(refused, &at(HERE, 1));
    let after = all();
    for ((_, name), (before, after)) in COUNTED.iter().zip(before.iter().zip(&after)) {
        checks.that(name, after > before);
    }
    close([server, client, refused]);
    close(both);
}

/// Reads until a signal with a handler comes.
fn interrupted_read(fd: i32) -> isize {
    extern "C" fn handle(_signal: i32) {}
    let _ = sys::rt_sigaction(14, handle as *const () as usize);
    let _ = sys::alarm(1);
    receive(fd, 0)
}

fn check_leaks(checks: &mut Checks) {
    const COUNT: usize = 1500;
    let (listener, port) = listener(8);
    let server = spawn(|| {
        for _ in 0..COUNT {
            let fd = sys::accept4(listener, 0) as i32;
            // The client closes first, so that it keeps the memory of the connection.
            while receive(fd, 0) > 0 {}
            close([fd]);
        }
        0
    });
    let start = micros();
    let is_right = (0..COUNT).all(|_| {
        let fd = connected(port);
        let is_right = sys::write(fd, b"hi") == 2;
        close([fd]);
        is_right
    });
    let time = (micros() - start) / COUNT as u64;
    checks.that(
        &format!("many connections ({time} us each)"),
        is_right && wait(server, 0).1 == 0,
    );
    let _ = sleep(50);
    let states = states(&[port]);
    let others: Vec<_> = states
        .iter()
        .filter(|state| !["time-wait", "listen"].contains(&state.as_str()))
        .collect();
    checks.that(
        &format!("only the memory of them is left ({others:?})"),
        others.is_empty() && states.len() <= COUNT + 1,
    );
    close([listener]);
    // An aborted connection leaves nothing at all.
    let [client, server] = pair();
    // Older connections may have one of the ports, but not both.
    let ports = [port_of(client), port_of(server)];
    let _ = sys::write(client, b"unread");
    close([server, client]);
    checks.that("nothing after a reset", self::states(&ports).is_empty());
}

/// The TTL that comes with the next message, and the flags.
fn received_ttl(fd: i32, room: usize) -> (Option<i32>, i32) {
    let mut data = [0u8; 64];
    let mut control = [0u64; 4];
    let part = [data.as_mut_ptr() as usize, data.len()];
    // The address and its length, the parts and their count, the control messages and their
    // length, and the flags.
    let control_ptr = control.as_mut_ptr() as usize;
    let mut header = [0, 0, part.as_ptr() as usize, 1, control_ptr, room, 0];
    // SAFETY: the pointers and lengths belong to live values.
    let len = unsafe {
        let header = header.as_mut_ptr() as usize;
        sys::syscall3(sys::NR_RECVMSG, fd as usize, header, 0)
    };
    // The length, then the level and the kind in one word, and the value.
    let is_ttl = len > 0 && header[5] >= 20 && control[..2] == [20, (TTL as u64) << 32];
    (is_ttl.then_some(control[2] as i32), header[6] as i32)
}

/// The text that the kernel takes. What the rules do is checked by `firewall_check`.
fn check_firewall(checks: &mut Checks) {
    let shown = || {
        let text = read_file(b"/proc/net/firewall").unwrap_or_default();
        String::from_utf8(text).unwrap_or_default()
    };
    let set = |text: &str| sys::firewall(text.as_ptr(), text.len());
    let before = shown();
    let rules = "default reject\nallow tcp 22,5000-5010 from 10.0.0.0/8 to 10.0.0.1/32 on eth0\n\
                 limit any # everything else\n";
    checks.is("rules", set(rules), 0);
    let text = shown();
    let is_there = |line| text.lines().any(|shown| shown.starts_with(line));
    checks.that(
        "all are there",
        is_there("default reject # 0")
            && is_there("allow tcp 22,5000-5010 from 10.0.0.0/8 to 10.0.0.1/32 on eth0 # 0")
            && is_there("limit any # 0"),
    );
    for bad in [
        "allow tcp 22",
        "default maybe",
        "default deny\nallow tcp 0",
        "default deny\nallow tcp 70000",
        "default deny\nallow sctp 1",
        "default deny\nallow tcp from 10.0.0.256",
        "\0",
    ] {
        checks.is(&format!("wrong: {bad:?}"), set(bad), EINVAL);
    }
    let many = "allow any\n".repeat(1025);
    checks.is("too many", set(&format!("default deny\n{many}")), EINVAL);
    checks.is("not text", sys::firewall([0xff_u8].as_ptr(), 1), EINVAL);
    checks.is("too long", sys::firewall(rules.as_ptr(), 1 << 20), E2BIG);
    checks.is("a bad address", sys::firewall(8 as *const u8, 9), EFAULT);
    let status = status_of(|| {
        let _ = sys::setuid(1000);
        i32::from(set("") != EPERM)
    });
    checks.is("only for root", status as isize, 0);
    checks.is(
        "nothing has changed",
        shown().len() as isize,
        text.len() as isize,
    );
    checks.is("off", set(""), 0);
    checks.that("it is off", shown() == "# off\n");
    checks.is("as before", set(&before), 0);
}

fn check_icmp(checks: &mut Checks) {
    let ping = sys::socket(INET, DATAGRAM, ICMP) as i32;
    let here = at(HERE, 0);
    let question = [8, 0, 0, 0, 0, 0, 0, 5, b'a', b'b', b'c'];
    let mut buffer = [0; 64];
    let mut from = at(EVERYWHERE, 0);
    checks.is("ping", send_to(ping, &question, &here), 11);
    let len = receive_from(ping, &mut buffer, &mut from);
    let [id_high, id_low] = port_of(ping).to_be_bytes();
    checks.that(
        "its answer has the number of the socket",
        len == 11
            && buffer[..2] == [0, 0]
            && buffer[4..11] == [id_high, id_low, 0, 5, b'a', b'b', b'c']
            && from.addr == HERE,
    );
    let other = sys::socket(INET, DATAGRAM, ICMP) as i32;
    let _ = send_to(ping, &question, &here);
    checks.is("only for its socket", receive(other, DONTWAIT), EAGAIN);
    checks.is("the other one gets it", receive(ping, DONTWAIT), 11);
    checks.is("only questions", send_to(ping, &[0; 8], &here), EINVAL);
    checks.is("a short one", send_to(ping, &question[..7], &here), EINVAL);

    let ttl = |fd| {
        let mut value = [0; 4];
        let _ = sys::getsockopt(fd, IP, TTL, value.as_mut_ptr(), &mut 4);
        i32::from_le_bytes(value)
    };
    checks.is("usual TTL", ttl(ping) as isize, 64);
    checks.is("no TTL", set_option(ping, IP, TTL, 0), EINVAL);
    checks.is("a large TTL", set_option(ping, IP, TTL, 256), EINVAL);
    checks.is("another TTL", set_option(ping, IP, TTL, 9), 0);
    checks.is("it stays", ttl(ping) as isize, 9);

    let raw = sys::socket(INET, RAW, ICMP) as i32;
    let _ = send_to(ping, &question, &here);
    let len = sys::recvfrom(raw, &mut buffer, 0);
    checks.that(
        "a raw socket gets the question with its header",
        len == 31 && buffer[0] == 0x45 && buffer[3] == 31 && buffer[8..10] == [9, 1],
    );
    let len = sys::recvfrom(raw, &mut buffer, 0);
    checks.that(
        "and the answer",
        len == 31 && buffer[8] == 64 && buffer[20] == 0,
    );
    let _ = receive(ping, 0);
    checks.is("the usual TTL again", set_option(ping, IP, TTL, -1), 0);
    checks.is("as before", ttl(ping) as isize, 64);

    let (udp, _) = bound(DATAGRAM, HERE, 0);
    let to = at(HERE, port_of(udp));
    let _ = set_option(udp, IP, TTL, 7);
    for fd in [udp, ping] {
        let to = if fd == udp { &to } else { &here };
        let _ = send_to(fd, &question, to);
        checks.that("without a TTL", received_ttl(fd, 32) == (None, 0));
        checks.is("asks for it", set_option(fd, IP, RECEIVE_TTL, 1), 0);
        let _ = send_to(fd, &question, to);
        let expected = if fd == udp { 7 } else { 64 };
        checks.that("with a TTL", received_ttl(fd, 32) == (Some(expected), 0));
        let _ = send_to(fd, &question, to);
        checks.that("no room for it", received_ttl(fd, 8) == (None, 8));
    }
    let user = spawn(|| {
        let _ = sys::setuid(1000);
        let is_denied = sys::socket(INET, RAW, ICMP) == EPERM;
        i32::from(!is_denied || sys::socket(INET, DATAGRAM, ICMP) < 0)
    });
    checks.is("users only have ping", wait(user, 0).1 as isize, 0);
    close([ping, other, raw, udp]);
}

fn check_names(checks: &mut Checks) {
    let result = net::self_check();
    checks.that(
        &format!("questions and answers ({result:?})"),
        result.is_ok(),
    );
    checks.that("an address", net::lookup(b"10.1.2.3") == Ok([10, 1, 2, 3]));
    checks.that("localhost", net::lookup(b"LocalHost") == Ok(HERE));
    checks.that(
        "a wrong name",
        net::lookup(b"a b") == Err(net::LookupError::Invalid),
    );

    // A server that knows one name, and first sends an answer to somebody else
    let (server, _) = bound(DATAGRAM, HERE, 0);
    let address = at(HERE, port_of(server));
    let child = spawn(|| {
        for _ in 0..2 {
            let mut message = vec![0; 512];
            let mut from = at(EVERYWHERE, 0);
            let len = receive_from(server, &mut message, &mut from);
            message.truncate(len.max(0) as usize);
            let is_known = message.windows(7).any(|part| part == b"\x05known\x04");
            message[2..4].copy_from_slice(&[0x81, if is_known { 0x80 } else { 0x83 }]);
            if is_known {
                message[7] = 1;
                message.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 10, 9, 8, 7]);
            }
            for change in [1, 1] {
                message[0] ^= change;
                let _ = send_to(server, &message, &from);
            }
        }
        0
    });
    let ask = |host: &[u8]| net::ask_servers(core::slice::from_ref(&address), host);
    checks.that("a server knows it", ask(b"known.home") == Ok([10, 9, 8, 7]));
    checks.that(
        "or not",
        ask(b"other.home") == Err(net::LookupError::Unknown),
    );
    let _ = wait(child, 0);
    close([server]);
}

/// Many programs that talk to one server at once, while others disappear.
fn check_load(checks: &mut Checks) {
    const CLIENTS: usize = 6;
    const ROUNDS: usize = 25;
    let (listener, port) = listener(64);
    let server = spawn(|| {
        loop {
            let fd = sys::accept4(listener, 0) as i32;
            if fd < 0 {
                return 1;
            }
            if sys::fork() == 0 {
                close([listener]);
                let mut buffer = vec![0; 30_000];
                while let Ok(len @ 1..) = usize::try_from(sys::read(fd, &mut buffer)) {
                    if sys::sendto(fd, &buffer[..len], NOSIGNAL) != len as isize {
                        break;
                    }
                }
                sys::exit_group(0);
            }
            close([fd]);
            while wait(-1, 1).0 > 0 {}
        }
    });
    let clients: Vec<isize> = (0..CLIENTS)
        .map(|_| {
            spawn(|| {
                for _ in 0..ROUNDS {
                    let fd = connected(port);
                    let is_right = transfer(fd, fd, 200_000).is_some();
                    close([fd]);
                    if !is_right {
                        return 1;
                    }
                }
                0
            })
        })
        .collect();
    let victims: Vec<isize> = (0..20)
        .map(|_| {
            let victim = spawn(|| {
                // `transfer` has a program for the other direction, which ends as well.
                let _ = sys::setpgid(0, 0);
                let fd = connected(port);
                let _ = transfer(fd, fd, 100 << 20);
                0
            });
            let _ = sleep(20);
            let _ = sys::kill(-victim, SIGKILL);
            victim
        })
        .collect();
    let results: Vec<i32> = clients.into_iter().map(|pid| wait(pid, 0).1).collect();
    checks.that(
        &format!("many programs at once ({results:?})"),
        results.iter().all(|status| *status == 0),
    );
    for pid in victims {
        let _ = wait(pid, 0);
    }
    let _ = sys::kill(server, SIGKILL);
    let _ = wait(server, 0);
    close([listener]);
}

/// Talks through the network card to a server that sends everything back.
fn check_outside(checks: &mut Checks, host: [u8; 4], port: u16) {
    const AMOUNT: usize = 20 << 20;
    let to = at(host, port);
    let fd = socket(STREAM);
    checks.is("connect", sys::connect(fd, &to), 0);
    let start = micros();
    checks.that(
        "a short text",
        sys::write(fd, b"hello") == 5 && gets(fd, b"hello"),
    );
    let time = (micros() - start) / 1000;
    let speed = transfer(fd, fd, AMOUNT);
    checks.that(
        &format!(
            "20 MiB there and back ({} MiB/s, {time} ms for an answer)",
            speed.unwrap_or(0)
        ),
        speed.is_some(),
    );
    let _ = sys::shutdown(fd, 1);
    checks.is("the end", receive(fd, 0), 0);
    close([fd]);
    let clients: Vec<isize> = (0..4)
        .map(|_| {
            spawn(|| {
                let fd = socket(STREAM);
                let is_open = sys::connect(fd, &to) == 0;
                i32::from(!is_open || transfer(fd, fd, 3 << 20).is_none())
            })
        })
        .collect();
    let results: Vec<i32> = clients.into_iter().map(|pid| wait(pid, 0).1).collect();
    checks.that(
        &format!("four at once ({results:?})"),
        results.iter().all(|status| *status == 0),
    );
}

fn main(args: &[&[u8]]) -> i32 {
    if args.get(1) == Some(&b"outside".as_slice()) {
        let host = args
            .get(2)
            .and_then(|host| net::lookup_or_say("net_check", host));
        let port = args.get(3).and_then(|port| net::parse_port(port));
        let (Some(host), Some(port)) = (host, port) else {
            print("usage: net_check [verbose | firewall | outside HOST PORT [verbose]]\n");
            return 2;
        };
        let mut checks = Checks::new("net_check outside", args.get(4).is_some());
        check_outside(&mut checks, host, port);
        return checks.finish();
    }
    let is_verbose = args.get(1) == Some(&b"verbose".as_slice());
    let mut checks = Checks::new("net_check", is_verbose);
    if args.contains(&&b"firewall"[..]) {
        check_firewall(&mut checks);
        return checks.finish();
    }
    for check in [
        check_addresses,
        check_interfaces,
        check_questions,
        check_settings,
        check_connecting,
        check_backlog,
        check_ending,
        check_amounts,
        check_latency,
        check_readiness,
        check_datagrams,
        check_counters,
        check_icmp,
        check_firewall,
        check_names,
        check_leaks,
        check_load,
    ] {
        check(&mut checks);
    }
    checks.finish()
}

ristux_userland::program_main!(main);
