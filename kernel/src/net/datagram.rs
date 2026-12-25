//! Sockets for single messages: UDP, and ICMP. Those that only `ping` are for everybody, and
//! the kernel chooses the number of their questions, which it keeps like a port. The raw ones
//! get all ICMP messages.

use crate::security::sandbox::{self, SandboxId};
use alloc::{collections::VecDeque, vec::Vec};

use super::{
    ICMP_ECHO_REPLY, Ipv4Addr, SocketAddress,
    interface::{Packet, USUAL_HOPS},
    socket::SocketError,
    unused_port,
};
use crate::{
    fs::PollReady,
    sched::{self, Event},
};

/// What the messages that a socket has not read yet may use.
const CAPACITY: usize = 256 * 1024;
/// What a message counts besides its data, so that empty ones cannot use up the memory.
const MESSAGE_COST: usize = 128;

type Result<T> = core::result::Result<T, SocketError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Udp,
    Ping,
    RawIcmp,
}

pub struct Message {
    pub from: SocketAddress,
    /// How many more routers it could have passed.
    pub hops: u8,
    pub payload: Vec<u8>,
}

struct Socket {
    kind: Kind,
    /// Without an address it is for all, and port 0 means that it has none yet.
    local: SocketAddress,
    /// The only one to receive from, and the usual one to send to.
    remote: Option<SocketAddress>,
    inbox: VecDeque<Message>,
    used: usize,
    can_share: bool,
    /// The user whose sockets may all have the same port, if this one takes part in that.
    team: Option<u32>,
    /// How many routers its messages may pass.
    hops: u8,
    /// Whether the program wants to know this of the messages that it receives.
    tells_hops: bool,
    event: Event,
    /// Where the program is that opened it.
    sandbox: Option<SandboxId>,
}

impl Socket {
    fn accepts(&self, from: SocketAddress, to: SocketAddress) -> bool {
        self.local.overlaps(to) && self.remote.is_none_or(|remote| remote == from)
    }

    fn receive(&mut self, from: SocketAddress, hops: u8, payload: &[u8]) {
        let cost = MESSAGE_COST + payload.len();
        // Too many are lost, as everybody who uses UDP has to expect.
        if self.used + cost <= CAPACITY && self.inbox.try_reserve(1).is_ok() {
            self.used += cost;
            self.inbox.push_back(Message {
                from,
                hops,
                payload: Vec::from(payload),
            });
            sched::notify(self.event);
        }
    }
}

pub struct Datagrams {
    sockets: Vec<Option<Socket>>,
}

impl Datagrams {
    pub const fn new() -> Self {
        Self {
            sockets: Vec::new(),
        }
    }

    pub fn open(&mut self, kind: Kind, sandbox: Option<SandboxId>) -> Result<usize> {
        let id = match self.sockets.iter().position(Option::is_none) {
            Some(id) => id,
            None => {
                self.sockets
                    .try_reserve(1)
                    .map_err(|_| SocketError::OutOfMemory)?;
                self.sockets.push(None);
                self.sockets.len() - 1
            }
        };
        self.sockets[id] = Some(Socket {
            kind,
            local: SocketAddress::NONE,
            remote: None,
            inbox: VecDeque::new(),
            used: 0,
            can_share: false,
            team: None,
            hops: USUAL_HOPS,
            tells_hops: false,
            event: Event::Special(crate::fs::special::new_id()),
            sandbox,
        });
        Ok(id)
    }

    pub fn close(&mut self, id: usize) {
        if let Some(socket) = self.sockets.get_mut(id) {
            *socket = None;
        }
    }

    /// The number and both ends of every UDP socket that has a port.
    pub fn list(&self) -> Vec<(usize, SocketAddress, Option<SocketAddress>)> {
        let sockets = self.sockets.iter().enumerate();
        sockets
            .filter_map(|(id, socket)| Some((id, socket.as_ref()?)))
            .filter(|(_, socket)| matches!(socket.kind, Kind::Udp) && socket.local.port != 0)
            .map(|(id, socket)| (id, socket.local, socket.remote))
            .collect()
    }

