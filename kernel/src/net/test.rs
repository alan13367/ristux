//! Tests of the network that run at every start, before the real card is in use. Two
//! networks exchange frames over a wire that loses, repeats, and delays them, with a
//! clock of its own.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};

use super::{
    Card, EthernetFrame, MacAddr, Network,
    address::{self, IpAddr, Ipv4Addr, SocketAddress},
    datagram, dhcp, discovery,
    firewall::Plan,
    links::Change,
    packet::{self, Content, Packet},
    socket::SocketError,
};
use crate::sync::spinlock::SpinLock;

const STEP: u64 = 10;
/// Data for each direction of the big transfers.
const AMOUNT: usize = 600_000;

/// A card that is only memory.
struct TestCard {
    mac: MacAddr,
    cable: Arc<SpinLock<Cable>>,
}

/// What is on its way to a card, and what it has sent.
#[derive(Default)]
struct Cable {
    incoming: VecDeque<EthernetFrame>,
    sent: VecDeque<EthernetFrame>,
    is_broken: bool,
}

impl Card for TestCard {
    fn mac(&self) -> MacAddr {
        self.mac
    }

    fn has_link(&self) -> bool {
        !self.cable.lock().is_broken
    }

    /// Like a real card, it has room for a limited number of frames.
    fn transmit(&mut self, frame: &EthernetFrame) -> bool {
        let sent = &mut self.cable.lock().sent;
        let has_room = sent.len() < 64;
        if has_room {
            sent.push_back(frame.clone());
        }
        has_room
    }

    fn receive(&mut self) -> Option<EthernetFrame> {
        self.cable.lock().incoming.pop_front()
    }

    fn has_interrupts(&self) -> bool {
        false
    }

    fn listen(&mut self, _is_wanted: bool) -> bool {
        !self.cable.lock().incoming.is_empty()
    }
}

fn address(number: u8) -> IpAddr {
    Ipv4Addr([10, 0, 2, number]).into()
}

/// Adds a card with an address to a network, and returns its other end.
fn plug_in(network: &mut Network, number: u8, settings: dhcp::Settings) -> Arc<SpinLock<Cable>> {
    let cable = Arc::new(SpinLock::new(Cable::default()));
    network.links.lock().add(Box::new(TestCard {
        mac: MacAddr([2, 0, 0, 0, 0, number]),
        cable: cable.clone(),
    }));
    let index = network.links.lock().len() - 1;
    network.links.lock().configure(index, Some(settings));
    cable
}

fn settings(number: u8) -> dhcp::Settings {
    dhcp::Settings {
        ip: Ipv4Addr([10, 0, 2, number]),
        mask: Ipv4Addr([255, 255, 255, 0]),
        gateway: None,
        names: [None; 3],
    }
}

/// What the wire does to one of so many frames, or nothing at 0.
#[derive(Clone, Copy, Default)]
struct Trouble {
    lost: u32,
    repeated: u32,
    delayed: u32,
}

struct Wire {
    ends: [Network; 2],
    cables: [Arc<SpinLock<Cable>>; 2],
    trouble: Trouble,
    late: Vec<(usize, EthernetFrame)>,
    random: u32,
    now: u64,
}

impl Wire {
    fn new(trouble: Trouble) -> Self {
        let mut ends = [Network::new(), Network::new()];
        let [first, second] = &mut ends;
        let cables = [
            plug_in(first, 1, settings(1)),
            plug_in(second, 2, settings(2)),
        ];
        Self {
            ends,
            cables,
            trouble,
            late: Vec::new(),
            random: 0x2545_f491,
            now: 1000,
        }
    }

    /// Always the same numbers, so that a failure can be repeated.
    fn happens(&mut self, one_of: u32) -> bool {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 17;
        self.random ^= self.random << 5;
        one_of > 0 && self.random % one_of == 0
    }

    fn step(&mut self) {
        self.now += STEP;
        for (to, frame) in core::mem::take(&mut self.late) {
            self.cables[to].lock().incoming.push_back(frame);
        }
        for from in [0, 1] {
            let to = 1 - from;
            let sent = core::mem::take(&mut self.cables[from].lock().sent);
            for frame in sent {
                if self.happens(self.trouble.lost) {
                    continue;
                }
                if self.happens(self.trouble.repeated) {
                    self.late.push((to, frame.clone()));
                }
                if self.happens(self.trouble.delayed) {
                    self.late.push((to, frame));
                } else {
                    self.cables[to].lock().incoming.push_back(frame);
                }
            }
        }
        for end in &mut self.ends {
            end.links.lock().at(0).interface.check_time(self.now);
            end.links.lock().check_time(self.now);
            end.tcp.lock().check_time(self.now);
            end.run(self.now);
        }
    }

