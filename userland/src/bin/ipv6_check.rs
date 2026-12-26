//! Checks sockets with IPv6 against what Linux does, and the settings that belong to it.
//!
//! `ipv6_check` runs all checks, and `ipv6_check verbose` also shows those that pass. All of them
//! stay within this computer, apart from the settings of a card.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};
use ristux_userland::{
    checks::{Checks, sleep, spawn, wait},
    sys::{self, SockAddrIn},
};

const EPERM: isize = -1;
const EAGAIN: isize = -11;
const EEXIST: isize = -17;
const ENODEV: isize = -19;
const EINVAL: isize = -22;
const ESRCH: isize = -3;
const EMSGSIZE: isize = -90;
const ENOPROTOOPT: isize = -92;
const EAFNOSUPPORT: isize = -97;
const EADDRINUSE: isize = -98;
const EADDRNOTAVAIL: isize = -99;
const ENETUNREACH: isize = -101;
const ECONNREFUSED: isize = -111;

const INET: i32 = 2;
const INET6: i32 = 10;
const NETLINK: i32 = 16;
const STREAM: i32 = 1;
const DATAGRAM: i32 = 2;
const RAW: i32 = 3;
const DONTWAIT: i32 = 0x40;

const SOCKET: i32 = 1;
const IP: i32 = 0;
const IPV6: i32 = 41;
const ICMPV6: i32 = 58;
const TOS: i32 = 1;
const RECEIVE_TTL: i32 = 12;
const RECEIVE_TOS: i32 = 13;
const PACKET_INFO: i32 = 8;
const HOPS: i32 = 16;
const GROUP_CARD: i32 = 17;
const GROUP_HOPS: i32 = 18;
const DISCOVER: i32 = 23;
const ONLY_V6: i32 = 26;
const RECEIVE_PLACE: i32 = 49;
const PLACE: i32 = 50;
const RECEIVE_HOPS: i32 = 51;
const HOP_LIMIT: i32 = 52;
const RECEIVE_CLASS: i32 = 66;
const CLASS: i32 = 67;

const HERE: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
const NONE: [u8; 16] = [0; 16];
/// `127.0.0.1` for sockets that only know IPv6.
const MAPPED: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1];
/// Addresses that nobody has, because they are for documentation.
const EXAMPLE: [u8; 16] = [0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7];

/// `struct sockaddr_in6`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Address {
    family: u16,
    port: u16,
    flow: u32,
    ip: [u8; 16],
    card: u32,
}

const ADDRESS_SIZE: usize = size_of::<Address>();

fn at(ip: [u8; 16], port: u16) -> Address {
    Address {
        family: INET6 as u16,
        port: port.to_be(),
        ip,
        ..Address::default()
    }
}

fn call(number: usize, fd: i32, address: &Address, len: usize) -> isize {
    // SAFETY: the address is as long as this says.
    unsafe { sys::syscall3(number, fd as usize, &raw const *address as usize, len) }
}

fn bind(fd: i32, address: &Address) -> isize {
    call(sys::NR_BIND, fd, address, ADDRESS_SIZE)
}

fn connect(fd: i32, address: &Address) -> isize {
    call(sys::NR_CONNECT, fd, address, ADDRESS_SIZE)
}

/// The own address of a socket, or that of the other end, and its length.
fn name(number: usize, fd: i32) -> (Address, u32) {
    let mut address = Address::default();
    let mut len = ADDRESS_SIZE as u32;
    // SAFETY: both belong to this function.
    unsafe {
        sys::syscall3(
            number,
            fd as usize,
            &raw mut address as usize,
            &raw mut len as usize,
        );
    }
    (address, len)
}

fn port_of(fd: i32) -> u16 {
    u16::from_be(name(sys::NR_GETSOCKNAME, fd).0.port)
}

fn send_to(fd: i32, data: &[u8], to: &Address) -> isize {
    // SAFETY: the data and the address live until the end of the call.
    unsafe {
        sys::syscall6(
            sys::NR_SENDTO,
            fd as usize,
            data.as_ptr() as usize,
            data.len(),
            0,
            &raw const *to as usize,
            ADDRESS_SIZE,
        )
    }
}

