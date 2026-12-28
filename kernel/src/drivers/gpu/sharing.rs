//! What programs have of the GPU: buffers, news about work, and names for them. Buffers and news
//! can go to other programs as open files.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

use super::{Gpu, fence::Fence, queue::Queue, vm::Vm};
use crate::{
    fs::{FsResult, PollReady, VfsError, special::new_id},
    memory::{address_space::SharedMemory, frame_allocator::FRAME_SIZE},
    sched::{self, Event},
    security::sandbox::Place,
    sync::spinlock::SpinLock,
};

/// How many things of each kind a program can have.
const MOST: usize = 1 << 16;

/// Memory for engines, programs, and the screen.
pub struct Buffer {
    pub memory: Arc<SharedMemory>,
    pub size: usize,
    /// Work that somebody has told us about, and whether it writes. As on Linux with `xe`, nobody
    /// finds out by themselves what work does with a buffer.
    work: SpinLock<Vec<(Arc<Fence>, bool)>>,
}

impl Buffer {
    /// `is_uncached` is for the screen, which does not look into the caches.
    pub fn new(size: usize, is_uncached: bool, sandbox: Place) -> FsResult<Arc<Self>> {
        let memory = SharedMemory::for_device(size, is_uncached, sandbox);
        let memory = memory.map_err(|_| VfsError::OutOfMemory)?;
        Ok(Arc::new(Self {
            size: memory.len(),
            memory,
            work: SpinLock::new(Vec::new()),
        }))
    }

    pub fn add_work(&self, fences: &[Arc<Fence>], writes: bool) {
        let mut work = self.work.lock();
        work.retain(|(fence, _)| !fence.is_done());
        work.extend(fences.iter().map(|fence| (Arc::clone(fence), writes)));
    }

    /// What has to be done before somebody reads it, or writes to it.
    pub fn work(&self, for_writing: bool) -> Vec<Arc<Fence>> {
        let work = self.work.lock();
        work.iter()
            .filter(|(fence, writes)| (for_writing || *writes) && !fence.is_done())
            .map(|(fence, _)| Arc::clone(fence))
            .collect()
    }

    pub fn poll(&self) -> PollReady {
        PollReady {
            read: self.work(false).is_empty(),
            write: self.work(true).is_empty(),
            ..PollReady::default()
        }
    }

    pub fn add_events(&self, events: &mut Vec<Event>) {
        events.extend(self.work(true).iter().map(|fence| fence.event()));
    }
}

/// News about some pieces of work, as an open file.
pub struct Moment {
    pub fences: Vec<Arc<Fence>>,
}

impl Moment {
    pub fn is_done(&self) -> bool {
        self.fences.iter().all(|fence| fence.is_done())
    }

    pub fn poll(&self) -> PollReady {
        PollReady {
            read: self.is_done(),
            ..PollReady::default()
        }
    }

    pub fn add_events(&self, events: &mut Vec<Event>) {
        events.extend(self.fences.iter().map(|fence| fence.event()));
    }
}

/// Something that programs wait for, whose fences come and go. Its points are numbers that grow,
/// and one is only done when all those before it are.
pub struct SyncObject {
    id: usize,
    state: SpinLock<Points>,
}

#[derive(Default)]
struct Points {
    /// Not done yet, or the last one
    points: Vec<(u64, Vec<Arc<Fence>>)>,
    /// The last one that is done
    passed: u64,
    has_any: bool,
}

impl Points {
    fn tidy(&mut self) {
        let is_done = |(_, fences): &(u64, Vec<Arc<Fence>>)| fences.iter().all(|it| it.is_done());
        let done = self.points.iter().take_while(|it| is_done(it)).count();
        if let Some((point, _)) = done.checked_sub(1).and_then(|last| self.points.get(last)) {
            self.passed = self.passed.max(*point);
        }
        self.points.drain(..done);
    }
}

impl SyncObject {
    pub fn new(is_done: bool) -> Arc<Self> {
        Arc::new(Self {
            id: new_id(),
            state: SpinLock::new(Points {
                has_any: is_done,
                ..Points::default()
            }),
        })
    }

    pub fn event(&self) -> Event {
        Event::Special(self.id)
    }

    /// Adds a point, or replaces everything if the point is 0.
    pub fn set(&self, point: u64, fences: Vec<Arc<Fence>>) {
        let old;
        {
            let mut state = self.state.lock();
            if point == 0 {
                old = core::mem::take(&mut *state);
            } else {
                old = Points::default();
            }
            let point = point.max(state.points.last().map_or(state.passed, |last| last.0));
            state.points.push((point, fences));
            state.has_any = true;
            state.tidy();
        }
        drop(old);
        sched::notify(self.event());
    }

    pub fn reset(&self) {
        let old = core::mem::take(&mut *self.state.lock());
        drop(old);
        sched::notify(self.event());
    }

