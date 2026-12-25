//! One network card with its address, and the way of packets to other computers.

use alloc::{boxed::Box, collections::VecDeque, vec::Vec};

use super::{Card, EthernetFrame, Ipv4Addr, MacAddr, Traffic, random_u32, tcp::segment::Segment};

const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;
const ARP_REQUEST: u16 = 1;
const ARP_REPLY: u16 = 2;
const ARP_LEN: usize = 28;
const ICMP: u8 = 1;
const TCP: u8 = 6;
const UDP: u8 = 17;
/// How many routers a packet may pass, unless a program wants something else.
pub const USUAL_HOPS: u8 = 64;
pub const IP_HEADER: usize = 20;
const UDP_HEADER: usize = 8;
/// Largest IP packet in a frame, and largest one at all.
pub const MTU: usize = 1500;
pub const MAX_PACKET: usize = u16::MAX as usize;

/// How long a hardware address is used without asking again, and how long at all.
const FRESH: u64 = 60_000;
const USABLE: u64 = 120_000;
/// Time between questions for a hardware address, and how many until giving up.
const ASK_PAUSE: u64 = 1000;
const ASK_ATTEMPTS: u32 = 3;
const MAX_NEIGHBORS: usize = 256;
/// Most packets that wait for one hardware address.
const MAX_WAITING: usize = 64;
/// Most frames that wait for the card.
const MAX_OUTGOING: usize = 1024;
/// How many interrupts may get lost before nobody waits for them any more.
const MOST_LOST: usize = 3;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Packet {
    pub from: Ipv4Addr,
    pub to: Ipv4Addr,
    /// How many more routers it may pass.
    pub hops: u8,
    pub content: Content,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Content {
    /// With its header and checksum.
    Icmp(Vec<u8>),
    Tcp(Segment),
    Udp {
        from: u16,
        to: u16,
        payload: Vec<u8>,
    },
}

/// What this computer needs to know to use a network.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings {
    pub ip: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
    /// The computer that looks up names.
    pub names: Option<Ipv4Addr>,
}

struct Neighbor {
    ip: Ipv4Addr,
    state: Reach,
    last_asked: u64,
}

enum Reach {
    Known { mac: MacAddr, since: u64 },
    Asking { attempts: u32, waiting: Vec<Packet> },
}

pub struct Interface {
    card: Box<dyn Card>,
    /// Whether it may be used at all.
    is_on: bool,
    /// Whether there was a cable when somebody looked last.
    is_up: bool,
    /// How often in a row a frame was there without an interrupt.
    lost_interrupts: usize,
    settings: Option<Settings>,
    neighbors: Vec<Neighbor>,
    /// Frames for which the card had no room yet.
    outgoing: VecDeque<EthernetFrame>,
    /// Where packets could not be delivered to.
    unreachable: Vec<Ipv4Addr>,
    /// An address that may belong to somebody else, and whether it does.
    probe: Option<(Ipv4Addr, bool)>,
    next_id: u16,
    pub received: Traffic,
    pub sent: Traffic,
}

impl Interface {
    pub fn new(card: Box<dyn Card>) -> Self {
        Self {
            is_on: true,
            is_up: card.has_link(),
            card,
            lost_interrupts: 0,
            settings: None,
            neighbors: Vec::new(),
            outgoing: VecDeque::new(),
            unreachable: Vec::new(),
            probe: None,
            next_id: 0,
            received: Traffic::NONE,
            sent: Traffic::NONE,
        }
    }

    /// Those that have answered.
    pub fn known_neighbors(&self) -> Vec<(Ipv4Addr, MacAddr)> {
        let neighbors = self.neighbors.iter();
        neighbors
            .filter_map(|neighbor| match neighbor.state {
                Reach::Known { mac, .. } => Some((neighbor.ip, mac)),
                Reach::Asking { .. } => None,
            })
            .collect()
    }

    pub fn mac(&self) -> MacAddr {
        self.card.mac()
    }

    pub fn is_up(&self) -> bool {
        self.is_up
    }

