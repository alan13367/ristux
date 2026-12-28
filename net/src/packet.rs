//! Packets of the internet, of both kinds, as bytes and as values.

use alloc::vec::Vec;

use super::{
    address::{IpAddr, Ipv4Addr, Ipv6Addr},
    discovery::GROUP_REPORT,
    segment::Segment,
};

pub const ICMP: u8 = 1;
pub const TCP: u8 = 6;
pub const UDP: u8 = 17;
pub const ICMP_V6: u8 = 58;

// What can come between the header of IPv6 and the content.
const HOP_OPTIONS: u8 = 0;
const ROUTING: u8 = 43;
const FRAGMENT: u8 = 44;
const END_OPTIONS: u8 = 60;

/// How many routers a packet may pass, unless a program wants something else.
pub const USUAL_HOPS: u8 = 64;
pub const IP_HEADER: usize = 20;
pub const IPV6_HEADER: usize = 40;
const FRAGMENT_HEADER: usize = 8;
pub const UDP_HEADER: usize = 8;
/// Largest IP packet in a frame, smallest one that all networks with IPv6 pass on, and largest
/// one at all.
pub const MTU: usize = 1500;
pub const SMALLEST_MTU: usize = 1280;
pub const MAX_PACKET: usize = u16::MAX as usize;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Packet {
    /// Both are of the same kind.
    pub from: IpAddr,
    pub to: IpAddr,
    /// How many more routers it may pass.
    pub hops: u8,
    /// How urgent it is, and whether routers may say that they have too much to do.
    pub class: u8,
    pub content: Content,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Content {
    /// With its header, and with a checksum for IPv4.
    Icmp(Vec<u8>),
    Tcp(Segment),
    Udp {
        from: u16,
        to: u16,
        payload: Vec<u8>,
    },
}

/// A part of a packet that was split on its way.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Part {
    pub key: Key,
    pub hops: u8,
    pub class: u8,
    /// Where the data belongs, and whether something comes after it.
    pub start: usize,
    pub has_more: bool,
    pub data: Vec<u8>,
}

/// What the parts of a packet have in common.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Key {
    pub from: IpAddr,
    pub to: IpAddr,
    pub protocol: u8,
    pub id: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Parsed {
    Whole(Packet),
    Part(Part),
}

/// The size of the header without options.
pub fn header_len(is_v6: bool) -> usize {
    if is_v6 { IPV6_HEADER } else { IP_HEADER }
}

impl Packet {
    pub fn new(from: IpAddr, to: IpAddr, content: Content) -> Self {
        Self {
            from,
            to,
            hops: USUAL_HOPS,
            class: 0,
            content,
        }
    }

    fn header_v4(
        &self,
        (from, to): (Ipv4Addr, Ipv4Addr),
        id: u16,
        protocol: u8,
        (start, body, has_more): (usize, usize, bool),
    ) -> [u8; IP_HEADER] {
        const MORE: u16 = 0x2000;
        let [total_high, total_low] = ((IP_HEADER + body) as u16).to_be_bytes();
        // Routers may split it, because this computer would not notice if they had to.
        let [id_high, id_low] = id.to_be_bytes();
        let part = (start / 8) as u16 | if has_more { MORE } else { 0 };
        let [part_high, part_low] = part.to_be_bytes();
        let mut header = [0; IP_HEADER];
        header[..10].copy_from_slice(&[
            0x45, self.class, total_high, total_low, id_high, id_low, part_high, part_low,
            self.hops, protocol,
        ]);
        header[12..16].copy_from_slice(&from.0);
        header[16..].copy_from_slice(&to.0);
        let sum = checksum(&[&header]);
        header[10..12].copy_from_slice(&sum.to_be_bytes());
        header
    }

    fn header_v6(
        &self,
        (from, to): (Ipv6Addr, Ipv6Addr),
        protocol: u8,
        body: usize,
    ) -> [u8; IPV6_HEADER] {
        let mut header = [0; IPV6_HEADER];
        let first = 6 << 28 | u32::from(self.class) << 20;
        header[..4].copy_from_slice(&first.to_be_bytes());
        header[4..6].copy_from_slice(&(body as u16).to_be_bytes());
        header[6..8].copy_from_slice(&[protocol, self.hops]);
        header[8..24].copy_from_slice(&from.outside().0);
        header[24..].copy_from_slice(&to.outside().0);
        header
    }

