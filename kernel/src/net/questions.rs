//! Sockets with which programs ask the kernel about the network, as with `AF_NETLINK` on Linux.
//! The system call that sends a question also makes the answers.

use alloc::{collections::VecDeque, vec::Vec};

use super::socket::SocketError;
use crate::{
    fs::{PollReady, special::new_id},
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

type Result<T> = core::result::Result<T, SocketError>;

/// Most answers that wait until the program reads them.
const MOST: usize = 1024;

pub struct Questions {
    id: usize,
    /// What the program calls this end.
    port: SpinLock<Option<u32>>,
    answers: SpinLock<VecDeque<Vec<u8>>>,
}

impl Questions {
    pub fn new() -> Self {
        Self {
            id: new_id(),
            port: SpinLock::new(None),
            answers: SpinLock::new(VecDeque::new()),
        }
    }

    pub fn event(&self) -> Event {
        Event::Special(self.id)
    }

    pub fn port(&self) -> Option<u32> {
        *self.port.lock()
    }

    pub fn set_port(&self, port: u32) {
        *self.port.lock() = Some(port);
    }

    pub fn answer(&self, message: Vec<u8>) -> Result<()> {
        {
            let mut answers = self.answers.lock();
            if answers.len() >= MOST || answers.try_reserve(1).is_err() {
                return Err(SocketError::OutOfMemory);
            }
            answers.push_back(message);
        }
        sched::notify(self.event());
        Ok(())
    }

    /// The next answer: how much of it was copied, and how long it is.
    pub fn receive(&self, output: &mut [u8], peek: bool) -> Result<(usize, usize)> {
        let mut answers = self.answers.lock();
        let message = answers.front().ok_or(SocketError::WouldBlock)?;
        let (count, len) = (message.len().min(output.len()), message.len());
        output[..count].copy_from_slice(&message[..count]);
        if !peek {
            answers.pop_front();
        }
        Ok((count, len))
    }

    pub fn poll(&self) -> PollReady {
        PollReady {
            read: !self.answers.lock().is_empty(),
            write: true,
            ..PollReady::default()
        }
    }
}
