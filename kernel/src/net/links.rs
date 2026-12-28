//! All network cards, each with its addresses, the table of routes, and the choice between them.

use alloc::{boxed::Box, collections::VecDeque, format, string::String, vec::Vec};
use core::cmp::Reverse;

use super::{
    EthernetFrame, MacAddr,
    address::{Block, IpAddr, Ipv4Addr, Ipv6Addr, prefix_of},
    counters,
    datagram::About,
    dhcp,
    discovery::{self, Message, RouterMessage},
    interface::{Claim, FOREVER, Interface, Origin, Own},
    packet::{Content, MAX_PACKET, Packet, SMALLEST_MTU, header_len},
    routes::{Route, Routes},
};

/// Most packets that wait for this computer itself.
const MAX_LOOPED: usize = 4096;
/// Pause between questions for routers, and how many there are after the cable was plugged in.
const ROUTER_PAUSE: u64 = 4000;
const ROUTER_QUESTIONS: u32 = 3;
/// Most addresses that routers can give a card, and most computers that look up names.
const MOST_FROM_ROUTERS: usize = 16;
const MOST_NAMES: usize = 8;
/// How often another address is tried when somebody has one already.
const MOST_TRIES: u8 = 3;
/// How long the way to a computer that cannot take whole packets is remembered, and how many are.
const NARROW_TIME: u64 = 600_000;
const MOST_NARROW: usize = 128;

/// What a driver does for a network card.
pub trait Card: Send {
    fn mac(&self) -> MacAddr;

    /// Whether it has a radio instead of a cable. This decides about its name.
    fn is_wireless(&self) -> bool {
        false
    }

    /// Whether there is a cable with something at its other end.
    fn has_link(&self) -> bool;

    /// Queues a frame. Returns false if there is no room at the moment. A frame that can
    /// never be sent is lost.
    fn transmit(&mut self, frame: &EthernetFrame) -> bool;

    /// The next frame, also for all groups.
    fn receive(&mut self) -> Option<EthernetFrame>;

    /// Whether the card says when something arrives. Otherwise, somebody has to ask it
    /// regularly.
    fn has_interrupts(&self) -> bool;

    /// Asks for an interrupt when the next frame arrives, or for none. Returns whether one
    /// is there already.
    fn listen(&mut self, is_wanted: bool) -> bool;
}

/// Who looks up names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NameServer {
    pub ip: IpAddr,
    pub origin: Origin,
    pub until: u64,
}

/// The search for routers with IPv6.
#[derive(Clone, Copy, Default)]
struct Search {
    /// Whether there was a cable the last time.
    had_link: bool,
    questions_left: u32,
    next_at: u64,
}

pub struct Link {
    /// The number in the name of the card, which never changes.
    pub number: u32,
    /// Its place among those without a cable, if it is one of them.
    place: Option<u32>,
    pub interface: Interface,
    pub dhcp: dhcp::Client,
    /// Whether DHCP decides about IPv4, and not somebody here.
    pub is_automatic: bool,
    names: Vec<NameServer>,
    search: Search,
    /// How many addresses that this computer made were taken already.
    tries: u8,
}

impl Link {
    pub fn name(&self) -> String {
        match self.place {
            Some(place) => format!("wlan{place}"),
            None => format!("eth{}", self.number),
        }
    }

    pub fn names(&self) -> &[NameServer] {
        &self.names
    }

    /// The number by which programs know a card. This computer itself has the first one.
    pub fn index(number: u32) -> u16 {
        const FIRST: u32 = 2;
        (FIRST + number) as u16
    }

    /// Until when the address from DHCP counts, if nobody prolongs it.
    pub fn dhcp_end(&self) -> Option<u64> {
        self.dhcp.ends_at()
    }

    fn set_names(&mut self, origin: Origin, ips: &[IpAddr], until: u64) {
        self.names.retain(|name| name.origin != origin);
        self.add_names(origin, ips, until);
    }

    fn add_names(&mut self, origin: Origin, ips: &[IpAddr], until: u64) {
        for ip in ips {
            let mut known = self.names.iter();
            let known = known.position(|name| (name.origin, name.ip) == (origin, *ip));
            match known {
                Some(index) => self.names[index].until = until,
                None if self.names.len() < MOST_NAMES => self.names.push(NameServer {
                    ip: *ip,
                    origin,
                    until,
                }),
                None => {}
            }
        }
    }