    /// An ICMP message of IPv4 as raw sockets get it, with the header in front. Those of IPv6 get
    /// none.
    pub fn raw_icmp(&self, message: &[u8]) -> Vec<u8> {
        let (IpAddr::V4(from), IpAddr::V4(to)) = (self.from, self.to) else {
            return Vec::from(message);
        };
        let place = (0, message.len(), false);
        let mut bytes = Vec::from(self.header_v4((from, to), 0, ICMP, place));
        bytes.extend_from_slice(message);
        bytes
    }

    /// The protocol and what comes after the header.
    fn body(&self) -> Option<(u8, Vec<u8>)> {
        let (from, to) = (self.from, self.to);
        Some(match &self.content {
            Content::Icmp(bytes) if from.is_v6() => {
                let mut bytes = bytes.clone();
                bytes.get_mut(2..4)?.fill(0);
                let sum = content_checksum(from, to, ICMP_V6, &bytes);
                bytes[2..4].copy_from_slice(&sum.to_be_bytes());
                if bytes[0] == GROUP_REPORT {
                    // Routers only look at it because of this option.
                    let options = [ICMP_V6, 0, 5, 2, 0, 0, 1, 0];
                    return Some((HOP_OPTIONS, [&options[..], &bytes].concat()));
                }
                (ICMP_V6, bytes)
            }
            Content::Icmp(bytes) => (ICMP, bytes.clone()),
            Content::Tcp(segment) => (TCP, segment.to_bytes(from, to)),
            Content::Udp {
                from: source,
                to: destination,
                payload,
            } => {
                let len = u16::try_from(UDP_HEADER + payload.len()).ok()?;
                let mut bytes = Vec::with_capacity(usize::from(len));
                bytes.extend_from_slice(&source.to_be_bytes());
                bytes.extend_from_slice(&destination.to_be_bytes());
                bytes.extend_from_slice(&len.to_be_bytes());
                bytes.extend_from_slice(&[0; 2]);
                bytes.extend_from_slice(payload);
                // 0 would mean that there is no checksum.
                let sum = match content_checksum(from, to, UDP, &bytes) {
                    0 => u16::MAX,
                    sum => sum,
                };
                bytes[6..8].copy_from_slice(&sum.to_be_bytes());
                (UDP, bytes)
            }
        })
    }

    /// The bytes for the wire, in several parts if one would be larger than `mtu`. The number
    /// tells these parts from those of other packets.
    pub fn to_bytes(&self, id: u32, mtu: usize) -> Vec<Vec<u8>> {
        let Some((protocol, body)) = self.body() else {
            return Vec::new();
        };
        let header = header_len(self.from.is_v6());
        // The header of IPv6 does not count in the length that it has.
        let counted = if self.to.is_v6() { 0 } else { header };
        if counted + body.len() > MAX_PACKET {
            return Vec::new();
        }
        if header + body.len() <= mtu {
            let bytes = self.part(id, protocol, &body, (0, false), false);
            return bytes.into_iter().collect();
        }
        let extra = if self.from.is_v6() {
            FRAGMENT_HEADER
        } else {
            0
        };
        // Places are given in units of eight bytes.
        let size = mtu.saturating_sub(header + extra).max(8) / 8 * 8;
        let count = body.len().div_ceil(size);
        let parts = body.chunks(size).enumerate().filter_map(|(index, data)| {
            let place = (index * size, index + 1 < count);
            self.part(id, protocol, data, place, true)
        });
        parts.collect()
    }

