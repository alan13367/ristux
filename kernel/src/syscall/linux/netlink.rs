//! Questions about network interfaces, their addresses, and routes with netlink sockets, which
//! `getifaddrs`, `if_nameindex`, and `ip` use, and changes of them.

use alloc::vec;

use super::*;
use super::{interfaces::Interface, sockets::Address};
use crate::net::{
    self, Change, FOREVER, Origin,
    address::{Block, IpAddr, Ipv4Addr, Ipv6Addr},
    questions::Questions,
    report,
    routes::Route,
};

/// The protocol of a socket for this.
pub(super) const ROUTES: i32 = 0;
/// Longest question.
pub(super) const LONGEST: usize = 64 * 1024;

const HEADER: usize = 16;
/// Everything has a multiple of this size.
const ALIGNMENT: usize = 4;

// Kinds of messages
const NLMSG_NOOP: u16 = 1;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_GETROUTE: u16 = 26;
const RTM_NEWNEIGH: u16 = 28;
const RTM_GETNEIGH: u16 = 30;

// Flags of messages
const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP: u16 = 0x300;
/// Change what is there already, instead of an error.
const NLM_F_REPLACE: u16 = 0x100;

const AF_UNSPEC: u8 = 0;
const AF_INET: u8 = 2;
const AF_INET6: u8 = 10;

/// A question of a program.
struct Question<'a> {
    header: &'a [u8],
    kind: u16,
    flags: u16,
    body: &'a [u8],
}

impl<'a> Question<'a> {
    /// The first one, and what follows it.
    fn split(bytes: &'a [u8]) -> Option<(Self, &'a [u8])> {
        let header = bytes.get(..HEADER)?;
        let len = u32::from_le_bytes(*header.first_chunk()?) as usize;
        let body = bytes.get(HEADER..len)?;
        let rest = bytes.get(len.next_multiple_of(ALIGNMENT)..);
        let short = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
        let question = Self {
            header,
            kind: short(4),
            flags: short(6),
            body,
        };
        Some((question, rest.unwrap_or_default()))
    }

    /// An answer, which carries the number of the question.
    fn answer(&self, kind: u16, flags: u16, port: u32) -> Message {
        let mut bytes = vec![0; HEADER];
        bytes[4..6].copy_from_slice(&kind.to_le_bytes());
        bytes[6..8].copy_from_slice(&flags.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.header[8..12]);
        bytes[12..].copy_from_slice(&port.to_le_bytes());
        Message(bytes)
    }

    /// The value of an attribute after `skipped` bytes of the body.
    fn attribute(&self, skipped: usize, kind: u16) -> Option<&'a [u8]> {
        let mut rest = self.body.get(skipped..)?;
        while let Some([a, b, c, d]) = rest.first_chunk() {
            let len = usize::from(u16::from_le_bytes([*a, *b]));
            let value = rest.get(4..len)?;
            if u16::from_le_bytes([*c, *d]) == kind {
                return Some(value);
            }
            rest = rest.get(len.next_multiple_of(ALIGNMENT)..)?;
        }
        None
    }
}

struct Message(Vec<u8>);

