//! All TCP sockets of this computer, and which segment belongs to which.
//!
//! A socket is a number here. It stays valid until `close`; what the connection still
//! has to do after that, it does alone.

mod connection;
pub mod segment;

use crate::security::sandbox::{self, SandboxId};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};

use self::{
    connection::Connection,
    segment::{Segment, Seq},
};
use super::{
    address::{IpAddr, Place, SocketAddress},
    counters::TCP,
    random_u32,
    socket::SocketError,
    unused_port,
};
use crate::{
    fs::PollReady,
    sched::{self, Event},
};

/// What a segment has in front of its payload.
pub const HEADER: usize = 20;
/// Most connections that wait for `accept`.
const MAX_BACKLOG: usize = 1024;
/// Most connections of a listener whose other end has not answered yet. If somebody
/// asks for many and never answers, the oldest make room.
const MAX_OPENING: usize = 256;
/// Most refusals to send at once.
const MAX_REFUSALS: usize = 64;

type Result<T> = core::result::Result<T, SocketError>;

/// Both ends of a connection.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Route {
    pub local: SocketAddress,
    pub remote: SocketAddress,
}

struct Listener {
    backlog: usize,
    /// Connections that a program can accept.
    ready: VecDeque<usize>,
    opening: VecDeque<usize>,
}

enum Role {
    Idle,
    Listener(Listener),
    Connection(Box<Connection>),
}

struct Socket {
    /// Without an address it is for all, and port 0 means that it has none yet.
    local: SocketAddress,
    /// The program speaks of addresses of IPv6. Those of IPv4 are among them, unless it does not
    /// want that.
    is_v6: bool,
    is_v6_only: bool,
    remote: SocketAddress,
    role: Role,
    event: Event,
    /// A program asked for a port that a former connection may still use.
    can_share: bool,
    /// The user whose sockets may all have the same port, if this one takes part in that.
    team: Option<u32>,
    is_prompt: bool,
    /// The listener whose `accept` has not taken it yet.
    listener: Option<usize>,
    is_queued: bool,
    /// Where the program is that opened it.
    sandbox: Option<SandboxId>,
}

impl Socket {
    fn new(role: Role) -> Self {
        Self {
            local: SocketAddress::NONE,
            is_v6: false,
            is_v6_only: false,
            remote: SocketAddress::NONE,
            role,
            event: Event::Special(crate::fs::special::new_id()),
            can_share: false,
            team: None,
            is_prompt: false,
            listener: None,
            is_queued: false,
            sandbox: None,
        }
    }

    fn place(&self) -> Place {
        Place {
            address: self.local,
            is_v6_only: self.is_v6_only,
        }
    }

    fn route(&self) -> Route {
        Route {
            local: self.local,
            remote: self.remote,
        }
    }

    fn connection(&self) -> Option<&Connection> {
        match &self.role {
            Role::Connection(connection) => Some(connection),
            _ => None,
        }
    }

    fn connection_mut(&mut self) -> Option<&mut Connection> {
        match &mut self.role {
            Role::Connection(connection) => Some(connection),
            _ => None,
        }
    }
}

pub struct TcpStack {
    sockets: Vec<Option<Socket>>,
    routes: BTreeMap<Route, usize>,
    /// Connections that may have something to send.
    queue: VecDeque<usize>,
    /// Answers to segments that belong to no connection.
    refusals: Vec<(Route, Segment)>,
    /// When something is due in a connection, or earlier.
    next_at: Option<u64>,
}

impl TcpStack {
    pub const fn new() -> Self {
        Self {
            sockets: Vec::new(),
            routes: BTreeMap::new(),
            queue: VecDeque::new(),
            refusals: Vec::new(),
            next_at: None,
        }
    }

