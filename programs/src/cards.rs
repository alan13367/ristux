//! What the kernel knows about the network, and the requests that change it. Most of them go
//! through a netlink socket, as those of iproute2 do.

use std::{
    fs, io,
    net::IpAddr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

// `ioctl`: only these know about DHCP and about who looks up names, and only Ristux has them
// but for the first.
const SET_ADDRESS: u32 = 0x8916;
const AUTOMATIC: u32 = 0x89f0;
const NAMES: u32 = 0x89f1;
const ADD_NAME: u32 = 0x89f2;

// Kinds of messages. The questions are two above what they are about.
const NEW_LINK: u16 = 16;
const NEW_ADDRESS: u16 = 20;
const OLD_ADDRESS: u16 = 21;
const NEW_ROUTE: u16 = 24;
const OLD_ROUTE: u16 = 25;
const NEW_NEIGHBOR: u16 = 28;

// Flags of messages
const REQUEST: u16 = 1;
const ANSWER: u16 = 4;
const LIST: u16 = 0x300;
const REPLACE: u16 = 0x100;
const EXCLUSIVE: u16 = 0x200;
const CREATE: u16 = 0x400;

/// These numbers are not in `libc` for other systems, on which only the tests run.
const NETLINK: i32 = 16;
const CLOSE_ON_EXEC: i32 = 0o200_0000;

const HEADER: usize = 16;

pub const IS_UP: u32 = 1;
pub const IS_LOOPBACK: u32 = 8;
/// There is a cable with somebody at the other end.
pub const HAS_LINK: u32 = 0x1_0000;

// Who an address is good for, and with whom a route leads
pub const EVERYBODY: u8 = 0;
pub const NEARBY: u8 = 253;
pub const THIS_COMPUTER: u8 = 254;

// Flags of addresses
pub const FAILED: u32 = 0x08;
pub const DEPRECATED: u32 = 0x20;
pub const TENTATIVE: u32 = 0x40;
pub const PERMANENT: u32 = 0x80;

/// The value for "for ever".
pub const FOREVER: u32 = u32::MAX;

const NAME: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub fn of(ip: IpAddr) -> Self {
        if ip.is_ipv6() { Self::V6 } else { Self::V4 }
    }

    fn number(self) -> u8 {
        match self {
            Self::V4 => libc::AF_INET as u8,
            // Other systems have another number, but only the tests run there.
            Self::V6 => 10,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::V4 => "inet",
            Self::V6 => "inet6",
        }
    }

    pub fn bits(self) -> u8 {
        match self {
            Self::V4 => 32,
            Self::V6 => 128,
        }
    }
}

pub struct Address {
    pub ip: IpAddr,
    pub len: u8,
    pub scope: u8,
    pub flags: u32,
    pub everybody: Option<IpAddr>,
    /// How many seconds it still counts, and how many of these it is a good choice.
    pub valid: u32,
    pub preferred: u32,
}

pub struct Card {
    pub index: u32,
    pub name: String,
    pub flags: u32,
    pub mtu: u32,
    pub mac: String,
    pub addresses: Vec<Address>,
    /// Bytes and packets that were received, and then those that were sent.
    pub traffic: [u64; 4],
}

impl Card {
    pub fn is_loopback(&self) -> bool {
        self.flags & IS_LOOPBACK != 0
    }

    pub fn is_up(&self) -> bool {
        self.flags & IS_UP != 0
    }

