//! Brings changes to the disk, some seconds after they were made.
//!
//! Only volumes with a journal need this. A thread of the kernel does the work, without having
//! the file system for that time.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use super::{Mount, Vfs, Volume, with_vfs};
use crate::{
    fs::{
        ext2::journal::{HAS_CHANGED, Progress, Work, waiting_blocks},
        node::{FsResult, VfsError},
    },
    memory::frame_allocator,
    process,
    sched::{self, Event},
    time,
};

/// How long a change waits for others.
const DELAY: u64 = 5_000_000_000;
/// After this time without changes, everything goes from the journal to its place.
const QUIET: u64 = 10_000_000_000;
/// How long to wait after there was no memory.
const RETRY: u64 = 100_000_000;
/// The most blocks that wait for the disk, and which part of the memory they may fill.
const MOST_WAITING: usize = 16 * 1024;
const WAITING_SHARE: usize = 16;

/// Somebody waits for the changes to be saved, or there are many.
static IS_URGENT: AtomicBool = AtomicBool::new(false);
static HAS_THREAD: AtomicBool = AtomicBool::new(false);

pub fn init() {
    if sched::start_server(serve) {
        HAS_THREAD.store(true, Ordering::Relaxed);
    } else {
        crate::println!("No memory for the thread that saves files.");
    }
}

extern "C" fn serve(_: usize) {
    let wait = |deadline, is_ready: &dyn Fn() -> bool| {
        sched::wait_without_signals(&[Event::Saving], deadline, || is_ready().then_some(()))
    };
    let is_urgent = || IS_URGENT.load(Ordering::Acquire);
    let has_changed = || HAS_CHANGED.load(Ordering::Acquire) || is_urgent();
    let mut is_in_journal = false;
    loop {
        let quiet_end = is_in_journal.then(|| time::uptime_nanos() + QUIET);
        if wait(quiet_end, &has_changed).is_err() {
            save_volumes(true);
            is_in_journal = false;
            continue;
        }
        let _ = wait(Some(time::uptime_nanos() + DELAY), &is_urgent);
        // In this order, what changes from now on is noticed.
        IS_URGENT.store(false, Ordering::Release);
        HAS_CHANGED.store(false, Ordering::Release);
        save_volumes(false);
        is_in_journal = true;
    }
}

/// Makes all transactions safe. With `empties`, everything goes from the journals to its place
/// after that.
fn save_volumes(empties: bool) {
    let volumes: Vec<u32> = with_vfs(|vfs| {
        let mounts = vfs.mounts.iter().flatten();
        let volumes = mounts.filter(|mount| matches!(mount.volume, Volume::Ext2(_)));
        volumes.map(|mount| mount.id).collect()
    });
    for id in volumes {
        save(id, false);
        if empties {
            save(id, true);
        }
    }
}

fn save(id: u32, empties: bool) {
    let with_volume = |f: &mut dyn FnMut(&mut super::Ext2Fs) -> FsResult<Option<Work>>| {
        with_vfs(|vfs| {
            let mount = vfs.mounts.iter_mut().flatten().find(|mount| mount.id == id);
            match mount.map(|mount| &mut mount.volume) {
                Some(Volume::Ext2(fs)) => f(fs),
                // It was unmounted meanwhile.
                _ => Ok(None),
            }
        })
    };
    let work = loop {
        let work = with_volume(&mut |fs| match empties {
            true => Ok(fs.begin_emptying()),
            false => fs.begin_saving(),
        });
        match work {
            Err(VfsError::OutOfMemory) => sched::pause(RETRY),
            Err(_) | Ok(None) => return,
            Ok(Some(work)) => break work,
        }
    };
    let result = loop {
        match work.run() {
            Err(VfsError::OutOfMemory) => sched::pause(RETRY),
            result => break result,
        }
    };
    let mut done = Some((work, result));
    let _ = with_volume(&mut |fs| {
        if let Some((work, result)) = done.take() {
            fs.finish_saving(work, result);
        }
        Ok(None)
    });
    sched::notify(Event::Saved);
}

fn hurry() {
    IS_URGENT.store(true, Ordering::Release);
    sched::notify(Event::Saving);
}

/// Waits until a transaction is safe.
fn wait_for((progress, transaction): (Arc<Progress>, u64)) -> FsResult<()> {
    if let Some(result) = progress.check(transaction) {
        return result;
    }
    hurry();
    let check = || progress.check(transaction);
    match sched::wait_without_signals(&[Event::Saved], None, check) {
        Ok(result) => result,
        Err(_) => Err(VfsError::OutOfMemory),
    }
}

