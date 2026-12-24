//! All network cards, each with its addresses, and the choice between them.

use alloc::{boxed::Box, collections::VecDeque, format, string::String, vec::Vec};

use super::{
    EthernetFrame, Ipv4Addr, MacAddr, dhcp,
    interface::{Interface, MAX_PACKET, MTU, Packet, Settings},
};

/// Most packets that wait for this computer itself.
const MAX_LOOPED: usize = 4096;

/// What a driver does for a network card.
pub trait Card: Send {
    fn mac(&self) -> MacAddr;

    /// Whether there is a cable with something at its other end.
    fn has_link(&self) -> bool;

    /// Queues a frame. Returns false if there is no room at the moment. A frame that can
    /// never be sent is lost.
    fn transmit(&mut self, frame: &EthernetFrame) -> bool;

    fn receive(&mut self) -> Option<EthernetFrame>;

    /// Whether the card says when something arrives. Otherwise, somebody has to ask it
    /// regularly.
    fn has_interrupts(&self) -> bool;

    /// Asks for an interrupt when the next frame arrives, or for none. Returns whether one
    /// is there already.
    fn listen(&mut self, is_wanted: bool) -> bool;
}

pub struct Link {
    /// The number in the name of the card, which never changes.
    pub number: u32,
    pub interface: Interface,
    pub dhcp: dhcp::Client,
}

impl Link {
    pub fn name(&self) -> String {
        format!("eth{}", self.number)
    }
}

pub struct Links {
    list: Vec<Link>,
    /// Packets from this computer to itself.
    looped: VecDeque<Packet>,
    /// Where packets could not be delivered to.
    unreachable: Vec<Ipv4Addr>,
    /// Which card may give the next packet, so that a busy one does not stop the others.
    turn: usize,
}

impl Links {
    pub const fn new() -> Self {
        Self {
            list: Vec::new(),
            looped: VecDeque::new(),
            unreachable: Vec::new(),
            turn: 0,
        }
    }

    /// Returns the name of the card.
    pub fn add(&mut self, card: Box<dyn Card>) -> String {
        let is_used = |number: u32| self.list.iter().any(|link| link.number == number);
        let number = (0..).find(|number| !is_used(*number)).unwrap_or(0);
        let link = Link {
            number,
            interface: Interface::new(card),
            dhcp: dhcp::Client::new(),
        };
        let name = link.name();
        self.list.push(link);
        self.list.sort_by_key(|link| link.number);
        name
    }

    pub fn remove(&mut self, name: &str) -> Option<Link> {
        let position = self.list.iter().position(|link| link.name() == name)?;
        Some(self.list.remove(position))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Link> {
        self.list.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Link> {
        self.list.iter_mut()
    }

    /// The card at a position, which `receive` has returned.
    pub fn at(&mut self, index: usize) -> &mut Link {
        &mut self.list[index]
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// The cards with an address, those with a cable first.
    pub fn configured(&self) -> Vec<(&Link, Settings)> {
        let mut found: Vec<_> = self
            .iter()
            .filter_map(|link| Some((link, link.interface.settings()?)))
            .collect();
        found.sort_by_key(|(link, _)| !link.interface.is_up());
        found
    }

    /// Whether an address belongs to this computer.
    pub fn is_own(&self, ip: Ipv4Addr) -> bool {
        let is_of = |link: &Link| link.interface.settings().is_some_and(|own| own.ip == ip);
        ip.is_loopback() || self.iter().any(is_of)
    }

    /// The position of the card to use for packets from one address, if that is decided,
    /// to another one.
    fn route(&self, from: Ipv4Addr, to: Ipv4Addr) -> Option<usize> {
        // The smallest wins: a card without a cable is the last choice, a computer on the
        // same network needs no router, and answers go out where the question came in.
        let rank = |(index, link): (usize, &Link)| {
            let interface = &link.interface;
            let settings = interface.settings()?;
            let is_near = settings.is_near(to) || to.is_broadcast();
            if !is_near && settings.gateway.is_none() {
                return None;
            }
            Some((!interface.is_up(), !is_near, settings.ip != from, index))
        };
        let best = self.iter().enumerate().filter_map(rank).min();
        best.map(|(.., index)| index)
    }

    /// The address to send from to another one, if there is a way.
    pub fn source_for(&self, to: Ipv4Addr) -> Option<Ipv4Addr> {
        if to.is_loopback() {
            return Some(Ipv4Addr::LOOPBACK);
        }
        if self.is_own(to) {
            return Some(to);
        }
        let link = &self.list[self.route(Ipv4Addr::NONE, to)?];
        link.interface.settings().map(|settings| settings.ip)
    }

    /// Most data after the IP header to send to an address.
    pub fn largest_content(&self, to: Ipv4Addr) -> usize {
        let packet = if self.is_own(to) { MAX_PACKET } else { MTU };
        packet - super::interface::IP_HEADER
    }

    /// Whether there are packets from this computer to itself.
    pub fn has_looped(&self) -> bool {
        !self.looped.is_empty()
    }

    /// Addresses that did not answer since the last call.
    pub fn take_unreachable(&mut self) -> Vec<Ipv4Addr> {
        for link in &mut self.list {
            for ip in link.interface.take_unreachable() {
                if !self.unreachable.contains(&ip) {
                    self.unreachable.push(ip);
                }
            }
        }
        core::mem::take(&mut self.unreachable)
    }

    /// Sends a packet. One that cannot be sent is lost, like on the wire.
    pub fn send(&mut self, packet: Packet, now: u64) {
        if self.is_own(packet.to) {
            if self.looped.len() < MAX_LOOPED {
                self.looped.push_back(packet);
            }
            return;
        }
        match self.route(packet.from, packet.to) {
            Some(index) => self.list[index].interface.send(packet, now),
            None if !self.unreachable.contains(&packet.to) => self.unreachable.push(packet.to),
            None => {}
        }
    }

    /// The next packet for this computer, and the position of the card that it came from.
    /// There is none for a packet from this computer.
    pub fn receive(&mut self, now: u64) -> Option<(Option<usize>, Packet)> {
        if let Some(packet) = self.looped.pop_front() {
            return Some((None, packet));
        }
        let count = self.list.len();
        for index in (0..count).map(|offset| (self.turn + offset) % count) {
            while let Some(packet) = self.list[index].interface.receive(now) {
                // Two cards can be on the same network, and hear each other.
                if !self.is_own(packet.from) {
                    self.turn = index + 1;
                    return Some((Some(index), packet));
                }
            }
        }
        None
    }
}