    fn add(&mut self, socket: Socket) -> Result<usize> {
        if let Some(id) = self.sockets.iter().position(Option::is_none) {
            self.sockets[id] = Some(socket);
            return Ok(id);
        }
        self.sockets
            .try_reserve(1)
            .map_err(|_| SocketError::OutOfMemory)?;
        self.sockets.push(Some(socket));
        Ok(self.sockets.len() - 1)
    }

    fn get(&self, id: usize) -> Result<&Socket> {
        let socket = self.sockets.get(id).and_then(Option::as_ref);
        socket.ok_or(SocketError::Invalid)
    }

    fn get_mut(&mut self, id: usize) -> Result<&mut Socket> {
        let socket = self.sockets.get_mut(id).and_then(Option::as_mut);
        socket.ok_or(SocketError::Invalid)
    }

    fn all(&self) -> impl Iterator<Item = (usize, &Socket)> {
        let sockets = self.sockets.iter().enumerate();
        sockets.filter_map(|(id, socket)| Some((id, socket.as_ref()?)))
    }

    /// Makes `transmit` look at a connection.
    fn enqueue(&mut self, id: usize) {
        if let Ok(socket) = self.get_mut(id)
            && !socket.is_queued
        {
            socket.is_queued = true;
            self.queue.push_back(id);
        }
    }

    // What programs do

    pub fn open(&mut self, is_v6: bool, sandbox: Option<SandboxId>) -> Result<usize> {
        self.add(Socket {
            local: match is_v6 {
                true => SocketAddress::NONE_V6,
                false => SocketAddress::NONE,
            },
            is_v6,
            sandbox,
            ..Socket::new(Role::Idle)
        })
    }

    pub fn event(&self, id: usize) -> Result<Event> {
        Ok(self.get(id)?.event)
    }

    pub fn local(&self, id: usize) -> Result<SocketAddress> {
        Ok(self.get(id)?.local)
    }

    pub fn remote(&self, id: usize) -> Result<Option<SocketAddress>> {
        let socket = self.get(id)?;
        let is_open = socket.connection().is_some_and(Connection::is_open);
        Ok(is_open.then_some(socket.remote))
    }

    pub fn is_v6(&self, id: usize) -> bool {
        self.get(id).is_ok_and(|socket| socket.is_v6)
    }

    pub fn is_v6_only(&self, id: usize) -> bool {
        self.get(id).is_ok_and(|socket| socket.is_v6_only)
    }

    /// Whether `::` is without the addresses of IPv4. This has to be clear before the socket has a
    /// port.
    pub fn set_v6_only(&mut self, id: usize, is_v6_only: bool) -> Result<()> {
        let socket = self.get_mut(id)?;
        if socket.local.port != 0 || !socket.is_v6 {
            return Err(SocketError::Invalid);
        }
        socket.is_v6_only = is_v6_only;
        Ok(())
    }

    pub fn is_listening(&self, id: usize) -> bool {
        matches!(
            self.get(id),
            Ok(Socket {
                role: Role::Listener(_),
                ..
            })
        )
    }

    pub fn set_shared(&mut self, id: usize, can_share: bool) -> Result<()> {
        self.get_mut(id)?.can_share = can_share;
        Ok(())
    }

    pub fn is_shared(&self, id: usize) -> Result<bool> {
        Ok(self.get(id)?.can_share)
    }

    pub fn set_team(&mut self, id: usize, owner: Option<u32>) -> Result<()> {
        self.get_mut(id)?.team = owner;
        Ok(())
    }

    pub fn has_team(&self, id: usize) -> Result<bool> {
        Ok(self.get(id)?.team.is_some())
    }

    pub fn set_prompt(&mut self, id: usize, is_prompt: bool) -> Result<()> {
        let socket = self.get_mut(id)?;
        socket.is_prompt = is_prompt;
        if let Some(connection) = socket.connection_mut() {
            connection.set_prompt(is_prompt);
            self.enqueue(id);
        }
        Ok(())
    }

    pub fn is_prompt(&self, id: usize) -> Result<bool> {
        Ok(self.get(id)?.is_prompt)
    }

