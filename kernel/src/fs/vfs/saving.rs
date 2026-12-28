//! Brings changes to the disk, some seconds after they were made.
//!
//! Threads of the kernel do the work, without having the file system for that time. Volumes of
//! FAT have a thread and a limit of their own, because a slow stick must not hold up the system.

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use super::{Mount, Vfs, Volume, look, look_to_change, with_vfs};
use crate::{
    fs::{
        ext2::{self, HAS_CHANGED, waiting_blocks},
        fat,
        node::{FsResult, VfsError},
    },
    memory::frame_allocator,
    process,
    sched::{self, Event},
    time,
};

/// How long to wait after there was no memory.
const RETRY: u64 = 100_000_000;
/// The longest that a program waits for room.
const LONGEST_WAIT: u64 = 5_000_000_000;

/// A thread that saves one kind of volumes.
struct Saver {
    is_fat: bool,
    has_changed: &'static AtomicBool,
    /// Somebody waits for the changes to be saved, or there are many.
    is_urgent: AtomicBool,
    has_thread: AtomicBool,
    /// How long a change waits for others.
    delay: u64,
    /// After this time without changes, everything goes from the journal to its place, or a
    /// volume without one is noted as complete.
    quiet: u64,
    /// The most pages that wait for the disk, and which part of the memory they may fill.
    most_waiting: usize,
    waiting_share: usize,
}

static JOURNALS: Saver = Saver {
    is_fat: false,
    has_changed: &HAS_CHANGED,
    is_urgent: AtomicBool::new(false),
    has_thread: AtomicBool::new(false),
    delay: 5_000_000_000,
    quiet: 10_000_000_000,
    most_waiting: 16 * 1024,
    waiting_share: 16,
};

static HAS_FAT_CHANGED: AtomicBool = AtomicBool::new(false);

/// People pull out sticks soon after the last change.
static STICKS: Saver = Saver {
    is_fat: true,
    has_changed: &HAS_FAT_CHANGED,
    is_urgent: AtomicBool::new(false),
    has_thread: AtomicBool::new(false),
    delay: 1_000_000_000,
    quiet: 1_000_000_000,
    most_waiting: 4 * 1024,
    waiting_share: 32,
};

/// Some volume waits until nobody uses it any more.
static HAS_DETACHED: AtomicBool = AtomicBool::new(false);

enum Work {
    Journal(ext2::Work),
    Fat(fat::Work),
}

enum Progress {
    Journal(Arc<ext2::Progress>, u64),
    Fat(Arc<fat::Progress>, u64),
}

impl Progress {
    fn check(&self) -> Option<FsResult<()>> {
        match self {
            Self::Journal(progress, transaction) => {
                let result = progress.check(*transaction)?;
                Some(result.map_err(VfsError::from))
            }
            Self::Fat(progress, number) => {
                let result = progress.check(*number)?;
                Some(result.map_err(VfsError::from))
            }
        }
    }

    fn saver(&self) -> &'static Saver {
        match self {
            Self::Journal(..) => &JOURNALS,
            Self::Fat(..) => &STICKS,
        }
    }
}