    /// The last half of an address that nobody can connect with other networks, but that is always
    /// the same on this one (RFC 7217).
    fn own_half(&self, secret: &[u8; 32], prefix: &[u8; 8]) -> [u8; 8] {
        let MacAddr([a, b, c, d, e, f]) = self.interface.mac();
        let [g, h, i, j, k, l, m, n] = *prefix;
        let input = [g, h, i, j, k, l, m, n, a, b, c, d, e, f, self.tries, 0];
        let output = crate::entropy::keyed(secret, &input);
        [0, 1, 2, 3, 4, 5, 6, 7].map(|index| output[index])
    }

    /// The address that only counts here, made from that of the card. The neighbors know this one
    /// anyway.
    fn link_local(&self, secret: &[u8; 32]) -> IpAddr {
        let mut bytes = [0; 16];
        bytes[..2].copy_from_slice(&[0xfe, 0x80]);
        let MacAddr([a, b, c, d, e, f]) = self.interface.mac();
        let half = match self.tries {
            0 => [a ^ 2, b, c, 0xff, 0xfe, d, e, f],
            _ => self.own_half(secret, &[0xfe, 0x80, 0, 0, 0, 0, 0, 0]),
        };
        bytes[8..].copy_from_slice(&half);
        IpAddr::V6(Ipv6Addr(bytes).on_card(self.interface.number()))
    }
}

/// What somebody wants to be different for a card.
#[derive(Clone, Copy, Debug)]
pub enum Change {
    On(bool),
    /// DHCP decides again about IPv4.
    Automatic,
    /// These two are about the first address of IPv4 and replace what DHCP says, as `ifconfig`
    /// does it.
    Address(Option<Ipv4Addr>),
    Mask(Ipv4Addr),
    /// Who looks up names, instead of all that others here have said before.
    Names(Option<IpAddr>),
    AddName(IpAddr),
    /// One more address, or one less.
    Add(IpAddr, u8),
    Remove(IpAddr, u8),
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
    NoRoom,
}

/// The way that a packet takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Way {
    /// The position of the card.
    pub index: usize,
    /// The next computer, which is the last one if there is no router between.
    pub hop: IpAddr,
    pub source: Option<IpAddr>,
}

/// A packet that has arrived, and what the cards know about it.
pub struct Arrival {
    pub packet: Packet,
    /// The number of the card, or nothing for a packet from this computer.
    pub card: Option<u16>,
    pub about: About,
    /// Whether it is for this computer alone.
    pub is_own: bool,
}

pub struct Links {
    list: Vec<Link>,
    pub routes: Routes,
    /// Packets from this computer to itself.
    looped: VecDeque<Packet>,
    /// Whether somebody has taken one of these, and is not done with it.
    is_looping: bool,
    /// Where packets could not be delivered to.
    unreachable: Vec<IpAddr>,
    /// Ways on which only smaller packets fit, and until when that counts.
    narrow: Vec<(IpAddr, usize, u64)>,
    /// Which card may give the next packet, so that a busy one does not stop the others.
    turn: usize,
    /// What makes own addresses that others cannot guess.
    secret: [u8; 32],
}

impl Links {
    pub const fn new() -> Self {
        Self {
            list: Vec::new(),
            routes: Routes::new(),
            looped: VecDeque::new(),
            is_looping: false,
            unreachable: Vec::new(),
            narrow: Vec::new(),
            turn: 0,
            secret: [0; 32],
        }
    }

    /// Returns the name of the card.
    pub fn add(&mut self, card: Box<dyn Card>) -> String {
        if self.secret == [0; 32] {
            crate::entropy::fill_random(&mut self.secret);
        }
        let is_used = |number: u32| self.list.iter().any(|link| link.number == number);
        let number = (0..).find(|number| !is_used(*number)).unwrap_or(0);
        let place = card.is_wireless().then(|| {
            let is_used = |place| self.list.iter().any(|link| link.place == Some(place));
            (0..).find(|place| !is_used(*place)).unwrap_or(0)
        });
        let link = Link {
            number,
            place,
            interface: Interface::new(card, Link::index(number)),
            dhcp: dhcp::Client::new(),
            is_automatic: true,
            names: Vec::new(),
            search: Search::default(),
            tries: 0,
        };
        let name = link.name();
        self.list.push(link);
        self.list.sort_by_key(|link| link.number);
        name
    }

    pub fn remove(&mut self, name: &str) -> Option<Link> {
        let position = self.list.iter().position(|link| link.name() == name)?;
        let link = self.list.remove(position);
        let number = link.interface.number();
        self.routes.remove(|route| route.card == number);
        Some(link)
    }

