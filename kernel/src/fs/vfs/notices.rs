//! Telling programs what happens to files and directories, as with `inotify`.
//!
//! A program watches a file, not its name. Who watches a directory also hears about the
//! files in it, by the name with which they were opened.

use alloc::{collections::VecDeque, string::String, sync::Arc, vec::Vec};

use super::{
    Access, At, Credentials, File, FsResult, NodeRef, Object, Place, Vfs, VfsError, fences::Reach,
};
use crate::{
    fs::{PollReady, special::new_id},
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

// What can happen, with the numbers of Linux.
pub(super) const ACCESS: u32 = 0x1;
pub(super) const MODIFY: u32 = 0x2;
pub(super) const ATTRIB: u32 = 0x4;
pub(super) const CLOSE_WRITE: u32 = 0x8;
pub(super) const CLOSE_NOWRITE: u32 = 0x10;
pub(super) const OPEN: u32 = 0x20;
pub(super) const MOVED_FROM: u32 = 0x40;
pub(super) const MOVED_TO: u32 = 0x80;
pub(super) const CREATE: u32 = 0x100;
pub(super) const DELETE: u32 = 0x200;
pub(super) const DELETE_SELF: u32 = 0x400;
pub(super) const MOVE_SELF: u32 = 0x800;
const ALL: u32 = 0xfff;
pub(super) const UNMOUNT: u32 = 0x2000;
const OVERFLOW: u32 = 0x4000;
const IGNORED: u32 = 0x8000;
/// It happened to a directory.
pub(super) const IS_DIR: u32 = 0x4000_0000;

// What a program can ask for besides.
const ONLY_DIR: u32 = 0x0100_0000;
const NO_FOLLOW: u32 = 0x0200_0000;
/// Nothing about files that have lost their name. In an event it says that this one has.
const EXCEPT_UNLINKED: u32 = 0x0400_0000;
const ONLY_NEW: u32 = 0x1000_0000;
const ADD: u32 = 0x2000_0000;
const ONCE: u32 = 0x8000_0000;

/// How much can wait for a program that does not read, and how much it can watch.
const MOST_NOTICES: usize = 16384;
const MOST_WATCHES: usize = 65536;
/// The watch, what happened, a number that connects two events, and the length of the name.
const HEADER: usize = 16;

/// The directory in which a file was found, and its name there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Name {
    pub dir: NodeRef,
    pub name: String,
}

impl Name {
    pub(super) fn of(place: &Place) -> Option<Self> {
        (!place.name.is_empty()).then(|| Self {
            dir: place.dir,
            name: place.name.clone(),
        })
    }
}

#[derive(Eq, PartialEq)]
struct Notice {
    watch: i32,
    what: u32,
    /// The same in both notices of a move.
    cookie: u32,
    name: String,
}

impl Notice {
    /// The name ends with a zero, and is filled up to a multiple of the header.
    fn name_len(&self) -> usize {
        match self.name.len() {
            0 => 0,
            len => (len + 1).next_multiple_of(HEADER),
        }
    }

    fn write(&self, output: &mut [u8]) {
        let len = self.name_len() as u32;
        let words = [self.watch as u32, self.what, self.cookie, len];
        for (place, word) in output.chunks_exact_mut(4).zip(words) {
            place.copy_from_slice(&word.to_le_bytes());
        }
        let name = &mut output[HEADER..];
        name.fill(0);
        name[..self.name.len()].copy_from_slice(self.name.as_bytes());
    }
}

struct State {
    notices: VecDeque<Notice>,
    last_watch: i32,
    watches: usize,
}

/// The file system adds notices here, and the program takes them out.
pub(super) struct Queue {
    id: usize,
    state: SpinLock<State>,
}

impl Queue {
    fn add(&self, notice: Notice) {
        {
            let mut state = self.state.lock();
            // As on Linux, a repeated notice says nothing new.
            if state.notices.back() == Some(&notice) {
                return;
            }
            let lost = Notice {
                watch: -1,
                what: OVERFLOW,
                cookie: 0,
                name: String::new(),
            };
            if state.notices.try_reserve(1).is_err() {
                if let Some(last) = state.notices.back_mut() {
                    *last = lost;
                }
            } else if state.notices.len() < MOST_NOTICES {
                state.notices.push_back(notice);
            } else if state.notices.len() == MOST_NOTICES {
                state.notices.push_back(lost);
            }
        }
        sched::notify(Event::Special(self.id));
    }

    fn end_watch(&self, watch: i32) {
        self.state.lock().watches -= 1;
        self.add(Notice {
            watch,
            what: IGNORED,
            cookie: 0,
            name: String::new(),
        });
    }
}