impl Volume {
    fn saver(&self) -> Option<&'static Saver> {
        match self {
            Self::Ext2(_) => Some(&JOURNALS),
            Self::Fat(_) => Some(&STICKS),
            Self::Foreign(_) | Self::Memory(_) | Self::Firmware(_) | Self::Proc => None,
        }
    }

    fn progress(&self) -> Option<Progress> {
        match self {
            Self::Ext2(fs) => {
                let (progress, transaction) = fs.progress()?;
                Some(Progress::Journal(progress, transaction))
            }
            Self::Fat(fs) => {
                let (progress, number) = fs.lock().progress();
                Some(Progress::Fat(progress, number))
            }
            _ => None,
        }
    }

    fn begin_saving(&mut self, is_quiet: bool) -> FsResult<Option<Work>> {
        match self {
            Self::Ext2(fs) if is_quiet => Ok(fs.begin_emptying().map(Work::Journal)),
            Self::Ext2(fs) => Ok(fs.begin_saving()?.map(Work::Journal)),
            Self::Fat(fs) if is_quiet => Ok(fs.lock().begin_resting()?.map(Work::Fat)),
            Self::Fat(fs) => Ok(fs.lock().begin_saving()?.map(Work::Fat)),
            _ => Ok(None),
        }
    }

    /// Returns memory to be dropped when nobody waits for the file system any more.
    fn finish_saving(&mut self, work: Work, result: FsResult<()>) -> Option<ext2::Unused> {
        match (self, work) {
            (Self::Ext2(fs), Work::Journal(work)) => {
                fs.finish_saving(work, result.map_err(|_| ristux_ext2::Error::Disk))
            }
            (Self::Fat(fs), Work::Fat(work)) => {
                let mut fs = fs.lock();
                fs.finish_saving(work, result.map_err(|_| ristux_fat::Error::Disk));
                None
            }
            _ => None,
        }
    }

    fn is_being_saved(&self) -> bool {
        match self {
            Self::Ext2(fs) => fs.is_saving(),
            Self::Fat(fs) => fs.lock().is_saving(),
            _ => false,
        }
    }

    /// Whether there may be more room once the changes are saved.
    fn has_held_blocks(&self) -> bool {
        match self {
            Self::Ext2(fs) => fs.has_held_blocks(),
            Self::Fat(fs) => fs.lock().has_held_blocks(),
            _ => false,
        }
    }
}

impl Work {
    fn run(&self) -> FsResult<()> {
        match self {
            Self::Journal(work) => Ok(work.run()?),
            Self::Fat(work) => Ok(work.run()?),
        }
    }
}

pub fn init() {
    for (saver, serve) in [
        (&JOURNALS, serve_journals as extern "C" fn(usize)),
        (&STICKS, serve_sticks),
    ] {
        if sched::start_server(serve) {
            saver.has_thread.store(true, Ordering::Relaxed);
        } else {
            crate::println!("No memory for a thread that saves files.");
        }
    }
}

extern "C" fn serve_journals(_: usize) {
    JOURNALS.serve();
}

extern "C" fn serve_sticks(_: usize) {
    STICKS.serve();
}

impl Saver {
    fn serve(&self) -> ! {
        let wait = |deadline, is_ready: &dyn Fn() -> bool| {
            sched::wait_without_signals(&[Event::Saving], deadline, || is_ready().then_some(()))
        };
        let is_urgent = || self.is_urgent.load(Ordering::Acquire);
        let has_changed = || self.has_changed.load(Ordering::Acquire) || is_urgent();
        let mut is_resting = true;
        loop {
            let quiet_end = (!is_resting).then(|| time::uptime_nanos() + self.quiet);
            if wait(quiet_end, &has_changed).is_err() {
                self.save_volumes(true);
                is_resting = true;
                continue;
            }
            let _ = wait(Some(time::uptime_nanos() + self.delay), &is_urgent);
            // In this order, what changes from now on is noticed.
            self.is_urgent.store(false, Ordering::Release);
            self.has_changed.store(false, Ordering::Release);
            self.save_volumes(false);
            if self.is_fat && HAS_DETACHED.load(Ordering::Acquire) {
                close_detached();
            }
            is_resting = false;
        }
    }

    /// Makes all changes safe. With `is_quiet`, the volumes are complete after that.
    fn save_volumes(&self, is_quiet: bool) {
        let volumes: Vec<u32> = look(|vfs| {
            let mounts = vfs.mounts.iter().flatten();
            let is_mine = |mount: &&Mount| matches!(mount.volume, Volume::Fat(_)) == self.is_fat;
            mounts.filter(is_mine).map(|mount| mount.id).collect()
        });
        for id in volumes {
            save(id, false);
            if is_quiet {
                save(id, true);
            }
        }
    }

