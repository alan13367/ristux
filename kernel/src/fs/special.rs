//! Open files that are nowhere in the tree of files: sockets, counters, timers, and
//! lists of watched files.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{
    FsResult, NodeKind, PollReady, VfsError, counter::Counter, timer::Timer, watch::Watch,
};
use crate::{
    net::{socket, unix},
    sched::Event,
};

#[derive(Clone)]
pub enum Special {
    Internet(Arc<socket::Socket>),
    Unix(Arc<unix::Socket>),
    Counter(Arc<Counter>),
    Timer(Arc<Timer>),
    Watch(Arc<Watch>),
}

/// A number for something that threads wait for with `Event::Special`.
pub fn new_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Special {
    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        match self {
            Self::Counter(counter) => counter.read(output),
            Self::Timer(timer) => timer.read(output),
            // The system calls use the functions of sockets.
            Self::Internet(_) | Self::Unix(_) | Self::Watch(_) => Err(VfsError::Invalid),
        }
    }

    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        match self {
            Self::Counter(counter) => counter.write(input),
            _ => Err(VfsError::Invalid),
        }
    }

    pub fn poll(&self) -> PollReady {
        match self {
            Self::Internet(socket) => socket.poll(),
            Self::Unix(socket) => socket.poll(),
            Self::Counter(counter) => counter.poll(),
            Self::Timer(timer) => timer.poll(),
            Self::Watch(watch) => PollReady {
                read: watch.has_ready(),
                ..PollReady::default()
            },
        }
    }

    /// Adds the events that can change the result of `poll`.
    pub fn add_events(&self, events: &mut Vec<Event>) {
        match self {
            Self::Internet(socket) => events.push(socket.event()),
            Self::Unix(socket) => socket.add_events(events),
            Self::Counter(counter) => events.push(Event::Special(counter.id)),
            Self::Timer(timer) => events.push(Event::Special(timer.id)),
            Self::Watch(watch) => watch.add_events(events),
        }
    }

    pub fn is_socket(&self) -> bool {
        matches!(self, Self::Internet(_) | Self::Unix(_))
    }

    pub fn kind(&self) -> NodeKind {
        if self.is_socket() {
            NodeKind::Socket
        } else {
            NodeKind::Fifo
        }
    }
}
