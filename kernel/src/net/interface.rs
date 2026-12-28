//! One network card with its addresses, and the way of packets to other computers nearby.

use alloc::{boxed::Box, collections::VecDeque, vec::Vec};

use super::{
    Card, EthernetFrame, MacAddr, Traffic,
    address::{Block, IpAddr, Ipv4Addr, Ipv6Addr, mask},
    counters,
    discovery::{self, Message},
    packet::{Content, MTU, Packet, Parsed, SMALLEST_MTU},
    parcels::Parcels,
    random_u32,
};

const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_IPV6: u16 = 0x86dd;
const ETHERTYPE_ARP: u16 = 0x0806;
const ARP_REQUEST: u16 = 1;
const ARP_REPLY: u16 = 2;
const ARP_LEN: usize = 28;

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
/// How long others have time to say that they have an address already.
const CLAIM_TIME: u64 = 1000;
/// Most addresses of a card.
const MOST_ADDRESSES: usize = 64;
/// For times: never.
pub const FOREVER: u64 = u64::MAX;

/// Who has set something.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin {
    /// It follows from something else, or from the card.
    Kernel,
    /// Somebody here.
    Manual,
    Dhcp,
    /// A router with IPv6 said so.
    Router,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Claim {
    /// Nobody knows yet whether somebody else has it. With the time when that is clear, once the
    /// others were asked.
    Asking(Option<u64>),
    Ready,
    /// Somebody else has it.
    Taken,
}

/// An address of this computer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Own {
    pub ip: IpAddr,
    /// How many bits it has in common with the others there.
    pub prefix: u8,
    pub origin: Origin,
    /// Whether these others can be reached without a router.
    pub has_neighbors: bool,
    pub claim: Claim,
    /// Until when it should be used for something new, and at all.
    pub preferred_until: u64,
    pub until: u64,
}

impl Own {
    pub fn new(ip: IpAddr, prefix: u8, origin: Origin) -> Self {
        Self {
            ip,
            prefix,
            origin,
            has_neighbors: true,
            claim: match ip {
                IpAddr::V4(_) => Claim::Ready,
                IpAddr::V6(_) => Claim::Asking(None),
            },
            preferred_until: FOREVER,
            until: FOREVER,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.claim == Claim::Ready
    }

    pub fn block(&self) -> Option<Block> {
        Block::around(self.ip, self.prefix)
    }

    /// The address that everybody on the network hears.
    pub fn everybody(&self) -> Option<Ipv4Addr> {
        let IpAddr::V4(ip) = self.ip else {
            return None;
        };
        // Networks of one or two computers have no such address.
        if self.prefix > 30 {
            return None;
        }
        let bits = u32::from_be_bytes(ip.0) | !u32::from_be_bytes(mask(self.prefix).0);
        Some(Ipv4Addr(bits.to_be_bytes()))
    }
}

struct Neighbor {
    ip: IpAddr,
    state: Reach,
    last_asked: u64,
}

enum Reach {
    Known {
        mac: MacAddr,
        since: u64,
    },
    Asking {
        attempts: u32,
        waiting: Vec<(Packet, Option<usize>)>,
    },
}

pub struct Interface {
    card: Box<dyn Card>,
    /// What tells the networks of the cards apart. See `Ipv6Addr::card`.
    number: u16,
    /// Whether it may be used at all.
    is_on: bool,
    /// Whether there was a cable when somebody looked last.
    is_up: bool,
    /// How often in a row a frame was there without an interrupt.
    lost_interrupts: usize,
    own: Vec<Own>,
    neighbors: Vec<Neighbor>,
    parcels: Parcels,
    /// Largest packet with IPv6 that everybody there can take.
    v6_mtu: usize,
    /// Frames for which the card had no room yet.
    outgoing: VecDeque<EthernetFrame>,
    /// Where packets could not be delivered to.
    unreachable: Vec<IpAddr>,
    /// An address that may belong to somebody else, and whether it does.
    probe: Option<(Ipv4Addr, bool)>,
    next_id: u32,
    pub received: Traffic,
    pub sent: Traffic,
}

impl Interface {
    pub fn new(card: Box<dyn Card>, number: u16) -> Self {
        Self {
            is_on: true,
            is_up: card.has_link(),
            card,
            number,
            lost_interrupts: 0,
            own: Vec::new(),
            neighbors: Vec::new(),
            parcels: Parcels::new(),
            v6_mtu: MTU,
            outgoing: VecDeque::new(),
            unreachable: Vec::new(),
            probe: None,
            next_id: random_u32(),
            received: Traffic::NONE,
            sent: Traffic::NONE,
        }
    }

