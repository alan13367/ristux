//! The files in `/proc/net`, in the formats of Linux.

use alloc::{collections::BTreeMap, format, string::String, vec::Vec};
use core::fmt::{self, Write};

use super::{
    MacAddr, NETWORK,
    address::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddress, mask},
    interface::{Origin, Own},
    links::Link,
    routes::Route,
    socket::SocketType,
    unix::{Address, Kind},
};

/// Addresses are in the order of the network, but shown as numbers of this processor.
fn hexadecimal(ip: Ipv4Addr) -> String {
    format!("{:08X}", u32::from_le_bytes(ip.0))
}

fn end(address: SocketAddress, is_v6: bool) -> String {
    let ip = match address.ip {
        IpAddr::V4(ip) if !is_v6 => hexadecimal(ip),
        ip => {
            // Nobody looks the same for both kinds.
            let nobody = Ipv6Addr::NONE;
            let ip = if ip.is_unspecified() {
                nobody
            } else {
                ip.outside().mapped()
            };
            let bytes = ip.0;
            let (words, _) = bytes.as_chunks::<4>();
            let words = words.iter().map(|word| u32::from_le_bytes(*word));
            words.map(|word| format!("{word:08X}")).collect()
        }
    };
    format!("{ip}:{:04X}", address.port)
}

/// A network card.
pub struct Card {
    pub name: String,
    /// Different for each card, from 2. Programs know it by this number.
    pub index: u16,
    pub mac: MacAddr,
    pub is_on: bool,
    pub has_link: bool,
    pub addresses: Vec<Own>,
}

impl Card {
    /// The usual address of IPv4.
    pub fn first_v4(&self) -> Option<(Ipv4Addr, &Own)> {
        self.addresses.iter().find_map(|own| match own.ip {
            IpAddr::V4(ip) => Some((ip, own)),
            IpAddr::V6(_) => None,
        })
    }
}

pub fn cards() -> Vec<Card> {
    let network = NETWORK.lock();
    let cards = network.links.iter().map(|link| Card {
        name: link.name(),
        index: link.interface.number(),
        mac: link.interface.mac(),
        is_on: link.interface.is_on(),
        has_link: link.interface.is_up(),
        addresses: addresses(link),
    });
    cards.collect()
}

/// The addresses of a card. DHCP itself knows until when its own one counts.
fn addresses(link: &Link) -> Vec<Own> {
    let mut all = link.interface.addresses().to_vec();
    if let Some(end) = link.dhcp_end() {
        let from_dhcp = all.iter_mut().filter(|own| own.origin == Origin::Dhcp);
        from_dhcp.for_each(|own| (own.until, own.preferred_until) = (end, end));
    }
    all
}

/// All ways to other computers: those in the table, and those that follow from the addresses.
pub fn all_routes() -> Vec<Route> {
    let network = NETWORK.lock();
    let on = |number: u16| {
        let mut links = network.links.iter();
        links.any(|link| link.interface.number() == number && link.interface.is_on())
    };
    // Those of cards that are off come back with them.
    let routes = network.links.routes.iter().copied();
    let mut all: Vec<Route> = routes.filter(|route| on(route.card)).collect();
    for link in network.links.iter().filter(|link| link.interface.is_on()) {
        for own in link.interface.addresses().iter() {
            let Some(to) = own.block().filter(|_| own.has_neighbors && own.is_ready()) else {
                continue;
            };
            let route = Route {
                to,
                gateway: None,
                card: link.interface.number(),
                source: Some(own.ip),
                cost: 0,
                origin: Origin::Kernel,
                until: own.until,
            };
            if to.prefix < own.ip.bits()
                && !all.iter().any(|old| (old.to, old.card) == (to, route.card))
            {
                all.push(route);
            }
        }
    }
    all
}

/// The hardware addresses that this computer knows, with the number of the card.
pub fn known_neighbors() -> Vec<(u16, IpAddr, MacAddr)> {
    let network = NETWORK.lock();
    let all = network.links.iter().flat_map(|link| {
        let known = link.interface.known_neighbors().into_iter();
        known.map(|(ip, mac)| (link.interface.number(), ip, mac))
    });
    all.collect()
}

