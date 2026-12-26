//! What sockets of the internet have on their own: options, and what goes along with messages.
//!
//! A socket for IPv6 can also speak IPv4, and then has the options of both. How messages are sent
//! is the same for both kinds, while a program chooses for each kind what it wants to know about
//! the messages that it receives.

use super::*;
use crate::net::{
    USUAL_HOPS,
    address::{IpAddr, Ipv4Addr, Ipv6Addr},
    datagram::{About, Manner},
    socket::{Details, Socket, SocketError},
};

pub(super) const IPPROTO_IP: i32 = 0;
pub(super) const IPPROTO_IPV6: i32 = 41;

const IP_TOS: i32 = 1;
const IP_TTL: i32 = 2;
const IP_PKTINFO: i32 = 8;
const IP_MTU_DISCOVER: i32 = 10;
const IP_RECVERR: i32 = 11;
const IP_RECVTTL: i32 = 12;
const IP_RECVTOS: i32 = 13;
const IP_MULTICAST_TTL: i32 = 33;

const IPV6_UNICAST_HOPS: i32 = 16;
const IPV6_MULTICAST_IF: i32 = 17;
const IPV6_MULTICAST_HOPS: i32 = 18;
const IPV6_MTU_DISCOVER: i32 = 23;
const IPV6_RECVERR: i32 = 25;
const IPV6_V6ONLY: i32 = 26;
const IPV6_RECVPKTINFO: i32 = 49;
const IPV6_PKTINFO: i32 = 50;
const IPV6_RECVHOPLIMIT: i32 = 51;
const IPV6_HOPLIMIT: i32 = 52;
const IPV6_RECVTCLASS: i32 = 66;
const IPV6_TCLASS: i32 = 67;

// What to do with messages that are too large for one packet.
const PMTUDISC_DONT: i32 = 0;
const PMTUDISC_WANT: i32 = 1;
const PMTUDISC_DO: i32 = 2;
const PMTUDISC_PROBE: i32 = 3;

/// The options of both kinds, under one name.
#[derive(Clone, Copy)]
enum Name {
    Hops,
    GroupHops,
    GroupCard,
    Class,
    Discover,
    Errors,
    OnlyV6,
    TellsHops,
    TellsClass,
    TellsPlace,
}

impl Name {
    fn find(socket: &Socket, level: i32, name: i32) -> Result<Self, i64> {
        // Programs that do not know what they have simply try both.
        if level == IPPROTO_IPV6 && !socket.is_v6() {
            return Err(ENOPROTOOPT);
        }
        Ok(match (level, name) {
            (IPPROTO_IP, IP_TTL) | (IPPROTO_IPV6, IPV6_UNICAST_HOPS) => Self::Hops,
            (IPPROTO_IP, IP_MULTICAST_TTL) | (IPPROTO_IPV6, IPV6_MULTICAST_HOPS) => Self::GroupHops,
            (IPPROTO_IPV6, IPV6_MULTICAST_IF) => Self::GroupCard,
            (IPPROTO_IP, IP_TOS) | (IPPROTO_IPV6, IPV6_TCLASS) => Self::Class,
            (IPPROTO_IP, IP_MTU_DISCOVER) | (IPPROTO_IPV6, IPV6_MTU_DISCOVER) => Self::Discover,
            (IPPROTO_IP, IP_RECVERR) | (IPPROTO_IPV6, IPV6_RECVERR) => Self::Errors,
            (IPPROTO_IPV6, IPV6_V6ONLY) => Self::OnlyV6,
            (IPPROTO_IP, IP_RECVTTL) | (IPPROTO_IPV6, IPV6_RECVHOPLIMIT) => Self::TellsHops,
            (IPPROTO_IP, IP_RECVTOS) | (IPPROTO_IPV6, IPV6_RECVTCLASS) => Self::TellsClass,
            (IPPROTO_IP, IP_PKTINFO) | (IPPROTO_IPV6, IPV6_RECVPKTINFO) => Self::TellsPlace,
            _ => return Err(ENOPROTOOPT),
        })
    }
}