    fn hurry(&self) {
        self.is_urgent.store(true, Ordering::Release);
        sched::notify(Event::Saving);
    }

    fn waiting(&self) -> usize {
        match self.is_fat {
            true => fat::waiting_pages(),
            false => waiting_blocks(),
        }
    }

    /// Lets a program that writes faster than the disk wait for it.
    fn wait_for_room(&self) {
        let waiting = self.waiting();
        // Few are always fine.
        if waiting < self.most_waiting / self.waiting_share {
            return;
        }
        let total = frame_allocator::stats().total_frames;
        let most = self.most_waiting.min(total / self.waiting_share);
        if waiting >= most / 2 {
            if !self.is_urgent.load(Ordering::Relaxed) {
                self.hurry();
            }
            // The thread takes the changes until now while the next ones come.
            if waiting >= most && self.has_thread.load(Ordering::Relaxed) {
                let has_room = || (self.waiting() < most).then_some(());
                // An error of the disk must not stop programs for ever.
                let end = time::uptime_nanos() + LONGEST_WAIT;
                let _ = sched::wait_without_signals(&[Event::Saved], Some(end), has_room);
            }
        }
    }
}

/// How many pages of all volumes wait for being saved.
pub fn waiting_pages() -> usize {
    waiting_blocks() + fat::waiting_pages()
}

/// Tells the threads what somebody has left to do for them, after every use of the volumes.
pub(super) fn announce(vfs: &Vfs) {
    if fat::waiting_pages() > 0 && !HAS_FAT_CHANGED.swap(true, Ordering::AcqRel) {
        sched::notify(Event::Saving);
    }
    if HAS_DETACHED.load(Ordering::Acquire)
        && !STICKS.is_urgent.load(Ordering::Acquire)
        && vfs.mounts.iter().flatten().any(is_over)
    {
        STICKS.hurry();
    }
}

fn is_over(mount: &Mount) -> bool {
    mount.is_detached && !mount.volume.is_in_use()
}

pub(super) fn note_detached() {
    HAS_DETACHED.store(true, Ordering::Release);
}

/// Closes the volumes to which no path leads, and that nobody uses any more.
fn close_detached() {
    let volumes: Vec<(u32, bool)> = look(|vfs| {
        let over = vfs.mounts.iter().flatten().filter(|mount| is_over(mount));
        over.map(|mount| (mount.id, matches!(mount.volume, Volume::Fat(_))))
            .collect()
    });
    for (id, is_fat) in volumes {
        match is_fat {
            true => save(id, false),
            // An error is on the console already.
            false => drop(wait_for_changes(Some(id))),
        }
    }
    with_vfs(|vfs| {
        vfs.close_detached();
        let is_left = vfs.mounts.iter().flatten().any(|mount| mount.is_detached);
        HAS_DETACHED.store(is_left, Ordering::Release);
    });
}