    /// Looks whether there is a cable.
    pub fn check_link(&mut self) -> bool {
        self.is_up = self.is_on && self.card.has_link();
        self.is_up
    }

    pub fn is_on(&self) -> bool {
        self.is_on
    }

    /// Turned off, it keeps its address, but nothing goes in or out.
    pub fn turn(&mut self, is_on: bool) {
        self.is_on = is_on;
        self.neighbors.clear();
        self.outgoing.clear();
        self.check_link();
    }

    pub fn settings(&self) -> Option<Settings> {
        self.settings
    }

    pub fn configure(&mut self, settings: Option<Settings>) {
        if self.settings != settings {
            self.neighbors.clear();
            self.settings = settings;
            self.next_id = random_u32() as u16;
        }
    }

    pub fn neighbor_count(&self) -> usize {
        self.neighbors.len()
    }

    /// Asks whether somebody else uses an address.
    pub fn start_probe(&mut self, ip: Ipv4Addr) {
        self.probe = Some((ip, false));
        self.send_arp(ARP_REQUEST, Ipv4Addr::NONE, None, ip);
    }

    pub fn end_probe(&mut self) -> bool {
        matches!(self.probe.take(), Some((_, true)))
    }

    /// Addresses that did not answer since the last call.
    pub fn take_unreachable(&mut self) -> Vec<Ipv4Addr> {
        core::mem::take(&mut self.unreachable)
    }

    // Sending

    /// Sends a packet, or keeps it until the hardware address is known. A packet that
    /// cannot be sent is lost, like on the wire.
    pub fn send(&mut self, packet: Packet, now: u64) {
        if packet.to.is_broadcast() {
            self.send_to(MacAddr::BROADCAST, &packet);
            return;
        }
        let Some(settings) = self.settings else {
            return;
        };
        if packet.to == settings.broadcast() {
            self.send_to(MacAddr::BROADCAST, &packet);
            return;
        }
        let hop = if settings.is_near(packet.to) {
            packet.to
        } else {
            match settings.gateway {
                Some(gateway) => gateway,
                None => return self.lose(packet.to),
            }
        };
        let mut place = self.neighbors.iter().position(|other| other.ip == hop);
        if let Some(index) = place
            && let Reach::Known { since, .. } = self.neighbors[index].state
            && now >= since + USABLE
        {
            self.neighbors.swap_remove(index);
            place = None;
        }
        let Some(neighbor) = place.map(|index| &mut self.neighbors[index]) else {
            self.make_room();
            self.neighbors.push(Neighbor {
                ip: hop,
                state: Reach::Asking {
                    attempts: 1,
                    waiting: Vec::from([packet]),
                },
                last_asked: now,
            });
            self.send_arp(ARP_REQUEST, settings.ip, None, hop);
            return;
        };
        match &mut neighbor.state {
            Reach::Asking { waiting, .. } => {
                if waiting.len() < MAX_WAITING {
                    waiting.push(packet);
                }
            }
            Reach::Known { mac, since } => {
                let mac = *mac;
                if now >= *since + FRESH && now >= neighbor.last_asked + ASK_PAUSE {
                    neighbor.last_asked = now;
                    self.send_arp(ARP_REQUEST, settings.ip, None, hop);
                }
                self.send_to(mac, &packet);
            }
        }
    }

    /// Forgets the neighbor that was confirmed longest ago, if there are too many.
    fn make_room(&mut self) {
        if self.neighbors.len() < MAX_NEIGHBORS {
            return;
        }
        let age = |neighbor: &Neighbor| match neighbor.state {
            Reach::Known { since, .. } => since,
            Reach::Asking { .. } => neighbor.last_asked,
        };
        let neighbors = self.neighbors.iter().enumerate();
        let oldest = neighbors.min_by_key(|(_, neighbor)| age(neighbor));
        if let Some((index, _)) = oldest {
            self.neighbors.swap_remove(index);
        }
    }

    fn lose(&mut self, ip: Ipv4Addr) {
        if !self.unreachable.contains(&ip) {
            self.unreachable.push(ip);
        }
    }