    fn part(
        &self,
        id: u32,
        protocol: u8,
        data: &[u8],
        (start, has_more): (usize, bool),
        is_split: bool,
    ) -> Option<Vec<u8>> {
        let mut bytes = Vec::with_capacity(IPV6_HEADER + FRAGMENT_HEADER + data.len());
        match (self.from, self.to) {
            (IpAddr::V4(from), IpAddr::V4(to)) => {
                let place = (start, data.len(), has_more);
                bytes.extend_from_slice(&self.header_v4((from, to), id as u16, protocol, place));
            }
            (IpAddr::V6(from), IpAddr::V6(to)) if is_split => {
                let len = FRAGMENT_HEADER + data.len();
                bytes.extend_from_slice(&self.header_v6((from, to), FRAGMENT, len));
                bytes.extend_from_slice(&[protocol, 0]);
                bytes.extend_from_slice(&(start as u16 | u16::from(has_more)).to_be_bytes());
                bytes.extend_from_slice(&id.to_be_bytes());
            }
            (IpAddr::V6(from), IpAddr::V6(to)) => {
                bytes.extend_from_slice(&self.header_v6((from, to), protocol, data.len()));
            }
            _ => return None,
        }
        bytes.extend_from_slice(data);
        Some(bytes)
    }

    /// Reads a packet that came through the card with a number.
    pub fn parse(bytes: &[u8], card: u16) -> Option<Parsed> {
        match bytes.first()? >> 4 {
            4 => Self::parse_v4(bytes),
            6 => Self::parse_v6(bytes, card),
            _ => None,
        }
    }

    fn parse_v4(bytes: &[u8]) -> Option<Parsed> {
        let header = bytes.first_chunk::<IP_HEADER>()?;
        let start = usize::from(header[0] & 0xf) * 4;
        let short = |at: usize| u16::from_be_bytes([header[at], header[at + 1]]);
        let total = usize::from(short(2));
        if start < IP_HEADER || start > total || total > bytes.len() {
            return None;
        }
        if checksum(&[&bytes[..start]]) != 0 {
            return None;
        }
        let part = short(6);
        let whole = Part {
            key: Key {
                from: Ipv4Addr([header[12], header[13], header[14], header[15]]).into(),
                to: Ipv4Addr([header[16], header[17], header[18], header[19]]).into(),
                protocol: header[9],
                id: short(4).into(),
            },
            hops: header[8],
            class: header[1],
            start: usize::from(part & 0x1fff) * 8,
            has_more: part & 0x2000 != 0,
            data: Vec::from(&bytes[start..total]),
        };
        whole.finish()
    }

    fn parse_v6(bytes: &[u8], card: u16) -> Option<Parsed> {
        let (header, rest) = bytes.split_first_chunk::<IPV6_HEADER>()?;
        let len = usize::from(u16::from_be_bytes([header[4], header[5]]));
        let mut rest = rest.get(..len)?;
        let address = |at: usize| {
            let bytes = header[at..].first_chunk().copied();
            bytes.map(|bytes| IpAddr::V6(Ipv6Addr(bytes).on_card(card)))
        };
        // Nobody may use the bytes in which the number of the card is here.
        let is_strange = |at: usize| header[at] == 0xfe && header[at + 2..at + 4] != [0; 2];
        if is_strange(8) || is_strange(24) {
            return None;
        }
        let mut whole = Part {
            key: Key {
                from: address(8)?,
                to: address(24)?,
                protocol: header[6],
                id: 0,
            },
            hops: header[7],
            class: (u16::from_be_bytes([header[0], header[1]]) >> 4) as u8,
            start: 0,
            has_more: false,
            data: Vec::new(),
        };
        loop {
            match whole.key.protocol {
                HOP_OPTIONS | END_OPTIONS | ROUTING => {
                    let (next, after) = skip(whole.key.protocol, rest)?;
                    (whole.key.protocol, rest) = (next, after);
                }
                FRAGMENT => {
                    let (part, after) = rest.split_first_chunk::<FRAGMENT_HEADER>()?;
                    let place = u16::from_be_bytes([part[2], part[3]]);
                    whole.key.protocol = part[0];
                    whole.key.id = u32::from_be_bytes([part[4], part[5], part[6], part[7]]);
                    whole.start = usize::from(place & 0xfff8);
                    whole.has_more = place & 1 != 0;
                    rest = after;
                    break;
                }
                _ => break,
            }
        }
        whole.data = Vec::from(rest);
        whole.finish()
    }
}