    /// Steps until something happens, up to a time limit in seconds.
    fn wait(&mut self, seconds: u64, mut is_done: impl FnMut(&mut Self) -> bool) -> bool {
        let end = self.now + seconds * 1000;
        while !is_done(self) {
            if self.now >= end {
                return false;
            }
            self.step();
        }
        true
    }

    /// Connects the first end to a port of the second. Returns the sockets of both.
    fn connect(&mut self, port: u16) -> Option<(usize, usize)> {
        let listener = self.ends[1].tcp.lock().open(false, None).ok()?;
        let everywhere = SocketAddress::new(Ipv4Addr::NONE, port);
        self.ends[1].tcp.lock().bind(listener, everywhere).ok()?;
        self.ends[1].tcp.lock().listen(listener, 1).ok()?;
        let client = self.ends[0].tcp.lock().open(false, None).ok()?;
        let to = SocketAddress::new(address(2), port);
        self.ends[0]
            .tcp.lock()
            .connect(client, address(1), to, 1460)
            .ok()?;
        let mut server = None;
        self.wait(60, |wire| {
            server = server.or(wire.ends[1].tcp.lock().accept(listener).ok());
            server.is_some() && wire.ends[0].tcp.lock().connected(client).is_ok()
        });
        self.ends[1].tcp.lock().close(listener, self.now);
        Some((client, server?))
    }
}

fn pattern(position: usize) -> u8 {
    (position * 7 + position / 251) as u8
}

/// Sends a lot in both directions at once, and checks all of it.
fn transfer(trouble: Trouble) -> bool {
    let mut wire = Wire::new(trouble);
    let Some((client, server)) = wire.connect(80) else {
        return false;
    };
    let ids = [client, server];
    let mut written = [0; 2];
    let mut read = [0; 2];
    let mut has_ended = [false; 2];
    let mut is_right = true;
    let is_complete = wire.wait(1200, |wire| {
        for side in [0, 1] {
            let tcp = &mut wire.ends[side].tcp.lock();
            let id = ids[side];
            let len = (AMOUNT - written[side]).min(50_000);
            if len > 0 {
                let data: Vec<u8> = (written[side]..written[side] + len).map(pattern).collect();
                written[side] += tcp.write(id, &data).unwrap_or(0);
                if written[side] == AMOUNT {
                    is_right &= tcp.finish(id).is_ok();
                }
            }
            let mut buffer = [0; 4096];
            // One end reads slowly, so that the other one has to wait for it.
            for _ in 0..if side == 0 { 40 } else { 5 } {
                match tcp.read(id, &mut buffer, false) {
                    Ok(0) => {
                        has_ended[side] = true;
                        break;
                    }
                    Ok(count) => {
                        let mut bytes = buffer[..count].iter().zip(read[side]..);
                        is_right &= bytes.all(|(byte, position)| *byte == pattern(position));
                        read[side] += count;
                    }
                    Err(SocketError::WouldBlock) => break,
                    Err(_) => return true,
                }
            }
        }
        has_ended == [true; 2]
    });
    for side in [0, 1] {
        wire.ends[side].tcp.lock().close(ids[side], wire.now);
    }
    // After a while nothing is left of the connection.
    let is_forgotten = wire.wait(1200, |wire| {
        wire.ends.iter().all(|end| end.tcp.lock().count() == 0)
    });
    is_right && is_complete && read == [AMOUNT; 2] && is_forgotten
}

