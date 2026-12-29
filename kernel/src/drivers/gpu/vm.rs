//! The addresses of a program for the engines, and what is there.

use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU32, Ordering};

use super::{
    Gpu,
    fence::Fence,
    memory::{Tables, Target},
};
use crate::{
    memory::{address_space::SharedMemory, frame_allocator::FRAME_SIZE, paging::PagingError},
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
};

/// The memory that the engines see when they work for one program.
pub struct Vm {
    root: u64,
    space: Mutex<Space>,
    /// The engines that may remember something else than what the tables say, with a bit for each
    changed: AtomicU32,
    /// Work that is not done yet
    work: SpinLock<Vec<Arc<Fence>>>,
}

struct Space {
    tables: Tables,
    /// What is where, by the first address
    bindings: BTreeMap<u64, Binding>,
    /// Changes that wait for work, in their order
    waiting: VecDeque<Waiting>,
}

struct Binding {
    end: u64,
    /// The memory, and the position in it. `None` reads zeros.
    memory: Option<(Arc<SharedMemory>, usize)>,
}

struct Waiting {
    changes: Vec<Change>,
    waits: Vec<Arc<Fence>>,
    /// The work of the program from before, which has to be done before something is taken away.
    /// What it hands in later may wait for this change, so this must not wait for that.
    before: Vec<Arc<Fence>>,
    done: Arc<Fence>,
}

/// Something new at an address. All numbers can be divided by the size of a page.
pub struct Change {
    pub start: u64,
    pub end: u64,
    pub new: New,
}

pub enum New {
    Memory {
        memory: Arc<SharedMemory>,
        offset: usize,
        kind: u8,
        is_writable: bool,
    },
    /// Reads zeros, and forgets what is written.
    Zeros,
    Nothing,
}

/// Memory that an engine may still use, and until when.
pub struct Old {
    work: Vec<Arc<Fence>>,
    _memory: Vec<Arc<SharedMemory>>,
}

impl Old {
    pub fn is_unused(&self) -> bool {
        self.work.iter().all(|fence| fence.is_done())
    }
}

