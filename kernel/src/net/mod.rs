//! The network: IPv4 with ICMP, UDP, and TCP, over network cards and within this computer, and
//! UNIX sockets.
//!
//! Everything about internet sockets is in one `Network` behind one lock. `run` handles
//! what has arrived and sends what is due. It runs with every call of a program and
//! regularly in between.

mod datagram;
mod dhcp;
mod firewall;
mod interface;
mod links;
pub mod questions;
pub mod report;
pub mod socket;
mod tcp;
mod test;
pub mod unix;

use alloc::{boxed::Box, string::String, vec::Vec};
use core::fmt;

use self::{
    datagram::Datagrams,
    firewall::{Action, Attempt, Firewall, Plan, Protocol},
    interface::{Content, Packet},
    links::Links,
    tcp::{Route, TcpStack},
};
use crate::{
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_ECHO_REQUEST: u8 = 8;
/// Most packets to handle in a row, and most rounds. The rest waits for the next time,
/// so that a flood cannot keep a CPU for ever.
const MAX_PACKETS: usize = 256;
const MAX_ROUNDS: usize = 64;

pub use firewall::LONGEST_TEXT as LONGEST_FIREWALL;
pub use interface::USUAL_HOPS;
pub use links::{Card, Change, ChangeError};

/// Spreads what arrives over the sockets that share a port: the one with the best number gets it,
/// which always is the same one for the same sender.
fn turn(id: usize, from: SocketAddress) -> u32 {
    let [a, b, c, d] = from.ip.0;
    let [e, f] = from.port.to_be_bytes();
    let bytes = [a, b, c, d, e, f].into_iter().chain(id.to_le_bytes());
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

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    pub const NONE: Self = Self([0; 4]);
    pub const LOOPBACK: Self = Self([127, 0, 0, 1]);
    pub const BROADCAST: Self = Self([255; 4]);

    pub fn is_loopback(self) -> bool {
        self.0[0] == 127
    }

    /// Whether it can belong to one computer in a network.
    pub fn is_for_one(self) -> bool {
        const FIRST_GROUP: u8 = 224;
        !self.is_loopback() && self.0[0] != 0 && self.0[0] < FIRST_GROUP
    }

    /// The mask that an address had before there were masks.
    pub fn usual_mask(self) -> Self {
        match self.0[0] {
            0..128 => Self([255, 0, 0, 0]),
            128..192 => Self([255, 255, 0, 0]),
            _ => Self([255, 255, 255, 0]),
        }
    }

    pub fn is_unspecified(self) -> bool {
        self == Self::NONE
    }

    pub fn is_broadcast(self) -> bool {
        self == Self::BROADCAST
    }
}

impl fmt::Display for Ipv4Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SocketAddress {
    pub ip: Ipv4Addr,
    pub port: u16,
}

impl SocketAddress {
    /// All addresses of this computer, and no port yet.
    pub const NONE: Self = Self {
        ip: Ipv4Addr::NONE,
        port: 0,
    };

    /// Whether packets could be for both.
    pub fn overlaps(self, other: Self) -> bool {
        let is_for_all = self.ip.is_unspecified() || other.ip.is_unspecified();
        self.port == other.port && (is_for_all || self.ip == other.ip)
    }
}

impl fmt::Display for SocketAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.ip, self.port)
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
}

impl Network {
    const fn new() -> Self {
        Self {
            wakes_at: 0,
            links: Links::new(),
            tcp: TcpStack::new(),
            datagrams: Datagrams::new(),
            firewall: Firewall::new(),
        }
    }

    /// When `check_time` has something to do, or the end of time.
    fn deadline(&self, now: u64) -> u64 {
        let cards = self
            .links
            .iter()
            .flat_map(|link| [link.interface.deadline(now), link.dhcp.deadline()]);
        let all = cards.chain([self.tcp.deadline()]);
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
                let packet = Packet {
                    from: route.local.ip,
                    to: route.remote.ip,
                    hops: USUAL_HOPS,
                    content: Content::Tcp(segment),
                };
                links.send(packet, now);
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
        let link = self.links.at(index);
        for action in actions {
            match action {
                dhcp::Action::Send(from, to, payload) => {
                    let content = Content::Udp {
                        from: dhcp::CLIENT_PORT,
                        to: dhcp::SERVER_PORT,
                        payload,
                    };
                    let packet = Packet {
                        from,
                        to,
                        hops: USUAL_HOPS,
                        content,
                    };
                    link.interface.send(packet, now);
                }
                dhcp::Action::Probe(ip) => link.interface.start_probe(ip),
                dhcp::Action::Configure(settings) => {
                    link.interface.configure(settings);
                    let name = link.name();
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
        if let Content::Icmp(message) = &packet.content {
            self.receive_icmp(&packet, message, now);
            return;
        }
        let Packet {
            from,
            to,
            hops,
            content,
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
                    Action::Allow => self.tcp.receive(route, &segment, card.is_none(), now),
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
                    && let Some(index) = card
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
                match self.ask_firewall(card, Protocol::Udp, from, to, now) {
                    Action::Allow => {}
                    Action::Reject if !is_for_all => {
                        let message = firewall::no_such_port(from, to, payload.len());
                        self.links.send(
                            Packet {
                                from: to.ip,
                                to: from.ip,
                                hops: USUAL_HOPS,
                                content: Content::Icmp(message),
                            },
                            now,
                        );
                        return;
                    }
                    _ => return,
                }
                self.datagrams
                    .receive_udp(from, to, is_for_all, card.is_none(), hops, &payload);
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

    fn receive_icmp(&mut self, packet: &Packet, message: &[u8], now: u64) {
        self.datagrams.receive_icmp(packet, message);
        if message.first() != Some(&ICMP_ECHO_REQUEST) {
            return;
        }
        let mut answer = Vec::from(message);
        answer[0] = ICMP_ECHO_REPLY;
        interface::set_icmp_checksum(&mut answer);
        let answer = Packet {
            from: packet.to,
            to: packet.from,
            hops: USUAL_HOPS,
            content: Content::Icmp(answer),
        };
        self.links.send(answer, now);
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
