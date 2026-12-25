//! Carries data between channels and files: terminals, pipes, and sockets.

use std::{
    collections::BTreeMap,
    collections::VecDeque,
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::fd::{AsRawFd, OwnedFd, RawFd},
};

use crate::{connection::Connection, wire::Result};

/// Files to wait for, and afterwards what can be done with them.
#[derive(Default)]
pub struct Polls(Vec<libc::pollfd>);

pub const IN: i16 = libc::POLLIN;
pub const OUT: i16 = libc::POLLOUT;

impl Polls {
    pub fn add(&mut self, file: &impl AsRawFd, events: i16) {
        self.0.push(libc::pollfd {
            fd: file.as_raw_fd(),
            events,
            revents: 0,
        });
    }

    /// Waits until something is ready, or for so many milliseconds.
    pub fn wait(&mut self, timeout: Option<u64>) -> io::Result<()> {
        let timeout = timeout.map_or(-1, |time| time.min(i32::MAX as u64) as i32);
        // SAFETY: The list is valid during the call.
        let count = unsafe { libc::poll(self.0.as_mut_ptr(), self.0.len() as _, timeout) };
        if count < 0 {
            let err = io::Error::last_os_error();
            self.0.clear();
            // The caller looks at what has changed, and comes again.
            return if err.kind() == ErrorKind::Interrupted {
                Ok(())
            } else {
                Err(err)
            };
        }
        Ok(())
    }

    /// Whether a file has something for one of these events, which errors count as.
    pub fn is_ready(&self, file: &impl AsRawFd, events: i16) -> bool {
        let fd: RawFd = file.as_raw_fd();
        let wanted = events | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
        let mut found = self
            .0
            .iter()
            .filter(|poll| poll.fd == fd && poll.events & events != 0);
        found.any(|poll| poll.revents & wanted != 0)
    }
}

