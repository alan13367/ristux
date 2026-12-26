//! UNIX sockets: connections between programs of this computer, which can also pass
//! open files to each other.
//!
//! Every socket has a queue of what it has received, and a connected one knows the
//! queue of the other. Nobody holds the locks of two queues or two sockets at once.

use crate::security::sandbox::SandboxId;
use alloc::{
    collections::VecDeque,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::mem;

use super::socket::SocketError;
use crate::{
    fs::{File, PollReady, pipe, special, special::Special},
    process::Pid,
    sched::{self, Event},
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
};

/// What a queue can hold.
const CAPACITY: usize = 208 * 1024;
/// What a message and each of its files count besides the data, so that empty ones
/// cannot use up the memory.
const MESSAGE_COST: usize = 128;
const FILE_COST: usize = 256;
/// Data of a stream is added to the last message up to this size.
const JOINED_SIZE: usize = 4096;
/// Most connections that wait for `accept`.
const MAX_BACKLOG: usize = 128;

type Result<T> = core::result::Result<T, SocketError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Stream,
    Datagram,
    /// A connection that keeps the messages apart.
    Packets,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Address {
    #[default]
    Unnamed,
    Path(String),
    /// A name that is not in the tree of files.
    Abstract(Vec<u8>),
}

/// Under what other programs find a socket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Key {
    /// Device and number of the file.
    Node(u64, u64),
    /// Each sandbox has its own names.
    Abstract(Option<SandboxId>, Vec<u8>),
}

/// The program at one end of a connection when it was made, or the one that sent a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Peer {
    pub pid: Pid,
    pub uid: u32,
    pub gid: u32,
}

/// Something that was received.
#[derive(Default)]
pub struct Received {
    pub len: usize,
    /// The length of the message, of which the rest is lost.
    pub full_len: usize,
    pub files: Vec<File>,
    pub from: Address,
    /// Who has sent it. A stream only gives data of one of them at a time to those who ask.
    pub sender: Option<Peer>,
}

struct Message {
    data: Vec<u8>,
    /// How much of the data was already taken.
    start: usize,
    files: Vec<File>,
    from: Address,
    sender: Peer,
}

struct Queue {
    id: usize,
    kind: Kind,
    state: SpinLock<QueueState>,
}

#[derive(Default)]
struct QueueState {
    messages: VecDeque<Message>,
    used: usize,
    /// Nobody will read any more.
    has_no_reader: bool,
    /// Nobody will write any more. Never set for datagrams.
    has_no_writer: bool,
}

pub struct Socket {
    kind: Kind,
    incoming: Arc<Queue>,
    state: SpinLock<State>,
}

struct State {
    address: Address,
    /// The file with its name, which stays the same one even if somebody removes it.
    place: Option<File>,
    maker: Option<SandboxId>,
    status: Status,
    /// Whether the program has not yet given up sending.
    can_send: bool,
    /// Whether messages come with who has sent them.
    wants_senders: bool,
    /// Time limits for receiving and sending, in milliseconds.
    timeouts: (Option<u64>, Option<u64>),
}

#[derive(Default)]
enum Status {
    #[default]
    Idle,
    Connecting,
    Listening {
        backlog: usize,
        waiting: VecDeque<Arc<Socket>>,
        owner: Peer,
    },
    Connected {
        outgoing: Arc<Queue>,
        address: Address,
        peer: Peer,
    },
}

/// Sockets that have a name.
static NAMES: SpinLock<Vec<(Key, Weak<Socket>)>> = SpinLock::new(Vec::new());

/// Held while files are sent, so that `check_files` sees all that are on the way.
static PASSING: Mutex<()> = Mutex::new(Rank::Passing, ());

impl Message {
    fn cost(&self) -> usize {
        self.data.len() - self.start + MESSAGE_COST + self.files.len() * FILE_COST
    }
}

impl QueueState {
    fn free(&self) -> usize {
        CAPACITY.saturating_sub(self.used)
    }

    fn pop(&mut self) -> Option<Message> {
        let message = self.messages.pop_front()?;
        self.used -= message.cost();
        Some(message)
    }
}