/// Attempts to connect that cannot work.
fn refusals() -> bool {
    let mut wire = Wire::new(Trouble::default());
    let mut result = |to: SocketAddress| {
        let id = wire.ends[0].tcp.lock().open(false, None).ok()?;
        wire.ends[0].tcp.lock().connect(id, address(1), to, 1460).ok()?;
        let mut result = Err(SocketError::WouldBlock);
        wire.wait(200, |wire| {
            result = wire.ends[0].tcp.lock().connected(id);
            result != Err(SocketError::WouldBlock)
        });
        wire.ends[0].tcp.lock().close(id, wire.now);
        Some((result, wire.now))
    };
    let start = 1000;
    let closed = result(SocketAddress::new(address(2), 81));
    let nobody = result(SocketAddress::new(address(3), 80));
    let is_quick = |time: u64| time < start + 10_000;
    matches!(closed, Some((Err(SocketError::Refused), time)) if is_quick(time))
        && matches!(nobody, Some((Err(SocketError::Unreachable), time)) if is_quick(time))
}

/// A firewall lets some in, and says no or nothing to the others.
fn protection() -> bool {
    let mut wire = Wire::new(Trouble::default());
    let Some(plan) = Plan::parse("default deny\nallow tcp 80\nreject tcp 81") else {
        return false;
    };
    wire.ends[1].firewall.lock().change(plan);
    let is_let_in = wire.connect(80).is_some();
    let mut result = |port| {
        let to = SocketAddress::new(address(2), port);
        let id = wire.ends[0].tcp.lock().open(false, None).ok()?;
        wire.ends[0].tcp.lock().connect(id, address(1), to, 1460).ok()?;
        let mut result = Err(SocketError::WouldBlock);
        wire.wait(10, |wire| {
            result = wire.ends[0].tcp.lock().connected(id);
            result != Err(SocketError::WouldBlock)
        });
        Some(result)
    };
    let hears_no = result(81) == Some(Err(SocketError::Refused));
    let hears_nothing = result(82) == Some(Err(SocketError::WouldBlock));
    // What it begins itself works.
    wire.ends.swap(0, 1);
    wire.cables.swap(0, 1);
    let Ok(id) = wire.ends[0].tcp.lock().open(false, None) else {
        return false;
    };
    let to = SocketAddress::new(address(1), 9);
    let has_begun = wire.ends[0].tcp.lock().connect(id, address(2), to, 1460).is_ok();
    let is_answered = wire.wait(10, |wire| {
        wire.ends[0].tcp.lock().connected(id) == Err(SocketError::Refused)
    });
    is_let_in && hears_no && hears_nothing && has_begun && is_answered
}

/// The other end disappears in the middle of a connection.
fn silence() -> bool {
    let mut wire = Wire::new(Trouble::default());
    let Some((client, _)) = wire.connect(80) else {
        return false;
    };
    wire.trouble.lost = 1;
    let has_written = wire.ends[0].tcp.lock().write(client, b"anybody there?") == Ok(14);
    let mut result = Ok(0);
    wire.wait(3600, |wire| {
        result = wire.ends[0].tcp.lock().read(client, &mut [0; 8], false);
        result != Err(SocketError::WouldBlock)
    });
    has_written && result == Err(SocketError::TimedOut)
}

/// A computer that asks for an address, answers `ping`, and ignores what is not for it.
fn packets() -> bool {
    let mut wire = Wire::new(Trouble::default());
    let ends = &mut wire.ends;
    let Ok(ping) = ends[0].datagrams.lock().open(datagram::Kind::RawIcmp, false, None) else {
        return false;
    };
    let mut request = Vec::from([8, 0, 0, 0, 0, 7, 0, 1]);
    let sum = packet::checksum(&[&request]);
    request[2..4].copy_from_slice(&sum.to_be_bytes());
    let packet = |from, content| Packet {
        from,
        to: address(2),
        hops: 9,
        class: 0,
        content,
    };
    ends[0]
        .links.lock()
        .send(packet(address(1), Content::Icmp(request)), 1000);
    let has_answer = wire.wait(1, |wire| {
        let answer =
            |message: &datagram::Message| message.from.ip == address(2) && message.payload[20] == 0;
        wire.ends[0].datagrams.lock().read(ping, false, answer) == Ok(true)
    });
    // One knows the address from the answer, and the other one from the request.
    let have_learned = wire
        .ends
        .iter_mut()
        .all(|end| end.links.lock().at(0).interface.neighbor_count() == 1);

    let local = SocketAddress::new(Ipv4Addr::NONE, 53);
    let Ok(server) = wire.ends[1]
        .datagrams.lock()
        .open(datagram::Kind::Udp, false, None)
    else {
        return false;
    };
    let has_port = wire.ends[1].datagrams.lock().bind(server, local).is_ok();
    // Nobody outside can pretend to be this computer itself.
    let mut arrives = |from| {
        let content = Content::Udp {
            from: 1,
            to: 53,
            payload: Vec::from(*b"name?"),
        };
        wire.ends[0].links.lock().send(packet(from, content), 1000);
        wire.wait(1, |wire| {
            let text = wire.ends[1]
                .datagrams.lock()
                .read(server, false, |message| message.payload == b"name?");
            text == Ok(true)
        })
    };
    let is_careful =
        arrives(address(1)) && !arrives(Ipv4Addr::LOOPBACK.into()) && !arrives(address(2));
    has_answer && have_learned && has_port && is_careful
}