    pub fn count(&self) -> usize {
        self.sockets.iter().flatten().count()
    }

    fn get(&self, id: usize) -> Result<&Socket> {
        let socket = self.sockets.get(id).and_then(Option::as_ref);
        socket.ok_or(SocketError::Invalid)
    }

    fn get_mut(&mut self, id: usize) -> Result<&mut Socket> {
        let socket = self.sockets.get_mut(id).and_then(Option::as_mut);
        socket.ok_or(SocketError::Invalid)
    }

    pub fn event(&self, id: usize) -> Result<Event> {
        Ok(self.get(id)?.event)
    }

    pub fn local(&self, id: usize) -> Result<SocketAddress> {
        Ok(self.get(id)?.local)
    }

    pub fn remote(&self, id: usize) -> Result<Option<SocketAddress>> {
        Ok(self.get(id)?.remote)
    }

    pub fn set_shared(&mut self, id: usize, can_share: bool) -> Result<()> {
        self.get_mut(id)?.can_share = can_share;
        Ok(())
    }

    pub fn is_shared(&self, id: usize) -> Result<bool> {
        Ok(self.get(id)?.can_share)
    }

    /// How many routers the messages of a socket may pass.
    pub fn hops(&self, id: usize) -> Result<u8> {
        Ok(self.get(id)?.hops)
    }

    pub fn set_hops(&mut self, id: usize, hops: u8) -> Result<()> {
        self.get_mut(id)?.hops = hops;
        Ok(())
    }

    pub fn tells_hops(&self, id: usize) -> Result<bool> {
        Ok(self.get(id)?.tells_hops)
    }

    pub fn set_tells_hops(&mut self, id: usize, tells_hops: bool) -> Result<()> {
        self.get_mut(id)?.tells_hops = tells_hops;
        Ok(())
    }

    pub fn set_team(&mut self, id: usize, owner: Option<u32>) -> Result<()> {
        self.get_mut(id)?.team = owner;
        Ok(())
    }

    pub fn has_team(&self, id: usize) -> Result<bool> {
        Ok(self.get(id)?.team.is_some())
    }

    /// Whether another socket keeps this one from using an address. Only one that the program has
    /// chosen can be shared.
    fn is_taken(&self, own: usize, address: SocketAddress, is_chosen: bool) -> bool {
        let (can_share, team) = match self.get(own) {
            Ok(socket) if is_chosen => (socket.can_share, socket.team),
            _ => (false, None),
        };
        let kind = self.get(own).map(|socket| socket.kind);
        let sandbox = self.get(own).map(|socket| socket.sandbox);
        let sockets = self.sockets.iter().enumerate();
        sockets.filter(|(id, _)| *id != own).any(|(_, other)| {
            other.as_ref().is_some_and(|other| {
                Ok(other.kind) == kind
                    && other.local.port == address.port
                    && other.local.overlaps(address)
                    && (team.is_none() || other.team != team)
                    && !(can_share && other.can_share && sandbox == Ok(other.sandbox))
            })
        })
    }

    pub fn bind(&mut self, id: usize, mut address: SocketAddress) -> Result<()> {
        let socket = self.get(id)?;
        if socket.kind == Kind::RawIcmp {
            address.port = 0;
        } else if socket.local.port != 0 {
            return Err(SocketError::Invalid);
        } else if address.port == 0 {
            let is_used = |port| self.is_taken(id, SocketAddress { port, ..address }, false);
            address.port = unused_port(is_used).ok_or(SocketError::AddressInUse)?;
        } else if self.is_taken(id, address, true) {
            return Err(SocketError::AddressInUse);
        }
        self.get_mut(id)?.local = address;
        Ok(())
    }

    /// Chooses the other end. `source` is the address of this computer that reaches it.
    pub fn connect(
        &mut self,
        id: usize,
        source: Ipv4Addr,
        mut remote: SocketAddress,
    ) -> Result<()> {
        self.ensure_port(id)?;
        let socket = self.get_mut(id)?;
        if socket.kind != Kind::Udp {
            remote.port = 0;
        }
        if socket.local.ip.is_unspecified() || socket.remote.is_some() {
            socket.local.ip = source;
        }
        socket.remote = Some(remote);
        Ok(())
    }