impl Message {
    fn add(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    fn add_attribute(&mut self, kind: u16, value: &[u8]) {
        let len = (4 + value.len()) as u16;
        self.add(&len.to_le_bytes());
        self.add(&kind.to_le_bytes());
        self.add(value);
        self.0.resize(self.0.len().next_multiple_of(ALIGNMENT), 0);
    }

    fn finish(mut self) -> Vec<u8> {
        let len = self.0.len() as u32;
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        self.0
    }
}

pub(super) fn bind(questions: &Questions, address: &Address) -> Result<u64, i64> {
    let Address::Netlink(port) = address else {
        return Err(EINVAL);
    };
    questions.set_port(match port {
        0 => own_number(),
        port => *port,
    });
    Ok(0)
}

fn own_number() -> u32 {
    process::current_pid().unwrap_or(0) as u32
}

/// Takes questions, and stores the answers for the next calls.
pub(super) fn ask(questions: &Questions, bytes: &[u8]) -> Result<u64, i64> {
    let port = questions.port().unwrap_or_else(|| {
        questions.set_port(own_number());
        own_number()
    });
    let mut rest = bytes;
    while let Some((question, next)) = Question::split(rest) {
        rest = next;
        if question.flags & NLM_F_REQUEST == 0 || question.kind <= NLMSG_NOOP {
            continue;
        }
        let is_list = question.flags & NLM_F_DUMP == NLM_F_DUMP;
        let flags = if is_list { NLM_F_MULTI } else { 0 };
        let result = match question.kind {
            RTM_GETLINK => links(&question, is_list, flags, port),
            RTM_GETADDR if is_list => Ok(addresses(&question, flags, port)),
            RTM_GETROUTE if is_list => Ok(routes(&question, flags, port)),
            RTM_GETROUTE => way(&question, port),
            RTM_GETNEIGH if is_list => Ok(neighbors(&question, flags, port)),
            _ if !files::user().may_administer() => Err(EPERM),
            RTM_NEWADDR => change_address(&question, true),
            RTM_DELADDR => change_address(&question, false),
            RTM_NEWROUTE => change_route(&question, true),
            RTM_DELROUTE => change_route(&question, false),
            _ => Err(EOPNOTSUPP),
        };
        let mut answers = Vec::new();
        let error = match result {
            Ok(found) => {
                answers = found;
                0
            }
            Err(err) => err,
        };
        if is_list && error == 0 {
            let mut end = question.answer(NLMSG_DONE, flags, port);
            end.add(&0_i32.to_le_bytes());
            answers.push(end);
        } else if error != 0 || question.flags & NLM_F_ACK != 0 {
            let mut end = question.answer(NLMSG_ERROR, 0, port);
            end.add(&(error as i32).to_le_bytes());
            end.add(question.header);
            answers.push(end);
        }
        for answer in answers {
            questions.answer(answer.finish()).map_err(|_| ENOBUFS)?;
        }
    }
    Ok(bytes.len() as u64)
}

/// Whether a list is asked for that has an address.
fn wants(question: &Question, ip: IpAddr) -> bool {
    match question.body.first().copied().unwrap_or(AF_UNSPEC) {
        AF_UNSPEC => true,
        family => family == family_of(ip),
    }
}

fn family_of(ip: IpAddr) -> u8 {
    if ip.is_v6() { AF_INET6 } else { AF_INET }
}

/// Reads an address of the family that a question is about.
fn read_ip(family: u8, bytes: &[u8]) -> Result<IpAddr, i64> {
    match family {
        AF_INET => Ok(Ipv4Addr(bytes.try_into().map_err(|_| EINVAL)?).into()),
        AF_INET6 => Ok(Ipv6Addr(bytes.try_into().map_err(|_| EINVAL)?).into()),
        _ => Err(EAFNOSUPPORT),
    }
}

fn number(bytes: Option<&[u8]>) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes?.first_chunk()?))
}

fn card_named(index: u32) -> Result<report::Card, i64> {
    let mut cards = report::cards().into_iter();
    let card = cards.find(|card| u32::from(card.index) == index);
    card.ok_or(ENODEV)
}

/// How long something still counts, in seconds, where nothing means for ever.
fn seconds_until(time: u64) -> u32 {
    match time {
        FOREVER => u32::MAX,
        time => (time.saturating_sub(crate::time::uptime_millis()) / 1000) as u32,
    }
}