    /// Makes addresses from another secret, which is the same at each start.
    pub fn set_secret(&mut self, secret: [u8; 32]) {
        if self.secret == secret {
            return;
        }
        self.secret = secret;
        for link in &mut self.list {
            let interface = &mut link.interface;
            interface.remove_addresses(|own| own.origin == Origin::Router);
            // The routers say again which networks there are.
            link.search.questions_left = ROUTER_QUESTIONS;
            link.search.next_at = 0;
        }
    }

    pub fn change(&mut self, name: &str, change: Change) -> Result<(), ChangeError> {
        let mut links = self.list.iter_mut();
        let link = links.find(|link| link.name() == name);
        let link = link.ok_or(ChangeError::NoCard)?;
        let number = link.interface.number();
        let interface = &mut link.interface;
        let first = interface.first_v4().map(|(ip, own)| (ip, *own));
        let is_first = |own: &Own| first.is_some_and(|(ip, _)| own.ip == ip.into());
        match change {
            Change::On(is_on) => {
                interface.turn(is_on);
                link.search.had_link = false;
                return Ok(());
            }
            Change::Automatic => {
                if link.is_automatic {
                    return Ok(());
                }
                link.is_automatic = true;
                link.dhcp = dhcp::Client::new();
                interface.remove_addresses(is_first);
                link.names.retain(|name| name.origin != Origin::Manual);
                // Whoever set the address also set the way.
                self.routes
                    .remove(|route| route.card == number && !route.to.address.is_v6());
            }
            Change::Address(None) => {
                link.is_automatic = false;
                interface.remove_addresses(is_first);
            }
            Change::Address(Some(ip)) => {
                if !ip.is_for_one() {
                    return Err(ChangeError::Invalid);
                }
                link.is_automatic = false;
                let near = first.filter(|(_, own)| {
                    let block = own.block();
                    block.is_some_and(|block| block.has(ip.into()))
                });
                let prefix = near.map_or(ip.usual_prefix(), |(_, own)| own.prefix);
                interface.remove_addresses(is_first);
                interface.add_first(Own::new(ip.into(), prefix, Origin::Manual));
            }
            Change::Mask(mask) => {
                let prefix = prefix_of(mask).ok_or(ChangeError::Invalid)?;
                let (_, old) = first.ok_or(ChangeError::NoAddress)?;
                link.is_automatic = false;
                interface.add_address(Own {
                    prefix,
                    origin: Origin::Manual,
                    ..old
                });
            }
            Change::Names(ip) => {
                link.set_names(Origin::Manual, ip.as_slice(), FOREVER);
                return Ok(());
            }
            Change::AddName(ip) => {
                link.add_names(Origin::Manual, &[ip], FOREVER);
                return Ok(());
            }
            Change::Add(ip, prefix) => {
                let ip = ip.on_card(number);
                if !ip.is_for_one() || prefix > ip.bits() {
                    return Err(ChangeError::Invalid);
                }
                if interface.addresses().iter().any(|own| own.ip == ip) {
                    return Err(ChangeError::Exists);
                }
                if !interface.add_address(Own::new(ip, prefix, Origin::Manual)) {
                    return Err(ChangeError::NoRoom);
                }
                return Ok(());
            }
            Change::Remove(ip, prefix) => {
                let ip = ip.on_card(number);
                let is_it = |own: &Own| own.ip == ip && own.prefix == prefix;
                let own = interface.addresses().iter().find(|own| is_it(own));
                let own = *own.ok_or(ChangeError::Missing)?;
                if own.origin == Origin::Dhcp {
                    // Otherwise it would come back.
                    link.is_automatic = false;
                }
                interface.remove_addresses(is_it);
            }
        }
        self.forget_far_routers();
        Ok(())
    }

    /// Removes the routes with routers that cannot be reached any more.
    fn forget_far_routers(&mut self) {
        let list = &self.list;
        self.routes.remove(|route| {
            let link = list
                .iter()
                .find(|link| link.interface.number() == route.card);
            let Some(link) = link else {
                return true;
            };
            let near = |gateway| is_near(link, gateway);
            route.gateway.is_some_and(|gateway| !near(gateway))
                || route.source.is_some_and(|source| !self_has(link, source))
        });
    }