/// The text of `/proc/netinfo`, for people.
pub fn describe() -> String {
    fn shown<T: fmt::Display>(value: Option<T>) -> String {
        value.map_or_else(|| String::from("none"), |value| format!("{value}"))
    }
    let network = NETWORK.lock();
    if network.links.len() == 0 {
        return String::from("Interface: none\nDHCP Status: no_card\n");
    }
    let mut parts = Vec::new();
    for link in network.links.iter() {
        let interface = &link.interface;
        let first = interface.first_v4();
        let gateway = |is_v6: bool| {
            let mut routes = network.links.routes.iter();
            let route = routes.find(|route| {
                route.card == interface.number()
                    && route.to.prefix == 0
                    && route.to.address.is_v6() == is_v6
            });
            shown(route.and_then(|route| route.gateway))
        };
        let v6 = interface.addresses().iter();
        let v6: Vec<_> = v6
            .filter(|own| own.ip.is_v6() && own.is_ready())
            .map(|own| format!("{}/{}", own.ip, own.prefix))
            .collect();
        let names: Vec<_> = link
            .names()
            .iter()
            .map(|name| format!("{}", name.ip))
            .collect();
        let list = |all: &[String]| match all {
            [] => String::from("none"),
            all => all.join(" "),
        };
        parts.push(format!(
            "Interface: {}\nMAC Address: {}\nIP Address: {}\nSubnet Mask: {}\n\
             Default Gateway: {}\nIPv6 Addresses: {}\nIPv6 Gateway: {}\nDNS Server: {}\n\
             DHCP Status: {}\nRx Frames: {}\nTx Frames: {}\nArp Cache Entries: {}\n",
            link.name(),
            interface.mac(),
            shown(first.map(|(ip, _)| ip)),
            shown(first.map(|(_, own)| mask(own.prefix))),
            gateway(false),
            list(&v6),
            gateway(true),
            list(&names),
            match link.is_automatic {
                true => link.dhcp.status(),
                false => "off",
            },
            interface.received.packets,
            interface.sent.packets,
            interface.neighbor_count()
        ));
    }
    parts.join("\n")
}

/// The text of `/proc/net/pnp`, which `/etc/resolv.conf` points to: who looks up names.
pub fn resolver() -> String {
    /// Programs only read that many.
    const MOST: usize = 3;
    let mut servers: Vec<String> = Vec::new();
    {
        let network = NETWORK.lock();
        let mut links: Vec<_> = network.links.iter().collect();
        links.sort_by_key(|link| !link.interface.is_up());
        for link in links.iter().filter(|link| link.interface.is_on()) {
            let mut names = link.names().to_vec();
            if names.iter().any(|name| name.origin == Origin::Manual) {
                // Somebody here has decided it.
                names.retain(|name| name.origin == Origin::Manual);
            } else {
                // Those of IPv4 come first, because they answer in every network.
                names.sort_by_key(|name| name.ip.is_v6());
            }
            for ip in names.into_iter().map(|name| name.ip) {
                let name = match ip.is_link_local() {
                    true => format!("{ip}%{}", link.name()),
                    false => format!("{ip}"),
                };
                if !servers.contains(&name) {
                    servers.push(name);
                }
            }
        }
    }
    let mut text = String::from("# From the network.\n");
    for names in servers.iter().take(MOST) {
        let _ = writeln!(text, "nameserver {names}");
    }
    text
}

/// Both ends and the state of every TCP socket, for people.
pub fn sockets() -> String {
    let sockets = NETWORK.lock().tcp.list();
    let mut text = String::from("local remote state\n");
    for (_, route, state) in sockets {
        let _ = writeln!(text, "{} {} {state}", route.local, route.remote);
    }
    text
}

pub fn neighbors() -> String {
    let mut text = String::from(
        "IP address       HW type     Flags       HW address            Mask     Device\n",
    );
    for link in NETWORK.lock().links.iter() {
        let known = link.interface.known_neighbors().into_iter();
        for (ip, mac) in known.filter(|(ip, _)| !ip.is_v6()) {
            let (ip, mac) = (format!("{ip}"), format!("{mac}"));
            let _ = writeln!(
                text,
                "{ip:<16} 0x1         0x2         {mac:<17}     *        {}",
                link.name()
            );
        }
    }
    text
}