    /// The sandbox whose ports a socket uses, if that has its own.
    fn network(&self, id: usize) -> Option<SandboxId> {
        sandbox::network(self.get(id).ok()?.sandbox)
    }

    /// Whether another socket keeps this one from using an address. Only one that the program has
    /// chosen can be shared.
    fn is_taken(&self, own: usize, address: SocketAddress, is_chosen: bool) -> bool {
        let network = self.network(own);
        let place = Place {
            address,
            is_v6_only: self.is_v6_only(own),
        };
        let (can_share, team) = match self.get(own) {
            Ok(socket) if is_chosen => (socket.can_share, socket.team),
            _ => (false, None),
        };
        self.all().any(|(id, other)| {
            let is_other = id != own
                && other.local.port == address.port
                && sandbox::network(other.sandbox) == network;
            is_other
                && other.place().overlaps(place)
                && (team.is_none() || other.team != team)
                && match &other.role {
                    Role::Idle => !(can_share && other.can_share),
                    Role::Listener(_) => true,
                    // One that has ended uses nothing any more.
                    Role::Connection(connection) => {
                        !can_share && connection.state() != connection::State::Closed
                    }
                }
        })
    }

    fn free_port(&self, own: usize, address: IpAddr) -> Result<u16> {
        unused_port(|port| self.is_taken(own, SocketAddress { ip: address, port }, false))
            .ok_or(SocketError::AddressInUse)
    }

    pub fn bind(&mut self, id: usize, mut address: SocketAddress) -> Result<()> {
        let socket = self.get(id)?;
        if socket.local.port != 0 || !matches!(socket.role, Role::Idle) {
            return Err(SocketError::Invalid);
        }
        if address.port == 0 {
            address.port = self.free_port(id, address.ip)?;
        } else if self.is_taken(id, address, true) {
            return Err(SocketError::AddressInUse);
        }
        self.get_mut(id)?.local = address;
        Ok(())
    }

    pub fn listen(&mut self, id: usize, backlog: usize) -> Result<()> {
        let backlog = backlog.clamp(1, MAX_BACKLOG);
        let socket = self.get_mut(id)?;
        match &mut socket.role {
            Role::Listener(listener) => {
                listener.backlog = backlog;
                return Ok(());
            }
            Role::Connection(_) => return Err(SocketError::Invalid),
            Role::Idle => {}
        }
        let mut local = socket.local;
        let place = socket.place();
        let team = socket.team;
        if local.port == 0 {
            local.port = self.free_port(id, local.ip)?;
        } else {
            // Two sockets may share an address, but only one of them can listen.
            let network = self.network(id);
            let mut others = self.all();
            let is_taken = others.any(|(other_id, other)| {
                other_id != id
                    && matches!(other.role, Role::Listener(_))
                    && other.local.port == local.port
                    && other.place().overlaps(place)
                    && (team.is_none() || other.team != team)
                    && sandbox::network(other.sandbox) == network
            });
            if is_taken {
                return Err(SocketError::AddressInUse);
            }
        }
        let socket = self.get_mut(id)?;
        socket.local = local;
        socket.role = Role::Listener(Listener {
            backlog,
            ready: VecDeque::new(),
            opening: VecDeque::new(),
        });
        Ok(())
    }