    /// Adds a route that somebody here wants. Without a card, the one near the router is taken.
    pub fn add_route(&mut self, mut route: Route, replaces: bool) -> Result<(), ChangeError> {
        if let Some(gateway) = route.gateway {
            if gateway.is_v6() != route.to.address.is_v6() {
                return Err(ChangeError::Invalid);
            }
            let is_it = |link: &&Link| {
                let number = link.interface.number();
                (route.card == 0 || route.card == number) && is_near(link, gateway.on_card(number))
            };
            let link = self.list.iter().find(is_it).ok_or(ChangeError::TooFar)?;
            route.card = link.interface.number();
            let gateway = gateway.on_card(route.card);
            if !gateway.is_for_one() || link.interface.has(gateway) {
                return Err(ChangeError::Invalid);
            }
            route.gateway = Some(gateway);
        }
        let mut links = self.list.iter();
        let link = links.find(|link| link.interface.number() == route.card);
        let link = link.ok_or(ChangeError::NoCard)?;
        if route.source.is_some_and(|source| !self_has(link, source)) {
            return Err(ChangeError::Invalid);
        }
        let block = Block::around(route.to.address.on_card(route.card), route.to.prefix);
        route.to = block.ok_or(ChangeError::Invalid)?;
        if replaces {
            // Whatever goes there with the same cost, also through another card.
            self.routes
                .remove(|old| old.to == route.to && old.cost == route.cost);
        } else if self.routes.has_like(&route) {
            return Err(ChangeError::Exists);
        }
        match self.routes.set(route) {
            true => Ok(()),
            false => Err(ChangeError::NoRoom),
        }
    }

    /// Removes the first route that fits. What is not known fits always.
    pub fn remove_route(
        &mut self,
        to: Block,
        gateway: Option<IpAddr>,
        card: u16,
        cost: Option<u32>,
    ) -> Result<(), ChangeError> {
        let fits = |route: &Route| {
            route.to.prefix == to.prefix
                && route.to.address.outside() == to.address.outside()
                && gateway.is_none_or(|gateway| {
                    route.gateway.map(IpAddr::outside) == Some(gateway.outside())
                })
                && (card == 0 || route.card == card)
                && cost.is_none_or(|cost| route.cost == cost)
        };
        let route = self.routes.iter().filter(|route| fits(route));
        let route = *route
            .min_by_key(|route| route.cost)
            .ok_or(ChangeError::Missing)?;
        self.routes.remove(|other| *other == route);
        Ok(())
    }