/// One file that one program watches.
pub(super) struct Watcher {
    queue: Arc<Queue>,
    watch: i32,
    wanted: u32,
}

/// What a program opens to watch files. All its watches end when it is closed.
pub struct Notices(Arc<Queue>);

impl Drop for Notices {
    fn drop(&mut self) {
        super::with_vfs(|vfs| {
            vfs.watchers.retain(|_, watchers| {
                watchers.retain(|watcher| !Arc::ptr_eq(&watcher.queue, &self.0));
                !watchers.is_empty()
            });
        });
    }
}

impl Notices {
    pub fn new() -> Self {
        Self(Arc::new(Queue {
            id: new_id(),
            state: SpinLock::new(State {
                notices: VecDeque::new(),
                last_watch: 0,
                watches: 0,
            }),
        }))
    }

    pub fn event(&self) -> Event {
        Event::Special(self.0.id)
    }

    /// Watches a file, or changes what is watched. Returns the number of the watch.
    pub fn watch(&self, at: At, wanted: u32, user: Credentials) -> FsResult<i32> {
        if wanted & ALL == 0 || wanted & ADD != 0 && wanted & ONLY_NEW != 0 {
            return Err(VfsError::Invalid);
        }
        super::with_vfs(|vfs| {
            let place = vfs.walk(at, wanted & NO_FOLLOW == 0, user)?;
            let node = place.node.ok_or(VfsError::NotFound)?;
            if !place.reach.allows(super::fences::READ) {
                return Err(VfsError::PermissionDenied);
            }
            let info = vfs.info(node)?;
            if wanted & ONLY_DIR != 0 && !info.is_dir() {
                return Err(VfsError::NotDirectory);
            }
            if !info.metadata.can_access(user, Access::Read) {
                return Err(VfsError::PermissionDenied);
            }
            let watchers = vfs.watchers.entry(node).or_default();
            let is_own = |watcher: &&mut Watcher| Arc::ptr_eq(&watcher.queue, &self.0);
            if let Some(known) = watchers.iter_mut().find(is_own) {
                if wanted & ONLY_NEW != 0 {
                    return Err(VfsError::AlreadyExists);
                }
                let kept = if wanted & ADD != 0 { known.wanted } else { 0 };
                known.wanted = kept | wanted;
                return Ok(known.watch);
            }
            let watch = {
                let mut state = self.0.state.lock();
                if state.watches >= MOST_WATCHES || state.last_watch == i32::MAX {
                    None
                } else {
                    state.watches += 1;
                    state.last_watch += 1;
                    Some(state.last_watch)
                }
            };
            if let Some(watch) = watch {
                watchers.push(Watcher {
                    queue: Arc::clone(&self.0),
                    watch,
                    wanted,
                });
            } else if watchers.is_empty() {
                vfs.watchers.remove(&node);
            }
            watch.ok_or(VfsError::NoSpace)
        })
    }

    pub fn end_watch(&self, watch: i32) -> FsResult<()> {
        let is_it =
            |watcher: &Watcher| watcher.watch == watch && Arc::ptr_eq(&watcher.queue, &self.0);
        super::with_vfs(|vfs| {
            let mut found = None;
            for (node, watchers) in &mut vfs.watchers {
                if let Some(index) = watchers.iter().position(is_it) {
                    watchers.remove(index);
                    found = Some((*node, watchers.is_empty()));
                    break;
                }
            }
            let (node, was_last) = found.ok_or(VfsError::Invalid)?;
            if was_last {
                vfs.watchers.remove(&node);
            }
            self.0.end_watch(watch);
            Ok(())
        })
    }

    /// Takes as many notices as fit.
    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        let mut state = self.0.state.lock();
        let mut done = 0;
        while let Some(notice) = state.notices.front() {
            let end = done + HEADER + notice.name_len();
            let Some(place) = output.get_mut(done..end) else {
                break;
            };
            notice.write(place);
            done = end;
            state.notices.pop_front();
        }
        match (done, state.notices.is_empty()) {
            (0, true) => Err(VfsError::WouldBlock),
            (0, false) => Err(VfsError::Invalid),
            _ => Ok(done),
        }
    }

    pub fn readable_bytes(&self) -> usize {
        let state = self.0.state.lock();
        let sizes = state
            .notices
            .iter()
            .map(|notice| HEADER + notice.name_len());
        sizes.sum()
    }

    pub fn poll(&self) -> PollReady {
        PollReady {
            read: !self.0.state.lock().notices.is_empty(),
            ..PollReady::default()
        }
    }
}