/// A number of routers, where -1 means the usual one.
fn hops(number: i32, least: u8) -> Result<Option<u8>, i64> {
    match number {
        -1 => Ok(None),
        number => match u8::try_from(number) {
            Ok(hops) if hops >= least => Ok(Some(hops)),
            _ => Err(EINVAL),
        },
    }
}

pub(super) fn set_option(socket: &Socket, level: i32, name: i32, number: i32) -> Result<(), i64> {
    let is_v6 = level == IPPROTO_IPV6;
    let is_on = number != 0;
    let name = Name::find(socket, level, name)?;
    let change = |change: &dyn Fn(&mut Manner)| match socket.change_manner(change) {
        // A stream may ask for a class, but gets the usual one.
        Err(SocketError::NotSupported) if matches!(name, Name::Class | Name::Discover) => Ok(()),
        result => result.map_err(sockets::errno),
    };
    let wants = |change: &dyn Fn(&mut Details)| {
        socket.change_options(|options| change(&mut options.wanted[usize::from(is_v6)]));
        Ok(())
    };
    match name {
        Name::Hops => {
            let least = if is_v6 { 0 } else { 1 };
            let hops = hops(number, least)?;
            change(&|manner| manner.hops = hops)
        }
        Name::GroupHops => {
            let hops = hops(number, 0)?;
            change(&|manner| manner.group_hops = hops)
        }
        Name::GroupCard => {
            let card = u16::try_from(number).map_err(|_| ENODEV)?;
            let is_known = interfaces::Interface::all().any(|it| it.index == u32::from(card));
            if card != 0 && !is_known {
                return Err(ENODEV);
            }
            change(&|manner| manner.card = Some(card).filter(|card| *card != 0))
        }
        Name::Class => {
            let class = match number {
                -1 if is_v6 => 0,
                number if is_v6 => u8::try_from(number).map_err(|_| EINVAL)?,
                number => number as u8,
            };
            change(&|manner| manner.class = Some(class))
        }
        Name::Discover => match number {
            PMTUDISC_DONT | PMTUDISC_WANT => change(&|manner| manner.is_whole = false),
            PMTUDISC_DO | PMTUDISC_PROBE => change(&|manner| manner.is_whole = true),
            _ => Err(EINVAL),
        },
        // A program with a connection hears of errors anyway, and nobody keeps the rest.
        Name::Errors => Ok(()),
        Name::OnlyV6 => socket.set_v6_only(is_on).map_err(sockets::errno),
        Name::TellsHops => wants(&|details| details.hops = is_on),
        Name::TellsClass => wants(&|details| details.class = is_on),
        Name::TellsPlace => wants(&|details| details.place = is_on),
    }
}

pub(super) fn option(socket: &Socket, level: i32, name: i32) -> Result<i32, i64> {
    let details = socket.options().wanted[usize::from(level == IPPROTO_IPV6)];
    let manner = socket.manner();
    Ok(match Name::find(socket, level, name)? {
        Name::Hops => manner.hops.unwrap_or(USUAL_HOPS).into(),
        Name::GroupHops => manner.group_hops.unwrap_or(1).into(),
        Name::GroupCard => manner.card.unwrap_or(0).into(),
        Name::Class => manner.class.unwrap_or(0).into(),
        Name::Discover if manner.is_whole => PMTUDISC_DO,
        Name::Discover => PMTUDISC_WANT,
        Name::Errors => 0,
        Name::OnlyV6 => socket.is_v6_only().into(),
        Name::TellsHops => details.hops.into(),
        Name::TellsClass => details.class.into(),
        Name::TellsPlace => details.place.into(),
    })
}

