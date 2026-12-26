//! The network: IPv4 and IPv6 with ICMP, UDP, and TCP, over network cards and within this
//! computer, and UNIX sockets.
//!
//! Everything about internet sockets is in one `Network` behind one lock. `run` handles
//! what has arrived and sends what is due. It runs with every call of a program and
//! regularly in between.

pub mod address;
pub mod counters;
pub mod datagram;
mod dhcp;
mod discovery;
mod firewall;
pub mod interface;
mod links;
mod packet;
mod parcels;
pub mod questions;
pub mod report;
pub mod routes;
pub mod socket;
mod tcp;
mod test;
pub mod unix;

use alloc::{boxed::Box, string::String, vec::Vec};
use core::fmt;

use self::{
    address::{Block, IpAddr, Ipv4Addr, SocketAddress},
    datagram::{About, Datagrams},
    firewall::{Action, Attempt, Firewall, Plan, Protocol},
    links::Links,
    packet::{Content, Packet, Quoted},
    routes::Route as Way,
    socket::SocketError,
    tcp::{Route, TcpStack},
};
use crate::{
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_ECHO_REQUEST: u8 = 8;
const ICMP_UNREACHABLE: u8 = 3;
const ICMP_V6_UNREACHABLE: u8 = 1;
const ICMP_V6_TOO_BIG: u8 = 2;
const ICMP_V6_ECHO_REQUEST: u8 = 128;
const ICMP_V6_ECHO_REPLY: u8 = 129;
/// How many errors to tell others in a second. Somebody who sends a lot of nonsense does not get as
/// much back.
const MOST_ERRORS: u32 = 100;
/// Most packets to handle in a row, and most rounds. The rest waits for the next time,
/// so that a flood cannot keep a CPU for ever.
const MAX_PACKETS: usize = 256;
const MAX_ROUNDS: usize = 64;

pub use firewall::LONGEST_TEXT as LONGEST_FIREWALL;
pub use interface::{FOREVER, Origin};
pub use links::{Card, Change, ChangeError};
pub use packet::USUAL_HOPS;

/// Spreads what arrives over the sockets that share a port: the one with the best number gets it,
/// which always is the same one for the same sender.
fn turn(id: usize, from: SocketAddress) -> u32 {
    let ip = from.ip.bytes().iter().copied();
    let bytes = ip.chain(from.port.to_be_bytes()).chain(id.to_le_bytes());
    let mixed = bytes.fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    // The last bytes would hardly change the upper bits otherwise.
    (mixed ^ mixed >> 15).wrapping_mul(0x2c1b_3c6d)
}

static NETWORK: SpinLock<Network> = SpinLock::new(Network::new());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    pub const BROADCAST: Self = Self([0xff; 6]);
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EthernetFrame {
    pub dst: MacAddr,
    pub src: MacAddr,
    pub ethertype: u16,
    pub payload: Vec<u8>,
}

impl EthernetFrame {
    /// Its length on the wire, without the checksum.
    fn len(&self) -> usize {
        14 + self.payload.len()
    }

    /// Reads a frame without its checksum.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let (header, payload) = bytes.split_first_chunk::<14>()?;
        let [a, b, c, d, e, f, g, h, i, j, k, l, high, low] = *header;
        Some(Self {
            dst: MacAddr([a, b, c, d, e, f]),
            src: MacAddr([g, h, i, j, k, l]),
            ethertype: u16::from_be_bytes([high, low]),
            payload: Vec::from(payload),
        })
    }
}

/// The network thread looks this often, in milliseconds, in case an interrupt gets lost.
const LONGEST_SLEEP: u64 = 1000;
/// And this often if the card gives none.
const POLL_PAUSE: u64 = 10;

struct Network {
    /// When the network thread wakes up, if nobody wakes it.
    wakes_at: u64,
    links: Links,
    tcp: TcpStack,
    datagrams: Datagrams,
    firewall: Firewall,
    /// How many errors were told in which second.
    errors: (u64, u32),
}

impl Network {
    const fn new() -> Self {
        Self {
            wakes_at: 0,
            links: Links::new(),
            tcp: TcpStack::new(),
            datagrams: Datagrams::new(),
            firewall: Firewall::new(),
            errors: (0, 0),
        }
    }

