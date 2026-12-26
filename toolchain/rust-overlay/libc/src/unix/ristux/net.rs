//! Addresses of computers.

use core::{
    mem::{size_of, MaybeUninit},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    prelude::rust_2021::*,
    ptr,
};

use super::{
    alloc::{free, malloc},
    bytes_of, calls, clock,
    names::{self, Address, Addresses, Answer, Kind, Question},
    users::Text,
};
use crate::*;

/// A result, with all that it refers to.
#[repr(C)]
struct Entry {
    info: addrinfo,
    address: Place,
}

/// A socket address of either kind.
#[repr(C)]
#[derive(Clone, Copy)]
union Place {
    v4: sockaddr_in,
    v6: sockaddr_in6,
}

impl Place {
    unsafe fn none() -> Self {
        MaybeUninit::zeroed().assume_init()
    }

    /// The address, its family, and its size.
    unsafe fn new(address: Address, port: u16) -> (Self, c_int, socklen_t) {
        let mut place = Self::none();
        match address.ip {
            IpAddr::V4(ip) => {
                place.v4.sin_family = AF_INET as sa_family_t;
                place.v4.sin_port = port.to_be();
                place.v4.sin_addr.s_addr = u32::from_ne_bytes(ip.octets());
                (place, AF_INET, size_of::<sockaddr_in>() as socklen_t)
            }
            IpAddr::V6(ip) => {
                place.v6.sin6_family = AF_INET6 as sa_family_t;
                place.v6.sin6_port = port.to_be();
                place.v6.sin6_addr.s6_addr = ip.octets();
                place.v6.sin6_scope_id = address.card;
                (place, AF_INET6, size_of::<sockaddr_in6>() as socklen_t)
            }
        }
    }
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
    let wanted: &[Kind] = match family {
        AF_UNSPEC => &[Kind::V4, Kind::V6],
        AF_INET => &[Kind::V4],
        AF_INET6 => &[Kind::V6],
        _ => return EAI_FAMILY,
    };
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
        for kind in wanted {
            let ip = match (kind, flags & AI_PASSIVE != 0) {
                (Kind::V4, true) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                (Kind::V4, false) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                (Kind::V6, true) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                (Kind::V6, false) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            own.push(ip.into());
        }
        own
    } else {
        match look_up(bytes_of(host), wanted, flags & AI_NUMERICHOST != 0) {
            Ok(mut found) => {
                found.sort(|address| names::rank(address.ip, own_address(*address)));
                found
            }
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
            let (address, family, len) = Place::new(*address, port);
            let mut info = MaybeUninit::<addrinfo>::zeroed().assume_init();
            info.ai_family = family;
            info.ai_socktype = *kind;
            info.ai_protocol = *protocol;
            info.ai_addrlen = len;
            info.ai_addr = ptr::addr_of_mut!((*entry).address).cast();
            entry.write(Entry { info, address });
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

const NAME_SIZE: usize = 16;

/// An address of an interface, with all that it refers to.
#[repr(C)]
struct Interface {
    info: ifaddrs,
    name: [c_char; NAME_SIZE],
    address: Place,
    mask: Place,
    /// The address of everybody there.
    everybody: Place,
}

/// `struct ifreq`: the name of an interface, and room for an answer.
#[repr(C)]
struct Request {
    name: [c_char; NAME_SIZE],
    number: c_int,
    rest: [u8; 20],
}

/// Asks any socket about an interface.
unsafe fn ask_about(what: c_int, request: &mut Request) -> bool {
    let socket = calls::socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if socket < 0 {
        return false;
    }
    let result = calls::ioctl(socket, what, ptr::from_mut(request) as usize);
    calls::close(socket);
    result == 0
}

unsafe fn index_of(name: &[u8]) -> Option<u32> {
    const GET_INDEX: c_int = 0x8933;
    let mut request: Request = MaybeUninit::zeroed().assume_init();
    // One zero has to stay.
    if name.len() >= NAME_SIZE {
        return None;
    }
    for (place, byte) in request.name.iter_mut().zip(name) {
        *place = *byte as c_char;
    }
    ask_about(GET_INDEX, &mut request).then_some(request.number as u32)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn if_nametoindex(name: *const c_char) -> c_uint {
    index_of(bytes_of(name)).unwrap_or_else(|| {
        super::set_errno(ENODEV);
        0
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn if_indextoname(index: c_uint, name: *mut c_char) -> *mut c_char {
    const GET_NAME: c_int = 0x8910;
    let mut request: Request = MaybeUninit::zeroed().assume_init();
    request.number = index as c_int;
    if !ask_about(GET_NAME, &mut request) {
        super::set_errno(ENXIO);
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping(request.name.as_ptr(), name, NAME_SIZE);
    name
}

/// A message about an interface or an address: its kind, and what follows its header.
struct Message<'a> {
    kind: u16,
    body: &'a [u8],
}

impl Message<'_> {
    fn number(&self, at: usize) -> u32 {
        let bytes = self.body.get(at..at + 4);
        bytes.map_or(0, |bytes| {
            u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    }

    /// The value of a part after the first `head` bytes.
    fn value(&self, head: usize, wanted: u16) -> Option<&[u8]> {
        let mut rest = self.body.get(head..)?;
        loop {
            let [a, b, c, d] = *rest.first_chunk()?;
            let len = usize::from(u16::from_ne_bytes([a, b]));
            let value = rest.get(4..len)?;
            if u16::from_ne_bytes([c, d]) == wanted {
                return Some(value);
            }
            rest = rest.get(len.next_multiple_of(4)..)?;
        }
    }
}

/// Asks the kernel for a list, and gives each message to a function until that returns false.
/// Returns whether there was no error.
unsafe fn list(socket: c_int, question: u16, mut take: impl FnMut(Message<'_>) -> bool) -> bool {
    const HEADER: usize = 16;
    const ERROR: u16 = 2;
    const END: u16 = 3;
    let mut message = [0u8; HEADER + 4];
    message[0] = message.len() as u8;
    message[4..6].copy_from_slice(&question.to_ne_bytes());
    // A question that wants all there is.
    message[6..8].copy_from_slice(&0x301u16.to_ne_bytes());
    if calls::send(socket, message.as_ptr().cast(), message.len(), 0) < 0 {
        return false;
    }
    let mut buffer = [0u8; 4096];
    loop {
        let len = calls::recv(socket, buffer.as_mut_ptr().cast(), buffer.len(), 0);
        let Ok(len) = usize::try_from(len) else {
            return false;
        };
        let mut rest = &buffer[..len];
        while let Some(header) = rest.first_chunk::<HEADER>() {
            let size = u32::from_ne_bytes([header[0], header[1], header[2], header[3]]) as usize;
            let kind = u16::from_ne_bytes([header[4], header[5]]);
            let Some(body) = rest.get(HEADER..size) else {
                return false;
            };
            if kind == END {
                return true;
            }
            if kind == ERROR || !take(Message { kind, body }) {
                return false;
            }
            rest = rest.get(size.next_multiple_of(4)..).unwrap_or_default();
        }
    }
}

/// How many interfaces are told apart.
const MOST: usize = 32;

/// What all addresses of an interface have in common.
#[derive(Clone, Copy)]
struct Common {
    index: u32,
    name: [c_char; NAME_SIZE],
    flags: c_uint,
}

unsafe fn to_place(family: u8, bytes: &[u8], card: u32) -> Option<Place> {
    let ip = match c_int::from(family) {
        AF_INET => IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
        AF_INET6 => IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
        _ => return None,
    };
    let is_near = matches!(ip, IpAddr::V6(ip) if ip.segments()[0] & 0xffc0 == 0xfe80);
    let card = if is_near { card } else { 0 };
    Some(Place::new(Address { ip, card }, 0).0)
}

/// Lists the addresses of all interfaces.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getifaddrs(result: *mut *mut ifaddrs) -> c_int {
    const GET_LINKS: u16 = 18;
    const GET_ADDRESSES: u16 = 22;
    /// The sizes of what comes before the parts.
    const LINK: usize = 16;
    const ADDRESS: usize = 8;

    let socket = calls::socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, 0);
    if socket < 0 {
        return -1;
    }
    let mut links = [None::<Common>; MOST];
    let mut count = 0;
    let has_links = list(socket, GET_LINKS, |link| {
        let mut name = [0; NAME_SIZE];
        let text = link.value(LINK, IFLA_IFNAME).unwrap_or_default();
        for (place, byte) in name[..NAME_SIZE - 1].iter_mut().zip(text) {
            *place = *byte as c_char;
        }
        if let Some(place) = links.get_mut(count) {
            *place = Some(Common {
                index: link.number(4),
                name,
                flags: link.number(8),
            });
            count += 1;
        }
        true
    });
    let mut first: *mut ifaddrs = ptr::null_mut();
    let mut place: *mut *mut ifaddrs = &mut first;
    let mut has_memory = true;
    let has_addresses = has_links
        && list(socket, GET_ADDRESSES, |message| {
            let [family, prefix, ..] = *message.body else {
                return true;
            };
            let index = message.number(4);
            let own = message.value(ADDRESS, IFA_LOCAL);
            let own = own.or_else(|| message.value(ADDRESS, IFA_ADDRESS));
            let own = own.and_then(|bytes| to_place(family, bytes, index));
            let link = links.iter().flatten().find(|link| link.index == index);
            let (Some(own), Some(link)) = (own, link) else {
                return true;
            };
            let entry = malloc(size_of::<Interface>()).cast::<Interface>();
            if entry.is_null() {
                has_memory = false;
                return false;
            }
            let mut mask = [0u8; 16];
            for bit in 0..usize::from(prefix).min(128) {
                mask[bit / 8] |= 0x80 >> (bit % 8);
            }
            let len = if family == AF_INET as u8 { 4 } else { 16 };
            let mask = to_place(family, &mask[..len], 0);
            let everybody = message.value(ADDRESS, IFA_BROADCAST);
            let everybody = everybody.and_then(|bytes| to_place(family, bytes, 0));
            let mut info = MaybeUninit::<ifaddrs>::zeroed().assume_init();
            info.ifa_name = ptr::addr_of_mut!((*entry).name).cast();
            info.ifa_flags = link.flags;
            info.ifa_addr = ptr::addr_of_mut!((*entry).address).cast();
            info.ifa_netmask = ptr::addr_of_mut!((*entry).mask).cast();
            if everybody.is_some() {
                info.ifa_ifu = ptr::addr_of_mut!((*entry).everybody).cast();
            }
            entry.write(Interface {
                info,
                name: link.name,
                address: own,
                mask: mask.unwrap_or(Place::none()),
                everybody: everybody.unwrap_or(Place::none()),
            });
            *place = entry.cast();
            place = ptr::addr_of_mut!((*entry).info.ifa_next);
            true
        });
    calls::close(socket);
    if !has_addresses {
        freeifaddrs(first);
        if !has_memory {
            super::set_errno(ENOMEM);
        }
        return -1;
    }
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

/// The own address that packets to another one would have, or nothing if there is no way.
unsafe fn own_address(to: Address) -> Option<IpAddr> {
    // Any port does, because nothing is sent.
    let (place, family, len) = Place::new(to, names::PORT);
    let fd = calls::socket(family, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return None;
    }
    let mut own = Place::none();
    let mut own_len = size_of::<Place>() as socklen_t;
    let is_known = calls::connect(fd, ptr::addr_of!(place).cast(), len) == 0
        && calls::getsockname(fd, ptr::addr_of_mut!(own).cast(), &mut own_len) == 0;
    calls::close(fd);
    is_known.then(|| match family {
        AF_INET => IpAddr::from(own.v4.sin_addr.s_addr.to_ne_bytes()),
        _ => IpAddr::from(own.v6.sin6_addr.s6_addr),
    })
}

/// The addresses of a computer, given as such or by name.
unsafe fn look_up(host: &[u8], wanted: &[Kind], is_number: bool) -> Result<Addresses, c_int> {
    let cards = |name: &[u8]| index_of(name);
    let is_wanted = |address: &Address| match address.ip {
        IpAddr::V4(_) => wanted.contains(&Kind::V4),
        IpAddr::V6(_) => wanted.contains(&Kind::V6),
    };
    if let Some(address) = names::parse_address(host, &cards) {
        let mut found = Addresses::default();
        found.push(address);
        return match is_wanted(&address) {
            true => Ok(found),
            false => Err(EAI_NONAME),
        };
    }
    let mut questions = [None, None];
    for (place, kind) in questions.iter_mut().zip(wanted) {
        *place = Question::new(host, *kind);
    }
    if is_number || questions[0].is_none() {
        return Err(EAI_NONAME);
    }
    let host = host.strip_suffix(b".").unwrap_or(host);
    if let Some(text) = Text::read(c"/etc/hosts") {
        let found = names::find_in_hosts(text.bytes(), host, &cards).filter(is_wanted);
        if !found.as_slice().is_empty() {
            return Ok(found);
        }
    }
    if host.eq_ignore_ascii_case(b"localhost") {
        // Nobody else can know that.
        let mut found = Addresses::default();
        found.push(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
        found.push(IpAddr::V6(Ipv6Addr::LOCALHOST).into());
        return Ok(found.filter(is_wanted));
    }
    let servers = Text::read(c"/etc/resolv.conf")
        .map(|text| names::servers(text.bytes(), &cards))
        .unwrap_or_default();
    for _ in 0..names::ATTEMPTS {
        for server in servers.as_slice() {
            match ask(*server, &mut questions) {
                Some(Answer::Found(found)) => return Ok(found),
                Some(Answer::Unknown) => return Err(EAI_NONAME),
                None => {}
            }
        }
    }
    Err(EAI_AGAIN)
}

/// Asks one server once, for all kinds of addresses at the same time. Nothing means that no
/// useful answer came.
unsafe fn ask(server: Address, questions: &mut [Option<Question>]) -> Option<Answer> {
    for question in questions.iter_mut().flatten() {
        let mut id = [0u8; 2];
        if calls::getrandom(id.as_mut_ptr().cast(), id.len(), 0) != 2 {
            return None;
        }
        question.set_id(id);
    }
    let (place, family, len) = Place::new(server, names::PORT);
    let fd = calls::socket(family, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return None;
    }
    // A connected socket ignores what others send.
    let is_connected = calls::connect(fd, ptr::addr_of!(place).cast(), len) == 0;
    let answer = match is_connected {
        true => ask_through(fd, questions),
        false => None,
    };
    calls::close(fd);
    answer
}

unsafe fn ask_through(fd: c_int, questions: &[Option<Question>]) -> Option<Answer> {
    let mut is_open = [false; 2];
    for (is_open, question) in is_open.iter_mut().zip(questions) {
        let Some(question) = question else {
            continue;
        };
        let message = question.message();
        let sent = calls::send(fd, message.as_ptr().cast(), message.len(), 0);
        if sent != message.len() as ssize_t {
            return None;
        }
        *is_open = true;
    }
    let mut end = milliseconds() + names::PATIENCE;
    let mut all = Addresses::default();
    let mut buffer = [0u8; names::MAX_MESSAGE];
    while is_open.contains(&true) {
        let left = end.saturating_sub(milliseconds());
        if left == 0 {
            break;
        }
        let mut wanted = pollfd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        match calls::poll(&mut wanted, 1, left as c_int) {
            0 => break,
            1.. => {}
            _ => continue,
        }
        let len = calls::recv(fd, buffer.as_mut_ptr().cast(), buffer.len(), 0);
        let Ok(len) = usize::try_from(len) else {
            break;
        };
        for (is_open, question) in is_open.iter_mut().zip(questions) {
            let Some(question) = question.as_ref().filter(|_| *is_open) else {
                continue;
            };
            match question.read_answer(&buffer[..len]) {
                Some(Answer::Found(found)) => {
                    found.as_slice().iter().for_each(|it| all.push(*it));
                    // Some servers never say anything about the other kind.
                    end = end.min(milliseconds() + names::MORE_PATIENCE);
                    *is_open = false;
                }
                Some(Answer::Unknown) => *is_open = false,
                None => {}
            }
        }
    }
    match (all.as_slice(), is_open.contains(&true)) {
        ([], true) => None,
        ([], false) => Some(Answer::Unknown),
        _ => Some(Answer::Found(all)),
    }
}

unsafe fn milliseconds() -> u64 {
    let mut now = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    clock::clock_gettime(CLOCK_MONOTONIC, &mut now);
    now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000
}