/// Waits until everything that has changed until now is safe: on one volume, by the number of
/// its mount, or on all.
pub fn wait_for_changes(volume: Option<u32>) -> FsResult<()> {
    if !HAS_THREAD.load(Ordering::Relaxed) {
        return Ok(());
    }
    let changes: Vec<_> = with_vfs(|vfs| {
        let mounts = vfs.mounts.iter().flatten();
        let mounts = mounts.filter(|mount| volume.is_none_or(|volume| mount.id == volume));
        let progress = mounts.map(|mount| match &mount.volume {
            Volume::Ext2(fs) => fs.progress(),
            _ => None,
        });
        progress.flatten().collect()
    });
    let results: Vec<_> = changes.into_iter().map(wait_for).collect();
    results.into_iter().collect()
}

/// Lets a program that writes faster than the disk wait for it. The caller has no locks.
pub fn wait_for_room() {
    let waiting = waiting_blocks();
    // Few blocks are always fine.
    if waiting < MOST_WAITING / WAITING_SHARE {
        return;
    }
    let most = MOST_WAITING.min(frame_allocator::stats().total_frames / WAITING_SHARE);
    if waiting >= most / 2 {
        if !IS_URGENT.load(Ordering::Relaxed) {
            hurry();
        }
        // The thread takes the blocks of one transaction while the next ones come.
        if waiting >= most && HAS_THREAD.load(Ordering::Relaxed) {
            let has_room = || (waiting_blocks() < most).then_some(());
            // An error of the disk must not stop programs for ever.
            let end = time::uptime_nanos() + DELAY;
            let _ = sched::wait_without_signals(&[Event::Saved], Some(end), has_room);
        }
    }
}

/// How often a change waits for memory.
const MOST_TRIES: usize = 16;
/// Somebody else could change the same files all the time.
const MOST_COPIES: usize = 16;

/// Repeats something that failed for want of space, once blocks that were freed shortly before
/// can be used again, or because files have to be copied into a layer first. The caller has no
/// locks.
pub fn with_space<T>(mut f: impl FnMut(&mut Vfs) -> FsResult<T>) -> FsResult<T> {
    for _ in 0..MOST_COPIES {
        let mut wanted = None;
        let result = with_free_blocks(|vfs| {
            let result = f(vfs);
            wanted = vfs.wanted.take();
            result
        });
        match (result, wanted) {
            (Err(VfsError::IsBelow), Some(copy)) => copy.run()?,
            (result, _) => return result,
        }
    }
    Err(VfsError::Busy)
}

fn with_free_blocks<T>(mut f: impl FnMut(&mut Vfs) -> FsResult<T>) -> FsResult<T> {
    let mut tries = 0;
    let (result, may_repeat) = loop {
        let (result, may_repeat) = with_vfs(|vfs| {
            let result = vfs.prepare_change().and_then(|()| f(vfs));
            let may_repeat = vfs.has_held_blocks();
            (result, may_repeat)
        });
        match result {
            // What waits for the disk may have all of it.
            Err(VfsError::OutOfMemory) if tries < MOST_TRIES && process::make_room() => tries += 1,
            _ => break (result, may_repeat),
        }
    };
    let may_repeat = may_repeat && matches!(result, Err(VfsError::NoSpace));
    match may_repeat && wait_for_changes(None).is_ok() {
        true => with_vfs(f),
        false => result,
    }
}

/// The same for a change of names, which waits if there are too many.
pub fn change_names<T>(f: impl FnMut(&mut Vfs) -> FsResult<T>) -> FsResult<T> {
    wait_for_room();
    with_space(f)
}

impl Vfs {
    /// See `Ext2Fs::prepare`.
    pub(super) fn prepare_change(&mut self) -> FsResult<()> {
        for mount in self.mounts.iter_mut().flatten() {
            if let Volume::Ext2(fs) = &mut mount.volume {
                fs.prepare()?;
            }
        }
        Ok(())
    }

    fn has_held_blocks(&self) -> bool {
        let mut mounts = self.mounts.iter().flatten();
        mounts.any(|mount| matches!(&mount.volume, Volume::Ext2(fs) if fs.has_held_blocks()))
    }

    pub(super) fn is_saving(&self, mount: Option<usize>) -> bool {
        let is_saving = |mount: &Mount| matches!(&mount.volume, Volume::Ext2(fs) if fs.is_saving());
        let mut mounts = self.mounts.iter().enumerate();
        mounts.any(|(index, found)| {
            mount.is_none_or(|mount| mount == index) && found.as_ref().is_some_and(is_saving)
        })
    }
}

/// Does something with the file system at a moment when no volume is being saved. `f` returns
/// nothing if one is.
pub fn between_savings<T>(mut f: impl FnMut(&mut Vfs) -> Option<T>) -> T {
    const PAUSE: u64 = 1_000_000;
    loop {
        match with_vfs(&mut f) {
            Some(result) => return result,
            None => sched::pause(PAUSE),
        }
    }
}