    /// When `check_time` has something to do, or the end of time.
    fn deadline(&self, now: u64) -> u64 {
        let cards = self
            .links
            .iter()
            .flat_map(|link| [link.interface.deadline(now), link.dhcp.deadline()]);
        let all = cards.chain([self.tcp.deadline(), self.links.deadline()]);
        all.flatten().min().unwrap_or(u64::MAX)
    }

    /// Handles what has arrived, and sends what may be sent now.
    fn run(&mut self, now: u64) {
        for link in self.links.iter_mut() {
            link.interface.flush();
        }
        for _ in 0..MAX_ROUNDS {
            let mut count = 0;
            while count < MAX_PACKETS
                && let Some((card, packet)) = self.links.receive(now)
            {
                self.receive(card, packet, now);
                count += 1;
            }
            let links = &mut self.links;
            self.tcp.transmit(now, &mut |route, segment| {
                let (from, to) = (route.local.ip, route.remote.ip);
                links.send(Packet::new(from, to, Content::Tcp(segment)), now);
            });
            for address in self.links.take_unreachable() {
                self.tcp.fail_opening(address);
            }
            // More from the card can wait, but not what a program sent to another one.
            if !self.links.has_looped() {
                break;
            }
        }
    }

    /// Does what becomes due without a packet. To be called regularly.
    fn check_time(&mut self, now: u64) {
        self.tcp.check_time(now);
        self.links.check_time(now);
        for index in 0..self.links.len() {
            let link = self.links.at(index);
            let interface = &mut link.interface;
            interface.check_time(now);
            let has_link = interface.check_link() && link.is_automatic;
            let mac = interface.mac();
            let is_taken = || interface.end_probe();
            let actions = link.dhcp.step(now, has_link, mac, random_u32, is_taken);
            self.act(index, actions, now);
        }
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
                    let hop = match self.links.way(Some(from), to) {
                        Some(way) if way.index == index => way.hop,
                        _ => to,
                    };
                    let link = self.links.at(index);
                    let packet = Packet::new(from, to, content);
                    link.interface.send(packet, hop, None, now);
                }
                dhcp::Action::Probe(ip) => self.links.at(index).interface.start_probe(ip),
                dhcp::Action::Configure(settings) => {
                    self.links.configure(index, settings);
                    let name = self.links.at(index).name();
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

    /// Handles a packet from the card at a position, or from this computer.
    fn receive(&mut self, card: Option<usize>, packet: Packet, now: u64) {
        counters::note_received(&packet);
        let about = self.about(card, &packet);
        if let Content::Icmp(message) = &packet.content {
            self.receive_icmp(&packet, about, message, now);
            return;
        }
        let Packet {
            from, to, content, ..
        } = packet;
        match content {
            Content::Tcp(segment) => {
                let route = Route {
                    local: SocketAddress {
                        ip: to,
                        port: segment.destination,
                    },
                    remote: SocketAddress {
                        ip: from,
                        port: segment.source,
                    },
                };
                let action = match self.tcp.has(route) {
                    true => Action::Allow,
                    false => self.ask_firewall(card, Protocol::Tcp, route.remote, route.local, now),
                };
                match action {
                    Action::Allow => {
                        let size = match segment.is_syn {
                            true => self.largest_payload(from),
                            false => 0,
                        };
                        let is_local = card.is_none();
                        self.tcp.receive(route, &segment, is_local, size, now);
                    }
                    Action::Reject => self.tcp.refuse(route, &segment),
                    _ => {}
                }
            }
            Content::Udp {
                from: source,
                to: destination,
                payload,
            } => {
                if (source, destination) == (dhcp::SERVER_PORT, dhcp::CLIENT_PORT)
                    && let (Some(index), IpAddr::V4(from)) = (card, from)
                {
                    let link = self.links.at(index);
                    let mac = link.interface.mac();
                    let actions = link.dhcp.receive(from, &payload, mac, now);
                    self.act(index, actions, now);
                    return;
                }
                let is_for_all = !self.links.is_own(to);
                let from = SocketAddress {
                    ip: from,
                    port: source,
                };
                let to = SocketAddress {
                    ip: to,
                    port: destination,
                };
                let is_known = match self.ask_firewall(card, Protocol::Udp, from, to, now) {
                    Action::Allow => {
                        let is_local = card.is_none();
                        self.datagrams
                            .receive_udp(from, to, is_for_all, is_local, about, &payload)
                    }
                    Action::Reject => false,
                    _ => true,
                };
                if !is_known {
                    counters::of(to.ip.is_v6()).no_port.note();
                }
                if !is_known && !is_for_all {
                    self.say_no_port(from, to, payload, now);
                }
            }
            Content::Icmp(_) => {}
        }
    }

    /// Whether somebody may begin to talk to this computer. What comes from itself always may.
    fn ask_firewall(
        &mut self,
        card: Option<usize>,
        protocol: Protocol,
        from: SocketAddress,
        to: SocketAddress,
        now: u64,
    ) -> Action {
        let Some(index) = card else {
            return Action::Allow;
        };
        let name = self.links.at(index).name();
        let attempt = Attempt {
            protocol,
            from,
            to,
            card: &name,
        };
        self.firewall.decide(attempt, now)
    }

    /// Largest payload of TCP to an address.
    fn largest_payload(&self, to: IpAddr) -> usize {
        self.links.largest_content(to) - tcp::HEADER
    }

    /// Tells the sender of a message of UDP that nobody listens there.
    fn say_no_port(&mut self, from: SocketAddress, to: SocketAddress, payload: Vec<u8>, now: u64) {
        /// Everybody can take that much back, with the headers around it.
        const MOST: usize = 548;
        if from.ip.is_group() || from.ip.is_unspecified() || from.ip.is_broadcast() {
            return;
        }
        let second = now / 1000;
        if self.errors.0 != second {
            self.errors = (second, 0);
        }
        if self.errors.1 >= MOST_ERRORS {
            return;
        }
        self.errors.1 += 1;
        let content = Content::Udp {
            from: from.port,
            to: to.port,
            payload,
        };
        let packet = Packet::new(from.ip, to.ip, content);
        let quoted = packet.to_bytes(0, packet::MAX_PACKET);
        let quoted = quoted
            .first()
            .map_or(&[][..], |bytes| &bytes[..bytes.len().min(MOST)]);
        const NO_PORT: u8 = 3;
        const NO_PORT_V6: u8 = 4;
        let start = match from.ip.is_v6() {
            true => [ICMP_V6_UNREACHABLE, NO_PORT_V6, 0, 0, 0, 0, 0, 0],
            false => [ICMP_UNREACHABLE, NO_PORT, 0, 0, 0, 0, 0, 0],
        };
        let mut message = [&start[..], quoted].concat();
        if !from.ip.is_v6() {
            packet::set_icmp_checksum(&mut message);
        }
        let answer = Packet::new(to.ip, from.ip, Content::Icmp(message));
        self.links.send(answer, now);
    }

    /// What programs can ask about a message besides its data.
    fn about(&mut self, card: Option<usize>, packet: &Packet) -> About {
        /// How programs call this computer itself.
        const HERE: u16 = 1;
        let answers_from = match packet.to {
            IpAddr::V4(to) if !self.links.is_own(packet.to) => {
                match self.links.source_for(packet.from) {
                    Some(IpAddr::V4(own)) => own,
                    _ => to,
                }
            }
            IpAddr::V4(to) => to,
            IpAddr::V6(_) => Ipv4Addr::NONE,
        };
        About {
            to: packet.to,
            answers_from,
            card: card.map_or(HERE, |index| self.links.at(index).interface.number()),
            hops: packet.hops,
            class: packet.class,
        }
    }

    fn receive_icmp(&mut self, packet: &Packet, about: About, message: &[u8], now: u64) {
        self.datagrams.receive_icmp(packet, about, message);
        let is_v6 = packet.from.is_v6();
        let answer = match message.first() {
            Some(&ICMP_ECHO_REQUEST) if !is_v6 => ICMP_ECHO_REPLY,
            Some(&ICMP_V6_ECHO_REQUEST) if is_v6 => ICMP_V6_ECHO_REPLY,
            Some(_) => return self.receive_error(about.card, is_v6, message, now),
            None => return,
        };
        let from = match packet.to.is_group() {
            // Everybody was asked.
            true => self.links.source_for(packet.from),
            false => Some(packet.to),
        };
        let Some(from) = from.filter(|_| !packet.from.is_unspecified()) else {
            return;
        };
        let mut message = Vec::from(message);
        message[0] = answer;
        if !is_v6 {
            packet::set_icmp_checksum(&mut message);
        }
        let answer = Packet::new(from, packet.from, Content::Icmp(message));
        self.links.send(answer, now);
    }

    /// Somebody says that a packet of this computer did not arrive.
    fn receive_error(&mut self, card: u16, is_v6: bool, message: &[u8], now: u64) {
        let Some((header, quoted)) = message.split_first_chunk::<8>() else {
            return;
        };
        // Those about routers come and go. The others would not have come without the packet.
        let is_no_port = matches!(
            (is_v6, header[0], header[1]),
            (false, ICMP_UNREACHABLE, 3) | (true, ICMP_V6_UNREACHABLE, 4)
        );
        let is_too_big = is_v6 && header[0] == ICMP_V6_TOO_BIG;
        if !is_no_port && !is_too_big {
            return;
        }
        let Some(quoted) = Quoted::parse(quoted, card) else {
            return;
        };
        let (source, destination) = quoted.ports();
        let (local, remote) = (
            SocketAddress::new(quoted.from, source),
            SocketAddress::new(quoted.to, destination),
        );
        if quoted.from.is_v6() != is_v6 || !self.links.is_own(quoted.from) {
            return;
        }
        if is_no_port {
            if quoted.protocol == packet::UDP {
                self.datagrams.fail(local, remote, SocketError::Refused);
            }
            return;
        }
        // Everybody could say this, so that it has to be about something that is going on.
        let is_real = match quoted.protocol {
            packet::TCP => self.tcp.has(Route { local, remote }),
            _ => self.firewall.has_asked(source, remote, now) || quoted.protocol == packet::ICMP_V6,
        };
        let mtu = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if is_real && self.links.note_narrow(quoted.to, mtu, now) {
            let size = self.largest_payload(quoted.to);
            self.tcp.narrow(quoted.to, size);
        }
    }
}

/// Does something with the network, and sends what comes out of it.
fn with_network<T>(f: impl FnOnce(&mut Network, u64) -> T) -> T {
    let now = crate::time::uptime_millis();
    let mut network = NETWORK.lock();
    let result = f(&mut network, now);
    network.run(now);
    if network.deadline(now) < network.wakes_at {
        // The thread sleeps longer than it may now.
        network.wakes_at = 0;
        wake();
    }
    result
}

/// Gives the firewall other rules, see `firewall`. Returns whether the text was understood.
pub fn set_firewall(text: &str) -> bool {
    let Some(plan) = Plan::parse(text) else {
        return false;
    };
    with_network(|network, _| network.firewall.change(plan));
    true
}

/// Lets the network thread look at the card and the time. Interrupts may call this.
pub fn wake() {
    sched::notify(Event::Network);
}

/// What the interrupts of network cards do.
pub fn card_interrupt() {
    wake();
}

fn random_u32() -> u32 {
    let mut bytes = [0; 4];
    crate::entropy::fill_random(&mut bytes);
    u32::from_ne_bytes(bytes)
}

/// A random port from the range for clients that is not in use.
fn unused_port(is_used: impl Fn(u16) -> bool) -> Option<u16> {
    const FIRST: u16 = 49152;
    const COUNT: u16 = 16384;
    let start = (random_u32() % u32::from(COUNT)) as u16;
    (0..COUNT)
        .map(|offset| FIRST + (start + offset) % COUNT)
        .find(|port| !is_used(*port))
}

pub fn init() {
    test::run();
    crate::drivers::devices::start_cards();
    if NETWORK.lock().links.len() == 0 {
        crate::println!("Network: no supported card, only connections within this computer.");
    }
}

/// Puts a card into use, and returns its name.
pub fn add_card(card: Box<dyn Card>) -> String {
    let name = NETWORK.lock().links.add(card);
    wake();
    name
}

/// Changes the settings of a card.
pub fn change_card(name: &str, change: Change) -> Result<(), ChangeError> {
    let result = NETWORK.lock().links.change(name, change);
    wake();
    result
}

/// Adds a way to other networks, or changes the one that is there.
pub fn add_route(route: Way, replaces: bool) -> Result<(), ChangeError> {
    let result = NETWORK.lock().links.add_route(route, replaces);
    wake();
    result
}

/// Removes a way. What is not known here fits always, also card 0.
pub fn remove_route(
    to: Block,
    gateway: Option<IpAddr>,
    card: u16,
    cost: Option<u32>,
) -> Result<(), ChangeError> {
    let result = NETWORK.lock().links.remove_route(to, gateway, card, cost);
    wake();
    result
}

/// The way that a packet would take: the number of the card, the router if there is one, and the own
/// address.
pub fn way_to(to: IpAddr) -> Option<(u16, Option<IpAddr>, IpAddr)> {
    let network = NETWORK.lock();
    let source = network.links.source_for(to)?;
    if network.links.is_own(to) {
        return Some((1, None, source));
    }
    let way = network.links.way(None, to)?;
    let number = network.links.iter().nth(way.index)?.interface.number();
    Some((number, Some(way.hop).filter(|hop| *hop != to), source))
}

/// What makes the own addresses with IPv6 the same at each start, and different for each network.
pub fn set_secret(secret: [u8; 32]) {
    NETWORK.lock().links.set_secret(secret);
    wake();
}

/// The number of the card that is meant when somebody names none, if there is only one.
pub fn only_card() -> Option<u16> {
    NETWORK.lock().links.only_card()
}

/// Forgets a card that was unplugged.
pub fn remove_card(name: &str) {
    let removed = NETWORK.lock().links.remove(name);
    drop(removed);
    wake();
}

/// Starts the thread that handles what arrives, and what is due.
pub fn start() {
    if !sched::start_server(serve) {
        crate::println!("No memory for the network thread.");
    }
}

extern "C" fn serve(_: usize) {
    let mut was_woken = true;
    loop {
        let changes = sched::changes(Event::Network);
        let now = crate::time::uptime_millis();
        let deadline = {
            let mut network = NETWORK.lock();
            // No interrupts are needed while this runs.
            for link in network.links.iter_mut() {
                link.interface.stop_listening(was_woken);
            }
            network.check_time(now);
            network.run(now);
            let mut pause = LONGEST_SLEEP;
            for link in network.links.iter_mut() {
                let interface = &mut link.interface;
                if interface.listen() {
                    // More has arrived, or did not fit into one round.
                    pause = 0;
                } else if !interface.has_interrupts() {
                    pause = pause.min(POLL_PAUSE);
                }
            }
            network.wakes_at = network.deadline(now).min(now + pause);
            network.wakes_at
        };
        if deadline <= now {
            was_woken = true;
            continue;
        }
        let result =
            sched::wait_without_signals(&[Event::Network], Some(deadline * 1_000_000), || {
                (sched::changes(Event::Network) != changes).then_some(())
            });
        was_woken = result.is_ok();
    }
}

/// What went one way through the card.
#[derive(Clone, Copy, Default)]
pub struct Traffic {
    pub packets: usize,
    pub bytes: usize,
}

impl Traffic {
    const NONE: Self = Self {
        packets: 0,
        bytes: 0,
    };

    fn count(&mut self, bytes: usize) {
        self.packets += 1;
        self.bytes += bytes;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct NetStats {
    pub rx_frames: usize,
    pub tx_frames: usize,
    pub arp_entries: usize,
    pub tcp_sockets: usize,
    pub datagram_sockets: usize,
}

pub fn stats() -> NetStats {
    let network = NETWORK.lock();
    let cards = || network.links.iter().map(|link| &link.interface);
    NetStats {
        rx_frames: cards().map(|card| card.received.packets).sum(),
        tx_frames: cards().map(|card| card.sent.packets).sum(),
        arp_entries: cards().map(|card| card.neighbor_count()).sum(),
        tcp_sockets: network.tcp.count(),
        datagram_sockets: network.datagrams.count(),
    }
}