impl Queue {
    fn new(kind: Kind) -> Arc<Self> {
        Arc::new(Self {
            id: special::new_id(),
            kind,
            state: SpinLock::new(QueueState::default()),
        })
    }

    fn announce(&self) {
        sched::notify(Event::Special(self.id));
    }

    /// Adds data, for a stream perhaps only a part of it. Takes the files if it adds
    /// anything.
    fn write(
        &self,
        data: &[u8],
        files: &mut Vec<File>,
        from: &Address,
        sender: Peer,
    ) -> Result<usize> {
        let mut state = self.state.lock();
        if state.has_no_reader {
            return Err(match self.kind {
                Kind::Datagram => SocketError::Refused,
                _ => SocketError::Broken,
            });
        }
        if self.kind == Kind::Stream && data.is_empty() {
            return Ok(0);
        }
        let extra = MESSAGE_COST + files.len() * FILE_COST;
        if self.kind != Kind::Stream && data.len() + extra > CAPACITY {
            return Err(SocketError::TooLong);
        }
        let free = state.free().saturating_sub(extra);
        let count = match self.kind {
            Kind::Stream => data.len().min(free),
            _ if data.len() <= free => data.len(),
            _ => 0,
        };
        if count < data.len() && (count == 0 || self.kind != Kind::Stream) || state.free() < extra {
            return Err(SocketError::WouldBlock);
        }
        let new = &data[..count];
        let joined = state.messages.back_mut().filter(|last| {
            self.kind == Kind::Stream
                && files.is_empty()
                && last.files.is_empty()
                && last.sender == sender
                && last.data.len() + count <= JOINED_SIZE
        });
        if let Some(last) = joined {
            last.data
                .try_reserve(count)
                .map_err(|_| SocketError::OutOfMemory)?;
            last.data.extend_from_slice(new);
            state.used += count;
        } else {
            let mut data = Vec::new();
            data.try_reserve_exact(count)
                .and_then(|()| state.messages.try_reserve(1))
                .map_err(|_| SocketError::OutOfMemory)?;
            data.extend_from_slice(new);
            let message = Message {
                data,
                start: 0,
                files: mem::take(files),
                from: from.clone(),
                sender,
            };
            state.used += message.cost();
            state.messages.push_back(message);
        }
        drop(state);
        self.announce();
        Ok(count)
    }

    /// Takes data. With `peek` it stays, and files do not come along.
    fn read(&self, output: &mut [u8], peek: bool, wants_sender: bool) -> Result<Received> {
        let mut state = self.state.lock();
        if state.messages.is_empty() {
            return if state.has_no_writer || state.has_no_reader {
                Ok(Received::default())
            } else {
                Err(SocketError::WouldBlock)
            };
        }
        let received = match (self.kind, peek) {
            (Kind::Stream, false) => state.read_stream(output, wants_sender),
            (Kind::Stream, true) => state.peek_stream(output, wants_sender),
            (_, true) => {
                let message = &state.messages[0];
                let len = copy(output, &message.data);
                Received {
                    len,
                    full_len: message.data.len(),
                    files: Vec::new(),
                    from: message.from.clone(),
                    sender: Some(message.sender),
                }
            }
            (_, false) => {
                let message = state.pop().ok_or(SocketError::WouldBlock)?;
                Received {
                    len: copy(output, &message.data),
                    full_len: message.data.len(),
                    files: message.files,
                    from: message.from,
                    sender: Some(message.sender),
                }
            }
        };
        drop(state);
        if !peek {
            self.announce();
        }
        Ok(received)
    }

    fn close_writing(&self) {
        if self.kind != Kind::Datagram {
            self.state.lock().has_no_writer = true;
            self.announce();
        }
    }

    fn close_reading(&self) {
        self.state.lock().has_no_reader = true;
        self.announce();
    }

    /// All files on their way in this queue.
    fn files(&self) -> Vec<File> {
        let state = self.state.lock();
        let files = state.messages.iter().flat_map(|message| &message.files);
        files.cloned().collect()
    }
}

