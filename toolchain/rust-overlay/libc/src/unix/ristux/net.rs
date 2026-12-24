//! Addresses of computers.

use core::{
    mem::{size_of, MaybeUninit},
    prelude::rust_2021::*,
    ptr,
};

use super::{
    alloc::{free, malloc},
    bytes_of, calls,
    names::{self, Address, Addresses, Answer, Question},
    users::Text,
};
use crate::*;

/// A result, with all that it refers to.
#[repr(C)]
struct Entry {
    info: addrinfo,
    address: sockaddr_in,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getaddrinfo(
    host: *const c_char,
    service: *const c_char,
    hints: *const addrinfo,
    result: *mut *mut addrinfo,
) -> c_int {
    let (flags, family, kind, protocol) = match hints.as_ref() {
        Some(hints) => (
            hints.ai_flags,
            hints.ai_family,
            hints.ai_socktype,
            hints.ai_protocol,
        ),
        None => (0, AF_UNSPEC, 0, 0),
    };
    match family {
        AF_UNSPEC | AF_INET => {}
        // There is no IPv6 yet.
        AF_INET6 => return EAI_NONAME,
        _ => return EAI_FAMILY,
    }
    let kinds: &[(c_int, c_int)] = match (kind, protocol) {
        (0, 0) => &[(SOCK_STREAM, IPPROTO_TCP), (SOCK_DGRAM, IPPROTO_UDP)],
        (0 | SOCK_STREAM, IPPROTO_TCP) | (SOCK_STREAM, 0) => &[(SOCK_STREAM, IPPROTO_TCP)],
        (0 | SOCK_DGRAM, IPPROTO_UDP) | (SOCK_DGRAM, 0) => &[(SOCK_DGRAM, IPPROTO_UDP)],
        _ => return EAI_SOCKTYPE,
    };
    let port = if service.is_null() {
        0
    } else {
        match names::parse_number(bytes_of(service)) {
            Some(port) => port,
            // There is no list of names for services.
            None if flags & AI_NUMERICSERV != 0 => return EAI_NONAME,
            None => return EAI_SERVICE,
        }
    };
    let found = if host.is_null() {
        if service.is_null() {
            return EAI_NONAME;
        }
        let mut own = Addresses::default();
        own.push(if flags & AI_PASSIVE != 0 {
            [0; 4]
        } else {
            [127, 0, 0, 1]
        });
        own
    } else {
        match look_up(bytes_of(host), flags & AI_NUMERICHOST != 0) {
            Ok(found) => found,
            Err(error) => return error,
        }
    };

    let mut first: *mut addrinfo = ptr::null_mut();
    let mut place: *mut *mut addrinfo = &mut first;
    for address in found.as_slice() {
        for (kind, protocol) in kinds {
            let entry = malloc(size_of::<Entry>()).cast::<Entry>();
            if entry.is_null() {
                freeaddrinfo(first);
                return EAI_MEMORY;
            }
            let mut internet = MaybeUninit::<sockaddr_in>::zeroed().assume_init();
            internet.sin_family = AF_INET as sa_family_t;
            internet.sin_port = port.to_be();
            internet.sin_addr.s_addr = u32::from_ne_bytes(*address);
            let mut info = MaybeUninit::<addrinfo>::zeroed().assume_init();
            info.ai_family = AF_INET;
            info.ai_socktype = *kind;
            info.ai_protocol = *protocol;
            info.ai_addrlen = size_of::<sockaddr_in>() as socklen_t;
            info.ai_addr = ptr::addr_of_mut!((*entry).address).cast();
            entry.write(Entry {
                info,
                address: internet,
            });
            *place = entry.cast();
            place = ptr::addr_of_mut!((*entry).info.ai_next);
        }
    }
    if flags & AI_CANONNAME != 0 && !host.is_null() {
        let name = bytes_of(host);
        let copy = malloc(name.len() + 1).cast::<c_char>();
        if copy.is_null() {
            freeaddrinfo(first);
            return EAI_MEMORY;
        }
        ptr::copy_nonoverlapping(host, copy, name.len() + 1);
        (*first).ai_canonname = copy;
    }
    *result = first;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn freeaddrinfo(mut entry: *mut addrinfo) {
    while !entry.is_null() {
        let next = (*entry).ai_next;
        free((*entry).ai_canonname.cast());
        free(entry.cast());
        entry = next;
    }
}

/// An interface, with all that it refers to.
#[repr(C)]
struct Interface {
    info: ifaddrs,
    name: [c_char; NAME_SIZE],
    address: sockaddr_in,
    mask: sockaddr_in,
    /// The address of everybody there.
    everybody: sockaddr_in,
}

const NAME_SIZE: usize = 16;

/// `struct ifreq`: the name of an interface, and room for an answer.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    name: [c_char; NAME_SIZE],
    answer: sockaddr_in,
    rest: u64,
}

/// `struct ifconf`.
#[repr(C)]
struct List {
    size: c_int,
    place: *mut Request,
}

/// Lists the interfaces that have an address.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getifaddrs(result: *mut *mut ifaddrs) -> c_int {
    const GET_LIST: c_int = 0x8912;
    const GET_FLAGS: c_int = 0x8913;
    const GET_EVERYBODY: c_int = 0x8919;
    const GET_MASK: c_int = 0x891b;
    const MOST: usize = 32;