fn receive_from(fd: i32, buffer: &mut [u8], flags: i32) -> (isize, Address) {
    let mut from = Address::default();
    let mut len = ADDRESS_SIZE as u32;
    // SAFETY: the buffer and the address live until the end of the call.
    let count = unsafe {
        sys::syscall6(
            sys::NR_RECVFROM,
            fd as usize,
            buffer.as_mut_ptr() as usize,
            buffer.len(),
            flags as usize,
            &raw mut from as usize,
            &raw mut len as usize,
        )
    };
    (count, from)
}

fn socket(kind: i32) -> i32 {
    sys::socket(INET6, kind, 0) as i32
}

/// A socket at any port of an address.
fn bound(kind: i32, ip: [u8; 16]) -> (i32, u16) {
    let fd = socket(kind);
    let _ = bind(fd, &at(ip, 0));
    (fd, port_of(fd))
}

fn close(fds: impl IntoIterator<Item = i32>) {
    for fd in fds {
        let _ = sys::close(fd);
    }
}

fn set(fd: i32, level: i32, name: i32, value: i32) -> isize {
    sys::setsockopt(fd, level, name, value.to_le_bytes().as_ptr(), 4)
}

fn get(fd: i32, level: i32, name: i32) -> isize {
    let mut value = [0; 4];
    match sys::getsockopt(fd, level, name, value.as_mut_ptr(), &mut 4) {
        0 => i32::from_le_bytes(value) as isize,
        err => err,
    }
}

/// The control messages that come with a message: level, kind, and value.
fn controls(fd: i32) -> Vec<(i32, i32, Vec<u8>)> {
    let mut data = [0u8; 64];
    let mut control = [0u64; 32];
    let part = [data.as_mut_ptr() as usize, data.len()];
    let control_ptr = control.as_mut_ptr() as usize;
    let mut header = [0, 0, part.as_ptr() as usize, 1, control_ptr, 256, 0];
    // SAFETY: the pointers and lengths belong to live values.
    let len = unsafe {
        let header = header.as_mut_ptr() as usize;
        sys::syscall3(sys::NR_RECVMSG, fd as usize, header, DONTWAIT as usize)
    };
    let mut found = Vec::new();
    if len < 0 {
        return found;
    }
    let bytes: Vec<u8> = control.iter().flat_map(|word| word.to_le_bytes()).collect();
    let word =
        |at: usize| i32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let mut start = 0;
    while start + 16 <= header[5] {
        let len = word(start) as usize;
        let value = bytes[start + 16..start + len].to_vec();
        found.push((word(start + 8), word(start + 12), value));
        start += len.next_multiple_of(8);
    }
    found
}

/// Sends a message with one control message.
fn send_with(fd: i32, to: &Address, level: i32, kind: i32, value: &[u8]) -> isize {
    let mut control = [0u64; 8];
    control[0] = 16 + value.len() as u64;
    control[1] = level as u64 | (kind as u64) << 32;
    for (index, byte) in value.iter().enumerate() {
        control[2 + index / 8] |= u64::from(*byte) << (index % 8 * 8);
    }
    let data = *b"with";
    let part = [data.as_ptr() as usize, data.len()];
    let len = 16 + value.len().next_multiple_of(8);
    let header = [
        &raw const *to as usize,
        ADDRESS_SIZE,
        part.as_ptr() as usize,
        1,
        control.as_ptr() as usize,
        len,
        0,
    ];
    // SAFETY: the pointers and lengths belong to live values.
    unsafe { sys::syscall3(sys::NR_SENDMSG, fd as usize, header.as_ptr() as usize, 0) }
}

