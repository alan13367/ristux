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
    /// Whether DHCP decides about the address, and not somebody here.
    pub is_automatic: bool,
    /// Who looks up names, while there is no address.
    names: Option<Ipv4Addr>,
}

impl Link {
    pub fn name(&self) -> String {
        format!("eth{}", self.number)
    }

    /// Changes the settings. What is not mentioned stays, as far as it still makes sense.
    fn change(&mut self, change: Change) -> Result<(), ChangeError> {
        let old = self.interface.settings();
        let settings = match change {
            Change::On(is_on) => {
                self.interface.turn(is_on);
                return Ok(());
            }
            Change::Automatic => {
                if !self.is_automatic {
                    self.is_automatic = true;
                    self.dhcp = dhcp::Client::new();
                    self.interface.configure(None);
                }
                return Ok(());
            }
            Change::Address(None) => {
                self.names = old.and_then(|old| old.names).or(self.names);
                None
            }
            Change::Address(Some(ip)) => {
                if !ip.is_for_one() {
                    return Err(ChangeError::Invalid);
                }
                let new = Settings {
                    ip,
                    mask: ip.usual_mask(),
                    gateway: None,
                    names: old.and_then(|old| old.names).or(self.names),
                };
                Some(match old {
                    Some(old) if old.is_near(ip) => Settings { ip, ..old },
                    _ => new,
                })
            }
            Change::Mask(mask) => {
                let bits = u32::from_be_bytes(mask.0);
                if bits.leading_ones() != bits.count_ones() {
                    return Err(ChangeError::Invalid);
                }
                let mut new = Settings {
                    mask,
                    ..old.ok_or(ChangeError::NoAddress)?
                };
                new.gateway = new.gateway.filter(|gateway| new.is_near(*gateway));
                Some(new)
            }
            Change::Gateway(gateway) => {
                let old = old.ok_or(ChangeError::NoAddress)?;
                match gateway {
                    Some(_) if old.gateway.is_some() => return Err(ChangeError::Exists),
                    Some(gateway) if !gateway.is_for_one() => return Err(ChangeError::Invalid),
                    Some(gateway) if !old.is_near(gateway) => return Err(ChangeError::TooFar),
                    None if old.gateway.is_none() => return Err(ChangeError::Missing),
                    _ => {}
                }
                Some(Settings { gateway, ..old })
            }
            Change::Names(names) => Some(Settings {
                names,
                ..old.ok_or(ChangeError::NoAddress)?
            }),
        };
        self.is_automatic = false;
        self.interface.configure(settings);
        Ok(())
    }
}

/// What somebody wants to be different for a card.
#[derive(Clone, Copy, Debug)]
pub enum Change {
    On(bool),
    /// DHCP decides again.
    Automatic,
    Address(Option<Ipv4Addr>),
    Mask(Ipv4Addr),
    Gateway(Option<Ipv4Addr>),
    Names(Option<Ipv4Addr>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeError {
    NoCard,
    /// The card has no address, which has to come first.
    NoAddress,
    Invalid,
    Exists,
    Missing,
    /// The router is not on the network of the card.
    TooFar,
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
            is_automatic: true,
            names: None,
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

    pub fn change(&mut self, name: &str, change: Change) -> Result<(), ChangeError> {
        let mut links = self.list.iter_mut();
        let link = links.find(|link| link.name() == name);
        link.ok_or(ChangeError::NoCard)?.change(change)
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
            .filter(|link| link.interface.is_on())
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
            let settings = interface.settings().filter(|_| interface.is_on())?;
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