    /// When something is due without a packet, at the latest.
    pub fn deadline(&self, now: u64) -> Option<u64> {
        /// The card gives no interrupt when it has room again.
        const SEND_PAUSE: u64 = 1;
        let sending = (!self.outgoing.is_empty()).then_some(now + SEND_PAUSE);
        let asking = self
            .neighbors
            .iter()
            .filter(|neighbor| matches!(neighbor.state, Reach::Asking { .. }))
            .map(|neighbor| neighbor.last_asked + ASK_PAUSE);
        asking.chain(sending).min()
    }

    /// Turns the interrupts off. `was_woken` says whether there was one, of any card.
    pub fn stop_listening(&mut self, was_woken: bool) {
        let has_frame = self.card.listen(false);
        if !has_frame || !self.has_interrupts() {
            return;
        }
        if was_woken {
            self.lost_interrupts = 0;
            return;
        }
        self.lost_interrupts += 1;
        if !self.has_interrupts() {
            crate::println!("Network: the card {} gives no interrupts.", self.mac());
        }
    }

    /// Asks for an interrupt. Returns whether something is there already.
    pub fn listen(&mut self) -> bool {
        self.card.listen(true)
    }

    pub fn has_interrupts(&self) -> bool {
        self.card.has_interrupts() && self.lost_interrupts < MOST_LOST
    }

    /// Asks again for hardware addresses, and gives up at some point. To be called
    /// regularly.
    pub fn check_time(&mut self, now: u64) {
        let Some(settings) = self.settings else {
            return;
        };
        let mut index = 0;
        while let Some(neighbor) = self.neighbors.get_mut(index) {
            index += 1;
            let Reach::Asking { attempts, waiting } = &mut neighbor.state else {
                continue;
            };
            if now < neighbor.last_asked + ASK_PAUSE {
                continue;
            }
            if *attempts < ASK_ATTEMPTS {
                *attempts += 1;
                neighbor.last_asked = now;
                let ip = neighbor.ip;
                self.send_arp(ARP_REQUEST, settings.ip, None, ip);
                continue;
            }
            let waiting = core::mem::take(waiting);
            index -= 1;
            self.neighbors.swap_remove(index);
            for packet in waiting {
                self.lose(packet.to);
            }
        }
    }

    fn send_to(&mut self, mac: MacAddr, packet: &Packet) {
        let own = self.mac();
        self.next_id = self.next_id.wrapping_add(1);
        let Some(payload) = packet.to_bytes(self.next_id) else {
            return;
        };
        self.transmit(EthernetFrame {
            dst: mac,
            src: own,
            ethertype: ETHERTYPE_IPV4,
            payload,
        });
    }

    fn send_arp(&mut self, opcode: u16, from: Ipv4Addr, to: Option<MacAddr>, ip: Ipv4Addr) {
        let own = self.mac();
        let mut payload = Vec::with_capacity(ARP_LEN);
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        payload.extend_from_slice(&[6, 4]);
        payload.extend_from_slice(&opcode.to_be_bytes());
        payload.extend_from_slice(&own.0);
        payload.extend_from_slice(&from.0);
        payload.extend_from_slice(&to.unwrap_or(MacAddr([0; 6])).0);
        payload.extend_from_slice(&ip.0);
        self.transmit(EthernetFrame {
            dst: to.unwrap_or(MacAddr::BROADCAST),
            src: own,
            ethertype: ETHERTYPE_ARP,
            payload,
        });
    }

    fn transmit(&mut self, frame: EthernetFrame) {
        if !self.is_on {
            return;
        }
        if self.outgoing.is_empty() && self.card.transmit(&frame) {
            self.sent.count(frame.len());
        } else if self.outgoing.len() < MAX_OUTGOING {
            self.outgoing.push_back(frame);
        }
    }

    /// Gives the card what it had no room for before.
    pub fn flush(&mut self) {
        while let Some(frame) = self.outgoing.front() {
            if !self.card.transmit(frame) {
                return;
            }
            self.sent.count(frame.len());
            self.outgoing.pop_front();
        }
    }