    pub fn has_link(&self) -> bool {
        self.flags & HAS_LINK != 0
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Route {
    /// Where it leads, or nothing for all that have no other route.
    pub to: Option<(IpAddr, u8)>,
    pub gateway: Option<IpAddr>,
    pub card: Option<u32>,
    pub source: Option<IpAddr>,
    pub cost: Option<u32>,
    pub origin: u8,
    pub scope: u8,
    pub is_local: bool,
}

pub struct Neighbor {
    pub ip: IpAddr,
    pub card: u32,
    pub mac: String,
}

fn hex(bytes: &[u8]) -> String {
    let bytes: Vec<_> = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    bytes.join(":")
}

fn to_ip(bytes: &[u8]) -> Option<IpAddr> {
    if let Ok(bytes) = <[u8; 4]>::try_from(bytes) {
        return Some(bytes.into());
    }
    <[u8; 16]>::try_from(bytes).ok().map(IpAddr::from)
}

fn octets(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(ip) => ip.octets().into(),
        IpAddr::V6(ip) => ip.octets().into(),
    }
}

/// A message of the kernel after its header.
struct Message(Vec<u8>);

impl Message {
    fn byte(&self, at: usize) -> u8 {
        self.0.get(at).copied().unwrap_or(0)
    }

    fn number(&self, at: usize) -> u32 {
        let bytes = self.0.get(at..).and_then(|rest| rest.first_chunk());
        bytes.map_or(0, |bytes| u32::from_le_bytes(*bytes))
    }

    /// The value of an attribute after a head of some size.
    fn value(&self, head: usize, wanted: u16) -> Option<&[u8]> {
        let mut rest = self.0.get(head..)?;
        loop {
            let [a, b, c, d] = *rest.first_chunk()?;
            let len = usize::from(u16::from_le_bytes([a, b]));
            let value = rest.get(4..len)?;
            if u16::from_le_bytes([c, d]) == wanted {
                return Some(value);
            }
            rest = rest.get(len.next_multiple_of(4)..)?;
        }
    }