fn links(question: &Question, is_list: bool, flags: u16, port: u32) -> Result<Vec<Message>, i64> {
    /// The size of `struct ifinfomsg`, and where the number is in it.
    const INFO: usize = 16;
    const INDEX: usize = 4;
    const IFLA_ADDRESS: u16 = 1;
    const IFLA_BROADCAST: u16 = 2;
    const IFLA_IFNAME: u16 = 3;
    const IFLA_MTU: u16 = 4;
    const IFLA_OPERSTATE: u16 = 16;
    const DOWN: u8 = 2;
    const UP: u8 = 6;
    /// There is a cable with somebody at the other end.
    const IFF_LOWER_UP: u32 = 0x1_0000;

    let index = question.body.get(INDEX..INDEX + 4);
    let index = index.and_then(|bytes| bytes.first_chunk());
    let index = index.map_or(0, |bytes| u32::from_le_bytes(*bytes));
    let name = question.attribute(INFO, IFLA_IFNAME);
    let name = name.map(|name| name.split(|byte| *byte == 0).next().unwrap_or_default());
    let is_wanted = |interface: &Interface| match (is_list, index, name) {
        (true, ..) => true,
        (_, 0, name) => Some(interface.name.as_bytes()) == name,
        (_, index, _) => interface.index == index,
    };
    let mut found = Vec::new();
    for interface in Interface::all().filter(is_wanted) {
        let mut message = question.answer(RTM_NEWLINK, flags, port);
        let has_link = interface.is_running();
        let state = u32::from(interface.flags) | if has_link { IFF_LOWER_UP } else { 0 };
        message.add(&[AF_UNSPEC, 0]);
        message.add(&interface.hardware.to_le_bytes());
        message.add(&interface.index.to_le_bytes());
        message.add(&state.to_le_bytes());
        message.add(&0_u32.to_le_bytes());
        message.add_attribute(IFLA_IFNAME, &[interface.name.as_bytes(), &[0]].concat());
        message.add_attribute(IFLA_MTU, &interface.mtu.to_le_bytes());
        message.add_attribute(IFLA_OPERSTATE, &[if has_link { UP } else { DOWN }]);
        message.add_attribute(IFLA_ADDRESS, &interface.mac);
        let everybody = if interface.is_local() { 0 } else { 0xff };
        message.add_attribute(IFLA_BROADCAST, &[everybody; 6]);
        found.push(message);
    }
    match found.is_empty() {
        true => Err(ENODEV),
        false => Ok(found),
    }
}

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const IFA_BROADCAST: u16 = 4;
const IFA_CACHEINFO: u16 = 6;
const IFA_FLAGS: u16 = 8;
/// The size of `struct ifaddrmsg`, and of `struct rtmsg`.
const ADDRESS_INFO: usize = 8;
const ROUTE_INFO: usize = 12;

// Where something is good: everywhere, on this network, or only in this computer.
const UNIVERSE: u8 = 0;
const LINK: u8 = 253;
const HOST: u8 = 254;

fn addresses(question: &Question, flags: u16, port: u32) -> Vec<Message> {
    use net::interface::{Claim, Own};
    const PERMANENT: u32 = 0x80;
    const DEPRECATED: u32 = 0x20;
    const TENTATIVE: u32 = 0x40;
    const FAILED: u32 = 0x08;

    let local = |ip, prefix| Own {
        claim: Claim::Ready,
        ..Own::new(ip, prefix, Origin::Kernel)
    };
    let local = [
        local(Ipv4Addr::LOOPBACK.into(), 8),
        local(Ipv6Addr::LOOPBACK.into(), 128),
    ];
    let local = local.map(|own| (1, String::from("lo"), own));
    let cards = report::cards().into_iter().flat_map(|card| {
        let (index, name) = (u32::from(card.index), card.name);
        let own = card.addresses.into_iter();
        own.map(move |own| (index, name.clone(), own))
    });
    let mut all: Vec<_> = local.into_iter().chain(cards).collect();
    // First all with IPv4, as on Linux.
    all.sort_by_key(|(.., own)| own.ip.is_v6());
    let all = all.into_iter();
    let mut found = Vec::new();
    for (index, name, own) in all.filter(|(.., own)| wants(question, own.ip)) {
        let ip = own.ip.outside();
        let scope = match ip {
            ip if ip.is_loopback() => HOST,
            ip if ip.is_link_local() => LINK,
            _ => UNIVERSE,
        };
        let mut state = match own.claim {
            Claim::Ready => 0,
            Claim::Asking(_) => TENTATIVE,
            Claim::Taken => TENTATIVE | FAILED,
        };
        if own.until == FOREVER {
            state |= PERMANENT;
        }
        let preferred = seconds_until(own.preferred_until);
        if preferred == 0 {
            state |= DEPRECATED;
        }
        let mut message = question.answer(RTM_NEWADDR, flags, port);
        message.add(&[family_of(ip), own.prefix, state as u8, scope]);
        message.add(&index.to_le_bytes());
        message.add_attribute(IFA_ADDRESS, ip.bytes());
        if !ip.is_v6() {
            message.add_attribute(IFA_LOCAL, ip.bytes());
            if index != 1
                && let Some(everybody) = own.everybody()
            {
                message.add_attribute(IFA_BROADCAST, &everybody.0);
            }
            message.add_attribute(IFA_LABEL, &[name.as_bytes(), &[0]].concat());
        }
        // Until when to prefer it, and to use it at all, and two times of changes.
        let times = [preferred, seconds_until(own.until), 0, 0];
        message.add_attribute(IFA_CACHEINFO, times.map(u32::to_le_bytes).as_flattened());
        message.add_attribute(IFA_FLAGS, &state.to_le_bytes());
        found.push(message);
    }
    found
}

