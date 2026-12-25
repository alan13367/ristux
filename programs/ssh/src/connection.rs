//! Channels: many streams of data and requests within one connection (RFC 4254).

use std::collections::{BTreeMap, VecDeque};

use crate::{
    transport::Transport,
    wire::{Error, Put, Reader, Result},
};

mod msg {
    pub const GLOBAL_REQUEST: u8 = 80;
    pub const REQUEST_SUCCESS: u8 = 81;
    pub const REQUEST_FAILURE: u8 = 82;
    pub const OPEN: u8 = 90;
    pub const OPEN_CONFIRMATION: u8 = 91;
    pub const OPEN_FAILURE: u8 = 92;
    pub const WINDOW_ADJUST: u8 = 93;
    pub const DATA: u8 = 94;
    pub const EXTENDED_DATA: u8 = 95;
    pub const EOF: u8 = 96;
    pub const CLOSE: u8 = 97;
    pub const REQUEST: u8 = 98;
    pub const SUCCESS: u8 = 99;
    pub const FAILURE: u8 = 100;
}

/// What the other side may send before we say that we have used it.
const WINDOW: u32 = 2 << 20;
const LARGEST_DATA: u32 = 32 << 10;
/// Each of them costs memory.
const MOST_CHANNELS: usize = 256;

/// Why a channel cannot be opened.
pub const PROHIBITED: u32 = 1;
pub const CONNECT_FAILED: u32 = 2;
pub const UNKNOWN_KIND: u32 = 3;

#[derive(Debug, Eq, PartialEq)]
pub enum Event {
    /// The other side wants a channel. `confirm` or `refuse` answers.
    Open {
        id: u32,
        kind: String,
        data: Vec<u8>,
    },
    Opened(u32),
    OpenFailed(u32, String),
    /// Data, or errors of a program if the second value is true.
    Data(u32, bool, Vec<u8>),
    Eof(u32),
    Closed(u32),
    Request {
        id: u32,
        kind: String,
        wants_reply: bool,
        data: Vec<u8>,
    },
    Reply(u32, bool),
    Global {
        kind: String,
        wants_reply: bool,
        data: Vec<u8>,
    },
    GlobalReply(bool, Vec<u8>),
    /// Something of another layer.
    Other(Vec<u8>),
}

#[derive(Default)]
struct Channel {
    /// The number that the other side gave it.
    theirs: Option<u32>,
    /// What we may send, and at most at once.
    window: u32,
    largest: u32,
    /// What they may still send, and what was used since we told them last.
    allowed: u32,
    used: u32,
    has_sent_eof: bool,
    has_sent_close: bool,
}

pub struct Connection {
    pub transport: Transport,
    channels: BTreeMap<u32, Channel>,
    next: u32,
    events: VecDeque<Event>,
}

const NO_CHANNEL: Error = Error::Protocol("there is no such channel");

impl Connection {
    pub fn new(transport: Transport) -> Self {
        Self {
            transport,
            channels: BTreeMap::new(),
            next: 0,
            events: VecDeque::new(),
        }
    }

