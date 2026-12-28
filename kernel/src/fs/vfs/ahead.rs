//! Reads what a program will want next, while it still works with what it has. The disk then has
//! something to do all the time. A thread does this as soon as a program reads a file from the start
//! to the end.

use core::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    NodeKind, NodeRef, OpenFile, Vfs, Volume, changing, contents::MAX_PAGES, look_to_change,
};
use crate::{
    memory::{
        frame_allocator::FRAME_SIZE,
        page_cache::{self, FileKey},
    },
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

const PAGE: u64 = FRAME_SIZE as u64;
/// How many pages are read at once, and how many may be left when the next ones are read.
const WINDOW: u64 = MAX_PAGES as u64;
const LEFT: u64 = WINDOW;
/// For so many files at the same time. More only have to wait for the disk.
const MOST_WISHES: usize = 8;

/// The pages of a file that somebody will want.
#[derive(Clone, Copy)]
struct Wish {
    node: NodeRef,
    first: u64,
}

static WISHES: SpinLock<[Option<Wish>; MOST_WISHES]> = SpinLock::new([None; MOST_WISHES]);
/// What the thread reads now. It has the file system then, together with others.
static CURRENT: SpinLock<Option<(FileKey, Range<u64>)>> = SpinLock::new(None);

/// How far an open file was read, and how far it was read ahead.
#[derive(Default)]
pub(super) struct Progress {
    /// In bytes.
    end: AtomicU64,
    /// In pages.
    ahead: AtomicU64,
}

pub fn start() {
    if !sched::start_server(serve) {
        crate::println!("No memory for a thread that reads files ahead.");
    }
}

extern "C" fn serve(_: usize) {
    loop {
        let next = || WISHES.lock().iter_mut().find_map(Option::take);
        if let Ok(wish) = sched::wait_without_signals(&[Event::ReadAhead], None, next) {
            look_to_change(|vfs| vfs.fulfil(wish));
        }
    }
}

/// If the thread reads this page now, waits until it is done. The caller has the file system, so
/// the thread has it already, but no lock of a file.
pub(super) fn wait_for(key: FileKey, index: u64) {
    let is_reading = || {
        let current = CURRENT.lock();
        matches!(&*current, Some((other, pages)) if *other == key && pages.contains(&index))
    };
    if is_reading() {
        let check = || (!is_reading()).then_some(());
        let _ = sched::wait_without_signals(&[Event::HasReadAhead], None, check);
    }
}

impl Vfs {
    /// Somebody is about to read a part of a file.
    pub(super) fn read_ahead(&self, file: &OpenFile, node: NodeRef, offset: u64, len: usize) {
        let Progress { end, ahead } = &file.progress;
        let new_end = offset.saturating_add(len as u64);
        let old_end = end.swap(new_end, Ordering::Relaxed);
        if offset == 0 || offset != old_end {
            ahead.store(0, Ordering::Relaxed);
            return;
        }
        let first = ahead
            .load(Ordering::Relaxed)
            .max(new_end.saturating_add(PAGE - 1) / PAGE);
        if first > new_end / PAGE + LEFT {
            return;
        }
        ahead.store(first + WINDOW, Ordering::Relaxed);
        // Most files are so small that this is behind their end, and waking the thread takes longer than reading them.
        let has_more = self
            .info(node)
            .is_ok_and(|info| first < info.size.div_ceil(PAGE));
        let is_there = || {
            let key = self.key(node);
            key.is_ok_and(|key| page_cache::contains(key, first))
        };
        if !has_more || is_there() {
            return;
        }
        let mut wishes = WISHES.lock();
        if let Some(free) = wishes.iter_mut().find(|wish| wish.is_none()) {
            *free = Some(Wish { node, first });
            drop(wishes);
            sched::notify(Event::ReadAhead);
        }
    }

    /// The file can be a different one by now, or gone. Then this does something useless.
    fn fulfil(&self, Wish { node, first }: Wish) {
        let Ok(info) = self.info(node) else {
            return;
        };
        let is_file = info.kind == NodeKind::File && self.uses_cache(node) == Ok(true);
        let pages = first..info.size.div_ceil(PAGE).min(first + WINDOW);
        let Ok(key) = self.key(node) else {
            return;
        };
        if !is_file || pages.is_empty() || page_cache::contains(key, first) {
            return;
        }
        let _held = changing::hold(node);
        // Somebody can have changed it meanwhile.
        let Ok(info) = self.info(node) else {
            return;
        };
        if pages.end > info.size.div_ceil(PAGE) {
            return;
        }
        // Nothing may be added to the cache for a file that is gone.
        let volume = self.volume(node);
        if let Ok(Volume::Ext2(fs)) = volume
            && !fs.retain(node.ino)
        {
            return;
        }
        *CURRENT.lock() = Some((key, pages));
        // Whoever wants it will see the error.
        let _ = self.load_now(node, first, WINDOW as usize, info.size);
        *CURRENT.lock() = None;
        if let Ok(Volume::Ext2(fs)) = volume {
            let _ = fs.release(node.ino);
        }
        sched::notify(Event::HasReadAhead);
    }
}