impl Vfs {
    /// Tells those who watch exactly this file or directory. `name` is that of a file in it.
    pub(super) fn tell(&mut self, node: NodeRef, what: u32, cookie: u32, name: &str) {
        let Some(watchers) = self.watchers.get_mut(&node) else {
            return;
        };
        watchers.retain(|watcher| {
            let is_unwanted = watcher.wanted & what & EXCEPT_UNLINKED != 0;
            if watcher.wanted & what & ALL == 0 || is_unwanted {
                return true;
            }
            watcher.queue.add(Notice {
                watch: watcher.watch,
                what: what & (ALL | IS_DIR),
                cookie,
                name: String::from(name),
            });
            if watcher.wanted & ONCE != 0 {
                watcher.queue.end_watch(watcher.watch);
            }
            watcher.wanted & ONCE == 0
        });
        if watchers.is_empty() {
            self.watchers.remove(&node);
        }
    }

    /// Tells those who watch a file, and those who watch its directory.
    pub(super) fn tell_all(&mut self, node: NodeRef, name: Option<&Name>, what: u32) {
        if self.watchers.is_empty() {
            return;
        }
        let Ok(info) = self.info(node) else {
            return;
        };
        let mut what = what;
        if info.is_dir() {
            what |= IS_DIR;
        }
        if info.links == 0 {
            what |= EXCEPT_UNLINKED;
        }
        if let Some(Name { dir, name }) = name {
            self.tell(*dir, what, 0, name);
        }
        self.tell(node, what & !EXCEPT_UNLINKED, 0, "");
    }

    /// Whether somebody watches a file, or its directory.
    pub(super) fn is_watched(&self, node: NodeRef, name: Option<&Name>) -> bool {
        let is_watched = |node| self.watchers.contains_key(node);
        !self.watchers.is_empty()
            && (is_watched(&node) || name.is_some_and(|name| is_watched(&name.dir)))
    }

    /// The same for an open file.
    pub(super) fn tell_open(&mut self, handle: &File, what: u32) {
        if self.watchers.is_empty() {
            return;
        }
        if let Ok(file) = self.file(handle)
            && let Object::Node(node, _) = file.object
        {
            let name = file.name.clone();
            self.tell_all(node, name.as_ref(), what);
        }
    }

    /// Says a last time what happened to a file that is gone, and ends its watches.
    pub(super) fn end_watches(&mut self, node: NodeRef, what: u32) {
        for watcher in self.watchers.remove(&node).unwrap_or_default() {
            // That a volume is gone, everybody hears.
            if (watcher.wanted | UNMOUNT) & what != 0 {
                watcher.queue.add(Notice {
                    watch: watcher.watch,
                    what,
                    cookie: 0,
                    name: String::new(),
                });
            }
            watcher.queue.end_watch(watcher.watch);
        }
    }

    pub(super) fn end_watches_of_mount(&mut self, mount: usize) {
        let nodes = self.watchers.keys().filter(|node| node.mount == mount);
        let nodes: Vec<NodeRef> = nodes.copied().collect();
        for node in nodes {
            self.end_watches(node, UNMOUNT);
        }
    }

    /// Tells about a move, and gives the open files their new name.
    pub(super) fn tell_move(&mut self, moved: NodeRef, is_dir: bool, from: &Place, to: &Place) {
        let is_from = |name: &Name| name.dir == from.dir && name.name == from.name;
        for cell in self.open.all() {
            let file = cell.get_mut(self);
            if file.name.as_ref().is_some_and(is_from) {
                file.name = Name::of(to);
            }
        }
        if self.watchers.is_empty() {
            return;
        }
        self.last_cookie = self.last_cookie.wrapping_add(1).max(1);
        let cookie = self.last_cookie;
        let dir = if is_dir { IS_DIR } else { 0 };
        self.tell(from.dir, MOVED_FROM | dir, cookie, &from.name);
        self.tell(to.dir, MOVED_TO | dir, cookie, &to.name);
        if let Some(replaced) = to.node {
            self.tell(replaced, ATTRIB, 0, "");
        }
        self.tell(moved, MOVE_SELF, 0, "");
    }

    /// The name of what a path leads to. An empty path means an open file.
    pub(super) fn find_named(
        &self,
        at: At,
        follow: bool,
        user: Credentials,
    ) -> FsResult<(NodeRef, Option<Name>, Reach)> {
        let place = self.walk(at, follow, user)?;
        let node = place.node.ok_or(VfsError::NotFound)?;
        let name = match at.base {
            Some(base) if at.path.is_empty() => self.file(base)?.name.clone(),
            _ => Name::of(&place),
        };
        Ok((node, name, place.reach))
    }
}