    pub fn next(&mut self) -> Result<Option<Event>> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            let Some(message) = self.transport.next()? else {
                return Ok(None);
            };
            self.read(message)?;
        }
    }

    fn channel(&mut self, reader: &mut Reader) -> Result<(u32, &mut Channel)> {
        let id = reader.u32()?;
        let channel = self.channels.get_mut(&id).ok_or(NO_CHANNEL)?;
        Ok((id, channel))
    }

    fn read(&mut self, message: Vec<u8>) -> Result<()> {
        let mut reader = Reader(&message[1..]);
        let event = match message[0] {
            msg::GLOBAL_REQUEST => Event::Global {
                kind: reader.text()?.to_owned(),
                wants_reply: reader.bool()?,
                data: reader.0.to_vec(),
            },
            msg::REQUEST_SUCCESS => Event::GlobalReply(true, reader.0.to_vec()),
            msg::REQUEST_FAILURE => Event::GlobalReply(false, Vec::new()),
            msg::OPEN => {
                let kind = reader.text()?.to_owned();
                let (theirs, window, largest) = (reader.u32()?, reader.u32()?, reader.u32()?);
                let is_full = self.channels.len() >= MOST_CHANNELS;
                let id = self.add(Channel {
                    theirs: Some(theirs),
                    window,
                    largest,
                    ..Channel::default()
                });
                if is_full {
                    return self.refuse(id, PROHIBITED, "too many channels");
                }
                let data = reader.0.to_vec();
                Event::Open { id, kind, data }
            }
            msg::OPEN_CONFIRMATION => {
                let (id, channel) = self.channel(&mut reader)?;
                if channel.theirs.is_some() {
                    return Err(NO_CHANNEL);
                }
                channel.theirs = Some(reader.u32()?);
                (channel.window, channel.largest) = (reader.u32()?, reader.u32()?);
                Event::Opened(id)
            }
            msg::OPEN_FAILURE => {
                let (id, channel) = self.channel(&mut reader)?;
                if channel.theirs.is_some() {
                    return Err(NO_CHANNEL);
                }
                let _reason = reader.u32()?;
                let why = reader.text()?.replace(char::is_control, " ");
                self.channels.remove(&id);
                Event::OpenFailed(id, why)
            }
            msg::WINDOW_ADJUST => {
                let (_, channel) = self.channel(&mut reader)?;
                channel.window = channel.window.saturating_add(reader.u32()?);
                return Ok(());
            }
            kind @ (msg::DATA | msg::EXTENDED_DATA) => {
                let (id, channel) = self.channel(&mut reader)?;
                let is_error = kind == msg::EXTENDED_DATA;
                if is_error {
                    reader.u32()?;
                }
                let data = reader.bytes()?;
                let left = channel.allowed.checked_sub(data.len() as u32);
                channel.allowed = left.ok_or(Error::Protocol("more data than is allowed"))?;
                Event::Data(id, is_error, data.to_vec())
            }
            msg::EOF => Event::Eof(self.channel(&mut reader)?.0),
            msg::CLOSE => {
                let (id, _) = self.channel(&mut reader)?;
                self.close(id)?;
                self.channels.remove(&id);
                Event::Closed(id)
            }
            msg::REQUEST => Event::Request {
                id: self.channel(&mut reader)?.0,
                kind: reader.text()?.to_owned(),
                wants_reply: reader.bool()?,
                data: reader.0.to_vec(),
            },
            msg::SUCCESS => Event::Reply(self.channel(&mut reader)?.0, true),
            msg::FAILURE => Event::Reply(self.channel(&mut reader)?.0, false),
            _ => Event::Other(message),
        };
        self.events.push_back(event);
        Ok(())
    }

    fn add(&mut self, channel: Channel) -> u32 {
        let id = self.next;
        self.next += 1;
        self.channels.insert(id, channel);
        id
    }

    /// Starts a message for a channel that both know, if it is still open.
    fn message(&self, kind: u8, id: u32) -> Option<Vec<u8>> {
        let channel = self
            .channels
            .get(&id)
            .filter(|channel| !channel.has_sent_close)?;
        let mut message = vec![kind];
        message.put_u32(channel.theirs?);
        Some(message)
    }

    pub fn open(&mut self, kind: &str, data: &[u8]) -> Result<u32> {
        let id = self.add(Channel {
            allowed: WINDOW,
            ..Channel::default()
        });
        let mut message = vec![msg::OPEN];
        message.put_text(kind);
        message.put_u32(id);
        message.put_u32(WINDOW);
        message.put_u32(LARGEST_DATA);
        message.extend(data);
        self.transport.send(message)?;
        Ok(id)
    }

    pub fn confirm(&mut self, id: u32) -> Result<()> {
        if let Some(mut message) = self.message(msg::OPEN_CONFIRMATION, id) {
            message.put_u32(id);
            message.put_u32(WINDOW);
            message.put_u32(LARGEST_DATA);
            self.transport.send(message)?;
        }
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.allowed = WINDOW;
        }
        Ok(())
    }

    pub fn refuse(&mut self, id: u32, reason: u32, why: &str) -> Result<()> {
        if let Some(mut message) = self.message(msg::OPEN_FAILURE, id) {
            message.put_u32(reason);
            message.put_text(why);
            message.put_text("");
            self.transport.send(message)?;
        }
        self.channels.remove(&id);
        Ok(())
    }

    /// How many bytes can be sent to a channel now.
    pub fn room(&self, id: u32) -> usize {
        let channel = self.channels.get(&id);
        let channel = channel.filter(|channel| !channel.has_sent_eof && !channel.has_sent_close);
        match channel {
            Some(channel) if channel.theirs.is_some() && self.transport.has_room() => {
                channel.window.min(channel.largest).min(LARGEST_DATA) as usize
            }
            _ => 0,
        }
    }

    /// Sends data, not more than `room` allows.
    pub fn send(&mut self, id: u32, is_error: bool, data: &[u8]) -> Result<()> {
        let kind = if is_error {
            msg::EXTENDED_DATA
        } else {
            msg::DATA
        };
        let Some(mut message) = self.message(kind, id) else {
            return Ok(());
        };
        if is_error {
            message.put_u32(1);
        }
        message.put_bytes(data);
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.window = channel.window.saturating_sub(data.len() as u32);
        }
        self.transport.send(message)
    }

    /// Lets the other side send as much again as was used here.
    pub fn used(&mut self, id: u32, len: usize) -> Result<()> {
        let Some(channel) = self.channels.get_mut(&id) else {
            return Ok(());
        };
        channel.used += len as u32;
        if channel.used < WINDOW / 4 {
            return Ok(());
        }
        let used = std::mem::take(&mut channel.used);
        channel.allowed += used;
        if let Some(mut message) = self.message(msg::WINDOW_ADJUST, id) {
            message.put_u32(used);
            self.transport.send(message)?;
        }
        Ok(())
    }

    pub fn eof(&mut self, id: u32) -> Result<()> {
        let message = self.message(msg::EOF, id);
        match (message, self.channels.get_mut(&id)) {
            (Some(message), Some(channel)) if !channel.has_sent_eof => {
                channel.has_sent_eof = true;
                self.transport.send(message)
            }
            _ => Ok(()),
        }
    }

    pub fn close(&mut self, id: u32) -> Result<()> {
        let message = self.message(msg::CLOSE, id);
        match (message, self.channels.get_mut(&id)) {
            (Some(message), Some(channel)) => {
                channel.has_sent_close = true;
                self.transport.send(message)
            }
            _ => Ok(()),
        }
    }

    pub fn is_open(&self, id: u32) -> bool {
        self.channels.contains_key(&id)
    }

    pub fn request(&mut self, id: u32, kind: &str, wants_reply: bool, data: &[u8]) -> Result<()> {
        let Some(mut message) = self.message(msg::REQUEST, id) else {
            return Ok(());
        };
        message.put_text(kind);
        message.put_bool(wants_reply);
        message.extend(data);
        self.transport.send(message)
    }

    pub fn reply(&mut self, id: u32, is_done: bool) -> Result<()> {
        let kind = if is_done { msg::SUCCESS } else { msg::FAILURE };
        match self.message(kind, id) {
            Some(message) => self.transport.send(message),
            None => Ok(()),
        }
    }

    pub fn global_request(&mut self, kind: &str, wants_reply: bool, data: &[u8]) -> Result<()> {
        let mut message = vec![msg::GLOBAL_REQUEST];
        message.put_text(kind);
        message.put_bool(wants_reply);
        message.extend(data);
        self.transport.send(message)
    }

    pub fn global_reply(&mut self, data: Option<&[u8]>) -> Result<()> {
        let mut message = vec![data.map_or(msg::REQUEST_FAILURE, |_| msg::REQUEST_SUCCESS)];
        message.extend(data.unwrap_or_default());
        self.transport.send(message)
    }
}