/// Which of several cards a packet takes.
fn routes() -> bool {
    let mut network = Network::new();
    let router = |number| Some(Ipv4Addr([10, 0, 2, number]));
    let with_router = |number| dhcp::Settings {
        gateway: router(200 + number),
        ..settings(number)
    };
    // The first and the second card are on the same network, and the third is elsewhere.
    let first = plug_in(&mut network, 1, with_router(1));
    let second = plug_in(&mut network, 2, with_router(2));
    let far = dhcp::Settings {
        ip: Ipv4Addr([192, 168, 7, 3]),
        ..settings(3)
    };
    let third = plug_in(&mut network, 3, far);
    let names: Vec<_> = network.links.lock().iter().map(|link| link.name()).collect();
    let near = address(50);
    let away = IpAddr::V4(Ipv4Addr([8, 8, 8, 8]));
    let far_ip = IpAddr::V4(far.ip);
    let source = |network: &Network, to| network.links.lock().source_for(to);
    let is_right = names == ["eth0", "eth1", "eth2"]
        && source(&network, near) == Some(address(1))
        && source(&network, away) == Some(address(1))
        && source(&network, Ipv4Addr([192, 168, 7, 9]).into()) == Some(far_ip)
        && source(&network, far_ip) == Some(far_ip)
        && [address(1), address(2), far_ip]
            .iter()
            .all(|ip| network.links.lock().is_own(*ip));

    // An answer leaves through the card that has its address.
    let leaves_through = |from, to| {
        let content = Content::Icmp(Vec::from([0; 8]));
        let packet = Packet {
            from,
            to,
            hops: 9,
            class: 0,
            content,
        };
        network.links.lock().send(packet, 1000);
        [&first, &second, &third].map(|cable| {
            let sent = core::mem::take(&mut cable.lock().sent);
            !sent.is_empty()
        })
    };
    let is_direct = leaves_through(address(2), near) == [false, true, false]
        && leaves_through(address(2), away) == [false, true, false]
        && leaves_through(far_ip, address(51)) == [true, false, false]
        // A packet to this computer does not leave it.
        && leaves_through(address(2), far_ip) == [false; 3];

    // Without its cable, a card is not used.
    first.lock().is_broken = true;
    network.links.lock().at(0).interface.check_link();
    let has_moved =
        source(&network, near) == Some(address(2)) && source(&network, away) == Some(address(2));
    second.lock().is_broken = true;
    network.links.lock().at(1).interface.check_link();
    let is_last_choice = source(&network, away) == Some(address(1));
    is_right && is_direct && has_moved && is_last_choice
}