impl QueueState {
    /// Data of several messages, but the files of only one.
    fn read_stream(&mut self, output: &mut [u8], separates: bool) -> Received {
        let mut received = Received::default();
        while received.len < output.len() {
            let Some(message) = self.messages.front_mut() else {
                break;
            };
            let has_files = !message.files.is_empty();
            let sender = Some(message.sender);
            let is_other = separates && sender != received.sender;
            if (has_files || is_other) && received.len > 0 {
                break;
            }
            received.sender = received.sender.or(sender);
            let count = copy(&mut output[received.len..], &message.data[message.start..]);
            message.start += count;
            received.len += count;
            self.used -= count + message.files.len() * FILE_COST;
            received.files.append(&mut message.files);
            if message.start == message.data.len() {
                self.pop();
            }
            if has_files {
                break;
            }
        }
        received.full_len = received.len;
        received
    }

    fn peek_stream(&self, output: &mut [u8], separates: bool) -> Received {
        let mut len = 0;
        let sender = self.messages.front().map(|message| message.sender);
        for message in &self.messages {
            if separates && Some(message.sender) != sender {
                break;
            }
            len += copy(&mut output[len..], &message.data[message.start..]);
        }
        Received {
            len,
            full_len: len,
            sender,
            ..Received::default()
        }
    }
}

fn copy(output: &mut [u8], data: &[u8]) -> usize {
    let count = output.len().min(data.len());
    output[..count].copy_from_slice(&data[..count]);
    count
}

impl Socket {
    pub fn new(kind: Kind) -> Arc<Self> {
        Self::with_status(kind, Address::Unnamed, Status::Idle)
    }

    fn with_status(kind: Kind, address: Address, status: Status) -> Arc<Self> {
        Arc::new(Self {
            kind,
            incoming: Queue::new(kind),
            state: SpinLock::new(State {
                place: None,
                address,
                maker: None,
                status,
                can_send: true,
                wants_senders: false,
                timeouts: (None, None),
            }),
        })
    }