    fn value_number(&self, head: usize, wanted: u16) -> Option<u32> {
        let bytes = self.value(head, wanted)?.first_chunk()?;
        Some(u32::from_le_bytes(*bytes))
    }
}

/// Splits what came with one call. The last one is an error, if there was one.
fn split(mut bytes: &[u8]) -> Vec<(u16, Message)> {
    let mut found = Vec::new();
    while let Some(head) = bytes.first_chunk::<HEADER>() {
        let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let Some(body) = bytes.get(HEADER..len) else {
            break;
        };
        let kind = u16::from_le_bytes([head[4], head[5]]);
        found.push((kind, Message(body.to_vec())));
        bytes = bytes.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    found
}

/// The size of the head of messages about cards and routes, and of those about addresses.
const LINK_HEAD: usize = 16;
const ADDRESS_HEAD: usize = 8;
const ROUTE_HEAD: usize = 12;

fn to_route(message: &Message) -> Route {
    const TO: u16 = 1;
    const CARD: u16 = 4;
    const GATEWAY: u16 = 5;
    const COST: u16 = 6;
    const SOURCE: u16 = 7;
    const LOCAL: u8 = 2;
    const BROADCAST: u8 = 3;
    let ip = |kind| message.value(ROUTE_HEAD, kind).and_then(to_ip);
    Route {
        to: ip(TO).map(|ip| (ip, message.byte(1))),
        gateway: ip(GATEWAY),
        card: message.value_number(ROUTE_HEAD, CARD),
        source: ip(SOURCE),
        cost: message.value_number(ROUTE_HEAD, COST),
        origin: message.byte(5),
        scope: message.byte(6),
        // Also those for everybody in a network
        is_local: matches!(message.byte(7), LOCAL | BROADCAST),
    }
}

/// A socket to ask the kernel.
pub struct Kernel(OwnedFd);

impl Kernel {
    pub fn new() -> io::Result<Self> {
        Self::socket(NETLINK, libc::SOCK_RAW)
    }

    fn socket(family: i32, kind: i32) -> io::Result<Self> {
        // SAFETY: the call has no pointers, and what it returns belongs to nobody else.
        unsafe {
            match libc::socket(family, kind | CLOSE_ON_EXEC, 0) {
                -1 => Err(io::Error::last_os_error()),
                fd => Ok(Self(OwnedFd::from_raw_fd(fd))),
            }
        }
    }

    /// Asks something, and returns the answers until the last one.
    fn ask(
        &self,
        kind: u16,
        flags: u16,
        head: &[u8],
        values: &[(u16, Vec<u8>)],
    ) -> io::Result<Vec<Message>> {
        const ERROR: u16 = 2;
        const DONE: u16 = 3;
        let mut question = vec![0; HEADER];
        question[4..6].copy_from_slice(&kind.to_le_bytes());
        question[6..8].copy_from_slice(&(flags | REQUEST).to_le_bytes());
        question.extend(head);
        for (kind, value) in values {
            question.extend((4 + value.len() as u16).to_le_bytes());
            question.extend(kind.to_le_bytes());
            question.extend(value);
            question.resize(question.len().next_multiple_of(4), 0);
        }
        let len = question.len() as u32;
        question[..4].copy_from_slice(&len.to_le_bytes());
        let fd = self.0.as_raw_fd();
        // SAFETY: the pointer and the length belong to `question`.
        if unsafe { libc::send(fd, question.as_ptr().cast(), question.len(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut answers = Vec::new();
        let mut buffer = vec![0; 1 << 16];
        loop {
            // SAFETY: the pointer and the length belong to `buffer`.
            let len = unsafe { libc::recv(fd, buffer.as_mut_ptr().cast(), buffer.len(), 0) };
            let len = usize::try_from(len).map_err(|_| io::Error::last_os_error())?;
            for (kind, message) in split(&buffer[..len]) {
                match kind {
                    DONE => return Ok(answers),
                    ERROR => {
                        return match message.number(0) as i32 {
                            0 => Ok(answers),
                            err => Err(io::Error::from_raw_os_error(err.wrapping_neg())),
                        };
                    }
                    _ => answers.push(message),
                }
            }
            // Only lists have an end of their own.
            if flags & (LIST | ANSWER) == 0 {
                return Ok(answers);
            }
        }
    }

    fn list(&self, kind: u16, head: usize) -> io::Result<Vec<Message>> {
        self.ask(kind + 2, LIST, &vec![0; head], &[])
    }

    fn change(
        &self,
        kind: u16,
        flags: u16,
        head: &[u8],
        values: &[(u16, Vec<u8>)],
    ) -> io::Result<()> {
        self.ask(kind, flags | ANSWER, head, values).map(drop)
    }

    pub fn cards(&self) -> io::Result<Vec<Card>> {
        const MAC: u16 = 1;
        const NAME: u16 = 3;
        const MTU: u16 = 4;
        let devices = fs::read_to_string("/proc/net/dev").unwrap_or_default();
        let traffic = |name: &str| {
            let mut lines = devices.lines().filter_map(|line| line.split_once(':'));
            let numbers = lines.find(|(card, _)| card.trim() == name);
            let numbers = numbers.map_or("", |(_, numbers)| numbers);
            let numbers: Vec<_> = numbers.split_whitespace().collect();
            [0, 1, 8, 9].map(|at| {
                let number = numbers.get(at).and_then(|number| number.parse().ok());
                number.unwrap_or(0)
            })
        };
        let links = self.list(NEW_LINK, LINK_HEAD)?;
        let addresses = self.list(NEW_ADDRESS, ADDRESS_HEAD)?;
        let cards = links.iter().map(|link| {
            let index = link.number(4);
            let name = link.value(LINK_HEAD, NAME).unwrap_or_default();
            let name = String::from_utf8_lossy(name);
            let name = name.trim_end_matches('\0').to_owned();
            Card {
                index,
                flags: link.number(8),
                mtu: link.value_number(LINK_HEAD, MTU).unwrap_or(0),
                mac: hex(link.value(LINK_HEAD, MAC).unwrap_or_default()),
                traffic: traffic(&name),
                name,
                addresses: addresses
                    .iter()
                    .filter(|address| address.number(4) == index)
                    .filter_map(Self::to_address)
                    .collect(),
            }
        });
        Ok(cards.collect())
    }

    fn to_address(message: &Message) -> Option<Address> {
        const ADDRESS: u16 = 1;
        const OWN: u16 = 2;
        const EVERYBODY: u16 = 4;
        const TIMES: u16 = 6;
        const FLAGS: u16 = 8;
        let value = |kind| message.value(ADDRESS_HEAD, kind);
        let times = value(TIMES).and_then(|times| times.first_chunk::<8>());
        let [a, b, c, d, e, f, g, h] = *times.unwrap_or(&[0xff; 8]);
        Some(Address {
            ip: to_ip(value(OWN).or_else(|| value(ADDRESS))?)?,
            len: message.byte(1),
            scope: message.byte(3),
            flags: message
                .value_number(ADDRESS_HEAD, FLAGS)
                .unwrap_or(message.byte(2).into()),
            everybody: value(EVERYBODY).and_then(to_ip),
            preferred: u32::from_le_bytes([a, b, c, d]),
            valid: u32::from_le_bytes([e, f, g, h]),
        })
    }

    pub fn routes(&self) -> io::Result<Vec<(Family, Route)>> {
        let routes = self.list(NEW_ROUTE, ROUTE_HEAD)?;
        let routes = routes.iter().map(|route| {
            let family = match route.byte(0) == Family::V6.number() {
                true => Family::V6,
                false => Family::V4,
            };
            (family, to_route(route))
        });
        Ok(routes.collect())
    }

    /// The way that packets to an address take.
    pub fn route_to(&self, ip: IpAddr, card: Option<u32>) -> io::Result<Route> {
        let wanted = Route {
            to: Some((ip, Family::of(ip).bits())),
            card,
            ..Route::default()
        };
        let (head, values) = Self::from_route(Family::of(ip), &wanted);
        let answers = self.ask(NEW_ROUTE + 2, 0, &head, &values)?;
        let answer = answers.first();
        answer
            .map(to_route)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENETUNREACH))
    }

    pub fn neighbors(&self) -> io::Result<Vec<Neighbor>> {
        const IP: u16 = 1;
        const MAC: u16 = 2;
        let all = self.list(NEW_NEIGHBOR, ROUTE_HEAD)?;
        // Some addresses need no question, such as those of groups.
        const NEEDS_NONE: u32 = 0x40;
        let all = all.iter().filter(|it| it.number(8) & NEEDS_NONE == 0);
        let all = all.filter_map(|message| {
            Some(Neighbor {
                ip: to_ip(message.value(ROUTE_HEAD, IP)?)?,
                card: message.number(4),
                mac: hex(message.value(ROUTE_HEAD, MAC)?),
            })
        });
        Ok(all.collect())
    }

    fn from_route(family: Family, route: &Route) -> (Vec<u8>, Vec<(u16, Vec<u8>)>) {
        const MAIN_TABLE: u8 = 254;
        const BY_HAND: u8 = 3;
        const TO_OTHERS: u8 = 1;
        let len = route.to.map_or(0, |(_, len)| len);
        let mut head = vec![family.number(), len, 0, 0, MAIN_TABLE, BY_HAND];
        head.extend([route.scope, TO_OTHERS, 0, 0, 0, 0]);
        let values = [
            (1, route.to.map(|(ip, _)| octets(ip))),
            (4, route.card.map(|card| card.to_le_bytes().into())),
            (5, route.gateway.map(octets)),
            (6, route.cost.map(|cost| cost.to_le_bytes().into())),
            (7, route.source.map(octets)),
        ];
        let values = values.into_iter();
        let values = values.filter_map(|(kind, value)| Some((kind, value?)));
        (head, values.collect())
    }

    pub fn add_route(&self, family: Family, route: &Route, may_replace: bool) -> io::Result<()> {
        let (head, values) = Self::from_route(family, route);
        let flags = if may_replace { REPLACE } else { EXCLUSIVE };
        self.change(NEW_ROUTE, CREATE | flags, &head, &values)
    }

    pub fn remove_route(&self, family: Family, route: &Route) -> io::Result<()> {
        let (head, values) = Self::from_route(family, route);
        self.change(OLD_ROUTE, 0, &head, &values)
    }

    fn change_address(
        &self,
        kind: u16,
        flags: u16,
        card: u32,
        (ip, len): (IpAddr, u8),
    ) -> io::Result<()> {
        const OWN: u16 = 2;
        let mut head = vec![Family::of(ip).number(), len, 0, 0];
        head.extend(card.to_le_bytes());
        self.change(kind, flags, &head, &[(OWN, octets(ip))])
    }

    pub fn add_address(&self, card: u32, ip: (IpAddr, u8), may_replace: bool) -> io::Result<()> {
        let flags = if may_replace { REPLACE } else { EXCLUSIVE };
        self.change_address(NEW_ADDRESS, CREATE | flags, card, ip)
    }

    pub fn remove_address(&self, card: u32, ip: (IpAddr, u8)) -> io::Result<()> {
        self.change_address(OLD_ADDRESS, 0, card, ip)
    }

    pub fn turn(&self, name: &str, is_on: bool) -> io::Result<()> {
        const SET_FLAGS: u32 = 0x8914;
        let flags = if is_on { IS_UP } else { 0 };
        Self::set(SET_FLAGS, name, &(flags as u16).to_le_bytes())
    }

    /// DHCP does not decide about the card any more, and what it said is gone.
    pub fn end_dhcp(&self, name: &str) -> io::Result<()> {
        Self::set(
            SET_ADDRESS,
            name,
            &[Family::V4.number(), 0, 0, 0, 0, 0, 0, 0],
        )
    }

    pub fn start_dhcp(&self, name: &str) -> io::Result<()> {
        Self::set(AUTOMATIC, name, &[])
    }

    /// Who looks up names, instead of all that somebody else has set by hand.
    pub fn forget_names(&self, name: &str) -> io::Result<()> {
        Self::set(NAMES, name, &[Family::V4.number(), 0, 0, 0, 0, 0, 0, 0])
    }

    pub fn add_name(&self, name: &str, ip: IpAddr) -> io::Result<()> {
        let mut value = vec![Family::of(ip).number(), 0, 0, 0];
        value.extend(octets(ip));
        Self::set(ADD_NAME, name, &value)
    }

    fn set(request: u32, name: &str, value: &[u8]) -> io::Result<()> {
        // One zero has to stay after the name.
        if name.len() >= NAME {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        let mut data = [0_u8; 40];
        data[..name.len()].copy_from_slice(name.as_bytes());
        data[NAME..NAME + value.len()].copy_from_slice(value);
        let socket = Self::socket(libc::AF_INET, libc::SOCK_DGRAM)?;
        // SAFETY: all of these requests read at most the size of `struct ifreq`.
        match unsafe { libc::ioctl(socket.0.as_raw_fd(), request as _, data.as_mut_ptr()) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages() {
        let bytes = [
            28, 0, 0, 0, 24, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, // the header
            7, 8, 9, 1, 5, 0, 3, 0, b'a', 0, 0, 0, // four bytes and an attribute
            16, 0, 0, 0, 3, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let found = split(&bytes);
        assert_eq!(found.iter().map(|it| it.0).collect::<Vec<_>>(), [24, 3]);
        assert_eq!(found[0].1.byte(1), 8);
        assert_eq!(found[0].1.value(4, 3), Some(&b"a"[..]));
        assert_eq!(found[0].1.value(4, 4), None);
        assert!(split(&bytes[..20]).is_empty());
    }

    #[test]
    fn routes_and_back() {
        let route = Route {
            to: Some(("2001:db8::".parse().unwrap(), 32)),
            gateway: Some("fe80::1".parse().unwrap()),
            card: Some(2),
            cost: Some(1024),
            origin: 3,
            ..Route::default()
        };
        let (mut bytes, values) = Kernel::from_route(Family::V6, &route);
        for (kind, value) in values {
            bytes.extend((4 + value.len() as u16).to_le_bytes());
            bytes.extend(kind.to_le_bytes());
            bytes.extend(value);
        }
        assert_eq!(to_route(&Message(bytes)), route);
    }
}