fn change_address(question: &Question, is_new: bool) -> Result<Vec<Message>, i64> {
    let info = question.body.first_chunk::<ADDRESS_INFO>().ok_or(EINVAL)?;
    let [family, prefix, _, _, index @ ..] = *info;
    let card = card_named(u32::from_le_bytes(index))?;
    let value = |kind| question.attribute(ADDRESS_INFO, kind);
    let ip = value(IFA_LOCAL).or_else(|| value(IFA_ADDRESS));
    let ip = read_ip(family, ip.ok_or(EINVAL)?)?;
    let is_there = |own: &net::interface::Own| {
        (own.ip.outside(), own.prefix, own.until) == (ip, prefix, FOREVER)
    };
    // `replace` is about how long it counts, which is always for ever here.
    if is_new && question.flags & NLM_F_REPLACE != 0 && card.addresses.iter().any(is_there) {
        return Ok(Vec::new());
    }
    let change = match is_new {
        true => Change::Add(ip, prefix),
        false => Change::Remove(ip, prefix),
    };
    net::change_card(&card.name, change).map_err(|err| match err {
        net::ChangeError::Missing => EADDRNOTAVAIL,
        err => interfaces::errno(err),
    })?;
    Ok(Vec::new())
}

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_PREFSRC: u16 = 7;
const RTA_TABLE: u16 = 15;
const MAIN_TABLE: u8 = 254;
const UNICAST: u8 = 1;
const LOCAL: u8 = 2;

/// Who has made a route.
const BY_KERNEL: u8 = 2;
const BY_HAND: u8 = 3;
const BY_ROUTER: u8 = 9;
const BY_DHCP: u8 = 16;

fn routes(question: &Question, flags: u16, port: u32) -> Vec<Message> {
    let mut found = Vec::new();
    let mut all = report::all_routes();
    all.sort_by_key(|route| {
        (
            route.to.address.is_v6(),
            route.to.address.outside(),
            route.cost,
        )
    });
    for route in all
        .into_iter()
        .filter(|route| wants(question, route.to.address))
    {
        let mut message = question.answer(RTM_NEWROUTE, flags, port);
        let to = route.to.address.outside();
        let scope = match route.gateway {
            None if !to.is_v6() => LINK,
            _ => UNIVERSE,
        };
        let origin = match route.origin {
            Origin::Kernel => BY_KERNEL,
            Origin::Manual => BY_HAND,
            Origin::Dhcp => BY_DHCP,
            Origin::Router => BY_ROUTER,
        };
        let prefix = route.to.prefix;
        message.add(&[
            family_of(to),
            prefix,
            0,
            0,
            MAIN_TABLE,
            origin,
            scope,
            UNICAST,
        ]);
        message.add(&0_u32.to_le_bytes());
        message.add_attribute(RTA_TABLE, &u32::from(MAIN_TABLE).to_le_bytes());
        if prefix > 0 {
            message.add_attribute(RTA_DST, to.bytes());
        }
        if let Some(gateway) = route.gateway {
            message.add_attribute(RTA_GATEWAY, gateway.outside().bytes());
        }
        // Linux only tells this for IPv4, unless somebody has chosen it.
        if let Some(source) = route
            .source
            .filter(|ip| !ip.is_v6() || route.origin == Origin::Manual)
        {
            message.add_attribute(RTA_PREFSRC, source.outside().bytes());
        }
        if route.cost != 0 {
            message.add_attribute(RTA_PRIORITY, &route.cost.to_le_bytes());
        }
        message.add_attribute(RTA_OIF, &u32::from(route.card).to_le_bytes());
        found.push(message);
    }
    found
}