fn check_addresses(checks: &mut Checks) {
    let fd = socket(STREAM);
    checks.that("a socket", fd >= 0);
    checks.is("its family", get(fd, SOCKET, 39), INET6 as isize);
    let (none, len) = name(sys::NR_GETSOCKNAME, fd);
    checks.that("no address yet", none == at(NONE, 0) && len == 28);
    checks.is(
        "too short",
        call(sys::NR_BIND, fd, &at(HERE, 0), 16),
        EINVAL,
    );
    let old = Address {
        family: INET as u16,
        ..at(HERE, 0)
    };
    checks.is("the other kind", bind(fd, &old), EAFNOSUPPORT);
    checks.is("not ours", bind(fd, &at(EXAMPLE, 0)), EADDRNOTAVAIL);
    checks.is(
        "without the card",
        call(sys::NR_BIND, fd, &at(HERE, 0), 24),
        0,
    );
    let port = port_of(fd);
    let (own, _) = name(sys::NR_GETSOCKNAME, fd);
    checks.that("its address", own == at(HERE, port) && port != 0);
    close([fd]);

    let v4 = sys::socket(INET, DATAGRAM, 0) as i32;
    checks.is(
        "not for a socket of IPv4",
        bind(v4, &at(HERE, 0)),
        EAFNOSUPPORT,
    );
    checks.is("nor its options", set(v4, IPV6, ONLY_V6, 1), ENOPROTOOPT);
    close([v4]);
    checks.is(
        "pairs",
        // SAFETY: the kernel refuses this before it uses the pointer.
        unsafe { sys::syscall4(sys::NR_SOCKETPAIR, INET6 as usize, STREAM as usize, 0, 0) },
        -95,
    );
}

/// One socket can be for both kinds, unless it does not want that.
fn check_both(checks: &mut Checks) {
    for kind in [STREAM, DATAGRAM] {
        let v4 = |port: u16| SockAddrIn::new([0; 4], port);
        let which = if kind == STREAM { "TCP" } else { "UDP" };
        let (both, port) = bound(kind, NONE);
        let old = sys::socket(INET, kind, 0) as i32;
        checks.is(
            &format!("{which}: `::` also has the port of IPv4"),
            sys::bind(old, &v4(port)),
            EADDRINUSE,
        );
        let only = socket(kind);
        checks.is("only IPv6", set(only, IPV6, ONLY_V6, 1), 0);
        checks.is("it stays so", get(only, IPV6, ONLY_V6), 1);
        checks.is("the port is taken", bind(only, &at(NONE, port)), EADDRINUSE);
        checks.is("no address of IPv4", bind(only, &at(MAPPED, 0)), EINVAL);
        close([both]);
        checks.is("then it is free", bind(only, &at(NONE, port)), 0);
        checks.is("too late to change", set(only, IPV6, ONLY_V6, 0), EINVAL);
        checks.is("both have it", sys::bind(old, &v4(port)), 0);
        close([only, old]);
    }
}

fn check_streams(checks: &mut Checks) {
    let (listener, port) = bound(STREAM, NONE);
    checks.is("listen", sys::listen(listener, 4), 0);
    for (title, ip) in [("IPv6", HERE), ("IPv4", MAPPED)] {
        let client = socket(STREAM);
        checks.is(
            &format!("connect with {title}"),
            connect(client, &at(ip, port)),
            0,
        );
        let server = sys::accept4(listener, 0) as i32;
        let (peer, len) = name(sys::NR_GETPEERNAME, server);
        checks.that("who it is", peer == at(ip, port_of(client)) && len == 28);
        let (own, _) = name(sys::NR_GETSOCKNAME, server);
        checks.that("its own end", own == at(ip, port));
        let data: Vec<u8> = (0..1_000_000_u32).map(|it| (it % 251) as u8).collect();
        let child = spawn(|| i32::from(sys::write(client, &data) != data.len() as isize));
        let mut got = alloc::vec![0; data.len()];
        let len = sys::recvfrom(server, &mut got, 0x100);
        checks.that("all of it", len == data.len() as isize && got == data);
        checks.is("it was sent", wait(child, 0).1 as isize, 0);
        close([client, server]);
    }
    // A program that only knows IPv4 can come, too.
    let old = sys::socket(INET, STREAM, 0) as i32;
    let to = SockAddrIn::new([127, 0, 0, 1], port);
    checks.is("an old program", sys::connect(old, &to), 0);
    let server = sys::accept4(listener, 0) as i32;
    let (peer, _) = name(sys::NR_GETPEERNAME, server);
    checks.that(
        "it looks like IPv6",
        peer.family == INET6 as u16 && peer.ip == MAPPED,
    );
    close([old, server]);
    let client = socket(STREAM);
    let _ = set(client, IPV6, ONLY_V6, 1);
    checks.is(
        "only IPv6 cannot reach IPv4",
        connect(client, &at(MAPPED, port)),
        ENETUNREACH,
    );
    close([listener]);
    checks.is(
        "nobody listens",
        connect(client, &at(HERE, port)),
        ECONNREFUSED,
    );
    close([client]);
}

