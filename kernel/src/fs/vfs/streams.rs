//! Pipes and pseudoterminals. Each has a lock of its own, so programs that talk to each other through
//! one never wait for those that use files.
//!
//! The lock of a stream comes after that of the file system. Who has which end only changes for
//! pseudoterminals and named pipes with the file system alone, because their names depend on it.

use alloc::sync::Arc;

use super::{File, FsResult, Object, PollReady, Terminal, TerminalUse, VfsError, process, sched};
use crate::{
    fs::{pipe::Pipe, pty::Pty, special},
    sync::mutex::{Mutex, Rank},
};

#[derive(Clone)]
pub(super) enum Stream {
    Pipe(Arc<Mutex<Pipe>>),
    Pty(Arc<Mutex<Pty>>),
}

/// A pipe, and the number that tells it apart from all others.
#[derive(Clone)]
pub(super) struct Numbered {
    pub(super) number: usize,
    pub(super) pipe: Arc<Mutex<Pipe>>,
}

impl Numbered {
    pub(super) fn new() -> Self {
        Self {
            number: special::new_id(),
            pipe: Arc::new(Mutex::new(Rank::Stream, Pipe::new())),
        }
    }

    pub(super) fn stream(&self) -> Stream {
        Stream::Pipe(Arc::clone(&self.pipe))
    }

    pub(super) fn object(&self) -> Object {
        Object::Pipe(self.number)
    }
}

pub(super) fn new_pty(pty: Pty) -> Arc<Mutex<Pty>> {
    Arc::new(Mutex::new(Rank::Stream, pty))
}

impl File {
    fn stream(&self) -> Option<&Stream> {
        self.facts()?.stream()
    }

    pub(super) fn is_stream(&self) -> bool {
        self.stream().is_some()
    }

    pub(super) fn pty(&self) -> Option<&Mutex<Pty>> {
        match self.stream()? {
            Stream::Pty(pty) => Some(pty),
            Stream::Pipe(_) => None,
        }
    }

    pub(super) fn pipe(&self) -> Option<&Mutex<Pipe>> {
        match self.stream()? {
            Stream::Pipe(pipe) => Some(pipe),
            Stream::Pty(_) => None,
        }
    }

    /// Tells those who wait for this stream that it has changed.
    pub(super) fn tell_waiting(&self) {
        if let Some(event) = self.facts().and_then(|facts| facts.object().event()) {
            sched::notify(event);
        }
    }

    /// Reads if this is a stream.
    pub(super) fn read_stream(&self, output: &mut [u8]) -> Option<FsResult<usize>> {
        let stream = self.stream()?;
        if !self.rights().read {
            return Some(Err(VfsError::BadFd));
        }
        let result = match stream {
            Stream::Pipe(pipe) => pipe.lock().read(output),
            Stream::Pty(pty) if self.is_pty_master() => pty.lock().read_master(output),
            // `read_terminal` is for these.
            Stream::Pty(_) => Err(VfsError::Invalid),
        };
        if result.is_ok_and(|count| count > 0) {
            self.tell_waiting();
        }
        Some(result)
    }

    /// Writes if this is a stream.
    pub(super) fn write_stream(&self, input: &[u8]) -> Option<FsResult<usize>> {
        let stream = self.stream()?;
        if !self.rights().write {
            return Some(Err(VfsError::BadFd));
        }
        let result = match stream {
            Stream::Pipe(pipe) => pipe.lock().write(input),
            Stream::Pty(pty) if self.is_pty_master() => pty.lock().write_master(input),
            Stream::Pty(pty) => self.show(&mut pty.lock(), input),
        };
        if result.is_ok_and(|count| count > 0) {
            self.tell_waiting();
        }
        Some(result)
    }

    /// Output of a program, if it may write to its terminal now.
    fn show(&self, pty: &mut Pty, input: &[u8]) -> FsResult<usize> {
        if pty.terminal.stops_output()
            && let Some(terminal) = self.terminal()
        {
            process::check_foreground(terminal, pty.terminal.foreground, TerminalUse::Change)?;
        }
        if pty.is_held() && !input.is_empty() {
            return Err(VfsError::WouldBlock);
        }
        pty.write_slave(input)
    }

    /// What a program can do with a stream without waiting.
    pub(super) fn poll_stream(&self) -> Option<PollReady> {
        let rights = self.rights();
        let ready = match self.stream()? {
            Stream::Pipe(pipe) => {
                let pipe = pipe.lock();
                // Before the first writer of a named pipe, nothing has ended.
                let has_ended = pipe.writers == 0 && self.has_met(&pipe);
                PollReady {
                    read: !pipe.is_empty() || has_ended,
                    write: pipe.has_space() && pipe.readers > 0,
                    error: rights.write && pipe.readers == 0,
                    hangup: rights.read && has_ended,
                }
            }
            Stream::Pty(pty) if self.is_pty_master() => {
                let pty = pty.lock();
                PollReady {
                    read: pty.can_read_master(),
                    write: pty.can_write_master(),
                    error: pty.is_deserted(),
                    hangup: pty.is_deserted() && !pty.has_output(),
                }
            }
            Stream::Pty(pty) => {
                let pty = pty.lock();
                PollReady {
                    read: pty.can_read_slave(),
                    write: pty.can_write_slave(),
                    error: pty.masters == 0,
                    hangup: pty.masters == 0,
                }
            }
        };
        Some(PollReady {
            read: ready.read && rights.read,
            write: ready.write && rights.write,
            ..ready
        })
    }

    /// Whether the other end of a named pipe is open, or was since this one is. Always true for
    /// others.
    pub fn has_peer(&self) -> bool {
        self.pipe().is_none_or(|pipe| self.has_met(&pipe.lock()))
    }

    fn has_met(&self, pipe: &Pipe) -> bool {
        let Some(since) = self.facts().and_then(|facts| facts.waits_since) else {
            return true;
        };
        match self.rights().read {
            true => pipe.writer_count != since,
            false => pipe.reader_count != since,
        }
    }

    /// Uses the pipe that this is an end of, and tells those who wait for it.
    pub fn with_pipe<T>(&self, f: impl FnOnce(&mut Pipe) -> FsResult<T>) -> FsResult<T> {
        let pipe = self.pipe().ok_or(VfsError::BadFd)?;
        let result = f(&mut pipe.lock())?;
        self.tell_waiting();
        Ok(result)
    }

    pub fn is_pipe(&self) -> bool {
        self.pipe().is_some()
    }

    /// Lets nobody open the slave, or everyone who has the permission.
    pub fn set_pty_lock(&self, is_locked: bool) -> FsResult<()> {
        match self.pty() {
            Some(pty) if self.is_pty_master() => {
                pty.lock().locked = is_locked;
                Ok(())
            }
            _ => Err(VfsError::NotTerminal),
        }
    }
}

/// Uses the pseudoterminal with a number, if it is still there.
pub(super) fn with_pty<T>(number: usize, f: impl FnOnce(&mut Pty) -> T) -> Option<T> {
    let pty = super::look(|vfs| vfs.pty(number).cloned()).ok()?;
    let result = f(&mut pty.lock());
    Some(result)
}

impl Terminal {
    /// The group in the foreground.
    pub(super) fn foreground(self) -> Option<super::Pid> {
        match self {
            Self::Console(number) => {
                super::tty::with_console(number, |console| console.foreground)
            }
            Self::Pty(number) => with_pty(number, |pty| pty.terminal.foreground)?,
        }
    }
}