    /// Without a port of its own, a socket gets one when it first needs it.
    pub fn ensure_port(&mut self, id: usize) -> Result<()> {
        let socket = self.get(id)?;
        if socket.kind != Kind::RawIcmp && socket.local.port == 0 {
            self.bind(id, socket.local)?;
        }
        Ok(())
    }

    /// Takes the next message, or shows it to `read`.
    pub fn read<T>(
        &mut self,
        id: usize,
        peeks: bool,
        read: impl FnOnce(&Message) -> T,
    ) -> Result<T> {
        let socket = self.get_mut(id)?;
        let message = socket.inbox.front().ok_or(SocketError::WouldBlock)?;
        let result = read(message);
        if !peeks {
            socket.used -= MESSAGE_COST + message.payload.len();
            socket.inbox.pop_front();
        }
        Ok(result)
    }

    /// The size of the next message.
    pub fn readable_bytes(&self, id: usize) -> usize {
        let next = self.get(id).ok().and_then(|socket| socket.inbox.front());
        next.map_or(0, |message| message.payload.len())
    }

    pub fn poll(&self, id: usize) -> PollReady {
        PollReady {
            read: self.get(id).is_ok_and(|socket| !socket.inbox.is_empty()),
            write: true,
            ..PollReady::default()
        }
    }

    /// Gives a UDP message to the socket that fits best, or to all if it is for all.
    /// `is_local` says that it comes from this computer.
    pub fn receive_udp(
        &mut self,
        from: SocketAddress,
        to: SocketAddress,
        is_for_all: bool,
        is_local: bool,
        hops: u8,
        payload: &[u8],
    ) {
        let senders: Vec<_> = self
            .sockets
            .iter()
            .flatten()
            .filter(|socket| is_local && socket.kind == Kind::Udp && socket.local.overlaps(from))
            .map(|socket| socket.sandbox)
            .collect();
        let is_allowed = |own| match is_local {
            true => senders.iter().all(|sender| sandbox::reaches(*sender, own)),
            false => !sandbox::is_offline(own),
        };
        let fitting = self
            .sockets
            .iter_mut()
            .enumerate()
            .filter_map(|(id, socket)| Some((id, socket.as_mut()?)))
            .filter(|(_, socket)| socket.kind == Kind::Udp && socket.local.port == to.port)
            .filter(|(_, socket)| is_allowed(socket.sandbox));
        if is_for_all {
            for (_, socket) in fitting {
                if socket.remote.is_none_or(|remote| remote == from) {
                    socket.receive(from, hops, payload);
                }
            }
            return;
        }
        let best = fitting
            .filter(|(_, socket)| socket.accepts(from, to))
            .max_by_key(|(id, socket)| {
                let is_exact = !socket.local.ip.is_unspecified();
                // Those of a team are chosen by who sends.
                (socket.remote.is_some(), is_exact, super::turn(*id, from))
            });
        if let Some((_, socket)) = best {
            socket.receive(from, hops, payload);
        }
    }

    pub fn receive_icmp(&mut self, packet: &Packet, message: &[u8]) {
        let from = SocketAddress {
            ip: packet.from,
            port: 0,
        };
        // Kind, code, checksum, and the number that the question had.
        let answered = match *message {
            [ICMP_ECHO_REPLY, 0, _, _, high, low, ..] => Some(u16::from_be_bytes([high, low])),
            _ => None,
        };
        for socket in self.sockets.iter_mut().flatten() {
            let to = SocketAddress {
                ip: packet.to,
                port: socket.local.port,
            };
            if !socket.accepts(from, to) {
                continue;
            }
            match socket.kind {
                Kind::Ping if answered == Some(to.port) => {
                    socket.receive(from, packet.hops, message)
                }
                Kind::RawIcmp => socket.receive(from, packet.hops, &packet.raw_icmp(message)),
                _ => {}
            }
        }
    }
}
