//! Open files that are nowhere in the tree of files: sockets, counters, timers, signals,
//! lists of watched files, and the devices for input, sound, and the screen.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{
    DeviceKind, FsResult, NodeKind, Notices, PollReady, RestorePoint, SoundDevice, VfsError,
    counter::Counter, timer::Timer, watch::Watch,
};
use crate::{
    drivers::{
        display::Display,
        gpu::sharing::{Buffer, Client, Moment, SyncObject},
        input::Reader,
        wireless,
    },
    messages,
    net::{questions::Questions, socket, unix},
    process::{Holder, ProcessHandle, Record, SignalFile},
    sched::Event,
    sound::SoundFile,
};

#[derive(Clone)]
pub enum Special {
    Internet(Arc<socket::Socket>),
    Unix(Arc<unix::Socket>),
    Questions(Arc<Questions>),
    Counter(Arc<Counter>),
    Timer(Arc<Timer>),
    Watch(Arc<Watch>),
    Notices(Arc<Notices>),
    Signals(Arc<SignalFile>),
    Input(Arc<Reader>),
    Sound(Arc<SoundFile>, SoundDevice),
    Display(Arc<Display>),
    Graphics(Arc<Client>),
    /// A buffer of the GPU, news about its work, and what programs wait for there
    Buffer(Arc<Buffer>),
    Moment(Arc<Moment>),
    SyncObject(Arc<SyncObject>),
    Messages(Arc<messages::Reader>),
    Wireless(Arc<wireless::Control>),
    Sandbox(Arc<Holder>),
    Record(Arc<Record>),
    Process(Arc<ProcessHandle>),
    /// Nothing can be done with it but closing it.
    RestorePoint(#[expect(dead_code, reason = "it ends with the last of these")] Arc<RestorePoint>),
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
            Self::Sound(file, _) => file.read(output),
            Self::Display(display) => display.read(output),
            Self::Messages(reader) => reader.read(output),
            Self::Wireless(control) => control.read(output),
            Self::Record(record) => record.read(output),
            // The system calls use the functions of sockets.
            Self::Internet(_)
            | Self::Unix(_)
            | Self::Questions(_)
            | Self::Watch(_)
            | Self::Sandbox(_)
            | Self::Process(_)
            | Self::Graphics(_)
            | Self::Buffer(_)
            | Self::Moment(_)
            | Self::SyncObject(_)
            | Self::RestorePoint(_) => Err(VfsError::Invalid),
        }
    }

    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        match self {
            Self::Counter(counter) => counter.write(input),
            Self::Sound(file, _) => file.write(input),
            Self::Messages(reader) => reader.write(input),
            Self::Wireless(control) => control.write(input),
            _ => Err(VfsError::Invalid),
        }
    }

    pub fn poll(&self) -> PollReady {
        match self {
            Self::Internet(socket) => socket.poll(),
            Self::Unix(socket) => socket.poll(),
            Self::Questions(questions) => questions.poll(),
            Self::Counter(counter) => counter.poll(),
            Self::Timer(timer) => timer.poll(),
            Self::Notices(notices) => notices.poll(),
            Self::Signals(signals) => signals.poll(),
            Self::Input(reader) => reader.poll(),
            Self::Sound(file, _) => file.poll(),
            Self::Display(display) => display.poll(),
            Self::Messages(reader) => reader.poll(),
            Self::Wireless(control) => control.poll(),
            Self::Sandbox(holder) => holder.poll(),
            Self::Record(record) => record.poll(),
            Self::Process(process) => process.poll(),
            Self::Buffer(buffer) => buffer.poll(),
            Self::Moment(moment) => moment.poll(),
            Self::Graphics(_) | Self::SyncObject(_) | Self::RestorePoint(_) => PollReady::default(),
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
            Self::Questions(questions) => events.push(questions.event()),
            Self::Counter(counter) => events.push(Event::Special(counter.id)),
            Self::Timer(timer) => events.push(Event::Special(timer.id)),
            Self::Notices(notices) => events.push(notices.event()),
            Self::Signals(signals) => signals.add_events(events),
            Self::Input(reader) => events.push(Event::Special(reader.id)),
            Self::Sound(file, _) => file.add_events(events),
            Self::Display(display) => events.push(Event::Special(display.id)),
            Self::Messages(reader) => events.push(Event::Special(reader.id)),
            Self::Wireless(control) => events.push(Event::Special(control.id)),
            Self::Watch(watch) => watch.add_events(events),
            Self::Sandbox(holder) => events.push(holder.event()),
            Self::Record(record) => events.push(record.event()),
            Self::Process(process) => events.push(process.event()),
            Self::Buffer(buffer) => buffer.add_events(events),
            Self::Moment(moment) => moment.add_events(events),
            Self::Graphics(_) | Self::SyncObject(_) | Self::RestorePoint(_) => {}
        }
    }

    /// How many bytes can be read without waiting, if that is known.
    pub fn readable_bytes(&self) -> FsResult<usize> {
        match self {
            Self::Notices(notices) => Ok(notices.readable_bytes()),
            Self::Internet(socket) => socket.readable_bytes().ok_or(VfsError::Invalid),
            Self::Unix(socket) => socket.readable_bytes().ok_or(VfsError::Invalid),
            _ => Err(VfsError::NotTerminal),
        }
    }

    pub fn is_socket(&self) -> bool {
        matches!(self, Self::Internet(_) | Self::Unix(_) | Self::Questions(_))
    }

    pub fn kind(&self) -> NodeKind {
        match self {
            Self::Internet(_) | Self::Unix(_) | Self::Questions(_) => NodeKind::Socket,
            Self::Input(reader) => NodeKind::Device(DeviceKind::Input(reader.source.number)),
            Self::Sound(_, device) => NodeKind::Device(DeviceKind::Sound(*device)),
            Self::Display(_) => NodeKind::Device(DeviceKind::Display),
            Self::Graphics(_) => NodeKind::Device(DeviceKind::Graphics),
            Self::Messages(_) => NodeKind::Device(DeviceKind::Messages),
            Self::Wireless(_) => NodeKind::Device(DeviceKind::Wireless),
            _ => NodeKind::Fifo,
        }
    }
}
