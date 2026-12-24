//! Open files that are nowhere in the tree of files: sockets, counters, timers, signals,
//! lists of watched files, and the devices for input.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{
    DeviceKind, FsResult, NodeKind, Notices, PollReady, VfsError, counter::Counter, timer::Timer,
    watch::Watch,
};
use crate::{
    drivers::input::Reader,
    net::{socket, unix},
    process::SignalFile,
    sched::Event,
};

#[derive(Clone)]
pub enum Special {
    Internet(Arc<socket::Socket>),
    Unix(Arc<unix::Socket>),
    Counter(Arc<Counter>),
    Timer(Arc<Timer>),
    Watch(Arc<Watch>),
    Notices(Arc<Notices>),
    Signals(Arc<SignalFile>),
    Input(Arc<Reader>),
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
            Self::Notices(notices) => notices.read(output),
            Self::Signals(signals) => signals.read(output),
            Self::Input(reader) => reader.read(output),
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
            Self::Notices(notices) => notices.poll(),
            Self::Signals(signals) => signals.poll(),
            Self::Input(reader) => reader.poll(),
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
            Self::Notices(notices) => events.push(notices.event()),
            Self::Signals(signals) => signals.add_events(events),
            Self::Input(reader) => events.push(Event::Special(reader.id)),
            Self::Watch(watch) => watch.add_events(events),
        }
    }

    /// How many bytes can be read without waiting, if that is known.
    pub fn readable_bytes(&self) -> FsResult<usize> {
        match self {
            Self::Notices(notices) => Ok(notices.readable_bytes()),
            _ => Err(VfsError::NotTerminal),
        }
    }

    pub fn is_socket(&self) -> bool {
        matches!(self, Self::Internet(_) | Self::Unix(_))
    }

    pub fn kind(&self) -> NodeKind {
        match self {
            Self::Internet(_) | Self::Unix(_) => NodeKind::Socket,
            Self::Input(reader) => NodeKind::Device(DeviceKind::Input(reader.source.number)),
            _ => NodeKind::Fifo,
        }
    }
}