fn save(id: u32, is_quiet: bool) {
    let with_volume = |f: &mut dyn FnMut(&mut Volume) -> FsResult<Option<Work>>| {
        with_vfs(|vfs| {
            let mount = vfs.mounts.iter_mut().flatten().find(|mount| mount.id == id);
            // It may have been unmounted meanwhile.
            mount.map_or(Ok(None), |mount| f(&mut mount.volume))
        })
    };
    let work = loop {
        match with_volume(&mut |volume| volume.begin_saving(is_quiet)) {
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
    let mut unused = None;
    let _ = with_volume(&mut |volume| {
        if let Some((work, result)) = done.take() {
            unused = volume.finish_saving(work, result);
        }
        Ok(None)
    });
    drop(unused);
    sched::notify(Event::Saved);
}

/// Waits until changes are safe.
fn wait_for(progress: &Progress) -> FsResult<()> {
    if let Some(result) = progress.check() {
        return result;
    }
    progress.saver().hurry();
    match sched::wait_without_signals(&[Event::Saved], None, || progress.check()) {
        Ok(result) => result,
        Err(_) => Err(VfsError::OutOfMemory),
    }
}

/// Waits until everything that has changed until now is safe: on one volume, by the number of
/// its mount, or on all.
pub fn wait_for_changes(volume: Option<u32>) -> FsResult<()> {
    wait_for_those(|mount| volume.is_none_or(|volume| mount.id == volume))
}

fn wait_for_those(is_wanted: impl Fn(&Mount) -> bool) -> FsResult<()> {
    let has_thread = |mount: &Mount| {
        let saver = mount.volume.saver();
        saver.is_some_and(|saver| saver.has_thread.load(Ordering::Relaxed))
    };
    let changes: Vec<Progress> = look(|vfs| {
        let mounts = vfs.mounts.iter().flatten();
        mounts
            .filter(|mount| is_wanted(mount) && has_thread(mount))
            .filter_map(|mount| mount.volume.progress())
            .collect()
    });
    let results: Vec<_> = changes.iter().map(wait_for).collect();
    results.into_iter().collect()
}

/// Lets a program that writes faster than the disk wait for it. The caller has no locks.
pub fn wait_for_room(is_fat: bool) {
    match is_fat {
        true => STICKS.wait_for_room(),
        false => JOURNALS.wait_for_room(),
    }
}

/// How often a change waits for memory.
const MOST_TRIES: usize = 16;
/// Somebody else could change the same files all the time.
const MOST_COPIES: usize = 256;

/// Repeats something that failed for want of space, once blocks that were freed shortly before
/// can be used again, or because files have to be copied into a layer first, or their old versions
/// for a restore point. The caller has no locks.
pub fn with_space<T>(mut f: impl FnMut(&mut Vfs) -> FsResult<T>) -> FsResult<T> {
    for _ in 0..MOST_COPIES {
        let mut wanted = None;
        let result = with_free_blocks(|vfs| {
            let result = f(vfs);
            wanted = vfs.wanted.take();
            result
        });
        match (result, wanted) {
            (Err(VfsError::IsBelow), Some(wanted)) => wanted.run()?,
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
            Err(VfsError::OutOfMemory) if tries < MOST_TRIES && process::make_room(0) => tries += 1,
            _ => break (result, may_repeat),
        }
    };
    let may_repeat = may_repeat && matches!(result, Err(VfsError::NoSpace));
    match may_repeat && wait_for_those(|mount| mount.volume.has_held_blocks()).is_ok() {
        true => with_vfs(f),
        false => result,
    }
}

/// The same for a change of names, which waits if there are too many. `shared` returns nothing if it
/// cannot do it.
pub fn change_names<T>(
    shared: impl FnOnce(&Vfs) -> Option<FsResult<T>>,
    f: impl FnMut(&mut Vfs) -> FsResult<T>,
) -> FsResult<T> {
    JOURNALS.wait_for_room();
    if let Some(result) = look_to_change(shared) {
        return result;
    }
    let waiting = fat::waiting_pages();
    let result = with_space(f);
    // Others should not wait for a slow stick.
    if fat::waiting_pages() > waiting {
        STICKS.wait_for_room();
    }
    result
}

impl Vfs {
    /// See `Ext2Fs::prepare`.
    pub(super) fn prepare_change(&mut self) -> FsResult<()> {
        for mount in self.mounts.iter_mut().flatten() {
            match &mut mount.volume {
                Volume::Ext2(fs) => fs.prepare()?,
                Volume::Fat(fs) => fs.lock().prepare()?,
                _ => {}
            }
        }
        Ok(())
    }

    fn has_held_blocks(&self) -> bool {
        let mut mounts = self.mounts.iter().flatten();
        mounts.any(|mount| mount.volume.has_held_blocks())
    }

    pub(super) fn is_saving(&self, mount: Option<usize>) -> bool {
        let is_saving = |mount: &Mount| mount.volume.is_being_saved();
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