    pub fn number(&self) -> u16 {
        self.number
    }

    /// Those that have answered.
    pub fn known_neighbors(&self) -> Vec<(IpAddr, MacAddr)> {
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

    /// Turned off, it keeps its addresses, but nothing goes in or out.
    pub fn turn(&mut self, is_on: bool) {
        self.is_on = is_on;
        self.neighbors.clear();
        self.outgoing.clear();
        self.check_link();
    }

    /// Largest packet for this network.
    pub fn mtu(&self, is_v6: bool) -> usize {
        if is_v6 { self.v6_mtu } else { MTU }
    }

    /// What a router says about it.
    pub fn set_v6_mtu(&mut self, mtu: usize) {
        if mtu >= SMALLEST_MTU {
            self.v6_mtu = mtu.min(MTU);
        }
    }

    // Addresses

    /// All addresses, also those that cannot be used yet.
    pub fn addresses(&self) -> &[Own] {
        &self.own
    }

    /// The usual address of IPv4.
    pub fn first_v4(&self) -> Option<(Ipv4Addr, &Own)> {
        self.own.iter().find_map(|own| match own.ip {
            IpAddr::V4(ip) => Some((ip, own)),
            IpAddr::V6(_) => None,
        })
    }

    pub fn has(&self, ip: IpAddr) -> bool {
        self.own.iter().any(|own| own.ip == ip && own.is_ready())
    }

    /// Adds an address, or changes what is known about one. Returns whether it is new.
    pub fn add_address(&mut self, new: Own) -> bool {
        if let Some(old) = self.own.iter_mut().find(|old| old.ip == new.ip) {
            *old = Own {
                claim: old.claim,
                ..new
            };
            return false;
        }
        let has_room = self.own.len() < MOST_ADDRESSES;
        if has_room {
            self.own.push(new);
        }
        has_room
    }

    /// Adds the usual address, which comes first.
    pub fn add_first(&mut self, new: Own) {
        self.own.insert(0, new);
    }

    pub fn remove_addresses(&mut self, mut is_unwanted: impl FnMut(&Own) -> bool) {
        self.own.retain(|own| !is_unwanted(own));
        let own = &self.own;
        // Who was only near because of these addresses is not any more.
        self.neighbors.retain(|neighbor| {
            let mut own = own.iter();
            own.any(|own| own.ip.is_v6() == neighbor.ip.is_v6())
        });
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

    /// Goes on with the addresses of IPv6 that nobody else may have. Returns those that somebody
    /// has, once.
    fn check_claims(&mut self, now: u64) {
        if !self.is_up {
            return;
        }
        let mut asks_for = Vec::new();
        for own in &mut self.own {
            let IpAddr::V6(ip) = own.ip else {
                continue;
            };
            match own.claim {
                Claim::Asking(None) => {
                    own.claim = Claim::Asking(Some(now + CLAIM_TIME));
                    asks_for.push(ip);
                }
                Claim::Asking(Some(end)) if now >= end => own.claim = Claim::Ready,
                _ => {}
            }
        }
        if asks_for.is_empty() {
            return;
        }
        // Without this, switches may keep the answers.
        self.report_groups();
        for target in asks_for {
            let message = Message::Solicitation { target, mac: None };
            let group = target.solicited_group().on_card(self.number);
            self.send_message(Ipv6Addr::NONE, group, message.to_bytes());
        }
    }

    /// The groups that this computer listens to besides the one of all.
    fn groups(&self) -> Vec<Ipv6Addr> {
        let mut groups = Vec::new();
        for own in &self.own {
            if let IpAddr::V6(ip) = own.ip
                && own.claim != Claim::Taken
            {
                let group = ip.solicited_group().on_card(self.number);
                if !groups.contains(&group) {
                    groups.push(group);
                }
            }
        }
        groups
    }

    fn report_groups(&mut self) {
        let groups = self.groups();
        if !groups.is_empty() {
            let from = self.link_local().unwrap_or(Ipv6Addr::NONE);
            let to = discovery::REPORT_GROUP.on_card(self.number);
            let report = Packet {
                hops: 1,
                ..Packet::new(
                    from.into(),
                    to.into(),
                    Content::Icmp(discovery::group_report(&groups)),
                )
            };
            self.send_to(mac_of_group(to.into()), &report, None);
        }
    }

    /// The own address that only counts on this network.
    pub fn link_local(&self) -> Option<Ipv6Addr> {
        self.own.iter().find_map(|own| match own.ip {
            IpAddr::V6(ip) if ip.is_link_local() && own.is_ready() => Some(ip),
            _ => None,
        })
    }

    /// Asks the routers for what they know.
    pub fn ask_routers(&mut self) {
        let from = self.link_local();
        let message = discovery::router_solicitation(from.map(|_| self.mac()));
        let to = Ipv6Addr::ALL_ROUTERS.on_card(self.number);
        self.send_message(from.unwrap_or(Ipv6Addr::NONE), to, message);
    }

    fn send_message(&mut self, from: Ipv6Addr, to: Ipv6Addr, message: Vec<u8>) {
        let packet = Packet {
            hops: discovery::HOPS,
            ..Packet::new(from.into(), to.into(), Content::Icmp(message))
        };
        self.send_to(mac_of_group(to.into()), &packet, None);
    }

    /// Whether `take_unreachable` has something.
    pub fn has_unreachable(&self) -> bool {
        !self.unreachable.is_empty()
    }

    /// Addresses that did not answer since the last call.
    pub fn take_unreachable(&mut self) -> Vec<IpAddr> {
        core::mem::take(&mut self.unreachable)
    }

    // Sending

    /// Sends a packet to a computer nearby, which may be a router, or keeps it until the hardware
    /// address is known. A packet that cannot be sent is lost, like on the wire. `largest` says
    /// what fits on the way after this network.
    pub fn send(&mut self, packet: Packet, hop: IpAddr, largest: Option<usize>, now: u64) {
        if hop.is_broadcast() || self.is_everybody(hop) {
            self.send_to(MacAddr::BROADCAST, &packet, largest);
            return;
        }
        if hop.is_group() {
            self.send_to(mac_of_group(hop), &packet, largest);
            return;
        }
        let mut place = self.neighbors.iter().position(|other| other.ip == hop);
        if let Some(index) = place
            && let Reach::Known { since, .. } = self.neighbors[index].state
            && now >= since + USABLE
        {
            self.neighbors.swap_remove(index);
            place = None;
        }
        let from = packet.from;
        let Some(neighbor) = place.map(|index| &mut self.neighbors[index]) else {
            self.make_room();
            self.neighbors.push(Neighbor {
                ip: hop,
                state: Reach::Asking {
                    attempts: 1,
                    waiting: Vec::from([(packet, largest)]),
                },
                last_asked: now,
            });
            self.ask_for(hop, Some(from));
            return;
        };
        match &mut neighbor.state {
            Reach::Asking { waiting, .. } => {
                if waiting.len() < MAX_WAITING {
                    waiting.push((packet, largest));
                }
            }
            Reach::Known { mac, since } => {
                let mac = *mac;
                if now >= *since + FRESH && now >= neighbor.last_asked + ASK_PAUSE {
                    neighbor.last_asked = now;
                    self.ask_for(hop, Some(from));
                }
                self.send_to(mac, &packet, largest);
            }
        }
    }

    /// Whether everybody on the network hears an address.
    pub fn is_everybody(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(ip) = ip else {
            return false;
        };
        ip.is_broadcast() || self.own.iter().any(|own| own.everybody() == Some(ip))
    }

    /// Asks for a hardware address. The other one also hears who asks, preferably with the address
    /// that it will hear more from.
    fn ask_for(&mut self, ip: IpAddr, from: Option<IpAddr>) {
        let from = from.filter(|from| self.has(*from));
        match ip {
            IpAddr::V4(ip) => {
                let own = match from {
                    Some(IpAddr::V4(own)) => own,
                    _ => self.first_v4().map_or(Ipv4Addr::NONE, |(own, _)| own),
                };
                self.send_arp(ARP_REQUEST, own, None, ip);
            }
            IpAddr::V6(target) => {
                let own = match from {
                    Some(IpAddr::V6(own)) => Some(own),
                    _ => self.link_local(),
                };
                let mac = own.map(|_| self.mac());
                let message = Message::Solicitation { target, mac };
                let group = target.solicited_group().on_card(self.number);
                self.send_message(own.unwrap_or(Ipv6Addr::NONE), group, message.to_bytes());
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

    fn lose(&mut self, ip: IpAddr) {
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
        let claims = self.own.iter().filter_map(|own| match own.claim {
            Claim::Asking(end) => self.is_up.then_some(end.unwrap_or(now)),
            _ => (own.until != FOREVER).then_some(own.until),
        });
        asking.chain(claims).chain(sending).min()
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
        self.own.retain(|own| now < own.until);
        self.check_claims(now);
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
                let from = waiting.first().map(|(packet, _)| packet.from);
                self.ask_for(ip, from);
                continue;
            }
            let waiting = core::mem::take(waiting);
            index -= 1;
            self.neighbors.swap_remove(index);
            for (packet, _) in waiting {
                self.lose(packet.to);
            }
        }
    }

    fn send_to(&mut self, mac: MacAddr, packet: &Packet, largest: Option<usize>) {
        let src = self.mac();
        self.next_id = self.next_id.wrapping_add(1);
        let is_v6 = packet.to.is_v6();
        let mtu = self.mtu(is_v6);
        let mtu = largest.map_or(mtu, |largest| largest.min(mtu));
        for payload in packet.to_bytes(self.next_id, mtu) {
            self.transmit(EthernetFrame {
                dst: mac,
                src,
                ethertype: if is_v6 {
                    ETHERTYPE_IPV6
                } else {
                    ETHERTYPE_IPV4
                },
                payload,
            });
        }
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
            // Groups are sorted out by their addresses.
            if !is_own && frame.dst.0[0] & 1 == 0 {
                continue;
            }
            if frame.ethertype == ETHERTYPE_ARP {
                self.receive_arp(&frame.payload, now);
                continue;
            }
            let is_v6 = match frame.ethertype {
                ETHERTYPE_IPV4 => false,
                ETHERTYPE_IPV6 => true,
                _ => continue,
            };
            let packet = match Packet::parse(&frame.payload, self.number) {
                Some(Parsed::Whole(packet)) => packet,
                Some(Parsed::Part(part)) if self.may_receive(part.key.from, part.key.to) => {
                    match self.parcels.add(part, now) {
                        Some(packet) => packet,
                        None => continue,
                    }
                }
                Some(Parsed::Part(_)) => continue,
                None => {
                    counters::of(is_v6).broken.note();
                    continue;
                }
            };
            if packet.to.is_v6() == is_v6 && self.is_for_this(&packet, is_own) {
                return Some(packet);
            }
        }
        None
    }

    fn may_receive(&self, from: IpAddr, to: IpAddr) -> bool {
        // These never come from outside, unless somebody wants to deceive this one.
        if from.is_loopback() || to.is_loopback() || from.is_broadcast() || from.is_group() {
            return false;
        }
        match to {
            IpAddr::V4(_) => self.has(to) || self.is_everybody(to),
            IpAddr::V6(ip) if ip.is_group() => {
                ip == Ipv6Addr::ALL_NODES.on_card(self.number) || self.groups().contains(&ip)
            }
            IpAddr::V6(_) => self.has(to),
        }
    }

    fn is_for_this(&self, packet: &Packet, is_own_frame: bool) -> bool {
        let is_datagram = matches!(packet.content, Content::Udp { .. });
        if !packet.to.is_v6() && self.first_v4().is_none() {
            // An offer of an address may already be sent to that address.
            return is_datagram
                && (is_own_frame || packet.to.is_broadcast())
                && !packet.from.is_loopback()
                && !packet.to.is_loopback();
        }
        let is_for_one = self.has(packet.to);
        let is_message = matches!(packet.content, Content::Icmp(_)) && packet.to.is_v6();
        // Somebody else may say that an address is taken that this computer wanted.
        self.may_receive(packet.from, packet.to)
            && !self.has(packet.from)
            && (is_for_one || is_datagram || is_message)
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
        let is_request = payload[6..8] == ARP_REQUEST.to_be_bytes();
        let is_for_this = self.has(to.into());
        let is_near = self.own.iter().any(|own| {
            let block = own.block().filter(|_| own.has_neighbors);
            block.is_some_and(|block| block.has(from.into()))
        });
        if is_near && !self.has(from.into()) && !from.is_unspecified() {
            self.learn(from.into(), mac, is_request && is_for_this, now);
        }
        if is_request && is_for_this {
            self.send_arp(ARP_REPLY, to, Some(mac), from);
        }
    }

    /// Handles a message about neighbors. `is_known_router` says whether the sender is one.
    pub fn receive_message(&mut self, packet: &Packet, message: &Message, now: u64) {
        let IpAddr::V6(from) = packet.from else {
            return;
        };
        match message {
            Message::Solicitation { target, mac } => {
                let target = target.on_card(self.number);
                if from.is_unspecified() {
                    // Somebody wants to have this address.
                    self.contest(target);
                }
                if !self.has(target.into()) {
                    return;
                }
                let answer = Message::Advertisement {
                    target,
                    mac: Some(self.mac()),
                    is_router: false,
                    is_answer: !from.is_unspecified(),
                    overrides: true,
                };
                if from.is_unspecified() {
                    let everybody = Ipv6Addr::ALL_NODES.on_card(self.number);
                    self.send_message(target, everybody, answer.to_bytes());
                    return;
                }
                if let Some(mac) = mac.filter(|mac| is_for_one(*mac)) {
                    self.learn(from.into(), mac, true, now);
                }
                let answer = Packet {
                    hops: discovery::HOPS,
                    ..Packet::new(target.into(), from.into(), Content::Icmp(answer.to_bytes()))
                };
                self.send(answer, from.into(), None, now);
            }
            Message::Advertisement {
                target,
                mac,
                is_answer,
                overrides,
                ..
            } => {
                let target = target.on_card(self.number);
                self.contest(target);
                let Some(mac) = mac.filter(|mac| is_for_one(*mac)) else {
                    return;
                };
                let known = self
                    .neighbors
                    .iter()
                    .find(|other| other.ip == target.into());
                let is_other = matches!(
                    known.map(|known| &known.state),
                    Some(Reach::Known { mac: old, .. }) if *old != mac
                );
                // Only what somebody has asked for is new.
                if known.is_some() && (*overrides || !is_other) && (*is_answer || !is_other) {
                    self.learn(target.into(), mac, false, now);
                }
            }
            Message::GroupQuery => self.report_groups(),
            Message::Router(_) => {}
        }
    }

    /// Somebody else uses an address. If this one also wanted it, it has to do without.
    fn contest(&mut self, ip: Ipv6Addr) {
        let own = self.own.iter_mut().find(|own| own.ip == ip.into());
        if let Some(own) = own.filter(|own| matches!(own.claim, Claim::Asking(_))) {
            own.claim = Claim::Taken;
            crate::serial_println!("Network: somebody else has the address {} already.", ip);
        }
    }

    /// Remembers a hardware address. A new one only if it will be needed.
    pub fn learn(&mut self, ip: IpAddr, mac: MacAddr, is_needed: bool, now: u64) {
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
            for (packet, largest) in waiting {
                self.send_to(mac, &packet, largest);
            }
        }
    }
}

fn is_for_one(mac: MacAddr) -> bool {
    mac.0[0] & 1 == 0
}

/// Where frames for a group go.
fn mac_of_group(ip: IpAddr) -> MacAddr {
    match ip {
        IpAddr::V4(Ipv4Addr([_, b, c, d])) => MacAddr([1, 0, 0x5e, b & 0x7f, c, d]),
        IpAddr::V6(Ipv6Addr([.., a, b, c, d])) => MacAddr([0x33, 0x33, a, b, c, d]),
    }
}