/// Reads a control message that says how to send one message.
pub(super) fn read_control(
    manner: &mut Manner,
    level: i32,
    kind: i32,
    value: &[u8],
) -> Result<(), i64> {
    let number = || match *value {
        [a, b, c, d, ..] => Ok(i32::from_le_bytes([a, b, c, d])),
        _ => Err(EINVAL),
    };
    let card = |number: i32| match u16::try_from(number) {
        Ok(0) => Ok(None),
        Ok(card) => Ok(Some(card)),
        Err(_) => Err(ENODEV),
    };
    match (level, kind) {
        (IPPROTO_IP, IP_TTL) => manner.hops = Some(hops(number()?, 1)?.unwrap_or(USUAL_HOPS)),
        (IPPROTO_IPV6, IPV6_HOPLIMIT) => manner.hops = hops(number()?, 0)?,
        // Some use one byte here, and some a whole number.
        (IPPROTO_IP, IP_TOS) => manner.class = Some(*value.first().ok_or(EINVAL)?),
        (IPPROTO_IPV6, IPV6_TCLASS) => {
            let class = number()?;
            if class != -1 {
                manner.class = Some(u8::try_from(class).map_err(|_| EINVAL)?);
            }
        }
        (IPPROTO_IP, IP_PKTINFO) => {
            // The card, the address to send from, and one that only matters for receiving.
            let from = value.get(4..).and_then(|rest| rest.first_chunk::<4>());
            let from = Ipv4Addr(*from.ok_or(EINVAL)?);
            manner.card = card(number()?)?;
            manner.from = (!from.is_unspecified()).then_some(from.into());
        }
        (IPPROTO_IPV6, IPV6_PKTINFO) => {
            let (from, number) = value.split_first_chunk::<16>().ok_or(EINVAL)?;
            let number = number.first_chunk::<4>().ok_or(EINVAL)?;
            manner.card = card(i32::from_le_bytes(*number))?;
            let from = from_program(Ipv6Addr(*from), manner.card.unwrap_or(0));
            let is_none = from.is_unspecified();
            manner.from = (!is_none).then_some(from);
        }
        _ => return Err(EINVAL),
    }
    Ok(())
}

/// An address as a program with a socket for IPv6 writes it, and the card that it belongs to.
pub(super) fn from_program(ip: Ipv6Addr, card: u16) -> IpAddr {
    if let Some(ip) = ip.mapped() {
        return ip.into();
    }
    let ip = IpAddr::from(ip.outside()).on_card(card);
    match card {
        // Linux wants to know the card, but there is nothing to decide with only one.
        0 => ip.on_card(crate::net::only_card().unwrap_or(0)),
        _ => ip,
    }
}

/// The control messages about how a message arrived: level, kind, and value of each.
pub(super) fn controls(socket: &Socket, about: &About) -> Vec<(i32, i32, Vec<u8>)> {
    let [v4, v6] = socket.options().wanted;
    let number = |number: u8| i32::from(number).to_le_bytes().to_vec();
    let card = u32::from(about.card).to_le_bytes();
    let mut found = Vec::new();
    if v6.place {
        let place = [&about.to.outside().mapped().0[..], &card].concat();
        found.push((IPPROTO_IPV6, IPV6_PKTINFO, place));
    }
    match about.to {
        IpAddr::V6(_) => {
            if v6.hops {
                found.push((IPPROTO_IPV6, IPV6_HOPLIMIT, number(about.hops)));
            }
            if v6.class {
                found.push((IPPROTO_IPV6, IPV6_TCLASS, number(about.class)));
            }
        }
        IpAddr::V4(to) => {
            if v4.place {
                let place = [&card[..], &about.answers_from.0, &to.0].concat();
                found.push((IPPROTO_IP, IP_PKTINFO, place));
            }
            if v4.hops {
                found.push((IPPROTO_IP, IP_TTL, number(about.hops)));
            }
            if v4.class {
                found.push((IPPROTO_IP, IP_TOS, Vec::from([about.class])));
            }
        }
    }
    found
}