    /// Two sockets that are connected to each other.
    pub fn pair(kind: Kind, owner: Peer) -> (Arc<Self>, Arc<Self>) {
        let (first, second) = (Self::new(kind), Self::new(kind));
        for (socket, other) in [(&first, &second), (&second, &first)] {
            socket.state.lock().status = Status::Connected {
                outgoing: Arc::clone(&other.incoming),
                address: Address::Unnamed,
                peer: owner,
            };
        }
        (first, second)
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Whether it waits for connections or has one, and its name, for `/proc`.
    pub fn report(&self) -> (bool, bool, Address) {
        let state = self.state.lock();
        let is_listening = matches!(state.status, Status::Listening { .. });
        let is_connected = matches!(state.status, Status::Connected { .. });
        (is_listening, is_connected, state.address.clone())
    }

    /// Changes when something arrives, or when a connection waits.
    pub fn event(&self) -> Event {
        Event::Special(self.incoming.id)
    }

    pub fn add_events(&self, events: &mut Vec<Event>) {
        events.push(self.event());
        if let Status::Connected { outgoing, .. } = &self.state.lock().status {
            events.push(Event::Special(outgoing.id));
        }
    }

    /// Gives the socket a name. The caller has created the file for it.
    pub fn bind(
        self: &Arc<Self>,
        key: Key,
        address: Address,
        maker: Option<SandboxId>,
        place: Option<File>,
    ) -> Result<()> {
        // What the list held of closed sockets goes after its lock.
        let is_taken = {
            let mut names = NAMES.lock();
            names.retain(|(_, socket)| socket.strong_count() > 0);
            let is_taken = names.iter().any(|(other, _)| *other == key);
            if !is_taken {
                names.try_reserve(1).map_err(|_| SocketError::OutOfMemory)?;
                names.push((key, Arc::downgrade(self)));
            }
            is_taken
        };
        if is_taken {
            return Err(SocketError::AddressInUse);
        }
        let mut state = self.state.lock();
        state.address = address;
        state.maker = maker;
        state.place = place;
        Ok(())
    }

    pub fn has_name(&self) -> bool {
        self.state.lock().address != Address::Unnamed
    }

    pub fn find(key: &Key) -> Option<Arc<Self>> {
        let names = NAMES.lock();
        let (_, socket) = names.iter().find(|(other, _)| other == key)?;
        socket.upgrade()
    }

    pub fn listen(&self, backlog: usize, owner: Peer) -> Result<()> {
        if self.kind == Kind::Datagram {
            return Err(SocketError::NotSupported);
        }
        let mut state = self.state.lock();
        if state.address == Address::Unnamed {
            return Err(SocketError::Invalid);
        }
        let limit = backlog.clamp(1, MAX_BACKLOG);
        match &mut state.status {
            Status::Listening { backlog, .. } => *backlog = limit,
            status @ Status::Idle => {
                *status = Status::Listening {
                    backlog: limit,
                    waiting: VecDeque::new(),
                    owner,
                };
            }
            _ => return Err(SocketError::Invalid),
        }
        Ok(())
    }

    /// The sandbox in which it got its name.
    pub fn maker(&self) -> Option<SandboxId> {
        self.state.lock().maker
    }

    pub fn is_listening(&self) -> bool {
        matches!(self.state.lock().status, Status::Listening { .. })
    }

    /// Connects to another socket. `WouldBlock` means that too many others wait there.
    pub fn connect(&self, target: &Arc<Self>, caller: Peer) -> Result<()> {
        if target.kind != self.kind {
            return Err(SocketError::WrongType);
        }
        if self.kind == Kind::Datagram {
            let address = target.address();
            // The old queue may go now, so not while the state is locked.
            let _old = mem::replace(
                &mut self.state.lock().status,
                Status::Connected {
                    outgoing: Arc::clone(&target.incoming),
                    address,
                    peer: caller,
                },
            );
            return Ok(());
        }
        let own_address = {
            let mut state = self.state.lock();
            match state.status {
                Status::Idle => state.status = Status::Connecting,
                Status::Connecting => return Err(SocketError::InProgress),
                Status::Connected { .. } => return Err(SocketError::AlreadyConnected),
                Status::Listening { .. } => return Err(SocketError::Invalid),
            }
            state.address.clone()
        };
        let result = target.add_connection(&self.incoming, own_address, caller);
        self.state.lock().status = match &result {
            Ok((outgoing, address, peer)) => Status::Connected {
                outgoing: Arc::clone(outgoing),
                address: address.clone(),
                peer: *peer,
            },
            Err(_) => Status::Idle,
        };
        result.map(|_| ())
    }

    /// Puts the other end of a new connection into the list for `accept`.
    fn add_connection(
        &self,
        outgoing: &Arc<Queue>,
        address: Address,
        peer: Peer,
    ) -> Result<(Arc<Queue>, Address, Peer)> {
        let status = Status::Connected {
            outgoing: Arc::clone(outgoing),
            address,
            peer,
        };
        let own_address = self.address();
        let socket = Self::with_status(self.kind, own_address.clone(), status);
        let incoming = Arc::clone(&socket.incoming);
        socket.set_wants_senders(self.wants_senders());
        let mut state = self.state.lock();
        let result = match &mut state.status {
            Status::Listening {
                backlog,
                waiting,
                owner,
            } => {
                if waiting.len() >= *backlog {
                    Err(SocketError::WouldBlock)
                } else if waiting.try_reserve(1).is_err() {
                    Err(SocketError::OutOfMemory)
                } else {
                    waiting.push_back(Arc::clone(&socket));
                    Ok(*owner)
                }
            }
            _ => Err(SocketError::Refused),
        };
        drop(state);
        match result {
            Ok(owner) => {
                self.incoming.announce();
                Ok((incoming, own_address, owner))
            }
            Err(err) => {
                // It never was connected, so its end must not close the other one.
                let _status = mem::take(&mut socket.state.lock().status);
                Err(err)
            }
        }
    }

    pub fn accept(&self) -> Result<Arc<Self>> {
        let accepted = match &mut self.state.lock().status {
            Status::Listening { waiting, .. } => waiting.pop_front(),
            _ => return Err(SocketError::Invalid),
        };
        let accepted = accepted.ok_or(SocketError::WouldBlock)?;
        // There is room for another one.
        self.incoming.announce();
        Ok(accepted)
    }

    /// Sends to `target`, or to the other end of the connection.
    pub fn send(
        &self,
        data: &[u8],
        files: &mut Vec<File>,
        target: Option<&Arc<Self>>,
        sender: Peer,
    ) -> Result<usize> {
        let (queue, from) = {
            let state = self.state.lock();
            let queue = match (&state.status, target) {
                (_, Some(_)) if self.kind != Kind::Datagram => {
                    return Err(match state.status {
                        Status::Connected { .. } => SocketError::AlreadyConnected,
                        _ => SocketError::NotSupported,
                    });
                }
                (_, Some(target)) => {
                    if target.kind != self.kind {
                        return Err(SocketError::WrongType);
                    }
                    Arc::clone(&target.incoming)
                }
                (Status::Connected { outgoing, .. }, None) => Arc::clone(outgoing),
                (_, None) if self.kind == Kind::Datagram => {
                    return Err(SocketError::NoDestination);
                }
                (_, None) => return Err(SocketError::NotConnected),
            };
            if !state.can_send {
                return Err(SocketError::Broken);
            }
            (queue, state.address.clone())
        };
        // One that is connected gets messages only from there.
        if let Some(target) = target
            && let Status::Connected { outgoing, .. } = &target.state.lock().status
            && !Arc::ptr_eq(outgoing, &self.incoming)
        {
            return Err(SocketError::NotPermitted);
        }
        if files.is_empty() {
            return queue.write(data, files, &from, sender);
        }
        let _passing = PASSING.lock();
        check_files(files, &queue)?;
        queue.write(data, files, &from, sender)
    }

    pub fn receive(&self, output: &mut [u8], peek: bool) -> Result<Received> {
        let wants_sender = {
            let state = self.state.lock();
            let is_connected = matches!(state.status, Status::Connected { .. });
            if self.kind != Kind::Datagram && !is_connected {
                return Err(SocketError::NotConnected);
            }
            state.wants_senders
        };
        let mut received = self.incoming.read(output, peek, wants_sender)?;
        if !wants_sender {
            received.sender = None;
        }
        Ok(received)
    }

    pub fn shut_down(&self, reading: bool, writing: bool) -> Result<()> {
        let outgoing = {
            let mut state = self.state.lock();
            let Status::Connected { outgoing, .. } = &state.status else {
                return Err(SocketError::NotConnected);
            };
            let outgoing = Arc::clone(outgoing);
            state.can_send &= !writing;
            outgoing
        };
        if writing {
            outgoing.close_writing();
        }
        if reading {
            self.incoming.close_reading();
        }
        Ok(())
    }

    pub fn timeouts(&self) -> (Option<u64>, Option<u64>) {
        self.state.lock().timeouts
    }

    pub fn set_timeout(&self, is_receiving: bool, millis: Option<u64>) {
        let timeouts = &mut self.state.lock().timeouts;
        if is_receiving {
            timeouts.0 = millis;
        } else {
            timeouts.1 = millis;
        }
    }

    pub fn wants_senders(&self) -> bool {
        self.state.lock().wants_senders
    }

    pub fn set_wants_senders(&self, wants: bool) {
        self.state.lock().wants_senders = wants;
    }

    pub fn address(&self) -> Address {
        self.state.lock().address.clone()
    }

    pub fn peer(&self) -> Option<(Address, Peer)> {
        match &self.state.lock().status {
            Status::Connected { address, peer, .. } => Some((address.clone(), *peer)),
            _ => None,
        }
    }

    /// What the next message has, or for a stream all that is there. A listener has none.
    pub fn readable_bytes(&self) -> Option<usize> {
        if self.is_listening() {
            return None;
        }
        let state = self.incoming.state.lock();
        let mut sizes = state
            .messages
            .iter()
            .map(|message| message.data.len() - message.start);
        Some(match self.kind {
            Kind::Stream => sizes.sum(),
            _ => sizes.next().unwrap_or(0),
        })
    }

    pub fn poll(&self) -> PollReady {
        let outgoing = {
            let state = self.state.lock();
            match &state.status {
                Status::Connected { outgoing, .. } => Some(Arc::clone(outgoing)),
                Status::Listening { waiting, .. } => {
                    return PollReady {
                        read: !waiting.is_empty(),
                        ..PollReady::default()
                    };
                }
                _ => None,
            }
        };
        let is_datagram = self.kind == Kind::Datagram;
        let (read, is_reading_over) = {
            let state = self.incoming.state.lock();
            let is_over = state.has_no_writer || state.has_no_reader;
            (!state.messages.is_empty() || is_over, is_over)
        };
        let (write, is_writing_over) = match outgoing {
            // Writing to a closed queue fails at once, which also counts as ready.
            Some(outgoing) => {
                let state = outgoing.state.lock();
                let is_over = state.has_no_reader || state.has_no_writer;
                let has_room = state.free() >= pipe::ATOMIC + MESSAGE_COST;
                (has_room || is_over, is_over)
            }
            None => (true, true),
        };
        let is_connected = !is_writing_over || is_reading_over;
        PollReady {
            read: read && (is_datagram || is_connected),
            write,
            hangup: !is_datagram && is_writing_over && (is_reading_over || !is_connected),
            error: false,
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let messages = {
            let mut state = self.incoming.state.lock();
            state.has_no_reader = true;
            state.used = 0;
            mem::take(&mut state.messages)
        };
        self.incoming.announce();
        let place = self.state.lock().place.take();
        drop_later(place.into_iter());
        drop_later(messages.into_iter().flat_map(|message| message.files));
        // Connections that nobody has accepted end here.
        if let Status::Connected { outgoing, .. } = mem::take(&mut self.state.lock().status) {
            outgoing.close_writing();
        }
    }
}

/// Files that are to be closed. Closing a socket can close files that were on their
/// way to it, which can be sockets as well. A list instead of calls inside each other
/// makes sure that this does not use up the stack.
static CLOSING: SpinLock<Closing> = SpinLock::new(Closing {
    files: Vec::new(),
    is_active: false,
});

struct Closing {
    files: Vec<File>,
    /// Whether a thread closes them, which then also does so with new ones.
    is_active: bool,
}

fn drop_later(files: impl Iterator<Item = File>) {
    let files: Vec<File> = files.collect();
    if files.is_empty() {
        return;
    }
    {
        let mut closing = CLOSING.lock();
        closing.files.extend(files);
        if mem::replace(&mut closing.is_active, true) {
            return;
        }
    }
    loop {
        let file = {
            let mut closing = CLOSING.lock();
            let file = closing.files.pop();
            closing.is_active = file.is_some();
            file
        };
        match file {
            Some(file) => drop(file),
            None => return,
        }
    }
}

/// Refuses files whose way would never end: a socket must not travel in a queue that
/// only it can read, not even through others, because nobody could close it then.
fn check_files(files: &[File], target: &Arc<Queue>) -> Result<()> {
    let mut rest: Vec<File> = files.to_vec();
    let mut seen: Vec<*const Queue> = Vec::new();
    while let Some(file) = rest.pop() {
        let Some(Special::Unix(socket)) = file.special() else {
            continue;
        };
        let mut queues = Vec::from([Arc::clone(&socket.incoming)]);
        if let Status::Listening { waiting, .. } = &socket.state.lock().status {
            queues.extend(waiting.iter().map(|socket| Arc::clone(&socket.incoming)));
        }
        for queue in queues {
            if Arc::ptr_eq(&queue, target) {
                return Err(SocketError::TooManyReferences);
            }
            if !seen.contains(&Arc::as_ptr(&queue)) {
                seen.push(Arc::as_ptr(&queue));
                rest.extend(queue.files());
            }
        }
    }
    Ok(())
}