    /// Starts a connection. `source` is the address of this computer that reaches it, and `size` the
    /// largest payload that fits in one piece.
    pub fn connect(
        &mut self,
        id: usize,
        source: IpAddr,
        remote: SocketAddress,
        size: usize,
    ) -> Result<()> {
        let socket = self.get(id)?;
        match &socket.role {
            Role::Idle => {}
            Role::Listener(_) => return Err(SocketError::AlreadyConnected),
            Role::Connection(connection) if connection.is_opening() => {
                return Err(SocketError::InProgress);
            }
            Role::Connection(connection) if connection.was_open() => {
                return Err(SocketError::AlreadyConnected);
            }
            // The last attempt has failed.
            Role::Connection(_) => {}
        }
        let mut local = socket.local;
        if local.ip.is_unspecified() {
            local.ip = source;
        }
        let is_free = |port| {
            let route = Route {
                local: SocketAddress { port, ..local },
                remote,
            };
            !self.routes.contains_key(&route)
        };
        if local.port == 0 {
            let blocks = |port| {
                self.all().any(|(_, other)| {
                    other.local.port == port && !matches!(other.role, Role::Connection(_))
                })
            };
            local.port = unused_port(|port| !is_free(port) || blocks(port))
                .ok_or(SocketError::AddressInUse)?;
        } else if !is_free(local.port) {
            return Err(SocketError::AddressInUse);
        }
        let ports = (local.port, remote.port);
        let first = Seq(random_u32());
        let mut connection = Connection::open(ports, first, size);
        let socket = self.get_mut(id)?;
        connection.set_prompt(socket.is_prompt);
        socket.local = local;
        socket.remote = remote;
        socket.role = Role::Connection(Box::new(connection));
        let route = socket.route();
        self.routes.insert(route, id);
        self.enqueue(id);
        TCP.opened.note();
        Ok(())
    }

    /// How an attempt to connect goes: nothing while nobody has answered.
    pub fn connected(&mut self, id: usize) -> Result<()> {
        let Some(connection) = self.get_mut(id)?.connection_mut() else {
            return Err(SocketError::NotConnected);
        };
        if connection.was_open() {
            return Ok(());
        }
        if connection.is_opening() {
            return Err(SocketError::WouldBlock);
        }
        Err(connection.take_error().unwrap_or(SocketError::Refused))
    }

    /// Takes the next connection of a listener.
    pub fn accept(&mut self, id: usize) -> Result<usize> {
        let Role::Listener(listener) = &mut self.get_mut(id)?.role else {
            return Err(SocketError::Invalid);
        };
        let accepted = listener.ready.pop_front().ok_or(SocketError::WouldBlock)?;
        self.get_mut(accepted)?.listener = None;
        self.answer_next(id);
        Ok(accepted)
    }

    /// Answers the request that waits longest for room at a listener.
    fn answer_next(&mut self, id: usize) {
        let Some(listener) = self.listener_mut(id) else {
            return;
        };
        let opening: Vec<usize> = listener.opening.iter().copied().collect();
        for id in opening {
            if let Some(connection) = self.connection_mut(id)
                && connection.is_held()
            {
                connection.release();
                self.enqueue(id);
                return;
            }
        }
    }

    fn has_room(&mut self, id: usize) -> bool {
        self.listener_mut(id)
            .is_some_and(|listener| listener.ready.len() < listener.backlog)
    }

    pub fn write(&mut self, id: usize, data: &[u8]) -> Result<usize> {
        let connection = self.get_mut(id)?.connection_mut();
        let count = connection.ok_or(SocketError::Broken)?.write(data)?;
        self.enqueue(id);
        Ok(count)
    }

    pub fn read(&mut self, id: usize, output: &mut [u8], peeks: bool) -> Result<usize> {
        let connection = self.get_mut(id)?.connection_mut();
        let count = connection
            .ok_or(SocketError::NotConnected)?
            .read(output, peeks)?;
        // The other end may wait for room.
        self.enqueue(id);
        Ok(count)
    }

    /// Ends the direction to the other end.
    pub fn finish(&mut self, id: usize) -> Result<()> {
        match self.get_mut(id)?.connection_mut() {
            Some(connection) if connection.was_open() => connection.finish(),
            _ => return Err(SocketError::NotConnected),
        }
        self.enqueue(id);
        Ok(())
    }

    pub fn take_error(&mut self, id: usize) -> Option<SocketError> {
        self.get_mut(id).ok()?.connection_mut()?.take_error()
    }

