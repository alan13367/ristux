//! The connection to the D-Bus of a system for Linux.

use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
};

use crate::message::{Kind, Message, Value};

pub const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const DO_NOT_QUEUE: u32 = 4;
const OWNER: u32 = 1;

pub struct Bus {
    stream: UnixStream,
    serial: u32,
}

/// Reads the messages that come.
pub struct Incoming {
    stream: UnixStream,
    data: Vec<u8>,
}

fn broken() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "D-Bus sent something wrong")
}

impl Bus {
    /// Connects, and takes the names under which the services are known.
    pub fn connect(socket: &Path, names: &[&str]) -> io::Result<(Self, Incoming)> {
        let mut stream = UnixStream::connect(socket)?;
        // SAFETY: this call cannot fail.
        let user = unsafe { libc::getuid() }.to_string();
        let user: String = user.bytes().map(|byte| format!("{byte:02x}")).collect();
        write!(stream, "\0AUTH EXTERNAL {user}\r\n")?;
        let mut line = Vec::new();
        while !line.ends_with(b"\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte)?;
            line.push(byte[0]);
            if line.len() > 512 {
                return Err(broken());
            }
        }
        if !line.starts_with(b"OK ") {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        stream.write_all(b"BEGIN\r\n")?;

        let mut incoming = Incoming {
            stream: stream.try_clone()?,
            data: Vec::new(),
        };
        let mut bus = Self { stream, serial: 0 };
        let call = |member| Message::call(BUS, BUS_PATH, BUS, member);
        bus.ask(&mut incoming, call("Hello"))?;
        for name in names {
            let request = Message {
                body: vec![Value::text(*name), Value::U32(DO_NOT_QUEUE)],
                ..call("RequestName")
            };
            let answer = bus.ask(&mut incoming, request)?;
            if answer.body.first().and_then(Value::as_u32) != Some(OWNER) {
                return Err(io::Error::other(format!("somebody else is {name}")));
            }
        }
        // To notice when a program ends.
        let rule = "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged'";
        let request = Message {
            body: vec![Value::text(rule)],
            ..call("AddMatch")
        };
        bus.ask(&mut incoming, request)?;
        Ok((bus, incoming))
    }

    pub fn send(&mut self, message: &Message) -> io::Result<()> {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.stream.write_all(&message.to_bytes(self.serial))
    }

    /// Only at the start, when nobody else can send anything that would be lost.
    fn ask(&mut self, incoming: &mut Incoming, message: Message) -> io::Result<Message> {
        self.send(&message)?;
        loop {
            let answer = incoming.next()?;
            if answer.answers == Some(self.serial) {
                return match answer.kind {
                    Kind::Answer => Ok(answer),
                    _ => Err(io::Error::other(answer.error)),
                };
            }
        }
    }
}

impl Incoming {
    pub fn next(&mut self) -> io::Result<Message> {
        loop {
            let length = Message::length(&self.data).map_err(|_| broken())?;
            if let Some(length) = length.filter(|length| *length <= self.data.len()) {
                let message = Message::read(&self.data[..length]).map_err(|_| broken())?;
                self.data.drain(..length);
                return Ok(message);
            }
            let mut part = [0; 4096];
            match self.stream.read(&mut part) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => self.data.extend_from_slice(&part[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}