pub fn interfaces() -> String {
    let mut text = String::from(
        "Inter-|   Receive                                                |  Transmit\n \
         face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets \
         errs drop fifo colls carrier compressed\n",
    );
    let mut line = |name: &str, received: super::Traffic, sent: super::Traffic| {
        let _ = writeln!(
            text,
            "{name:>6}: {:7} {:7}    0    0    0     0          0         0 {:8} {:7}    0    0    \
             0     0       0          0",
            received.bytes, received.packets, sent.bytes, sent.packets
        );
    };
    line("lo", super::Traffic::default(), super::Traffic::default());
    for link in NETWORK.lock().links.iter() {
        line(&link.name(), link.interface.received, link.interface.sent);
    }
    text
}

pub fn routes() -> String {
    const IS_UP: u32 = 1;
    const IS_GATEWAY: u32 = 2;
    let mut text = format!(
        "{:<127}\n",
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT"
    );
    let cards = cards();
    for route in all_routes() {
        let IpAddr::V4(to) = route.to.address else {
            continue;
        };
        let name = cards.iter().find(|card| card.index == route.card);
        let name = name.map_or("*", |card| &card.name);
        let (gateway, flags) = match route.gateway {
            Some(IpAddr::V4(gateway)) => (gateway, IS_UP | IS_GATEWAY),
            _ => (Ipv4Addr::NONE, IS_UP),
        };
        let (to, gateway) = (hexadecimal(to), hexadecimal(gateway));
        let mask = hexadecimal(mask(route.to.prefix));
        let cost = route.cost;
        let line = format!("{name}\t{to}\t{gateway}\t{flags:04X}\t0\t0\t{cost}\t{mask}\t0\t0\t0");
        let _ = writeln!(text, "{line:<127}");
    }
    text
}