    /// Nothing for a listener.
    pub fn readable_bytes(&self, id: usize) -> Option<usize> {
        match &self.get(id).ok()?.role {
            Role::Listener(_) => None,
            Role::Connection(connection) => Some(connection.readable_bytes()),
            _ => Some(0),
        }
    }

    pub fn poll(&self, id: usize) -> PollReady {
        match self.get(id).map(|socket| &socket.role) {
            Ok(Role::Listener(listener)) => PollReady {
                read: !listener.ready.is_empty(),
                ..PollReady::default()
            },
            Ok(Role::Connection(connection)) => PollReady {
                read: connection.is_readable(),
                write: connection.is_writable(),
                error: connection.has_error(),
                hangup: connection.has_ended(),
            },
            _ => PollReady {
                write: true,
                hangup: true,
                ..PollReady::default()
            },
        }
    }

    /// The program does not use a socket any more.
    pub fn close(&mut self, id: usize, now: u64) {
        let Ok(socket) = self.get_mut(id) else {
            return;
        };
        let waiting = match &mut socket.role {
            Role::Idle => {
                self.sockets[id] = None;
                return;
            }
            Role::Listener(listener) => {
                let ready = core::mem::take(&mut listener.ready);
                let opening = core::mem::take(&mut listener.opening);
                self.sockets[id] = None;
                ready.into_iter().chain(opening)
            }
            Role::Connection(connection) => {
                connection.close(now);
                self.enqueue(id);
                return;
            }
        };
        // Nobody will ever accept these.
        for id in waiting {
            self.give_up(id, now);
        }
    }

    /// Ends a connection at once, without its remaining output.
    pub fn reset(&mut self, id: usize) {
        if let Ok(socket) = self.get_mut(id)
            && let Some(connection) = socket.connection_mut()
        {
            connection.abort();
        }
    }

    /// Ends a connection that no program has.
    fn give_up(&mut self, id: usize, now: u64) {
        if let Ok(socket) = self.get_mut(id) {
            socket.listener = None;
            if let Some(connection) = socket.connection_mut() {
                connection.abort();
                connection.close(now);
            }
            self.enqueue(id);
        }
    }

    // What the network does

    /// `is_local` says that the segment comes from this computer, and `size` is the largest payload
    /// for the other one.
    pub fn receive(
        &mut self,
        route: Route,
        segment: &Segment,
        is_local: bool,
        size: usize,
        now: u64,
    ) {
        if let Some(id) = self.routes.get(&route).copied() {
            let Some(connection) = self.connection_mut(id) else {
                return;
            };
            if !connection.yields_to(segment) {
                self.receive_for(id, segment, now);
                return;
            }
            connection.end(None);
            self.routes.remove(&route);
            self.enqueue(id);
        }
        // The socket that asks, for which this connection has the ends the other way round.
        let asking = self.routes.get(&Route {
            local: route.remote,
            remote: route.local,
        });
        let asking = asking.and_then(|id| self.get(*id).ok()?.sandbox);
        let is_allowed = |sandbox| match is_local {
            true => sandbox::reaches(asking, sandbox),
            false => !sandbox::is_offline(sandbox),
        };
        match self.listener_for(
            route.local,
            route.remote,
            sandbox::network(asking),
            is_allowed,
        ) {
            Some(id) if segment.is_syn && segment.ack.is_none() && !segment.is_reset => {
                self.receive_request(id, route, segment, size, now);
            }
            _ => self.refuse(route, segment),
        }
    }

    /// Whether there is a connection between these two.
    pub fn has(&self, route: Route) -> bool {
        self.routes.contains_key(&route)
    }

    /// Answers that nobody listens.
    pub fn refuse(&mut self, route: Route, segment: &Segment) {
        if self.refusals.len() < MAX_REFUSALS
            && let Some(refusal) = segment.refusal()
        {
            self.refusals.push((route, refusal));
        }
    }