impl Vm {
    pub fn new(has_empty_page: bool) -> Result<Arc<Self>, PagingError> {
        let tables = Tables::new(has_empty_page)?;
        Ok(Arc::new(Self {
            root: tables.root(),
            space: Mutex::new(
                Rank::Graphics,
                Space {
                    tables,
                    bindings: BTreeMap::new(),
                    waiting: VecDeque::new(),
                },
            ),
            changed: AtomicU32::new(!0),
            work: SpinLock::new(Vec::new()),
        }))
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    /// Whether something has changed since the last call for this engine.
    pub fn takes_changes(&self, engine: usize) -> bool {
        let bit = 1 << engine;
        self.changed.fetch_and(!bit, Ordering::AcqRel) & bit != 0
    }

    /// Says that the engine has not forgotten anything after `takes_changes`.
    pub fn keep_changes(&self, engine: usize) {
        self.changed.fetch_or(1 << engine, Ordering::AcqRel);
    }

    pub fn add_work(&self, fence: &Arc<Fence>) {
        let mut work = self.work.lock();
        work.retain(|fence| !fence.is_done());
        work.push(Arc::clone(fence));
    }

    /// What is not done yet.
    pub fn work(&self) -> Vec<Arc<Fence>> {
        let work = self.work.lock();
        work.iter()
            .filter(|fence| !fence.is_done())
            .cloned()
            .collect()
    }

    /// Makes changes after something else is done, and after the work so far if they take something
    /// away. Memory is only free when no work is left at all. `done` is finished afterwards.
    pub fn change(
        self: &Arc<Self>,
        gpu: &'static Gpu,
        changes: Vec<Change>,
        waits: Vec<Arc<Fence>>,
        done: Arc<Fence>,
    ) -> Result<(), PagingError> {
        let mut space = self.space.lock();
        space.waiting.push_back(Waiting {
            changes,
            waits,
            before: self.work(),
            done,
        });
        let is_first = space.waiting.len() == 1;
        if is_first {
            self.go_on(gpu, &mut space)?;
        }
        if !space.waiting.is_empty() {
            drop(space);
            gpu.add_changing(self);
        }
        Ok(())
    }

    /// Makes the changes that need not wait any more, and says whether others are left.
    pub fn tend(&self, gpu: &'static Gpu) -> bool {
        let mut space = self.space.lock();
        // Nobody is there to be told. The fence says it.
        let _ = self.go_on(gpu, &mut space);
        !space.waiting.is_empty()
    }

    fn go_on(&self, gpu: &'static Gpu, space: &mut Space) -> Result<(), PagingError> {
        let mut result = Ok(());
        while let Some(next) = space.waiting.front_mut() {
            next.waits.retain(|fence| !fence.is_done());
            if !next.waits.is_empty() {
                break;
            }
            let bindings = &space.bindings;
            let takes_away = |change: &Change| has_any(bindings, change.start, change.end);
            if next.changes.iter().any(takes_away) {
                next.before.retain(|fence| !fence.is_done());
                if !next.before.is_empty() {
                    break;
                }
            }
            let Some(next) = space.waiting.pop_front() else {
                break;
            };
            let mut old = Vec::new();
            let made = next
                .changes
                .into_iter()
                .try_for_each(|change| space.apply(change, &mut old));
            self.changed.store(!0, Ordering::Release);
            if !old.is_empty() {
                gpu.add_old(Old {
                    work: self.work(),
                    _memory: old,
                });
            }
            gpu.finish_change(&next.done, made.is_ok());
            result = result.and(made);
        }
        result
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // Others can still wait for changes that nobody makes any more.
        for waiting in self.space.get_mut().waiting.drain(..) {
            waiting.done.finish(false);
        }
    }
}

fn has_any(bindings: &BTreeMap<u64, Binding>, start: u64, end: u64) -> bool {
    let before = bindings.range(..end).next_back();
    before.is_some_and(|(_, binding)| binding.end > start)
}

impl Space {
    fn apply(
        &mut self,
        change: Change,
        old: &mut Vec<Arc<SharedMemory>>,
    ) -> Result<(), PagingError> {
        let Change { start, end, new } = change;
        self.make_room(start, end, old);
        let memory = match new {
            New::Nothing => {
                self.tables.clear(start, end);
                return Ok(());
            }
            New::Zeros => {
                let count = (end - start) as usize / FRAME_SIZE;
                self.tables
                    .set(start, core::iter::repeat_n(Target::Nothing, count))?;
                None
            }
            New::Memory {
                memory,
                offset,
                kind,
                is_writable,
            } => {
                let first = offset / FRAME_SIZE;
                let count = (end - start) as usize / FRAME_SIZE;
                let frames = memory.frames(first, count)?;
                let targets = frames.into_iter().map(|address| Target::Frame {
                    address,
                    kind,
                    is_writable,
                });
                self.tables.set(start, targets)?;
                Some((memory, offset))
            }
        };
        self.bindings.insert(start, Binding { end, memory });
        Ok(())
    }

    /// Removes what was there from the list. What lies partly outside stays there.
    fn make_room(&mut self, start: u64, end: u64, old: &mut Vec<Arc<SharedMemory>>) {
        while let Some((&first, _)) = self
            .bindings
            .range(..end)
            .next_back()
            .filter(|(_, binding)| binding.end > start)
        {
            let Some(binding) = self.bindings.remove(&first) else {
                break;
            };
            let part = |from: u64, to: u64| Binding {
                end: to,
                memory: binding
                    .memory
                    .as_ref()
                    .map(|(memory, offset)| (Arc::clone(memory), offset + (from - first) as usize)),
            };
            if first < start {
                self.bindings.insert(first, part(first, start));
            }
            if binding.end > end {
                self.bindings.insert(end, part(end, binding.end));
            }
            old.extend(binding.memory.map(|(memory, _)| memory));
        }
    }

    /// Everything that is there, for a program that wants all of it to go away.
    fn everything(&self) -> Vec<Change> {
        let bindings = self.bindings.iter();
        bindings
            .map(|(&start, binding)| Change {
                start,
                end: binding.end,
                new: New::Nothing,
            })
            .collect()
    }
}

impl Vm {
    /// The changes that remove a buffer, or everything.
    pub fn removals(&self, memory: Option<&Arc<SharedMemory>>) -> Vec<Change> {
        let space = self.space.lock();
        let Some(memory) = memory else {
            return space.everything();
        };
        let bindings = space.bindings.iter().filter(|(_, binding)| {
            let other = binding.memory.as_ref();
            other.is_some_and(|(other, _)| Arc::ptr_eq(other, memory))
        });
        bindings
            .map(|(&start, binding)| Change {
                start,
                end: binding.end,
                new: New::Nothing,
            })
            .collect()
    }
}