fn all_digits(ip: IpAddr) -> String {
    let bytes = ip.outside().mapped().0;
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The text of `/proc/net/ipv6_route`.
pub fn v6_routes() -> String {
    const IS_UP: u32 = 1;
    const IS_GATEWAY: u32 = 2;
    let cards = cards();
    let none = "0".repeat(32);
    let mut text = String::new();
    for route in all_routes().iter().filter(|route| route.to.address.is_v6()) {
        let name = cards.iter().find(|card| card.index == route.card);
        let name = name.map_or("lo", |card| &card.name);
        let flags = IS_UP | route.gateway.map_or(0, |_| IS_GATEWAY);
        let _ = writeln!(
            text,
            "{} {:02x} {none} 00 {} {:08x} 00000001 00000000 {flags:08x} {name:>8}",
            all_digits(route.to.address),
            route.to.prefix,
            route.gateway.map_or_else(|| none.clone(), all_digits),
            route.cost
        );
    }
    text
}

/// The text of `/proc/net/if_inet6`.
pub fn v6_addresses() -> String {
    const PERMANENT: u8 = 0x80;
    const TENTATIVE: u8 = 0x40;
    const NOT_USABLE: u8 = 0x08;
    let mut text = format!("{:0>32} 01 80 10 80       lo\n", 1);
    for card in cards() {
        for own in card.addresses.iter().filter(|own| own.ip.is_v6()) {
            let scope = if own.ip.is_link_local() { 0x20 } else { 0 };
            let mut flags = match own.claim {
                super::interface::Claim::Ready => 0,
                super::interface::Claim::Asking(_) => TENTATIVE,
                super::interface::Claim::Taken => TENTATIVE | NOT_USABLE,
            };
            if own.until == super::FOREVER {
                flags |= PERMANENT;
            }
            let _ = writeln!(
                text,
                "{} {:02x} {:02x} {scope:02x} {flags:02x} {:>8}",
                all_digits(own.ip),
                card.index,
                own.prefix,
                card.name
            );
        }
    }
    text
}

/// The number that a socket has as a file, and the user who opened it.
fn owners(kind: SocketType) -> BTreeMap<usize, (u64, u32)> {
    crate::process::open_sockets()
        .into_iter()
        .filter(|(socket, ..)| socket.kind() == kind)
        .map(|(socket, number, user)| (socket.id(), (number, user)))
        .collect()
}

fn table(
    kind: SocketType,
    is_v6: bool,
    rest_of_header: &str,
    rest_of_line: &str,
    sockets: Vec<(usize, SocketAddress, SocketAddress, u8)>,
) -> String {
    let owners = owners(kind);
    let addresses = match is_v6 {
        true => format!("{:<39}{:<38}", "local_address", "remote_address"),
        false => String::from("local_address rem_address  "),
    };
    let header = format!(
        "  sl  {addresses} st tx_queue rx_queue tr tm->when retrnsmt   uid  \
         timeout inode{rest_of_header}"
    );
    let mut text = format!("{header:<149}\n");
    for (id, local, remote, state) in sockets {
        let (number, user) = owners.get(&id).copied().unwrap_or((0, 0));
        let line = format!(
            "{id:4}: {} {} {state:02X} 00000000:00000000 00:00000000 00000000 {user:5}        0 \
             {number} {rest_of_line}",
            end(local, is_v6),
            end(remote, is_v6)
        );
        let _ = writeln!(text, "{line:<149}");
    }
    text
}

pub fn unix() -> String {
    let mut text = String::from("Num       RefCount Protocol Flags    Type St Inode Path\n");
    for (socket, number) in crate::process::open_unix_sockets() {
        let (is_listening, is_connected, address) = socket.report();
        let kind = match socket.kind() {
            Kind::Stream => 1,
            Kind::Datagram => 2,
            Kind::Packets => 5,
        };
        // A program that waits for connections is not connected itself.
        let (flags, state) = match (is_listening, is_connected) {
            (true, _) => (0x10000, 1),
            (_, true) => (0, 3),
            _ => (0, 1),
        };
        let _ = write!(
            text,
            "{:016x}: 00000002 00000000 {flags:08X} {kind:04X} {state:02X} {number:5}",
            0
        );
        let _ = match address {
            Address::Unnamed => writeln!(text),
            Address::Path(path) => writeln!(text, " {path}"),
            Address::Abstract(name) => writeln!(text, " @{}", String::from_utf8_lossy(&name)),
        };
    }
    text
}

/// The sockets of IPv4, or those of IPv6, which can also have addresses of IPv4.
pub fn tcp(is_v6: bool) -> String {
    let sockets: Vec<_> = {
        let network = NETWORK.lock();
        let sockets = network.tcp.list().into_iter();
        sockets
            .filter(|(id, ..)| network.tcp.is_v6(*id) == is_v6)
            .collect()
    };
    let sockets = sockets.into_iter().filter_map(|(id, route, state)| {
        let state = match state {
            "established" => 1,
            "syn-sent" => 2,
            "syn-received" => 3,
            "fin-wait-1" => 4,
            "fin-wait-2" => 5,
            "time-wait" => 6,
            "close-wait" => 8,
            "last-ack" => 9,
            "listen" => 10,
            "closing" => 11,
            _ => return None,
        };
        Some((id, route.local, route.remote, state))
    });
    let rest = "1 0000000000000000 100 0 0 10 0";
    table(SocketType::Stream, is_v6, "", rest, sockets.collect())
}

pub fn firewall() -> String {
    let now = crate::time::uptime_millis();
    NETWORK.lock().firewall.describe(now)
}

pub fn udp(is_v6: bool) -> String {
    const UNCONNECTED: u8 = 7;
    const CONNECTED: u8 = 1;
    let sockets: Vec<_> = {
        let network = NETWORK.lock();
        let sockets = network.datagrams.list().into_iter();
        sockets
            .filter(|(id, ..)| network.datagrams.is_v6(*id) == is_v6)
            .collect()
    };
    let sockets = sockets.into_iter().map(|(id, local, remote)| match remote {
        Some(remote) => (id, local, remote, CONNECTED),
        None => (
            id,
            local,
            SocketAddress::new(local.ip.none(), 0),
            UNCONNECTED,
        ),
    });
    let rest = "2 0000000000000000 0";
    table(
        SocketType::Datagram,
        is_v6,
        " ref pointer drops",
        rest,
        sockets.collect(),
    )
}