/// An address of the network with IPv6 in these tests.
fn v6(number: u16) -> IpAddr {
    let mut bytes = [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    bytes[14..].copy_from_slice(&number.to_be_bytes());
    address::Ipv6Addr(bytes).into()
}

/// Whether a card has an address that is ready.
fn has(network: &mut Network, ip: IpAddr) -> bool {
    network.links.lock().at(0).interface.has(ip)
}

/// Two computers find each other, notice when they want the same address, and send more than fits
/// in one packet.
fn neighbors_v6() -> bool {
    let mut wire = Wire::new(Trouble::default());
    for (end, number) in wire.ends.iter_mut().zip([1, 2]) {
        if end
            .links.lock()
            .change("eth0", Change::Add(v6(number), 64))
            .is_err()
        {
            return false;
        }
    }
    // Nobody may use an address before the others had time to complain.
    let waits = !has(&mut wire.ends[0], v6(1));
    let are_ready = wire.wait(10, |wire| {
        has(&mut wire.ends[0], v6(1)) && has(&mut wire.ends[1], v6(2))
    });
    let is_added = wire.ends[1]
        .links.lock()
        .change("eth0", Change::Add(v6(1), 64))
        .is_ok();
    wire.wait(10, |_| false);
    let has_local = wire.ends[0].links.lock().at(0).interface.link_local().is_some();
    let is_refused = !has(&mut wire.ends[1], v6(1)) && has(&mut wire.ends[0], v6(1));

    let Ok(server) = wire.ends[1].datagrams.lock().open(datagram::Kind::Udp, true, None) else {
        return false;
    };
    let place = SocketAddress::new(address::Ipv6Addr::NONE, 53);
    let has_port = wire.ends[1].datagrams.lock().bind(server, place).is_ok();
    let mut arrives = |from: IpAddr, to: IpAddr, len: usize| {
        let payload: Vec<u8> = (0..len).map(pattern).collect();
        let content = Content::Udp {
            from: 1,
            to: 53,
            payload: payload.clone(),
        };
        let now = wire.now;
        wire.ends[0].links.lock().send(Packet::new(from, to, content), now);
        wire.wait(2, |wire| {
            let is_same =
                |message: &datagram::Message| message.payload == payload && message.from.ip == from;
            wire.ends[1].datagrams.lock().read(server, false, is_same) == Ok(true)
        })
    };
    let is_whole = [1, 1452, 1453, 9000, 65_507]
        .iter()
        .all(|len| arrives(v6(1), v6(2), *len) && arrives(address(1), address(2), *len));
    let results = [
        waits, are_ready, has_local, is_added, is_refused, has_port, is_whole,
    ];
    results == [true; 7]
}

/// A stream with IPv6, and the same with a program that only knows IPv6 but gets a connection of
/// IPv4. In the middle, a router says that less fits.
fn streams_v6() -> bool {
    let mut wire = Wire::new(Trouble::default());
    for (end, number) in wire.ends.iter_mut().zip([1, 2]) {
        if end
            .links.lock()
            .change("eth0", Change::Add(v6(number), 64))
            .is_err()
        {
            return false;
        }
    }
    wire.wait(10, |wire| {
        has(&mut wire.ends[0], v6(1)) && has(&mut wire.ends[1], v6(2))
    });
    let connect = |wire: &mut Wire, from: IpAddr, to: IpAddr, port: u16| {
        let mut tcp = wire.ends[1].tcp.lock();
        let listener = tcp.open(true, None).ok()?;
        tcp.bind(listener, SocketAddress::new(address::Ipv6Addr::NONE, port))
            .ok()?;
        tcp.listen(listener, 1).ok()?;
        drop(tcp);
        let mut tcp = wire.ends[0].tcp.lock();
        let client = tcp.open(true, None).ok()?;
        tcp.connect(client, from, SocketAddress::new(to, port), 1440)
            .ok()?;
        drop(tcp);
        let mut server = None;
        wire.wait(5, |wire| {
            server = server.or(wire.ends[1].tcp.lock().accept(listener).ok());
            server.is_some() && wire.ends[0].tcp.lock().connected(client).is_ok()
        });
        wire.ends[1].tcp.lock().close(listener, wire.now);
        Some((client, server?))
    };
    let old_kind = connect(&mut wire, address(1), address(2), 80);
    let Some((client, server)) = connect(&mut wire, v6(1), v6(2), 81) else {
        return false;
    };
    let data: Vec<u8> = (0..20_000).map(pattern).collect();
    let is_written = wire.ends[0].tcp.lock().write(client, &data) == Ok(data.len());
    let now = wire.now;
    wire.ends[0].run(now);
    // The first segments are under way, and this router has thrown them away.
    let first = wire.cables[0].lock().sent.pop_front();
    let Some(quoted) = first else {
        return false;
    };
    wire.cables[0].lock().sent.clear();
    let mut message = Vec::from([2, 0, 0, 0, 0, 0, 5, 0]);
    message.extend(&quoted.payload[..200]);
    let packet = Packet::new(v6(9), v6(1), Content::Icmp(message));
    for payload in packet.to_bytes(1, packet::MTU) {
        wire.cables[0].lock().incoming.push_back(EthernetFrame {
            dst: MacAddr([2, 0, 0, 0, 0, 1]),
            src: MacAddr([2, 0, 0, 0, 0, 9]),
            ethertype: 0x86dd,
            payload,
        });
    }
    let mut largest = 0;
    let mut got = Vec::new();
    let is_complete = wire.wait(20, |wire| {
        for frame in &wire.cables[0].lock().sent {
            largest = largest.max(frame.payload.len());
        }
        let mut buffer = [0; 4096];
        while let Ok(count) = wire.ends[1].tcp.lock().read(server, &mut buffer, false)
            && count > 0
        {
            got.extend_from_slice(&buffer[..count]);
        }
        got.len() == data.len()
    });
    old_kind.is_some() && is_written && is_complete && got == data && largest == 1280
}

/// A router says which network this is, and another time that it is over.
fn automatic_v6() -> bool {
    let mut wire = Wire::new(Trouble::default());
    wire.ends[0].links.lock().set_secret([7; 32]);
    let router = |lifetime: u16, valid: u32| {
        let mut message = Vec::from([134, 0, 0, 0, 64, 0]);
        message.extend(lifetime.to_be_bytes());
        message.extend([0; 8]);
        // The network: `2001:db8::/64`, for addresses that everybody makes for themselves.
        message.extend([3, 4, 64, 0xc0]);
        message.extend(valid.to_be_bytes());
        message.extend(valid.to_be_bytes());
        message.extend([0; 4]);
        message.extend([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        // Who looks up names, and the largest packet.
        message.extend([25, 3, 0, 0]);
        message.extend(u32::from(lifetime).to_be_bytes());
        message.extend([0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x53]);
        message.extend([5, 1, 0, 0, 0, 0, 5, 0xdc]);
        message
    };
    let own = address::Ipv6Addr([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    let hear = |wire: &mut Wire, hops: u8, message: Vec<u8>| {
        let packet = Packet {
            hops,
            ..Packet::new(
                own.into(),
                address::Ipv6Addr::ALL_NODES.into(),
                Content::Icmp(message),
            )
        };
        for payload in packet.to_bytes(1, packet::MTU) {
            wire.cables[0].lock().incoming.push_back(EthernetFrame {
                dst: MacAddr([0x33, 0x33, 0, 0, 0, 1]),
                src: MacAddr([2, 0, 0, 0, 0, 9]),
                ethertype: 0x86dd,
                payload,
            });
        }
        wire.wait(5, |_| false);
        let links = &wire.ends[0].links.lock();
        let away = address::Ipv6Addr([0x26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        (links.source_for(away.into()), links.way(None, away.into()))
    };
    // One that has passed a router is a lie.
    let (nothing, _) = hear(&mut wire, 254, router(1800, 86_400));
    let (source, way) = hear(&mut wire, discovery::HOPS, router(1800, 86_400));
    let is_near = |ip: IpAddr| {
        address::Block {
            address: v6(0),
            prefix: 64,
        }
        .has(ip)
    };
    let names = wire.ends[0].links.lock().at(0).names().to_vec();
    let has_names = names.iter().map(|name| name.ip).eq([v6(0x53)]);
    let is_through = way.is_some_and(|way| way.hop.outside() == own.into());
    let (after, _) = hear(&mut wire, discovery::HOPS, router(0, 86_400));
    nothing.is_none()
        && source.is_some_and(is_near)
        && is_through
        && has_names
        && after.is_none()
        && wire.ends[0].links.lock().at(0).names().is_empty()
        && source.is_some_and(|ip| has(&mut wire.ends[0], ip))
}

pub fn run() {
    let perfect = Trouble::default();
    let bad = Trouble {
        lost: 25,
        repeated: 40,
        delayed: 10,
    };
    let checks: [(&str, fn() -> bool); 8] = [
        ("packets", packets),
        ("several cards", routes),
        ("refused connections", refusals),
        ("a firewall", protection),
        ("a silent end", silence),
        ("neighbors with IPv6", neighbors_v6),
        ("streams with IPv6", streams_v6),
        ("a router with IPv6", automatic_v6),
    ];
    let failed = checks.iter().filter(|(_, check)| !check());
    let failed: Vec<_> = failed.map(|(name, _)| *name).collect();
    assert!(failed.is_empty(), "network tests failed: {failed:?}");
    assert!(transfer(perfect), "network test failed: a transfer");
    assert!(transfer(bad), "network test failed: a transfer with losses");
    crate::println!("Networking self-test passed: ARP, IPv6, ICMP, UDP, TCP with losses.");
}