/// Goes over a header with options that nobody here needs. Returns the kind of the next one.
fn skip(kind: u8, bytes: &[u8]) -> Option<(u8, &[u8])> {
    let (next, len) = (*bytes.first()?, usize::from(*bytes.get(1)?) * 8 + 8);
    let header = bytes.get(..len)?;
    if kind == ROUTING {
        // It would have to go on to another computer.
        return (header[3] == 0).then_some((next, &bytes[len..]));
    }
    let mut options = &header[2..];
    while let [option, rest @ ..] = options {
        if *option == 0 {
            options = rest;
            continue;
        }
        let size = usize::from(*rest.first()?);
        options = rest.get(1 + size..)?;
        // The first bits say what to do with one that is not known. All but this ignore the packet.
        const ROUTER_ALERT: u8 = 5;
        const PADDING: u8 = 1;
        if !matches!(*option, PADDING | ROUTER_ALERT) && option >> 6 != 0 {
            return None;
        }
    }
    Some((next, &bytes[len..]))
}

impl Part {
    /// Makes a packet of it if it is one.
    fn finish(self) -> Option<Parsed> {
        if self.start != 0 || self.has_more {
            return Some(Parsed::Part(self));
        }
        self.into_packet().map(Parsed::Whole)
    }

    /// Reads the content, once all of it is there.
    pub fn into_packet(self) -> Option<Packet> {
        let Key {
            from, to, protocol, ..
        } = self.key;
        let body = &self.data[..];
        let content = match protocol {
            ICMP if !from.is_v6() && body.len() >= 4 && checksum(&[body]) == 0 => {
                Content::Icmp(self.data)
            }
            ICMP_V6
                if from.is_v6()
                    && body.len() >= 4
                    && content_checksum(from, to, ICMP_V6, body) == 0 =>
            {
                Content::Icmp(self.data)
            }
            TCP => Content::Tcp(Segment::parse(from, to, body)?),
            UDP => {
                let header = body.first_chunk::<UDP_HEADER>()?;
                let short = |at: usize| u16::from_be_bytes([header[at], header[at + 1]]);
                let body = body.get(..usize::from(short(4)))?;
                // IPv6 has no other checksum, so that there always has to be one.
                let is_checked = short(6) != 0 || from.is_v6();
                if is_checked && content_checksum(from, to, UDP, body) != 0 {
                    return None;
                }
                Content::Udp {
                    from: short(0),
                    to: short(2),
                    payload: Vec::from(body.get(UDP_HEADER..)?),
                }
            }
            _ => return None,
        };
        Some(Packet {
            from,
            to,
            hops: self.hops,
            class: self.class,
            content,
        })
    }
}

/// Puts the checksum into an ICMP message of IPv4, which has at least its header.
pub fn set_icmp_checksum(message: &mut [u8]) {
    message[2..4].fill(0);
    let sum = checksum(&[message]);
    message[2..4].copy_from_slice(&sum.to_be_bytes());
}

