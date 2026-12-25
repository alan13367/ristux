//! Questions about network interfaces, their addresses, and routes with netlink sockets, which
//! `getifaddrs` and `if_nameindex` use. Changes go through `ioctl`.

use alloc::vec;

use super::*;
use super::{interfaces::Interface, sockets::Address};
use crate::net::{Ipv4Addr, questions::Questions, report};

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
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;

// Flags of messages
const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_DUMP: u16 = 0x300;

const AF_UNSPEC: u8 = 0;
const AF_INET: u8 = 2;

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
            _ if !files::user().may_administer() => Err(EPERM),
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

/// The family that a list is asked for.
fn wants_internet(question: &Question) -> bool {
    let family = question.body.first().copied().unwrap_or(AF_UNSPEC);
    matches!(family, AF_UNSPEC | AF_INET)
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

fn addresses(question: &Question, flags: u16, port: u32) -> Vec<Message> {
    const IFA_ADDRESS: u16 = 1;
    const IFA_LOCAL: u16 = 2;
    const IFA_LABEL: u16 = 3;
    const IFA_BROADCAST: u16 = 4;
    const PERMANENT: u8 = 0x80;
    /// Whether an address is good everywhere, or only in this computer.
    const UNIVERSE: u8 = 0;
    const HOST: u8 = 254;

    let mut found = Vec::new();
    for interface in Interface::all().filter(|_| wants_internet(question)) {
        let Some([address, mask, everybody]) = interface.addresses else {
            continue;
        };
        let mut message = question.answer(RTM_NEWADDR, flags, port);
        let scope = if interface.is_local() { HOST } else { UNIVERSE };
        message.add(&[AF_INET, mask_len(mask), PERMANENT, scope]);
        message.add(&interface.index.to_le_bytes());
        message.add_attribute(IFA_ADDRESS, &address.0);
        message.add_attribute(IFA_LOCAL, &address.0);
        if !interface.is_local() {
            message.add_attribute(IFA_BROADCAST, &everybody.0);
        }
        message.add_attribute(IFA_LABEL, &[interface.name.as_bytes(), &[0]].concat());
        found.push(message);
    }
    found
}

fn mask_len(mask: Ipv4Addr) -> u8 {
    u32::from_be_bytes(mask.0).leading_ones() as u8
}

fn routes(question: &Question, flags: u16, port: u32) -> Vec<Message> {
    const RTA_DST: u16 = 1;
    const RTA_OIF: u16 = 4;
    const RTA_GATEWAY: u16 = 5;
    const RTA_PREFSRC: u16 = 7;
    const RTA_TABLE: u16 = 15;
    const MAIN_TABLE: u8 = 254;
    const BY_KERNEL: u8 = 2;
    const UNIVERSE: u8 = 0;
    const LINK: u8 = 253;
    const UNICAST: u8 = 1;

    let mut found = Vec::new();
    for card in report::cards().iter().filter(|_| wants_internet(question)) {
        let Some(settings) = card.settings else {
            continue;
        };
        let mut add = |to: Option<Ipv4Addr>, gateway: Option<Ipv4Addr>| {
            let mut message = question.answer(RTM_NEWROUTE, flags, port);
            let len = to.map_or(0, |_| mask_len(settings.mask));
            let scope = if gateway.is_some() { UNIVERSE } else { LINK };
            message.add(&[AF_INET, len, 0, 0, MAIN_TABLE, BY_KERNEL, scope, UNICAST]);
            message.add(&0_u32.to_le_bytes());
            message.add_attribute(RTA_TABLE, &u32::from(MAIN_TABLE).to_le_bytes());
            if let Some(to) = to {
                message.add_attribute(RTA_DST, &to.0);
            }
            if let Some(gateway) = gateway {
                message.add_attribute(RTA_GATEWAY, &gateway.0);
            }
            message.add_attribute(RTA_PREFSRC, &settings.ip.0);
            message.add_attribute(RTA_OIF, &Interface::index_of(card).to_le_bytes());
            found.push(message);
        };
        if settings.gateway.is_some() {
            add(None, settings.gateway);
        }
        let mut network = settings.ip;
        for (byte, mask) in network.0.iter_mut().zip(settings.mask.0) {
            *byte &= mask;
        }
        add(Some(network), None);
    }
    found
}