    fn connection_mut(&mut self, id: usize) -> Option<&mut Connection> {
        self.get_mut(id).ok()?.connection_mut()
    }

    fn receive_for(&mut self, id: usize, segment: &Segment, now: u64) {
        let Ok(socket) = self.get_mut(id) else {
            return;
        };
        let event = socket.event;
        let listener = socket.listener;
        // One that asks again may have waited for another one that never came.
        let is_answered = segment.is_syn && listener.is_some_and(|owner| self.has_room(owner));
        let Some(connection) = self.connection_mut(id) else {
            return;
        };
        if is_answered {
            connection.release();
        }
        let before = connection.progress();
        let was_opening = connection.is_opening();
        connection.receive(segment, now);
        let is_opened = was_opening && connection.is_open();
        let has_changed = connection.progress() != before;
        self.enqueue(id);
        if has_changed {
            sched::notify(event);
        }
        if is_opened && let Some(owner) = listener {
            TCP.accepted.note();
            self.make_ready(owner, id);
        }
    }

    fn listener_mut(&mut self, id: usize) -> Option<&mut Listener> {
        match &mut self.get_mut(id).ok()?.role {
            Role::Listener(listener) => Some(listener),
            _ => None,
        }
    }

    /// Offers a connection to `accept`.
    fn make_ready(&mut self, owner: usize, id: usize) {
        if let Some(listener) = self.listener_mut(owner) {
            listener.opening.retain(|other| *other != id);
            listener.ready.push_back(id);
        }
        if let Ok(socket) = self.get(owner) {
            sched::notify(socket.event);
        }
    }

    /// The listener for an address. One in the network of who asks comes first, and then one for
    /// exactly this address.
    fn listener_for(
        &self,
        address: SocketAddress,
        remote: SocketAddress,
        network: Option<SandboxId>,
        is_allowed: impl Fn(Option<SandboxId>) -> bool,
    ) -> Option<usize> {
        self.all()
            .filter(|(_, socket)| {
                matches!(socket.role, Role::Listener(_))
                    && socket.place().has(address)
                    && is_allowed(socket.sandbox)
            })
            .min_by_key(|(id, socket)| {
                let is_far = sandbox::network(socket.sandbox) != network;
                // Those of a team are chosen by who asks.
                let turn = super::turn(*id, remote);
                let ip = socket.local.ip;
                let is_other_kind = ip.is_v6() != address.ip.is_v6();
                (is_far, ip.is_unspecified(), is_other_kind, turn)
            })
            .map(|(id, _)| id)
    }

    fn receive_request(
        &mut self,
        owner: usize,
        route: Route,
        segment: &Segment,
        size: usize,
        now: u64,
    ) {
        let Ok(socket) = self.get(owner) else {
            return;
        };
        let (is_prompt, can_share) = (socket.is_prompt, socket.can_share);
        let team = socket.team;
        let sandbox = socket.sandbox;
        let (is_v6, is_v6_only) = (socket.is_v6, socket.is_v6_only);
        let has_room = self.has_room(owner);
        let Some(listener) = self.listener_mut(owner) else {
            return;
        };
        let oldest = if listener.opening.len() >= MAX_OPENING {
            listener.opening.pop_front()
        } else {
            None
        };
        if let Some(id) = oldest {
            self.give_up(id, now);
        }
        let mut connection = Connection::accept(segment, Seq(random_u32()), size);
        connection.set_prompt(is_prompt);
        if !has_room {
            connection.hold(now);
        }
        let socket = Socket {
            local: route.local,
            is_v6,
            is_v6_only,
            remote: route.remote,
            is_prompt,
            can_share,
            team,
            listener: Some(owner),
            sandbox,
            ..Socket::new(Role::Connection(Box::new(connection)))
        };
        // Without memory the request counts as lost.
        let Ok(id) = self.add(socket) else {
            return;
        };
        self.routes.insert(route, id);
        if let Some(listener) = self.listener_mut(owner) {
            listener.opening.push_back(id);
        }
        self.enqueue(id);
    }