fn check_messages(checks: &mut Checks) {
    let (server, port) = bound(DATAGRAM, NONE);
    let (client, own) = bound(DATAGRAM, NONE);
    let mut buffer = [0; 64];
    for ip in [HERE, MAPPED] {
        checks.is("send", send_to(client, b"hello", &at(ip, port)), 5);
        let (len, from) = receive_from(server, &mut buffer, DONTWAIT);
        checks.that("it arrives", len == 5 && from == at(ip, own));
    }
    let large = alloc::vec![7; 65_527];
    checks.is(
        "a large one",
        send_to(client, &large, &at(HERE, port)),
        65_527,
    );
    let mut room = alloc::vec![0; 70_000];
    let (len, _) = receive_from(server, &mut room, DONTWAIT);
    checks.that("all of it", len == 65_527 && room[65_526] == 7);
    let too_large = alloc::vec![0; 65_536];
    checks.is(
        "too large",
        send_to(client, &too_large, &at(HERE, port)),
        EMSGSIZE,
    );

    // What goes along with messages
    for name in [RECEIVE_PLACE, RECEIVE_HOPS, RECEIVE_CLASS] {
        checks.is("ask for it", set(server, IPV6, name, 1), 0);
        checks.is("it stays", get(server, IPV6, name), 1);
    }
    for name in [RECEIVE_TTL, RECEIVE_TOS, PACKET_INFO] {
        checks.is("also for IPv4", set(server, IP, name, 1), 0);
    }
    checks.is("a class", set(client, IPV6, CLASS, 0xb8), 0);
    checks.is("a number of routers", set(client, IPV6, HOPS, 9), 0);
    checks.is("too many", set(client, IPV6, HOPS, 256), EINVAL);
    checks.is("they stay", get(client, IPV6, HOPS), 9);
    let _ = send_to(client, b"about", &at(HERE, port));
    let word = |value: u32| value.to_le_bytes().to_vec();
    let place = [&HERE[..], &1_u32.to_le_bytes()].concat();
    let expected = [
        (IPV6, PLACE, place),
        (IPV6, HOP_LIMIT, word(9)),
        (IPV6, CLASS, word(0xb8)),
    ];
    let found = controls(server);
    checks.that(
        &format!("all of it with IPv6 ({found:?})"),
        found == expected,
    );
    let _ = send_to(client, b"about", &at(MAPPED, port));
    let found = controls(server);
    let place = [&MAPPED[..], &1_u32.to_le_bytes()].concat();
    let old_place = [&1_u32.to_le_bytes()[..], &[127, 0, 0, 1], &[127, 0, 0, 1]].concat();
    let expected = [
        (IPV6, PLACE, place),
        (IP, PACKET_INFO, old_place),
        (IP, 2, word(9)),
        (IP, TOS, Vec::from([0xb8])),
    ];
    checks.that(&format!("and with IPv4 ({found:?})"), found == expected);

    // The same for one message
    let to = at(HERE, port);
    checks.is(
        "a limit for one message",
        send_with(client, &to, IPV6, HOP_LIMIT, &word(3)),
        4,
    );
    let found = controls(server);
    checks.that("it has it", found.contains(&(IPV6, HOP_LIMIT, word(3))));
    checks.is(
        "a class for one message",
        send_with(client, &to, IPV6, CLASS, &word(2)),
        4,
    );
    let found = controls(server);
    checks.that("it has that", found.contains(&(IPV6, CLASS, word(2))));
    let place = |ip: [u8; 16], card: u32| [&ip[..], &card.to_le_bytes()].concat();
    checks.is(
        "from an own address",
        send_with(client, &to, IPV6, PLACE, &place(HERE, 0)),
        4,
    );
    let _ = controls(server);
    checks.is(
        "not from another one",
        send_with(client, &to, IPV6, PLACE, &place(EXAMPLE, 0)),
        EADDRNOTAVAIL,
    );
    checks.is(
        "one that is cut off",
        send_with(client, &to, IPV6, PLACE, &[0; 8]),
        EINVAL,
    );
    checks.is(
        "one that nobody knows",
        send_with(client, &to, IPV6, 99, &[0; 4]),
        EINVAL,
    );

    checks.is("the default for groups", get(client, IPV6, GROUP_HOPS), 1);
    checks.is("another one", set(client, IPV6, GROUP_HOPS, 5), 0);
    checks.is("the card for groups", set(client, IPV6, GROUP_CARD, 1), 0);
    checks.is("it is known", get(client, IPV6, GROUP_CARD), 1);
    checks.is(
        "a card that is missing",
        set(client, IPV6, GROUP_CARD, 99),
        ENODEV,
    );
    checks.is("whole messages only", set(client, IPV6, DISCOVER, 2), 0);
    checks.is("it is so", get(client, IPV6, DISCOVER), 2);
    checks.is("an unknown way", set(client, IPV6, DISCOVER, 77), EINVAL);
    close([server]);

    // Who is connected hears that nobody is there.
    checks.is("connect", connect(client, &to), 0);
    checks.is("send to nobody", sys::write(client, b"?"), 1);
    let _ = sleep(20);
    checks.is(
        "nobody was there",
        sys::recvfrom(client, &mut buffer, DONTWAIT),
        ECONNREFUSED,
    );
    checks.is(
        "said once",
        sys::recvfrom(client, &mut buffer, DONTWAIT),
        EAGAIN,
    );
    let nobody = Address::default();
    checks.is("connected to nobody", connect(client, &nobody), 0);
    let (_, len) = name(sys::NR_GETPEERNAME, client);
    checks.is("then there is no other end", len as isize, 28);
    checks.is("a message without a goal", sys::write(client, b"?"), -89);
    close([client]);
}