/// The checksum of the internet protocols over several parts, of which only the last
/// may have an odd length. 0 if they already contain the right one.
pub fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u64;
    for part in parts {
        let (pairs, last) = part.as_chunks::<2>();
        for pair in pairs {
            sum += u64::from(u16::from_be_bytes(*pair));
        }
        sum += last.first().map_or(0, |byte| u64::from(*byte) << 8);
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The checksum of TCP, UDP, and ICMP for IPv6, which also covers the addresses.
pub fn content_checksum(from: IpAddr, to: IpAddr, protocol: u8, body: &[u8]) -> u16 {
    let len = (body.len() as u16).to_be_bytes();
    let (from, to) = (from.outside(), to.outside());
    checksum(&[from.bytes(), to.bytes(), &[0, protocol], &len, body])
}

/// The start of a packet that came back with an error, as far as it was sent along.
pub struct Quoted {
    pub from: IpAddr,
    pub to: IpAddr,
    pub protocol: u8,
    /// The first bytes of the content, such as the ports.
    pub start: [u8; 8],
}

impl Quoted {
    /// Reads what is quoted in an error that came through the card with a number.
    pub fn parse(bytes: &[u8], card: u16) -> Option<Self> {
        if bytes.first()? >> 4 == 6 {
            let header = bytes.first_chunk::<IPV6_HEADER>()?;
            let address = |at: usize| {
                let bytes = header[at..].first_chunk().copied();
                bytes.map(|bytes| IpAddr::V6(Ipv6Addr(bytes).on_card(card)))
            };
            return Some(Self {
                from: address(8)?,
                to: address(24)?,
                protocol: header[6],
                start: *bytes[IPV6_HEADER..].first_chunk()?,
            });
        }
        let header = bytes.first_chunk::<IP_HEADER>()?;
        let len = usize::from(header[0] & 0xf) * 4;
        let is_first = u16::from_be_bytes([header[6], header[7]]) & 0x1fff == 0;
        Some(Self {
            from: Ipv4Addr(*header[12..].first_chunk()?).into(),
            to: Ipv4Addr(*header[16..].first_chunk()?).into(),
            protocol: header[9],
            start: *bytes.get(len..)?.first_chunk().filter(|_| is_first)?,
        })
    }

    pub fn ports(&self) -> (u16, u16) {
        let [a, b, c, d, ..] = self.start;
        (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both kinds of packets, whole and split, there and back.
    fn self_test() -> bool {
        let v4 = |number| IpAddr::V4(Ipv4Addr([10, 0, 2, number]));
        let v6 = |number| {
            let mut bytes = [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            bytes[15] = number;
            IpAddr::V6(Ipv6Addr(bytes))
        };
        let near = |number| {
            let mut bytes = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            bytes[15] = number;
            IpAddr::V6(Ipv6Addr(bytes).on_card(7))
        };
        let payload: Vec<u8> = (0..5000_u32).map(|number| (number * 7) as u8).collect();
        let packets = [(v4(1), v4(2)), (v6(1), v6(2)), (near(1), near(2))].map(|(from, to)| Packet {
            class: 0x2e << 2 | 1,
            hops: 33,
            ..Packet::new(
                from,
                to,
                Content::Udp {
                    from: 1000,
                    to: 53,
                    payload: payload.clone(),
                },
            )
        });
        let is_same = packets.iter().all(|packet| {
            let whole = packet.to_bytes(9, MAX_PACKET);
            let parts = packet.to_bytes(9, SMALLEST_MTU);
            let mut parcels = crate::parcels::Parcels::new();
            let mut found = None;
            // They may come in any order, and twice.
            for bytes in parts.iter().rev().chain(&parts[..2]) {
                match Packet::parse(bytes, 7) {
                    Some(Parsed::Part(part)) => found = found.or(parcels.add(part, 5)),
                    _ => return false,
                }
            }
            whole.len() == 1
                && Packet::parse(&whole[0], 7) == Some(Parsed::Whole(packet.clone()))
                && parts.len() == if packet.to.is_v6() { 5 } else { 4 }
                && parts.iter().all(|part| part.len() <= SMALLEST_MTU)
                && found.as_ref() == Some(packet)
        });
        let notices = packets.iter().all(|packet| {
            let mut bytes = packet.to_bytes(9, MAX_PACKET).remove(0);
            bytes[600] ^= 4;
            Packet::parse(&bytes, 7).is_none()
        });
        // Options in front of the content, such as those in questions about groups.
        let with_options = {
            let mut bytes = packets[1].to_bytes(9, MAX_PACKET).remove(0);
            let options = [UDP, 0, 5, 2, 0, 0, 1, 0];
            bytes[6] = HOP_OPTIONS;
            let len = u16::from_be_bytes([bytes[4], bytes[5]]) + 8;
            bytes[4..6].copy_from_slice(&len.to_be_bytes());
            bytes.splice(IPV6_HEADER..IPV6_HEADER, options);
            let is_read = Packet::parse(&bytes, 7) == Some(Parsed::Whole(packets[1].clone()));
            // One that has to be known, and one that is longer than its header.
            bytes[IPV6_HEADER + 2] = 0xc9;
            let is_refused = Packet::parse(&bytes, 7).is_none();
            bytes[IPV6_HEADER + 2..IPV6_HEADER + 4].copy_from_slice(&[5, 200]);
            is_read && is_refused && Packet::parse(&bytes, 7).is_none()
        };
        is_same && notices && with_options
    }

    #[test]
    fn all_is_right() {
        assert!(self_test());
    }
}