    /// What has to be done before a point is, or nothing if nobody has said yet what that is. The
    /// point 0 stands for everything so far.
    pub fn find(&self, point: u64) -> Option<Vec<Arc<Fence>>> {
        let mut state = self.state.lock();
        state.tidy();
        let last = state.points.last().map_or(state.passed, |last| last.0);
        if !state.has_any || point > last {
            return None;
        }
        let end = match point {
            0 => state.points.len(),
            _ if point <= state.passed => 0,
            _ => state.points.partition_point(|it| it.0 < point) + 1,
        };
        let fences = state.points[..end].iter().flat_map(|it| &it.1);
        Some(fences.filter(|it| !it.is_done()).cloned().collect())
    }

    /// The last point that is done, or that somebody has added.
    pub fn point(&self, is_added: bool) -> u64 {
        let mut state = self.state.lock();
        state.tidy();
        match state.points.last() {
            Some(last) if is_added => last.0,
            _ => state.passed,
        }
    }
}

/// Things with numbers from 1 on.
struct Names<T> {
    things: BTreeMap<u32, T>,
    next: u32,
}

impl<T: Clone> Names<T> {
    const fn new() -> Self {
        Self {
            things: BTreeMap::new(),
            next: 1,
        }
    }

    fn add(&mut self, thing: T) -> FsResult<u32> {
        if self.things.len() >= MOST {
            return Err(VfsError::OutOfMemory);
        }
        while self.next == 0 || self.things.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1);
        }
        let name = self.next;
        self.next = self.next.wrapping_add(1);
        self.things.insert(name, thing);
        Ok(name)
    }
}

/// Where a program hands in work.
#[derive(Clone)]
pub enum Entry {
    Queue(Arc<Queue>),
    /// Changes of addresses
    Changes(Arc<Vm>),
}

/// The open file. Nobody else can use its names.
pub struct Client {
    gpu: &'static Gpu,
    buffers: SpinLock<Names<Arc<Buffer>>>,
    vms: SpinLock<Names<Arc<Vm>>>,
    entries: SpinLock<Names<Entry>>,
    objects: SpinLock<Names<Arc<SyncObject>>>,
}

pub fn open() -> FsResult<Arc<Client>> {
    let gpu = super::get().ok_or(VfsError::NoDevice)?;
    Ok(Arc::new(Client {
        gpu,
        buffers: SpinLock::new(Names::new()),
        vms: SpinLock::new(Names::new()),
        entries: SpinLock::new(Names::new()),
        objects: SpinLock::new(Names::new()),
    }))
}

/// Methods to add, find, and remove one kind of thing. What is removed is dropped without the lock.
macro_rules! names {
    ($list:ident, $kind:ty, $add:ident, $find:ident, $remove:ident) => {
        pub fn $add(&self, thing: $kind) -> FsResult<u32> {
            self.$list.lock().add(thing)
        }

        pub fn $find(&self, name: u32) -> Option<$kind> {
            self.$list.lock().things.get(&name).cloned()
        }

        pub fn $remove(&self, name: u32) -> Option<$kind> {
            self.$list.lock().things.remove(&name)
        }
    };
}

impl Client {
    names!(vms, Arc<Vm>, add_vm, vm, remove_vm);
    names!(entries, Entry, add_entry, entry, remove_entry);
    names!(objects, Arc<SyncObject>, add_object, object, remove_object);

    pub fn gpu(&self) -> &'static Gpu {
        self.gpu
    }

    /// The same buffer always has the same name.
    pub fn add_buffer(&self, buffer: Arc<Buffer>) -> FsResult<u32> {
        let mut buffers = self.buffers.lock();
        let mut others = buffers.things.iter();
        let same = others.find(|(_, other)| Arc::ptr_eq(other, &buffer));
        match same {
            Some((&name, _)) => Ok(name),
            None => buffers.add(buffer),
        }
    }

    pub fn buffer(&self, name: u32) -> Option<Arc<Buffer>> {
        self.buffers.lock().things.get(&name).cloned()
    }

    pub fn remove_buffer(&self, name: u32) -> Option<Arc<Buffer>> {
        self.buffers.lock().things.remove(&name)
    }

    /// What is at a position of the file for `mmap`: the upper half is the name of a buffer.
    pub fn mapping(&self, offset: usize, len: usize) -> FsResult<(Arc<SharedMemory>, usize)> {
        let buffer = self.buffer((offset >> 32) as u32);
        let buffer = buffer.ok_or(VfsError::Invalid)?;
        let offset = offset & 0xffff_ffff;
        part_of(&buffer, offset, len)
    }
}

/// A part of a buffer for a program.
pub fn part_of(buffer: &Buffer, offset: usize, len: usize) -> FsResult<(Arc<SharedMemory>, usize)> {
    let end = offset.checked_add(len.next_multiple_of(FRAME_SIZE));
    match end.is_some_and(|end| end <= buffer.size) {
        true => Ok((Arc::clone(&buffer.memory), offset)),
        false => Err(VfsError::Invalid),
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        for entry in self.entries.get_mut().things.values() {
            if let Entry::Queue(queue) = entry {
                self.gpu.abandon(queue);
            }
        }
    }
}