fn check_ping(checks: &mut Checks) {
    let ping = sys::socket(INET6, DATAGRAM, ICMPV6) as i32;
    checks.that("a socket for ping", ping >= 0);
    checks.is("its protocol", get(ping, SOCKET, 38), ICMPV6 as isize);
    checks.is("not that of IPv4", sys::socket(INET6, DATAGRAM, 1), -93);
    let question = [128, 0, 0, 0, 0, 0, 0, 5, b'a', b'b'];
    let to = at(HERE, 0);
    checks.is("ping", send_to(ping, &question, &to), 10);
    let mut buffer = [0; 64];
    let (len, from) = receive_from(ping, &mut buffer, DONTWAIT);
    checks.that(
        "its answer",
        len == 10
            && from.ip == HERE
            && buffer[..2] == [129, 0]
            && buffer[6..10] == [0, 5, b'a', b'b'],
    );
    let mut old = question;
    old[0] = 8;
    checks.is("the question of IPv4", send_to(ping, &old, &to), EINVAL);
    let raw = sys::socket(INET6, RAW, ICMPV6) as i32;
    let _ = send_to(ping, &question, &to);
    let (len, _) = receive_from(raw, &mut buffer, DONTWAIT);
    checks.that(
        "a raw socket sees it, without a header",
        len == 10 && buffer[0] == 128,
    );
    close([ping, raw]);
}