    /// An address does not answer at all, so that attempts to connect to it fail.
    pub fn fail_opening(&mut self, address: IpAddr) {
        for id in 0..self.sockets.len() {
            let Ok(socket) = self.get_mut(id) else {
                continue;
            };
            let (event, remote) = (socket.event, socket.remote.ip);
            if remote == address
                && let Some(connection) = socket.connection_mut()
                && connection.is_opening()
            {
                connection.end(Some(SocketError::Unreachable));
                self.enqueue(id);
                sched::notify(event);
            }
        }
    }

    /// Larger segments do not get to an address any more.
    pub fn narrow(&mut self, address: IpAddr, size: usize) {
        for id in 0..self.sockets.len() {
            if let Ok(socket) = self.get_mut(id)
                && socket.remote.ip == address
                && let Some(connection) = socket.connection_mut()
            {
                connection.narrow(size);
                self.enqueue(id);
            }
        }
    }

    /// Looks for connections whose time has come. To be called regularly.
    pub fn check_time(&mut self, now: u64) {
        self.next_at = None;
        for id in 0..self.sockets.len() {
            let deadline = self.sockets[id]
                .as_ref()
                .and_then(|socket| socket.connection()?.deadline());
            match deadline {
                Some(deadline) if now >= deadline => self.enqueue(id),
                deadline => self.note_deadline(deadline),
            }
        }
    }

    /// When `check_time` may have something to do.
    pub fn deadline(&self) -> Option<u64> {
        self.next_at
    }

    fn note_deadline(&mut self, deadline: Option<u64>) {
        self.next_at = self.next_at.into_iter().chain(deadline).min();
    }

    /// Sends what may be sent now.
    pub fn transmit(&mut self, now: u64, send: &mut impl FnMut(Route, Segment)) {
        for (route, segment) in self.refusals.drain(..) {
            send(route, segment);
        }
        while let Some(id) = self.queue.pop_front() {
            let Ok(socket) = self.get_mut(id) else {
                continue;
            };
            socket.is_queued = false;
            let (route, event, listener) = (socket.route(), socket.event, socket.listener);
            let Some(connection) = socket.connection_mut() else {
                continue;
            };
            let before = connection.progress();
            connection.transmit(now, |segment| send(route, segment));
            let deadline = connection.deadline();
            if connection.progress() != before {
                sched::notify(event);
            }
            let is_closed = connection.state() == connection::State::Closed;
            // Nobody has seen a connection that ended before `accept`.
            let is_over = connection.is_over() || listener.is_some();
            self.note_deadline(deadline);
            if !is_closed {
                continue;
            }
            if self.routes.get(&route) == Some(&id) {
                self.routes.remove(&route);
            }
            if is_over {
                self.sockets[id] = None;
                if let Some(listener) = listener.and_then(|owner| self.listener_mut(owner)) {
                    listener.opening.retain(|other| *other != id);
                    listener.ready.retain(|other| *other != id);
                }
            }
        }
    }

    /// How many sockets there are, with those that only finish their work.
    pub fn count(&self) -> usize {
        self.all().count()
    }

    /// How many connections go both ways now.
    pub fn established(&self) -> usize {
        let connections = self.all().filter_map(|(_, socket)| socket.connection());
        let is_open = |connection: &&Connection| {
            use connection::State::{CloseWait, Established};
            matches!(connection.state(), Established | CloseWait)
        };
        connections.filter(is_open).count()
    }

    /// The number, both ends, and the state of every socket, for `/proc`.
    pub fn list(&self) -> Vec<(usize, Route, &'static str)> {
        self.all()
            .map(|(id, socket)| {
                let state = match &socket.role {
                    Role::Idle => "idle",
                    Role::Listener(_) => "listen",
                    Role::Connection(connection) => connection.state().name(),
                };
                (id, socket.route(), state)
            })
            .collect()
    }
}