    // Receiving

    /// The next packet that is for this computer.
    pub fn receive(&mut self, now: u64) -> Option<Packet> {
        while let Some(frame) = self.card.receive() {
            if !self.is_on {
                continue;
            }
            self.received.count(frame.len());
            let is_own = frame.dst == self.mac();
            if !is_own && frame.dst != MacAddr::BROADCAST {
                continue;
            }
            match frame.ethertype {
                ETHERTYPE_ARP => self.receive_arp(&frame.payload, now),
                ETHERTYPE_IPV4 => {
                    if let Some(packet) = Packet::parse(&frame.payload)
                        && self.is_for_this(&packet, is_own)
                    {
                        return Some(packet);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn is_for_this(&self, packet: &Packet, is_own_frame: bool) -> bool {
        // These never come from outside, unless somebody wants to deceive this one.
        if packet.from.is_loopback() || packet.to.is_loopback() || packet.from.is_broadcast() {
            return false;
        }
        let is_datagram = matches!(packet.content, Content::Udp { .. });
        match self.settings {
            // An offer of an address may already be sent to that address.
            None => is_datagram && (is_own_frame || packet.to.is_broadcast()),
            Some(settings) => {
                let is_broadcast = packet.to.is_broadcast() || packet.to == settings.broadcast();
                packet.from != settings.ip
                    && (packet.to == settings.ip || is_broadcast && is_datagram)
            }
        }
    }

    fn receive_arp(&mut self, payload: &[u8], now: u64) {
        let Some(payload) = payload.first_chunk::<ARP_LEN>() else {
            return;
        };
        let is_known_kind = payload[..6] == [0, 1, 8, 0, 6, 4];
        let part = |start: usize| [0, 1, 2, 3].map(|index| payload[start + index]);
        let (from, to) = (Ipv4Addr(part(14)), Ipv4Addr(part(24)));
        let mac = MacAddr([0, 1, 2, 3, 4, 5].map(|index| payload[8 + index]));
        if !is_known_kind || mac == self.mac() || mac == MacAddr::BROADCAST {
            return;
        }
        if let Some((ip, is_taken)) = &mut self.probe
            && *ip == from
        {
            *is_taken = true;
        }
        let Some(settings) = self.settings else {
            return;
        };
        let is_request = payload[6..8] == ARP_REQUEST.to_be_bytes();
        let is_for_this = to == settings.ip;
        if settings.is_near(from) && from != settings.ip && !from.is_unspecified() {
            self.learn(from, mac, is_request && is_for_this, now);
        }
        if is_request && is_for_this {
            self.send_arp(ARP_REPLY, settings.ip, Some(mac), from);
        }
    }

    /// Remembers a hardware address. A new one only if it will be needed.
    fn learn(&mut self, ip: Ipv4Addr, mac: MacAddr, is_needed: bool, now: u64) {
        let state = Reach::Known { mac, since: now };
        let known = self.neighbors.iter_mut().find(|other| other.ip == ip);
        let Some(neighbor) = known else {
            if is_needed {
                self.make_room();
                self.neighbors.push(Neighbor {
                    ip,
                    state,
                    last_asked: now,
                });
            }
            return;
        };
        if let Reach::Asking { waiting, .. } = core::mem::replace(&mut neighbor.state, state) {
            for packet in waiting {
                self.send_to(mac, &packet);
            }
        }
    }
}

impl Settings {
    /// Whether an address is on the same network, so that no router is needed.
    pub fn is_near(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::from_be_bytes(self.mask.0);
        u32::from_be_bytes(self.ip.0) & mask == u32::from_be_bytes(ip.0) & mask
    }

    fn broadcast(&self) -> Ipv4Addr {
        let mask = u32::from_be_bytes(self.mask.0);
        // Networks of one or two computers have no such address.
        if mask.count_zeros() < 2 {
            return Ipv4Addr::BROADCAST;
        }
        Ipv4Addr((u32::from_be_bytes(self.ip.0) | !mask).to_be_bytes())
    }
}

impl Packet {
    /// The header in front of a body of some length.
    fn header(&self, id: u16, protocol: u8, body: usize) -> [u8; IP_HEADER] {
        let [total_high, total_low] = ((IP_HEADER + body) as u16).to_be_bytes();
        // Routers may split it, because this computer would not notice if they had to.
        let [id_high, id_low] = id.to_be_bytes();
        let mut header = [0; IP_HEADER];
        header[..10].copy_from_slice(&[
            0x45, 0, total_high, total_low, id_high, id_low, 0, 0, self.hops, protocol,
        ]);
        header[12..16].copy_from_slice(&self.from.0);
        header[16..].copy_from_slice(&self.to.0);
        let sum = checksum(&[&header]);
        header[10..12].copy_from_slice(&sum.to_be_bytes());
        header
    }

    /// An ICMP message as raw sockets get it, with the header in front.
    pub fn raw_icmp(&self, message: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::from(self.header(0, ICMP, message.len()));
        bytes.extend_from_slice(message);
        bytes
    }

    fn to_bytes(&self, id: u16) -> Option<Vec<u8>> {
        let (protocol, body) = match &self.content {
            Content::Icmp(bytes) => (ICMP, bytes.clone()),
            Content::Tcp(segment) => (TCP, segment.to_bytes(self.from, self.to)),
            Content::Udp { from, to, payload } => {
                let len = u16::try_from(UDP_HEADER + payload.len()).ok()?;
                let mut bytes = Vec::with_capacity(usize::from(len));
                bytes.extend_from_slice(&from.to_be_bytes());
                bytes.extend_from_slice(&to.to_be_bytes());
                bytes.extend_from_slice(&len.to_be_bytes());
                bytes.extend_from_slice(&[0; 2]);
                bytes.extend_from_slice(payload);
                // 0 would mean that there is no checksum.
                let sum = match content_checksum(self.from, self.to, UDP, &bytes) {
                    0 => u16::MAX,
                    sum => sum,
                };
                bytes[6..8].copy_from_slice(&sum.to_be_bytes());
                (UDP, bytes)
            }
        };
        let total = IP_HEADER + body.len();
        if total > MTU {
            return None;
        }
        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(&self.header(id, protocol, body.len()));
        bytes.extend_from_slice(&body);
        Some(bytes)
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let header = bytes.first_chunk::<IP_HEADER>()?;
        let start = usize::from(header[0] & 0xf) * 4;
        let total = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let is_valid = header[0] >> 4 == 4 && start >= IP_HEADER && start <= total;
        if !is_valid || total > bytes.len() || checksum(&[&bytes[..start]]) != 0 {
            return None;
        }
        // Only a part of a packet. Nobody puts them together yet.
        if u16::from_be_bytes([header[6], header[7]]) & 0x3fff != 0 {
            return None;
        }
        let from = Ipv4Addr([header[12], header[13], header[14], header[15]]);
        let to = Ipv4Addr([header[16], header[17], header[18], header[19]]);
        let body = &bytes[start..total];
        let content = match header[9] {
            ICMP if body.len() >= 4 && checksum(&[body]) == 0 => Content::Icmp(Vec::from(body)),
            TCP => Content::Tcp(Segment::parse(from, to, body)?),
            UDP => {
                let header = body.first_chunk::<UDP_HEADER>()?;
                let short = |at: usize| u16::from_be_bytes([header[at], header[at + 1]]);
                let body = body.get(..usize::from(short(4)))?;
                if short(6) != 0 && content_checksum(from, to, UDP, body) != 0 {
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
        Some(Self {
            from,
            to,
            hops: header[8],
            content,
        })
    }
}

/// Puts the checksum into an ICMP message, which has at least its header.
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

/// The checksum of TCP and UDP, which also covers the addresses.
pub fn content_checksum(from: Ipv4Addr, to: Ipv4Addr, protocol: u8, body: &[u8]) -> u16 {
    let len = (body.len() as u16).to_be_bytes();
    checksum(&[&from.0, &to.0, &[0, protocol], &len, body])
}
