//! The files in `/proc/net`, in the formats of Linux.

use alloc::{collections::BTreeMap, format, string::String, vec::Vec};
use core::fmt::Write;

use super::{Ipv4Addr, MacAddr, NETWORK, SocketAddress, interface::Settings, socket::SocketType};

/// Addresses are in the order of the network, but shown as numbers of this processor.
fn hexadecimal(ip: Ipv4Addr) -> String {
    format!("{:08X}", u32::from_le_bytes(ip.0))
}

fn end(address: SocketAddress) -> String {
    format!("{}:{:04X}", hexadecimal(address.ip), address.port)
}

/// The network card, if there is one.
pub struct Card {
    pub mac: MacAddr,
    pub has_link: bool,
    pub settings: Option<Settings>,
}

pub fn card() -> Option<Card> {
    let network = NETWORK.lock();
    let interface = &network.interface;
    Some(Card {
        mac: interface.mac()?,
        has_link: interface.has_link(),
        settings: interface.settings(),
    })
}

/// The text of `/proc/net/pnp`, which `/etc/resolv.conf` points to: who looks up names.
pub fn resolver() -> String {
    let settings = NETWORK.lock().interface.settings();
    let mut text = String::from("# From the network, by DHCP.\n");
    if let Some(names) = settings.and_then(|settings| settings.names) {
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
    let neighbors = NETWORK.lock().interface.known_neighbors();
    let mut text = String::from(
        "IP address       HW type     Flags       HW address            Mask     Device\n",
    );
    for (ip, mac) in neighbors {
        let (ip, mac) = (format!("{ip}"), format!("{mac}"));
        let _ = writeln!(
            text,
            "{ip:<16} 0x1         0x2         {mac:<17}     *        eth0"
        );
    }
    text
}

pub fn interfaces() -> String {
    let (has_card, received, sent) = {
        let network = NETWORK.lock();
        let interface = &network.interface;
        (
            interface.mac().is_some(),
            interface.received,
            interface.sent,
        )
    };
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
    if has_card {
        line("eth0", received, sent);
    }
    text
}

pub fn routes() -> String {
    const IS_UP: u32 = 1;
    const IS_GATEWAY: u32 = 2;
    let settings = NETWORK.lock().interface.settings();
    let mut text = format!(
        "{:<127}\n",
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT"
    );
    let mut line = |to: Ipv4Addr, gateway: Ipv4Addr, mask: Ipv4Addr, flags: u32| {
        let (to, gateway, mask) = (hexadecimal(to), hexadecimal(gateway), hexadecimal(mask));
        let line = format!("eth0\t{to}\t{gateway}\t{flags:04X}\t0\t0\t0\t{mask}\t0\t0\t0");
        let _ = writeln!(text, "{line:<127}");
    };
    if let Some(settings) = settings {
        let none = Ipv4Addr([0; 4]);
        if let Some(gateway) = settings.gateway {
            line(none, gateway, none, IS_UP | IS_GATEWAY);
        }
        let mut own = settings.ip.0;
        for (byte, mask) in own.iter_mut().zip(settings.mask.0) {
            *byte &= mask;
        }
        line(Ipv4Addr(own), none, settings.mask, IS_UP);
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
