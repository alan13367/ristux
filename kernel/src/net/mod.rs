//! The network: IPv4 and IPv6 with ICMP, UDP, and TCP, over network cards and within this
//! computer, and UNIX sockets.
//!
//! Everything about internet sockets is in one `Network`, whose parts have a lock each. `run`
//! handles what has arrived and sends what is due. It runs with every call of a program and
//! regularly in between.

pub mod datagram;
pub mod interface;
mod links;
pub mod questions;
pub mod report;
pub mod routes;
pub mod socket;
mod tcp;
mod test;
pub mod unix;

pub use ristux_net::{MacAddr, address, counters};
use ristux_net::{dhcp, discovery, firewall, packet, parcels};

use alloc::{boxed::Box, string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

use self::{
    address::{Block, IpAddr, SocketAddress},
    datagram::Datagrams,
    firewall::{Action, Attempt, Firewall, Plan, Protocol},
    links::{Arrival, Links},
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
/// Most packets to handle in a row, without interrupts, and most rounds. The rest waits for the next
/// time, so that a flood cannot keep a CPU for ever.
const MAX_PACKETS: usize = 64;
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

static NETWORK: Network = Network::new();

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

/// Each part has its own lock, so that a program that sends does not wait for one that receives. Of
/// `tcp`, `datagrams`, and `firewall`, nobody holds two at once. `links` comes after each of them, and
/// `receiver` before all.
struct Network {
    /// When the network thread wakes up, if nobody wakes it.
    wakes_at: AtomicU64,
    links: SpinLock<Links>,
    tcp: SpinLock<TcpStack>,
    datagrams: SpinLock<Datagrams>,
    firewall: SpinLock<Firewall>,
    /// How many errors were told in which second.
    errors: SpinLock<(u64, u32)>,
    /// Belongs to the CPU that handles what arrives, so that packets stay in their order.
    receiver: SpinLock<()>,
    /// Somebody else has looked for packets since the receiver has.
    is_asked: AtomicBool,
}

/// What a round of `Network::receive_some` leaves.
struct Round {
    /// Whether there is something that cannot wait.
    has_more: bool,
    /// When the connections and the cards have something to do. Nothing was sent without the first one.
    tcp: Option<u64>,
    links: Option<u64>,
}

impl Network {
    const fn new() -> Self {
        Self {
            wakes_at: AtomicU64::new(0),
            links: SpinLock::new(Links::new()),
            tcp: SpinLock::new(TcpStack::new()),
            datagrams: SpinLock::new(Datagrams::new()),
            firewall: SpinLock::new(Firewall::new()),
            errors: SpinLock::new((0, 0)),
            receiver: SpinLock::new(()),
            is_asked: AtomicBool::new(false),
        }
    }

    /// When `check_time` has something to do, or the end of time.
    fn deadline(&self, now: u64) -> u64 {
        let tcp = self.tcp.lock().deadline();
        let links = self.links.lock().deadline(now);
        tcp.into_iter().chain(links).min().unwrap_or(u64::MAX)
    }

    /// Handles what has arrived, and sends what may be sent now. Returns when something is due after
    /// that, as far as nobody else takes care of it. Every call of a program comes here, usually with
    /// nothing to do, so that it takes as few locks as possible.
    fn run(&self, now: u64) -> u64 {
        let mut tcp = self.transmit(now);
        for _ in 0..MAX_ROUNDS {
            self.is_asked.store(true, Ordering::SeqCst);
            let receiver = match self.receiver.try_lock() {
                Some(receiver) => receiver,
                // Programs rely on it that what they send to this computer has arrived afterwards.
                None if self.links.lock().is_looping() => self.receiver.lock(),
                // Everything else is done by the CPU that is at it already.
                None => return tcp.unwrap_or(u64::MAX),
            };
            self.is_asked.store(false, Ordering::SeqCst);
            let round = self.receive_some(now);
            drop(receiver);
            // Who did not get the lock has asked before that, so this has to look after giving it back.
            fence(Ordering::SeqCst);
            tcp = round.tcp.or(tcp);
            if !round.has_more && !self.is_asked.load(Ordering::SeqCst) {
                return tcp.into_iter().chain(round.links).min().unwrap_or(u64::MAX);
            }
        }
        // The rest is for the thread, so that this program can go on.
        wake();
        u64::MAX
    }

    /// Handles some packets, and answers them. Only for the receiver.
    fn receive_some(&self, now: u64) -> Round {
        let (arrivals, unreachable, due) = {
            let mut links = self.links.lock();
            links.flush();
            let arrivals = links.receive_some(MAX_PACKETS, now);
            (arrivals, links.take_unreachable(), links.deadline(now))
        };
        if arrivals.is_empty() && unreachable.is_empty() {
            return Round {
                has_more: false,
                tcp: None,
                links: due,
            };
        }
        for arrival in arrivals {
            self.receive(arrival, now);
        }
        for address in unreachable {
            self.tcp.lock().fail_opening(address);
        }
        let tcp = self.transmit(now);
        let mut links = self.links.lock();
        links.note_handled();
        Round {
            // More from the card can wait, but not what a program sent to another one.
            has_more: links.has_looped() || links.has_unreachable(),
            tcp,
            links: links.deadline(now),
        }
    }

    /// Sends what the connections have to send, and returns when they have something to do.
    fn transmit(&self, now: u64) -> Option<u64> {
        let mut tcp = self.tcp.lock();
        // Given back before the other one, because it comes later.
        let mut links = None;
        tcp.transmit(now, &mut |route, segment| {
            let (from, to) = (route.local.ip, route.remote.ip);
            let packet = Packet::new(from, to, Content::Tcp(segment));
            let links = links.get_or_insert_with(|| self.links.lock());
            links.send(packet, now);
        });
        tcp.deadline()
    }

    /// Does what becomes due without a packet. To be called regularly.
    fn check_time(&self, now: u64) {
        self.tcp.lock().check_time(now);
        let mut links = self.links.lock();
        links.check_time(now);
        links.check_cards(now);
    }

    fn receive(&self, arrival: Arrival, now: u64) {
        let Arrival {
            packet,
            card,
            about,
            is_own,
        } = arrival;
        counters::note_received(&packet);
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
                let mut tcp = self.tcp.lock();
                let mut action = Action::Allow;
                if !tcp.has(route) && card.is_some() {
                    drop(tcp);
                    let (from, to) = (route.remote, route.local);
                    action = self.ask_firewall(card, Protocol::Tcp, from, to, now);
                    tcp = self.tcp.lock();
                }
                match action {
                    Action::Allow => {
                        let size = match segment.is_syn {
                            true => self.largest_payload(from),
                            false => 0,
                        };
                        let is_local = card.is_none();
                        tcp.receive(route, &segment, is_local, size, now);
                    }
                    Action::Reject => tcp.refuse(route, &segment),
                    _ => {}
                }
            }
            Content::Udp {
                from: source,
                to: destination,
                payload,
            } => {
                if (source, destination) == (dhcp::SERVER_PORT, dhcp::CLIENT_PORT)
                    && let (Some(number), IpAddr::V4(from)) = (card, from)
                {
                    let mut links = self.links.lock();
                    links.receive_dhcp(number, from, &payload, now);
                    return;
                }
                let is_for_all = !is_own;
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
                            .lock()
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
        &self,
        card: Option<u16>,
        protocol: Protocol,
        from: SocketAddress,
        to: SocketAddress,
        now: u64,
    ) -> Action {
        let Some(number) = card else {
            return Action::Allow;
        };
        let name = self.links.lock().name_of(number);
        let Some(name) = name else {
            // The card was unplugged just now.
            return Action::Deny;
        };
        let attempt = Attempt {
            protocol,
            from,
            to,
            card: &name,
        };
        self.firewall.lock().decide(attempt, now)
    }

    /// Largest payload of TCP to an address.
    fn largest_payload(&self, to: IpAddr) -> usize {
        self.links.lock().largest_content(to) - tcp::HEADER
    }

    /// Tells the sender of a message of UDP that nobody listens there.
    fn say_no_port(&self, from: SocketAddress, to: SocketAddress, payload: Vec<u8>, now: u64) {
        /// Everybody can take that much back, with the headers around it.
        const MOST: usize = 548;
        if from.ip.is_group() || from.ip.is_unspecified() || from.ip.is_broadcast() {
            return;
        }
        {
            let mut errors = self.errors.lock();
            let second = now / 1000;
            if errors.0 != second {
                *errors = (second, 0);
            }
            if errors.1 >= MOST_ERRORS {
                return;
            }
            errors.1 += 1;
        }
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
        self.links.lock().send(answer, now);
    }

    fn receive_icmp(&self, packet: &Packet, about: datagram::About, message: &[u8], now: u64) {
        self.datagrams.lock().receive_icmp(packet, about, message);
        let is_v6 = packet.from.is_v6();
        let answer = match message.first() {
            Some(&ICMP_ECHO_REQUEST) if !is_v6 => ICMP_ECHO_REPLY,
            Some(&ICMP_V6_ECHO_REQUEST) if is_v6 => ICMP_V6_ECHO_REPLY,
            Some(_) => return self.receive_error(about.card, is_v6, message, now),
            None => return,
        };
        let from = match packet.to.is_group() {
            // Everybody was asked.
            true => self.links.lock().source_for(packet.from),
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
        self.links.lock().send(answer, now);
    }

    /// Somebody says that a packet of this computer did not arrive.
    fn receive_error(&self, card: u16, is_v6: bool, message: &[u8], now: u64) {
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
        if quoted.from.is_v6() != is_v6 || !self.links.lock().is_own(quoted.from) {
            return;
        }
        if is_no_port {
            if quoted.protocol == packet::UDP {
                let mut datagrams = self.datagrams.lock();
                datagrams.fail(local, remote, SocketError::Refused);
            }
            return;
        }
        // Everybody could say this, so that it has to be about something that is going on.
        let is_real = match quoted.protocol {
            packet::TCP => self.tcp.lock().has(Route { local, remote }),
            packet::ICMP_V6 => true,
            _ => self.firewall.lock().has_asked(source, remote, now),
        };
        let mtu = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if is_real && self.links.lock().note_narrow(quoted.to, mtu, now) {
            let size = self.largest_payload(quoted.to);
            self.tcp.lock().narrow(quoted.to, size);
        }
    }
}

/// Does something with the network, and sends what comes out of it.
fn with_network<T>(f: impl FnOnce(&Network, u64) -> T) -> T {
    let now = crate::time::uptime_millis();
    let result = f(&NETWORK, now);
    settle(now);
    result
}

/// Handles what has arrived, sends what is due, and tells the thread when to go on.
fn settle(now: u64) {
    if NETWORK.run(now) < NETWORK.wakes_at.load(Ordering::SeqCst) {
        // The thread sleeps longer than it may now.
        NETWORK.wakes_at.store(0, Ordering::SeqCst);
        wake();
    }
}

/// Gives the firewall other rules, see `firewall`. Returns whether the text was understood.
pub fn set_firewall(text: &str) -> bool {
    let Some(plan) = Plan::parse(text) else {
        return false;
    };
    with_network(|network, _| network.firewall.lock().change(plan));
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

/// The text of `/proc/net/snmp`.
pub fn snmp() -> String {
    let established = NETWORK.tcp.lock().established();
    counters::v4(established)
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
    if NETWORK.links.lock().len() == 0 {
        crate::println!("Network: no supported card, only connections within this computer.");
    }
}

/// Puts a card into use, and returns its name.
pub fn add_card(card: Box<dyn Card>) -> String {
    let name = NETWORK.links.lock().add(card);
    wake();
    name
}

/// Changes the settings of a card.
pub fn change_card(name: &str, change: Change) -> Result<(), ChangeError> {
    let result = NETWORK.links.lock().change(name, change);
    wake();
    result
}

/// Adds a way to other networks, or changes the one that is there.
pub fn add_route(route: Way, replaces: bool) -> Result<(), ChangeError> {
    let result = NETWORK.links.lock().add_route(route, replaces);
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
    let result = NETWORK.links.lock().remove_route(to, gateway, card, cost);
    wake();
    result
}

/// The way that a packet would take: the number of the card, the router if there is one, and the own
/// address.
pub fn way_to(to: IpAddr) -> Option<(u16, Option<IpAddr>, IpAddr)> {
    let links = NETWORK.links.lock();
    let source = links.source_for(to)?;
    if links.is_own(to) {
        return Some((1, None, source));
    }
    let way = links.way(None, to)?;
    let number = links.iter().nth(way.index)?.interface.number();
    Some((number, Some(way.hop).filter(|hop| *hop != to), source))
}

/// What makes the own addresses with IPv6 the same at each start, and different for each network.
pub fn set_secret(secret: [u8; 32]) {
    NETWORK.links.lock().set_secret(secret);
    wake();
}

/// The number of the card that is meant when somebody names none, if there is only one.
pub fn only_card() -> Option<u16> {
    NETWORK.links.lock().only_card()
}

/// Forgets a card that was unplugged.
pub fn remove_card(name: &str) {
    let removed = NETWORK.links.lock().remove(name);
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
        // Nobody needs to wake this thread before it has decided how long to sleep.
        NETWORK.wakes_at.store(0, Ordering::SeqCst);
        // No interrupts are needed while this runs.
        for link in NETWORK.links.lock().iter_mut() {
            link.interface.stop_listening(was_woken);
        }
        NETWORK.check_time(now);
        NETWORK.run(now);
        let mut pause = LONGEST_SLEEP;
        for link in NETWORK.links.lock().iter_mut() {
            let interface = &mut link.interface;
            if interface.listen() {
                // More has arrived, or did not fit into one round.
                pause = 0;
            } else if !interface.has_interrupts() {
                pause = pause.min(POLL_PAUSE);
            }
        }
        NETWORK.wakes_at.store(now + pause, Ordering::SeqCst);
        // Whoever changes something from here on compares it with that time.
        let deadline = NETWORK.deadline(now).min(now + pause);
        NETWORK.wakes_at.fetch_min(deadline, Ordering::SeqCst);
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
    let tcp_sockets = NETWORK.tcp.lock().count();
    let datagram_sockets = NETWORK.datagrams.lock().count();
    let links = NETWORK.links.lock();
    let cards = || links.iter().map(|link| &link.interface);
    NetStats {
        rx_frames: cards().map(|card| card.received.packets).sum(),
        tx_frames: cards().map(|card| card.sent.packets).sum(),
        arp_entries: cards().map(|card| card.neighbor_count()).sum(),
        tcp_sockets,
        datagram_sockets,
    }
}