/// The way that a packet to one address takes.
fn way(question: &Question, port: u32) -> Result<Vec<Message>, i64> {
    let family = *question.body.first().ok_or(EINVAL)?;
    let to = question.attribute(ROUTE_INFO, RTA_DST).ok_or(EINVAL)?;
    let to = read_ip(family, to)?;
    let card = number(question.attribute(ROUTE_INFO, RTA_OIF));
    let card = card.map_or(Ok(0), u16::try_from).map_err(|_| ENODEV)?;
    let (card, gateway, source) = net::way_to(to.on_card(card)).ok_or(ENETUNREACH)?;
    let mut message = question.answer(RTM_NEWROUTE, 0, port);
    let kind = if card == 1 { LOCAL } else { UNICAST };
    message.add(&[family, to.bits(), 0, 0, MAIN_TABLE, 0, UNIVERSE, kind]);
    message.add(&0_u32.to_le_bytes());
    message.add_attribute(RTA_TABLE, &u32::from(MAIN_TABLE).to_le_bytes());
    message.add_attribute(RTA_DST, to.outside().bytes());
    if let Some(gateway) = gateway {
        message.add_attribute(RTA_GATEWAY, gateway.outside().bytes());
    }
    message.add_attribute(RTA_PREFSRC, source.outside().bytes());
    message.add_attribute(RTA_OIF, &u32::from(card).to_le_bytes());
    Ok(Vec::from([message]))
}

fn change_route(question: &Question, is_new: bool) -> Result<Vec<Message>, i64> {
    let [family, prefix, _, _, table, _, _, kind, ..] =
        *question.body.first_chunk::<ROUTE_INFO>().ok_or(EINVAL)?;
    let value = |kind| question.attribute(ROUTE_INFO, kind);
    // There is only one table, and there are only ways to others.
    let table = number(value(RTA_TABLE)).unwrap_or(table.into());
    if ![0, u32::from(MAIN_TABLE)].contains(&table) || is_new && kind != UNICAST {
        return Err(EOPNOTSUPP);
    }
    let ip = |kind| value(kind).map(|bytes| read_ip(family, bytes)).transpose();
    let to = match (ip(RTA_DST)?, family) {
        (Some(to), _) => to,
        (None, _) if prefix != 0 => return Err(EINVAL),
        (None, AF_INET) => Ipv4Addr::NONE.into(),
        (None, AF_INET6) => Ipv6Addr::NONE.into(),
        _ => return Err(EAFNOSUPPORT),
    };
    let to = Block::around(to, prefix).filter(|block| block.address == to);
    let to = to.ok_or(EINVAL)?;
    let gateway = ip(RTA_GATEWAY)?;
    let source = ip(RTA_PREFSRC)?;
    let card = match number(value(RTA_OIF)) {
        Some(index) => card_named(index)?.index,
        None if is_new && gateway.is_none() => return Err(ENODEV),
        None => 0,
    };
    let cost = number(value(RTA_PRIORITY));
    let result = match is_new {
        true => net::add_route(
            Route {
                to,
                gateway,
                card,
                source: source.map(|ip| ip.on_card(card)),
                cost: cost.unwrap_or(0),
                origin: Origin::Manual,
                until: FOREVER,
            },
            question.flags & NLM_F_REPLACE != 0,
        ),
        false => net::remove_route(to, gateway, card, cost),
    };
    result.map(|()| Vec::new()).map_err(interfaces::errno)
}

/// The hardware addresses of others.
fn neighbors(question: &Question, flags: u16, port: u32) -> Vec<Message> {
    const NDA_DST: u16 = 1;
    const NDA_LLADDR: u16 = 2;
    const REACHABLE: u16 = 2;
    let all = report::known_neighbors().into_iter();
    let all = all.filter(|(_, ip, _)| wants(question, *ip));
    all.map(|(card, ip, mac)| {
        let ip = ip.outside();
        let mut message = question.answer(RTM_NEWNEIGH, flags, port);
        message.add(&[family_of(ip), 0, 0, 0]);
        message.add(&u32::from(card).to_le_bytes());
        message.add(&REACHABLE.to_le_bytes());
        message.add(&[0, UNICAST]);
        message.add_attribute(NDA_DST, ip.bytes());
        message.add_attribute(NDA_LLADDR, &mac.0);
        message
    })
    .collect()
}
