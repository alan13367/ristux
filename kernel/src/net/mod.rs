//! The network: IPv4 with ICMP, UDP, and TCP, over a card and within this computer, and
//! UNIX sockets.
//!
//! Everything about internet sockets is in one `Network` behind one lock. `run` handles
//! what has arrived and sends what is due. It runs with every call of a program and
//! regularly in between.

mod datagram;
mod device;
mod dhcp;
mod interface;
pub mod socket;
mod tcp;
mod test;
pub mod unix;

use alloc::{string::String, vec::Vec};
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicUsize, Ordering},
};

use self::{
    datagram::Datagrams,
    device::Device,
    interface::{Content, Interface, Packet},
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

static NETWORK: SpinLock<Network> = SpinLock::new(Network::new(Device::None));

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
    interface: Interface,
    dhcp: dhcp::Client,
    tcp: TcpStack,
    datagrams: Datagrams,
}

impl Network {
    const fn new(device: Device) -> Self {
        Self {
            wakes_at: 0,
            interface: Interface::new(device),
            dhcp: dhcp::Client::new(),
            tcp: TcpStack::new(),
            datagrams: Datagrams::new(),
        }
    }

    /// When `check_time` has something to do, or the end of time.
    fn deadline(&self, now: u64) -> u64 {
        [
            self.interface.deadline(now),
            self.tcp.deadline(),
            self.dhcp.deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(u64::MAX)
    }

    /// Handles what has arrived, and sends what may be sent now.
    fn run(&mut self, now: u64) {
        self.interface.flush();
        for _ in 0..MAX_ROUNDS {
            let mut count = 0;
            while count < MAX_PACKETS
                && let Some(packet) = self.interface.receive(now)
            {
                self.receive(packet, now);
                count += 1;
            }
            let interface = &mut self.interface;
            self.tcp.transmit(now, &mut |route, segment| {
                let packet = Packet {
                    from: route.local.ip,
                    to: route.remote.ip,
                    content: Content::Tcp(segment),
                };
                interface.send(packet, now);
            });
            for address in self.interface.take_unreachable() {
                self.tcp.fail_opening(address);
            }
            // More from the card can wait, but not what a program sent to another one.
            if !self.interface.has_looped() {
                break;
            }
        }
    }

    /// Does what becomes due without a packet. To be called regularly.
    fn check_time(&mut self, now: u64) {
        self.interface.check_time(now);
        self.tcp.check_time(now);
        let Some(mac) = self.interface.mac() else {
            return;
        };
        let has_link = self.interface.has_link();
        let interface = &mut self.interface;
        let is_taken = || interface.end_probe();
        let actions = self.dhcp.step(now, has_link, mac, random_u32, is_taken);
        self.act(actions, now);
    }

    /// Does what the search for an address needs.
    fn act(&mut self, actions: Vec<dhcp::Action>, now: u64) {
        for action in actions {
            match action {
                dhcp::Action::Send(from, to, payload) => {
                    let content = Content::Udp {
                        from: dhcp::CLIENT_PORT,
                        to: dhcp::SERVER_PORT,
                        payload,
                    };
                    self.interface.send(Packet { from, to, content }, now);
                }
                dhcp::Action::Probe(ip) => self.interface.start_probe(ip),
                dhcp::Action::Configure(settings) => {
                    self.interface.configure(settings);
                    match settings {
                        Some(settings) => {
                            crate::serial_println!("Network: this computer is {}.", settings.ip)
                        }
                        None => crate::serial_println!("Network: the address has expired."),
                    }
                }
            }
        }
    }

    fn receive(&mut self, packet: Packet, now: u64) {
        let Packet { from, to, content } = packet;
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
                self.tcp.receive(route, &segment, now);
            }
            Content::Udp {
                from: source,
                to: destination,
                payload,
            } => {
                if (source, destination) == (dhcp::SERVER_PORT, dhcp::CLIENT_PORT)
                    && !from.is_loopback()
                    && let Some(mac) = self.interface.mac()
                {
                    let actions = self.dhcp.receive(from, &payload, mac, now);
                    self.act(actions, now);
                    return;
                }
                let is_for_all = !self.interface.is_own(to);
                let from = SocketAddress {
                    ip: from,
                    port: source,
                };
                let to = SocketAddress {
                    ip: to,
                    port: destination,
                };
                self.datagrams.receive_udp(from, to, is_for_all, &payload);
            }
            Content::Icmp(bytes) => self.receive_icmp(from, to, bytes, now),
        }
    }

    fn receive_icmp(&mut self, from: Ipv4Addr, to: Ipv4Addr, mut bytes: Vec<u8>, now: u64) {
        if bytes.first() != Some(&ICMP_ECHO_REQUEST) {
            self.datagrams.receive_icmp(from, to, &bytes);
            return;
        }
        bytes[0] = ICMP_ECHO_REPLY;
        bytes[2..4].fill(0);
        let sum = interface::checksum(&[&bytes]);
        bytes[2..4].copy_from_slice(&sum.to_be_bytes());
        let answer = Packet {
            from: to,
            to: from,
            content: Content::Icmp(bytes),
        };
        self.interface.send(answer, now);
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

/// Lets the network thread look at the card and the time. Interrupts may call this.
pub fn wake() {
    sched::notify(Event::Network);
}

/// How often the card has interrupted.
static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);