    let socket = calls::socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if socket < 0 {
        return -1;
    }
    let mut found = [MaybeUninit::<Request>::zeroed().assume_init(); MOST];
    let mut list = List {
        size: size_of::<[Request; MOST]>() as c_int,
        place: found.as_mut_ptr(),
    };
    if calls::ioctl(socket, GET_LIST, ptr::addr_of_mut!(list) as usize) < 0 {
        calls::close(socket);
        return -1;
    }
    let count = (list.size as usize / size_of::<Request>()).min(MOST);
    let mut first: *mut ifaddrs = ptr::null_mut();
    let mut place: *mut *mut ifaddrs = &mut first;
    for request in &found[..count] {
        let ask = |what: c_int| {
            let mut asked = *request;
            asked.answer = MaybeUninit::zeroed().assume_init();
            let result = calls::ioctl(socket, what, ptr::addr_of_mut!(asked) as usize);
            (result == 0).then_some(asked.answer)
        };
        let entry = malloc(size_of::<Interface>()).cast::<Interface>();
        if entry.is_null() {
            freeifaddrs(first);
            calls::close(socket);
            super::set_errno(ENOMEM);
            return -1;
        }
        let none = MaybeUninit::<sockaddr_in>::zeroed().assume_init();
        let (mask, everybody) = (ask(GET_MASK), ask(GET_EVERYBODY));
        let mut info = MaybeUninit::<ifaddrs>::zeroed().assume_init();
        info.ifa_name = ptr::addr_of_mut!((*entry).name).cast();
        // The flags take the place of the family of an address.
        info.ifa_flags = ask(GET_FLAGS).map_or(0, |answer| c_uint::from(answer.sin_family));
        info.ifa_addr = ptr::addr_of_mut!((*entry).address).cast();
        if mask.is_some() {
            info.ifa_netmask = ptr::addr_of_mut!((*entry).mask).cast();
        }
        if everybody.is_some() && info.ifa_flags & IFF_BROADCAST as c_uint != 0 {
            info.ifa_ifu = ptr::addr_of_mut!((*entry).everybody).cast();
        }
        entry.write(Interface {
            info,
            name: request.name,
            address: request.answer,
            mask: mask.unwrap_or(none),
            everybody: everybody.unwrap_or(none),
        });
        *place = entry.cast();
        place = ptr::addr_of_mut!((*entry).info.ifa_next);
    }
    calls::close(socket);
    *result = first;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn freeifaddrs(mut entry: *mut ifaddrs) {
    while !entry.is_null() {
        let next = (*entry).ifa_next;
        free(entry.cast());
        entry = next;
    }
}

/// The addresses of a computer, given as such or by name.
unsafe fn look_up(host: &[u8], is_number: bool) -> Result<Addresses, c_int> {
    if let Some(address) = names::parse_address(host) {
        let mut found = Addresses::default();
        found.push(address);
        return Ok(found);
    }
    let Some(mut question) = Question::new(host).filter(|_| !is_number) else {
        return Err(EAI_NONAME);
    };
    if let Some(text) = Text::read(c"/etc/hosts") {
        let host = host.strip_suffix(b".").unwrap_or(host);
        let found = names::find_in_hosts(text.bytes(), host);
        if !found.as_slice().is_empty() {
            return Ok(found);
        }
    }
    let servers = Text::read(c"/etc/resolv.conf")
        .map(|text| names::servers(text.bytes()))
        .unwrap_or_default();
    for _ in 0..names::ATTEMPTS {
        for server in servers.as_slice() {
            match ask(*server, &mut question) {
                Some(Answer::Found(found)) => return Ok(found),
                Some(Answer::Unknown) => return Err(EAI_NONAME),
                None => {}
            }
        }
    }
    Err(EAI_AGAIN)
}

/// Asks one server once. Nothing means that no useful answer came.
unsafe fn ask(server: Address, question: &mut Question) -> Option<Answer> {
    let mut id = [0u8; 2];
    if calls::getrandom(id.as_mut_ptr().cast(), id.len(), 0) != 2 {
        return None;
    }
    question.set_id(id);
    let fd = calls::socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return None;
    }
    let answer = ask_through(fd, server, question);
    calls::close(fd);
    answer
}

unsafe fn ask_through(fd: c_int, server: Address, question: &Question) -> Option<Answer> {
    let mut address = MaybeUninit::<sockaddr_in>::zeroed().assume_init();
    address.sin_family = AF_INET as sa_family_t;
    address.sin_port = names::PORT.to_be();
    address.sin_addr.s_addr = u32::from_ne_bytes(server);
    let len = size_of::<sockaddr_in>() as socklen_t;
    // A connected socket ignores what others send.
    if calls::connect(fd, ptr::addr_of!(address).cast(), len) < 0 {
        return None;
    }
    let message = question.message();
    if calls::send(fd, message.as_ptr().cast(), message.len(), 0) != message.len() as ssize_t {
        return None;
    }
    let end = milliseconds() + names::PATIENCE;
    let mut buffer = [0u8; names::MAX_MESSAGE];
    loop {
        let left = end.saturating_sub(milliseconds());
        if left == 0 {
            return None;
        }
        let mut wanted = pollfd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        match calls::poll(&mut wanted, 1, left as c_int) {
            0 => return None,
            1.. => {}
            _ => continue,
        }
        let len = calls::recv(fd, buffer.as_mut_ptr().cast(), buffer.len(), 0);
        let len = usize::try_from(len).ok()?;
        let answer = question.read_answer(&buffer[..len]);
        if answer.is_some() {
            return answer;
        }
    }
}

unsafe fn milliseconds() -> u64 {
    let mut now = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    calls::clock_gettime(CLOCK_MONOTONIC, &mut now);
    now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000
}