    /// Uses what DHCP has found, or nothing any more.
    pub fn configure(&mut self, index: usize, settings: Option<dhcp::Settings>) {
        let link = &mut self.list[index];
        let number = link.interface.number();
        let ip = settings.map(|settings| IpAddr::V4(settings.ip));
        link.interface
            .remove_addresses(|own| own.origin == Origin::Dhcp && Some(own.ip) != ip);
        self.routes
            .remove(|route| route.card == number && route.origin == Origin::Dhcp);
        let Some(settings) = settings else {
            link.set_names(Origin::Dhcp, &[], FOREVER);
            return;
        };
        let prefix = prefix_of(settings.mask).unwrap_or(settings.ip.usual_prefix());
        let own = Own::new(settings.ip.into(), prefix, Origin::Dhcp);
        link.interface.add_address(own);
        let names: Vec<IpAddr> = settings
            .names
            .into_iter()
            .flatten()
            .map(IpAddr::V4)
            .collect();
        link.set_names(Origin::Dhcp, &names, FOREVER);
        if let Some(gateway) = settings.gateway {
            self.routes
                .set(Route::default(gateway.into(), number, Origin::Dhcp));
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Link> {
        self.list.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Link> {
        self.list.iter_mut()
    }

    /// The card at a position.
    pub fn at(&mut self, index: usize) -> &mut Link {
        &mut self.list[index]
    }

    /// The name of the card with a number.
    pub fn name_of(&self, number: u16) -> Option<String> {
        let mut links = self.list.iter();
        let link = links.find(|link| link.interface.number() == number)?;
        Some(link.name())
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// The number of the only card in use, if there is just one.
    pub fn only_card(&self) -> Option<u16> {
        let mut used = self.list.iter().filter(|link| link.interface.is_up());
        let first = used.next()?;
        used.next().is_none().then(|| first.interface.number())
    }

    /// Whether an address belongs to this computer.
    pub fn is_own(&self, ip: IpAddr) -> bool {
        ip.is_loopback() || self.list.iter().any(|link| link.interface.has(ip))
    }

    /// The way to an address for packets from another one, if that is decided.
    pub fn way(&self, from: Option<IpAddr>, to: IpAddr) -> Option<Way> {
        let usable = |number: u16| {
            let mut links = self.list.iter().enumerate();
            links.find(|(_, link)| link.interface.number() == number && link.interface.is_on())
        };
        if to.is_group() || to.is_broadcast() {
            let from_card = |link: &Link| from.is_some_and(|from| link.interface.has(from));
            let candidates = self.list.iter().enumerate().filter(|(_, link)| {
                let number = link.interface.number();
                link.interface.is_on() && to.card().is_none_or(|card| card == number)
            });
            let best =
                candidates.min_by_key(|(_, link)| (!link.interface.is_up(), !from_card(link)));
            return best.map(|(index, _)| Way {
                index,
                hop: to,
                source: None,
            });
        }
        // The smallest wins: a card without a cable is the last choice, then the most exact way
        // counts, answers go out where the question came in, and then the cost decides. With the same
        // cost, a cable is better than a radio.
        let rank = |link: &Link, prefix: u8, cost: u32| {
            let is_other = from.is_some_and(|from| !link.interface.has(from));
            let is_wireless = link.place.is_some();
            (!link.interface.is_up(), Reverse(prefix), is_other, cost, is_wireless)
        };
        let near = self.list.iter().enumerate().flat_map(|(index, link)| {
            let interface = &link.interface;
            let own = interface.addresses().iter().filter(|own| {
                let is_near = own.block().is_some_and(|block| block.has(to));
                interface.is_on() && own.has_neighbors && is_near && own.is_ready()
            });
            own.map(move |own| {
                let way = Way {
                    index,
                    hop: to,
                    source: None,
                };
                (rank(link, own.prefix, 0), way)
            })
        });
        let far = self.routes.iter().filter_map(|route| {
            let (index, link) = usable(route.card).filter(|_| route.to.has(to))?;
            let way = Way {
                index,
                hop: route.gateway.unwrap_or(to),
                source: route.source,
            };
            Some((rank(link, route.to.prefix, route.cost), way))
        });
        let best = near.chain(far).min_by_key(|(rank, _)| *rank);
        best.map(|(_, way)| way)
    }

    /// The address to send from to another one, if there is a way.
    pub fn source_for(&self, to: IpAddr) -> Option<IpAddr> {
        if to.is_loopback() {
            return Some(to.loopback());
        }
        if self.is_own(to) {
            return Some(to);
        }
        let way = self.way(None, to)?;
        way.source
            .or_else(|| best_source(&self.list[way.index], way.hop, to))
    }

    /// Largest packet to an address.
    fn mtu_for(&self, to: IpAddr) -> usize {
        if self.is_own(to) {
            return MAX_PACKET;
        }
        let narrow = self.narrow.iter().find(|(ip, ..)| *ip == to);
        let card = self.way(None, to).map(|way| {
            let interface = &self.list[way.index].interface;
            interface.mtu(to.is_v6())
        });
        let card = card.unwrap_or(super::packet::MTU);
        narrow.map_or(card, |(_, mtu, _)| card.min(*mtu))
    }

    /// Most data after the IP header to send to an address in one piece.
    pub fn largest_content(&self, to: IpAddr) -> usize {
        self.mtu_for(to) - header_len(to.is_v6())
    }

    /// A router says that larger packets do not fit. Returns whether this is news.
    pub fn note_narrow(&mut self, to: IpAddr, mtu: usize, now: u64) -> bool {
        self.narrow.retain(|(.., until)| now < *until);
        // Smaller ones always have to fit. Nobody needs to believe anything else.
        let mtu = mtu.max(SMALLEST_MTU);
        if mtu >= self.mtu_for(to) {
            return false;
        }
        self.narrow.retain(|(ip, ..)| *ip != to);
        if self.narrow.len() >= MOST_NARROW {
            self.narrow.remove(0);
        }
        self.narrow.push((to, mtu, now + NARROW_TIME));
        true
    }

    /// Whether there are packets from this computer to itself.
    pub fn has_looped(&self) -> bool {
        !self.looped.is_empty()
    }

    /// Whether such packets still have to get to their sockets, also if somebody is about to do it.
    pub fn is_looping(&self) -> bool {
        self.is_looping || self.has_looped()
    }

    /// Everything that `receive` has returned is where it belongs.
    pub fn note_handled(&mut self) {
        self.is_looping = false;
    }

    /// Addresses that did not answer since the last call.
    pub fn take_unreachable(&mut self) -> Vec<IpAddr> {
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
        counters::note_sent(&packet);
        if self.is_own(packet.to) {
            if self.looped.len() < MAX_LOOPED {
                self.looped.push_back(packet);
            }
            return;
        }
        let from = Some(packet.from).filter(|from| !from.is_unspecified());
        match self.way(from, packet.to) {
            Some(way) => {
                let interface = &mut self.list[way.index].interface;
                let mtu = self.narrow.iter().find(|(ip, ..)| *ip == packet.to);
                interface.send(packet, way.hop, mtu.map(|(_, mtu, _)| *mtu), now);
            }
            None => {
                counters::of(packet.to.is_v6()).lost.note();
                if !self.unreachable.contains(&packet.to) {
                    self.unreachable.push(packet.to);
                }
            }
        }
    }

    /// Whether `take_unreachable` has something.
    pub fn has_unreachable(&self) -> bool {
        let mut links = self.list.iter();
        !self.unreachable.is_empty() || links.any(|link| link.interface.has_unreachable())
    }

    /// Sends what did not fit into the cards before.
    pub fn flush(&mut self) {
        for link in &mut self.list {
            link.interface.flush();
        }
    }

    /// The next packets for this computer, up to a number.
    pub fn receive_some(&mut self, most: usize, now: u64) -> Vec<Arrival> {
        core::iter::from_fn(|| self.receive(now)).take(most).collect()
    }

    fn receive(&mut self, now: u64) -> Option<Arrival> {
        let (index, packet) = self.next_packet(now)?;
        let card = index.map(|index| self.list[index].interface.number());
        Some(Arrival {
            about: self.about(card, &packet),
            is_own: self.is_own(packet.to),
            card,
            packet,
        })
    }

    /// What programs can ask about a message besides its data.
    fn about(&self, card: Option<u16>, packet: &Packet) -> About {
        /// How programs call this computer itself.
        const HERE: u16 = 1;
        let answers_from = match packet.to {
            IpAddr::V4(to) if !self.is_own(packet.to) => match self.source_for(packet.from) {
                Some(IpAddr::V4(own)) => own,
                _ => to,
            },
            IpAddr::V4(to) => to,
            IpAddr::V6(_) => Ipv4Addr::NONE,
        };
        About {
            to: packet.to,
            answers_from,
            card: card.unwrap_or(HERE),
            hops: packet.hops,
            class: packet.class,
        }
    }

    /// The position of the card is missing for a packet from this computer.
    fn next_packet(&mut self, now: u64) -> Option<(Option<usize>, Packet)> {
        if let Some(packet) = self.looped.pop_front() {
            self.is_looping = true;
            return Some((None, packet));
        }
        let (count, turn) = (self.list.len(), self.turn);
        for index in (0..count).map(|offset| (turn + offset) % count) {
            while let Some(packet) = self.list[index].interface.receive(now) {
                // Two cards can be on the same network, and hear each other.
                if self.is_own(packet.from) {
                    continue;
                }
                let message = match &packet.content {
                    Content::Icmp(message) if packet.to.is_v6() => Message::parse(message),
                    _ => None,
                };
                if let Some(message) = message {
                    self.discover(index, &packet, &message, now);
                    continue;
                }
                self.turn = index + 1;
                return Some((Some(index), packet));
            }
        }
        None
    }

    fn discover(&mut self, index: usize, packet: &Packet, message: &Message, now: u64) {
        let is_from_here = packet.hops == discovery::HOPS;
        match message {
            Message::GroupQuery => {}
            _ if !is_from_here => return,
            Message::Router(_) if !packet.from.is_link_local() => return,
            Message::Router(message) => return self.hear_router(index, packet, message, now),
            _ => {}
        }
        let link = &mut self.list[index];
        link.interface.receive_message(packet, message, now);
    }

    /// Follows what a router says about the network.
    fn hear_router(&mut self, index: usize, packet: &Packet, message: &RouterMessage, now: u64) {
        /// Nobody may end an address sooner than this, or everybody could do it.
        const LEAST: u64 = 2 * 3600 * 1000;
        let after = |seconds: u32| match seconds {
            u32::MAX => FOREVER,
            seconds => now + u64::from(seconds) * 1000,
        };
        let secret = self.secret;
        let link = &mut self.list[index];
        link.search.questions_left = 0;
        let number = link.interface.number();
        if let Some(mac) = message.mac {
            link.interface.learn(packet.from, mac, true, now);
        }
        if let Some(mtu) = message.mtu {
            link.interface.set_v6_mtu(mtu as usize);
        }
        for prefix in &message.prefixes {
            let IpAddr::V6(Ipv6Addr(network)) = prefix.block.address else {
                continue;
            };
            let is_usual = prefix.block.prefix == 64;
            let is_wrong = Ipv6Addr(network).is_link_local() || Ipv6Addr(network).is_group();
            if is_wrong || prefix.preferred > prefix.valid {
                continue;
            }
            if prefix.is_near && !(prefix.is_free && is_usual) {
                let route = Route {
                    gateway: None,
                    to: prefix.block,
                    until: after(prefix.valid),
                    ..Route::default(packet.from, number, Origin::Router)
                };
                self.routes.set(route);
            }
            if !prefix.is_free || !is_usual {
                continue;
            }
            let mut old = link.interface.addresses().iter().copied();
            let old =
                old.find(|own| own.origin == Origin::Router && own.block() == Some(prefix.block));
            let mut until = after(prefix.valid);
            if let Some(old) = old {
                until = until.max(old.until.min(now + LEAST));
            } else {
                let count = link.interface.addresses().iter();
                let count = count.filter(|own| own.origin == Origin::Router).count();
                if prefix.valid == 0 || count >= MOST_FROM_ROUTERS {
                    continue;
                }
            }
            let ip = old.map_or_else(
                || {
                    let mut bytes = network;
                    let start = [0, 1, 2, 3, 4, 5, 6, 7].map(|index| network[index]);
                    bytes[8..].copy_from_slice(&link.own_half(&secret, &start));
                    IpAddr::V6(Ipv6Addr(bytes))
                },
                |old| old.ip,
            );
            let is_new = link.interface.add_address(Own {
                has_neighbors: prefix.is_near,
                preferred_until: after(prefix.preferred),
                until,
                ..Own::new(ip, prefix.block.prefix, Origin::Router)
            });
            if is_new {
                crate::serial_println!("Network: this computer is {} on {}.", ip, link.name());
            }
        }
        let mut names = Vec::new();
        for (ip, seconds) in &message.names {
            let ip = IpAddr::V6(ip.on_card(number));
            link.names
                .retain(|name| (name.origin, name.ip) != (Origin::Router, ip));
            if *seconds > 0 && ip.is_for_one() {
                link.add_names(Origin::Router, &[ip], after(*seconds));
                names.push(ip);
            }
        }
        let route = Route::default(packet.from, number, Origin::Router);
        self.set_until(route, after(message.lifetime.into()), message.lifetime == 0);
        for (to, seconds) in &message.routes {
            let to = *to;
            let route = Route { to, ..route };
            self.set_until(route, after(*seconds), *seconds == 0);
        }
    }

    fn set_until(&mut self, route: Route, until: u64, is_over: bool) {
        let route = Route { until, ..route };
        if is_over {
            self.routes.remove(|old| {
                old.origin == route.origin
                    && (old.to, old.gateway, old.card) == (route.to, route.gateway, route.card)
            });
        } else {
            self.routes.set(route);
        }
    }

    /// Does for the cards and DHCP what is due without a packet.
    pub fn check_cards(&mut self, now: u64) {
        for index in 0..self.list.len() {
            let link = &mut self.list[index];
            let interface = &mut link.interface;
            interface.check_time(now);
            let has_link = interface.check_link() && link.is_automatic;
            let mac = interface.mac();
            let is_taken = || interface.end_probe();
            let random = super::random_u32;
            let actions = link.dhcp.step(now, has_link, mac, random, is_taken);
            self.act(index, actions, now);
        }
    }

    /// Handles a message of DHCP that has come through a card.
    pub fn receive_dhcp(&mut self, number: u16, from: Ipv4Addr, payload: &[u8], now: u64) {
        let mut links = self.list.iter();
        let Some(index) = links.position(|link| link.interface.number() == number) else {
            return;
        };
        let link = &mut self.list[index];
        let mac = link.interface.mac();
        let actions = link.dhcp.receive(from, payload, mac, now);
        self.act(index, actions, now);
    }

    /// Does what the search for an address needs, for the card at a position.
    fn act(&mut self, index: usize, actions: Vec<dhcp::Action>, now: u64) {
        for action in actions {
            match action {
                dhcp::Action::Send(from, to, payload) => {
                    let content = Content::Udp {
                        from: dhcp::CLIENT_PORT,
                        to: dhcp::SERVER_PORT,
                        payload,
                    };
                    let (from, to) = (IpAddr::V4(from), IpAddr::V4(to));
                    // Its way is not in the table yet, or not any more.
                    let hop = match self.way(Some(from), to) {
                        Some(way) if way.index == index => way.hop,
                        _ => to,
                    };
                    let packet = Packet::new(from, to, content);
                    self.list[index].interface.send(packet, hop, None, now);
                }
                dhcp::Action::Probe(ip) => self.list[index].interface.start_probe(ip),
                dhcp::Action::Configure(settings) => {
                    self.configure(index, settings);
                    let name = self.list[index].name();
                    match settings {
                        Some(settings) => crate::serial_println!(
                            "Network: this computer is {} on {}.",
                            settings.ip,
                            name
                        ),
                        None => {
                            crate::serial_println!("Network: the address of {} has expired.", name)
                        }
                    }
                }
            }
        }
    }

    /// Does for IPv6 and the routes what is due without a packet.
    pub fn check_time(&mut self, now: u64) {
        self.routes.check_time(now);
        self.narrow.retain(|(.., until)| now < *until);
        let secret = self.secret;
        for link in &mut self.list {
            link.names.retain(|name| now < name.until);
            let had_link = core::mem::replace(&mut link.search.had_link, link.interface.is_up());
            if !link.interface.is_up() {
                continue;
            }
            if !had_link {
                // Possibly this is another network now.
                link.search.questions_left = ROUTER_QUESTIONS;
                link.search.next_at = now + 1;
            }
            let is_taken = |own: &Own| own.claim == Claim::Taken && own.origin != Origin::Manual;
            if link.interface.addresses().iter().any(is_taken) && link.tries < MOST_TRIES {
                link.tries += 1;
                link.interface.remove_addresses(is_taken);
                link.search.questions_left = ROUTER_QUESTIONS;
            }
            let is_local = |own: &Own| own.ip.is_link_local();
            if !link.interface.addresses().iter().any(is_local) {
                let ip = link.link_local(&secret);
                link.interface.add_address(Own::new(ip, 64, Origin::Kernel));
            }
            // They answer to an address, which has to be there first.
            let can_ask = link.interface.link_local().is_some();
            let search = &mut link.search;
            if can_ask && search.questions_left > 0 && now >= search.next_at {
                search.questions_left -= 1;
                search.next_at = now + ROUTER_PAUSE;
                link.interface.ask_routers();
            }
        }
    }

    /// When `check_time` or `check_cards` has something to do.
    pub fn deadline(&self, now: u64) -> Option<u64> {
        let cards = self
            .list
            .iter()
            .flat_map(|link| [link.interface.deadline(now), link.dhcp.deadline()]);
        let searches = self.list.iter().filter_map(|link| {
            let is_due = link.search.questions_left > 0 && link.interface.link_local().is_some();
            is_due.then_some(link.search.next_at)
        });
        let all = cards.flatten().chain(searches);
        all.chain(self.routes.deadline()).min()
    }
}

/// Whether a card has an address, or could get one that is still being checked.
fn self_has(link: &Link, ip: IpAddr) -> bool {
    let mut own = link.interface.addresses().iter();
    own.any(|own| own.ip == ip)
}

/// Whether somebody can be reached through a card without a router.
fn is_near(link: &Link, ip: IpAddr) -> bool {
    let mut own = link.interface.addresses().iter();
    ip.is_link_local()
        || own.any(|own| own.has_neighbors && own.block().is_some_and(|block| block.has(ip)))
}

/// The best address of a card for packets to another one, as in RFC 6724.
fn best_source(link: &Link, hop: IpAddr, to: IpAddr) -> Option<IpAddr> {
    let now = crate::time::uptime_millis();
    let usable = link
        .interface
        .addresses()
        .iter()
        .filter(|own| own.is_ready() && own.ip.is_v6() == to.is_v6());
    if !to.is_v6() {
        // The one on the same network, and otherwise the first.
        let is_far = |own: &&Own| !own.block().is_some_and(|block| block.has(hop));
        return usable.min_by_key(is_far).map(|own| own.ip);
    }
    let is_local =
        to.is_link_local() || matches!(to, IpAddr::V6(ip) if ip.is_group() && ip.card() != 0);
    usable
        .min_by_key(|own| {
            let is_old = now >= own.preferred_until;
            (
                own.ip.is_link_local() != is_local,
                is_old,
                Reverse(own.ip.common_bits(to)),
            )
        })
        // Nobody far away could answer to an address that only counts here.
        .filter(|own| is_local || !own.ip.is_link_local())
        .map(|own| own.ip)
}
