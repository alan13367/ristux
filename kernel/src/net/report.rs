//! The files in `/proc/net`, in the formats of Linux.

use alloc::{collections::BTreeMap, format, string::String, vec::Vec};
use core::fmt::{self, Write};

use super::{Ipv4Addr, MacAddr, NETWORK, SocketAddress, interface::Settings, socket::SocketType};

/// Addresses are in the order of the network, but shown as numbers of this processor.
fn hexadecimal(ip: Ipv4Addr) -> String {
    format!("{:08X}", u32::from_le_bytes(ip.0))
}

fn end(address: SocketAddress) -> String {
    format!("{}:{:04X}", hexadecimal(address.ip), address.port)
}

/// A network card.
pub struct Card {
    pub name: String,
    /// Different for each card, from 0.
    pub number: u32,
    pub mac: MacAddr,
    pub is_on: bool,
    pub has_link: bool,
    pub settings: Option<Settings>,
}

pub fn cards() -> Vec<Card> {
    let network = NETWORK.lock();
    let cards = network.links.iter().map(|link| Card {
        name: link.name(),
        number: link.number,
        mac: link.interface.mac(),
        is_on: link.interface.is_on(),
        has_link: link.interface.is_up(),
        settings: link.interface.settings(),
    });
    cards.collect()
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
        let settings = interface.settings();
        parts.push(format!(
            "Interface: {}\nMAC Address: {}\nIP Address: {}\nSubnet Mask: {}\n\
             Default Gateway: {}\nDNS Server: {}\nDHCP Status: {}\nRx Frames: {}\n\
             Tx Frames: {}\nArp Cache Entries: {}\n",
            link.name(),
            interface.mac(),
            shown(settings.map(|settings| settings.ip)),
            shown(settings.map(|settings| settings.mask)),
            shown(settings.and_then(|settings| settings.gateway)),
            shown(settings.and_then(|settings| settings.names)),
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
    let mut servers: Vec<Ipv4Addr> = Vec::new();
    for (_, settings) in NETWORK.lock().links.configured() {
        if let Some(names) = settings.names
            && !servers.contains(&names)
        {
            servers.push(names);
        }
    }
    let mut text = String::from("# From the network, by DHCP.\n");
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
        for (ip, mac) in link.interface.known_neighbors() {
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
    let mut line = |name: &str, to: Ipv4Addr, gateway: Ipv4Addr, mask: Ipv4Addr, flags: u32| {
        let (to, gateway, mask) = (hexadecimal(to), hexadecimal(gateway), hexadecimal(mask));
        let line = format!("{name}\t{to}\t{gateway}\t{flags:04X}\t0\t0\t0\t{mask}\t0\t0\t0");
        let _ = writeln!(text, "{line:<127}");
    };
    let none = Ipv4Addr([0; 4]);
    let network = NETWORK.lock();
    let found = network.links.configured();
    for (link, settings) in &found {
        if let Some(gateway) = settings.gateway {
            line(&link.name(), none, gateway, none, IS_UP | IS_GATEWAY);
        }
    }
    for (link, settings) in &found {
        let mut own = settings.ip.0;
        for (byte, mask) in own.iter_mut().zip(settings.mask.0) {
            *byte &= mask;
        }
        line(&link.name(), Ipv4Addr(own), none, settings.mask, IS_UP);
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
    rest_of_header: &str,
    rest_of_line: &str,
    sockets: Vec<(usize, SocketAddress, SocketAddress, u8)>,
) -> String {
    let owners = owners(kind);
    let header = format!(
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  \
         timeout inode{rest_of_header}"
    );
    let mut text = format!("{header:<149}\n");
    for (id, local, remote, state) in sockets {
        let (number, user) = owners.get(&id).copied().unwrap_or((0, 0));
        let line = format!(
            "{id:4}: {} {} {state:02X} 00000000:00000000 00:00000000 00000000 {user:5}        0 \
             {number} {rest_of_line}",
            end(local),
            end(remote)
        );
        let _ = writeln!(text, "{line:<149}");
    }
    text
}

pub fn tcp() -> String {
    let sockets = NETWORK.lock().tcp.list();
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
    table(SocketType::Stream, "", rest, sockets.collect())
}

pub fn firewall() -> String {
    let now = crate::time::uptime_millis();
    NETWORK.lock().firewall.describe(now)
}

pub fn udp() -> String {
    const UNCONNECTED: u8 = 7;
    const CONNECTED: u8 = 1;
    let sockets = NETWORK.lock().datagrams.list();
    let sockets = sockets.into_iter().map(|(id, local, remote)| match remote {
        Some(remote) => (id, local, remote, CONNECTED),
        None => {
            let ip = Ipv4Addr([0; 4]);
            (id, local, SocketAddress { ip, port: 0 }, UNCONNECTED)
        }
    });
    let rest = "2 0000000000000000 0";
    table(
        SocketType::Datagram,
        " ref pointer drops",
        rest,
        sockets.collect(),
    )
}