pub fn card_interrupt() {
    INTERRUPTS.fetch_add(1, Ordering::Relaxed);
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
    let device = Device::probe();
    if device.mac().is_none() {
        crate::println!("Network: no supported card, only connections within this computer.");
    }
    NETWORK.lock().interface = Interface::new(device);
}

/// Starts the thread that handles what arrives, and what is due.
pub fn start() {
    if !sched::start_server(serve) {
        crate::println!("No memory for the network thread.");
    }
}

extern "C" fn serve(_: usize) {
    /// How many interrupts may get lost before nobody waits for them any more.
    const MOST_LOST: usize = 3;
    let mut lost = 0;
    let mut interrupts = 0;
    let mut was_woken = true;
    loop {
        let changes = sched::changes(Event::Network);
        let now = crate::time::uptime_millis();
        let count = INTERRUPTS.load(Ordering::Relaxed);
        if count != interrupts {
            interrupts = count;
            lost = 0;
        }
        let deadline = {
            let mut network = NETWORK.lock();
            // None is needed while this runs.
            if network.interface.listen(false) && !was_woken && network.interface.has_interrupts() {
                lost += 1;
                if lost == MOST_LOST {
                    crate::println!("Network: the card gives no interrupts.");
                }
            }
            network.check_time(now);
            network.run(now);
            let has_interrupts = network.interface.has_interrupts() && lost < MOST_LOST;
            let longest = if has_interrupts {
                LONGEST_SLEEP
            } else {
                POLL_PAUSE
            };
            let has_more = network.interface.listen(true);
            // More has arrived, or did not fit into one round.
            let pause = if has_more { 0 } else { longest };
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
    NetStats {
        rx_frames: network.interface.received,
        tx_frames: network.interface.sent,
        arp_entries: network.interface.neighbor_count(),
        tcp_sockets: network.tcp.count(),
        datagram_sockets: network.datagrams.count(),
    }
}

/// The text of `/proc/netinfo`, for people.
pub fn describe() -> String {
    let stats = stats();
    let (mac, settings, status) = {
        let network = NETWORK.lock();
        let interface = &network.interface;
        (interface.mac(), interface.settings(), network.dhcp.status())
    };
    let status = if mac.is_some() { status } else { "no_card" };
    let mut text = String::from("Interface: eth0\n");
    let mut line = |name: &str, value: Option<&dyn fmt::Display>| {
        // Writing to a string cannot fail.
        let _ = match value {
            Some(value) => writeln!(text, "{name}: {value}"),
            None => writeln!(text, "{name}: none"),
        };
    };
    fn shown<T: fmt::Display>(value: &Option<T>) -> Option<&dyn fmt::Display> {
        value.as_ref().map(|value| value as &dyn fmt::Display)
    }
    line("MAC Address", shown(&mac));
    line("IP Address", shown(&settings.map(|settings| settings.ip)));
    line(
        "Subnet Mask",
        shown(&settings.map(|settings| settings.mask)),
    );
    line(
        "Default Gateway",
        shown(&settings.and_then(|settings| settings.gateway)),
    );
    line(
        "DNS Server",
        shown(&settings.and_then(|settings| settings.names)),
    );
    line("DHCP Status", Some(&status));
    line("Rx Frames", Some(&stats.rx_frames));
    line("Tx Frames", Some(&stats.tx_frames));
    line("Arp Cache Entries", Some(&stats.arp_entries));
    text
}

/// The text of `/proc/net/pnp`, which `/etc/resolv.conf` points to: who looks up names.
pub fn resolver_text() -> String {
    let settings = NETWORK.lock().interface.settings();
    let mut text = String::from("# From the network, by DHCP.\n");
    if let Some(names) = settings.and_then(|settings| settings.names) {
        let _ = writeln!(text, "nameserver {names}");
    }
    text
}

/// The text of `/proc/net/sockets`: both ends and the state of every TCP socket.
pub fn sockets_text() -> String {
    let sockets = NETWORK.lock().tcp.list();
    let mut text = String::from("local remote state\n");
    for (route, state) in sockets {
        let _ = writeln!(text, "{} {} {state}", route.local, route.remote);
    }
    text
}