/// Asks with a netlink socket for a change, and returns the number of the error.
fn change(kind: u16, flags: u16, body: &[u8], attributes: &[(u16, &[u8])]) -> isize {
    let fd = sys::socket(NETLINK, RAW, 0) as i32;
    let mut question = Vec::from([0; 16]);
    question[4..6].copy_from_slice(&kind.to_le_bytes());
    // It has to be answered.
    question[6..8].copy_from_slice(&(flags | 5).to_le_bytes());
    question.extend(body);
    for (kind, value) in attributes {
        question.extend((4 + value.len() as u16).to_le_bytes());
        question.extend(kind.to_le_bytes());
        question.extend(*value);
        question.resize(question.len().next_multiple_of(4), 0);
    }
    let len = question.len() as u32;
    question[..4].copy_from_slice(&len.to_le_bytes());
    let _ = sys::write(fd, &question);
    let mut answer = [0; 4096];
    let len = sys::recvfrom(fd, &mut answer, DONTWAIT);
    close([fd]);
    match u16::from_le_bytes([answer[4], answer[5]]) {
        2 if len >= 20 => {
            i32::from_le_bytes([answer[16], answer[17], answer[18], answer[19]]) as isize
        }
        kind => kind as isize,
    }
}

/// Addresses and routes of a card, as `ip` changes them.
fn check_settings(checks: &mut Checks) {
    const NEW_ADDRESS: u16 = 20;
    const OLD_ADDRESS: u16 = 21;
    const NEW_ROUTE: u16 = 24;
    const OLD_ROUTE: u16 = 25;
    const LOCAL: u16 = 2;
    const TO: u16 = 1;
    const THROUGH: u16 = 4;
    const GATEWAY: u16 = 5;
    const COST: u16 = 6;

    const GET_FLAGS: usize = 0x8913;
    const GET_INDEX: usize = 0x8933;
    const RUNNING: u8 = 0x40;

    // The first one with a cable. Without one, no address can be used.
    let mut request = [0u8; 40];
    let fd = socket(DATAGRAM);
    let name = (b'0'..=b'9')
        .map(|digit| [b'e', b't', b'h', digit])
        .find(|name| {
            request[..4].copy_from_slice(name);
            sys::ioctl(fd, GET_FLAGS, request.as_mut_ptr() as usize) == 0
                && request[16] & RUNNING != 0
        });
    let has_card = sys::ioctl(fd, GET_INDEX, request.as_mut_ptr() as usize) == 0;
    close([fd]);
    let Some(name) = name.filter(|_| has_card) else {
        return;
    };
    let card = u32::from_le_bytes([request[16], request[17], request[18], request[19]]);
    let index = card.to_le_bytes();
    let info = |family: i32, prefix: u8| [&[family as u8, prefix, 0, 0][..], &index].concat();
    let v6 = info(INET6, 64);
    let v4 = info(INET, 24);
    let own = [10, 77, 0, 5];

    let child = sys::fork();
    if child == 0 {
        let _ = sys::setuid(1000);
        let is_refused = change(NEW_ADDRESS, 0, &v6, &[(LOCAL, &EXAMPLE)]) == EPERM
            && change(OLD_ROUTE, 0, &[INET6 as u8; 12], &[]) == EPERM;
        sys::exit(i32::from(!is_refused));
    }
    checks.is("only root changes anything", wait(child, 0).1 as isize, 0);
    let add = |body: &[u8], ip: &[u8]| change(NEW_ADDRESS, 0, body, &[(LOCAL, ip)]);
    let remove = |body: &[u8], ip: &[u8]| change(OLD_ADDRESS, 0, body, &[(LOCAL, ip)]);
    checks.is("one more address", add(&v6, &EXAMPLE), 0);
    checks.is("the same again", add(&v6, &EXAMPLE), EEXIST);
    checks.is("and one of IPv4", add(&v4, &own), 0);
    checks.is("a group is no address", add(&v6, &[0xff; 16]), EINVAL);
    checks.is("a short one", add(&v6, &[1; 4]), EINVAL);
    let mut wrong = v6.clone();
    wrong[4] = 99;
    checks.is("a card that is missing", add(&wrong, &EXAMPLE), ENODEV);

    // Others have a second to say that they have it already.
    let (mut fd, mut result) = (socket(STREAM), 0);
    for _ in 0..30 {
        result = bind(fd, &at(EXAMPLE, 0));
        if result == 0 {
            break;
        }
        close([fd]);
        let _ = sleep(100);
        fd = socket(STREAM);
    }
    checks.is("then it can be used", result, 0);
    let _ = sys::listen(fd, 1);
    let client = socket(STREAM);
    checks.is(
        "also from here",
        connect(client, &at(EXAMPLE, port_of(fd))),
        0,
    );
    close([fd, client]);

    let route = |family: i32, prefix: u8| [family as u8, prefix, 0, 0, 254, 3, 0, 1, 0, 0, 0, 0];
    let network = [0x20, 1, 0x0d, 0xb8, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let router = [0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    let far = [0x20, 1, 0x0d, 0xb8, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    let to_network = route(INET6, 48);
    let ways: &[(u16, &[u8])] = &[(TO, &network), (GATEWAY, &router)];
    checks.is("a route", change(NEW_ROUTE, 0, &to_network, ways), 0);
    checks.is(
        "the same route",
        change(NEW_ROUTE, 0, &to_network, ways),
        EEXIST,
    );
    checks.is(
        "in its place",
        change(NEW_ROUTE, 0x100, &to_network, ways),
        0,
    );
    checks.is(
        "another cost",
        change(
            NEW_ROUTE,
            0,
            &to_network,
            &[ways[0], ways[1], (COST, &[9, 0, 0, 0])],
        ),
        0,
    );
    checks.is(
        "a router far away",
        change(NEW_ROUTE, 0, &to_network, &[ways[0], (GATEWAY, &far)]),
        ENETUNREACH,
    );
    checks.is(
        "bits after the network",
        change(NEW_ROUTE, 0, &to_network, &[(TO, &far), ways[1]]),
        EINVAL,
    );
    checks.is(
        "a route of IPv4",
        change(
            NEW_ROUTE,
            0,
            &route(INET, 16),
            &[(TO, &[10, 78, 0, 0]), (THROUGH, &index)],
        ),
        0,
    );
    let text = ristux_userland::installer_support::read_file(b"/proc/net/route");
    let text = text.unwrap_or_default();
    let has_line = text.split(|byte| *byte == b'\n').any(|line| {
        line.strip_prefix(&name)
            .is_some_and(|rest| rest.starts_with(b"\t00004E0A\t00000000\t0001\t"))
    });
    checks.that("it is in the table", has_line);
    checks.is("remove one", change(OLD_ROUTE, 0, &to_network, ways), 0);
    checks.is(
        "and the other",
        change(OLD_ROUTE, 0, &to_network, &ways[..1]),
        0,
    );
    checks.is(
        "then there is none",
        change(OLD_ROUTE, 0, &to_network, ways),
        ESRCH,
    );
    checks.is(
        "nor of IPv4",
        change(OLD_ROUTE, 0, &route(INET, 16), &[(TO, &[10, 78, 0, 0])]),
        0,
    );
    checks.is("remove the address", remove(&v6, &EXAMPLE), 0);
    checks.is("it is gone", remove(&v6, &EXAMPLE), EADDRNOTAVAIL);
    checks.is("that of IPv4 as well", remove(&v4, &own), 0);
}

fn main(args: &[&[u8]]) -> i32 {
    let is_verbose = args.get(1) == Some(&b"verbose".as_slice());
    let mut checks = Checks::new("ipv6_check", is_verbose);
    for check in [
        check_addresses,
        check_both,
        check_streams,
        check_messages,
        check_ping,
        check_settings,
    ] {
        check(&mut checks);
    }
    checks.finish()
}

ristux_userland::program_main!(main);