pub fn never_wait(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: These calls only change flags of the file.
    let result = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK)
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn must_wait(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

/// Where data of a channel goes.
struct Sink {
    file: File,
    waiting: VecDeque<u8>,
    /// How much is written at once. If the file can make us wait, only a little.
    portion: usize,
    is_socket: bool,
    ends: bool,
}

/// The files of one channel.
#[derive(Default)]
pub struct Relay {
    /// What is read, and whether it is for errors.
    sources: Vec<(File, bool)>,
    /// For data, and for errors.
    sinks: [Option<Sink>; 2],
    /// Whether the end of all sources is told to the other side.
    keeps_open: bool,
    has_ended: bool,
}

/// Pipes always have room for this much when they say that they are ready.
const SMALL_PORTION: usize = 4096;

impl Relay {
    pub fn read_from(mut self, file: impl Into<OwnedFd>, is_error: bool) -> Self {
        self.sources.push((File::from(file.into()), is_error));
        self
    }

    /// `is_shared` is for files that others use, too, which cannot be told never to wait.
    pub fn write_to(mut self, file: impl Into<OwnedFd>, is_error: bool, is_shared: bool) -> Self {
        self.sinks[usize::from(is_error)] = Some(Sink {
            file: File::from(file.into()),
            waiting: VecDeque::new(),
            portion: if is_shared { SMALL_PORTION } else { usize::MAX },
            is_socket: false,
            ends: false,
        });
        self
    }

    /// Both directions of a connection.
    pub fn of_socket(socket: impl Into<OwnedFd>) -> io::Result<Self> {
        let socket = socket.into();
        never_wait(&socket)?;
        let other = socket.try_clone()?;
        let mut relay = Self::default()
            .read_from(socket, false)
            .write_to(other, false, false);
        if let Some(sink) = &mut relay.sinks[0] {
            sink.is_socket = true;
        }
        Ok(relay)
    }

    /// Whether everything that was read is on its way, and nothing more will come.
    pub fn is_read(&self) -> bool {
        self.sources.is_empty()
    }

    pub fn is_written(&self) -> bool {
        self.sinks
            .iter()
            .flatten()
            .all(|sink| sink.waiting.is_empty())
    }

    /// Reads no more, as nobody wants the data.
    pub fn stop_reading(&mut self, is_error: bool) {
        self.sources.retain(|(_, own)| *own != is_error);
    }

    pub fn stop_reading_all(&mut self) {
        self.sources.clear();
    }

    /// Writes these bytes, too, as if they had come from the other side.
    pub fn show(&mut self, bytes: &[u8]) {
        if let Some(sink) = &mut self.sinks[0] {
            sink.waiting.extend(bytes);
        }
    }
}

/// Gets what was read from a file before it is sent, and can change it.
pub type Filter<'a> = &'a mut dyn FnMut(u32, &mut Vec<u8>);

#[derive(Default)]
pub struct Relays(pub BTreeMap<u32, Relay>);

impl Relays {
    pub fn add_polls(&self, connection: &Connection, polls: &mut Polls) {
        for (id, relay) in &self.0 {
            if connection.room(*id) > 0 {
                relay
                    .sources
                    .iter()
                    .for_each(|(file, _)| polls.add(file, IN));
            }
            let sinks = relay.sinks.iter().flatten();
            sinks
                .filter(|sink| !sink.waiting.is_empty())
                .for_each(|sink| polls.add(&sink.file, OUT));
        }
    }

    /// Takes data for a channel.
    pub fn receive(
        &mut self,
        connection: &mut Connection,
        id: u32,
        is_error: bool,
        data: &[u8],
    ) -> Result<()> {
        let sink = self
            .0
            .get_mut(&id)
            .and_then(|relay| relay.sinks[usize::from(is_error)].as_mut());
        match sink {
            Some(sink) => sink.waiting.extend(data),
            // It goes nowhere, but the other side must not wait.
            None => connection.used(id, data.len())?,
        }
        Ok(())
    }

    /// The other side will send no more.
    pub fn end(&mut self, id: u32) {
        if let Some(relay) = self.0.get_mut(&id) {
            relay
                .sinks
                .iter_mut()
                .flatten()
                .for_each(|sink| sink.ends = true);
            relay.close_sinks();
        }
    }

    /// Reads and writes what is ready. `polls` has the answers for `add_polls`.
    pub fn run(
        &mut self,
        connection: &mut Connection,
        polls: &Polls,
        filter: Filter,
    ) -> Result<()> {
        for (id, relay) in &mut self.0 {
            relay.write(*id, connection, polls)?;
            relay.read(*id, connection, polls, filter)?;
        }
        Ok(())
    }
}

impl Relay {
    fn close_sinks(&mut self) {
        for sink in &mut self.sinks {
            if let Some(own) = sink.take_if(|own| own.ends && own.waiting.is_empty())
                && own.is_socket
            {
                // SAFETY: This is a system call on our own file.
                unsafe { libc::shutdown(own.file.as_raw_fd(), libc::SHUT_WR) };
            }
        }
    }

    fn write(&mut self, id: u32, connection: &mut Connection, polls: &Polls) -> Result<()> {
        for sink in &mut self.sinks {
            let Some(own) = sink else {
                continue;
            };
            if own.waiting.is_empty() || !polls.is_ready(&own.file, OUT) {
                continue;
            }
            let (first, _) = own.waiting.as_slices();
            match own.file.write(&first[..first.len().min(own.portion)]) {
                Ok(count) => {
                    own.waiting.drain(..count);
                    connection.used(id, count)?;
                }
                Err(err) if must_wait(&err) => {}
                Err(_) => {
                    connection.used(id, own.waiting.len())?;
                    *sink = None;
                    // So that a program at the other side does not write for ever
                    connection.request(id, "eow@openssh.com", false, &[])?;
                }
            }
        }
        self.close_sinks();
        Ok(())
    }

    fn read(
        &mut self,
        id: u32,
        connection: &mut Connection,
        polls: &Polls,
        filter: Filter,
    ) -> Result<()> {
        let is_ready = |(file, _): &(File, bool)| polls.is_ready(file, IN);
        if !self.sources.is_empty() && !self.sources.iter().any(is_ready) {
            return Ok(());
        }
        let mut buffer = [0; 32 << 10];
        let mut failed = Ok(());
        self.sources.retain_mut(|(file, is_error)| {
            let room = connection.room(id).min(buffer.len());
            if room == 0 || !polls.is_ready(file, IN) {
                return true;
            }
            match file.read(&mut buffer[..room]) {
                Ok(0) => false,
                Ok(count) => {
                    let mut data = buffer[..count].to_vec();
                    filter(id, &mut data);
                    if !data.is_empty() && failed.is_ok() {
                        failed = connection.send(id, *is_error, &data);
                    }
                    true
                }
                // A terminal without programs gives an error.
                Err(err) => must_wait(&err),
            }
        });
        failed?;
        if self.sources.is_empty() && !self.has_ended && !self.keeps_open {
            self.has_ended = true;
            connection.eof(id)?;
        }
        Ok(())
    }

    /// The end of what is read is not told, because the caller does it.
    pub fn keep_open(mut self) -> Self {
        self.keeps_open = true;
        self
    }

    /// Whether both directions of a forwarded connection are at their end.
    pub fn is_done(&self) -> bool {
        self.sources.is_empty() && self.sinks.iter().all(Option::is_none)
    }
}
