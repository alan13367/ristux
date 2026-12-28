//! Remembers which directories the last paths have led to. Programs use many files of a few directories, one after
//! the other, and most of a path is the way to the directory.
//!
//! This stays right until a name on some way leads elsewhere, or a directory gets other rights. All ways are
//! forgotten then, which happens rarely: files can come, go, and change without that. `Volume` and the methods for
//! mounts note it with `Change`.

use core::sync::atomic::{AtomicU64, Ordering};

use super::{NodeKind, NodeRef, NodeRights};
use crate::{
    sched,
    security::{Credentials, UserId},
    sync::spinlock::SpinLock,
};

/// Longer paths are looked up each time.
const LONGEST: usize = 120;
/// Enough to copy from one directory to another, with a program that looks for its own files meanwhile.
const MOST: usize = 4;
/// Everybody may go through a directory with these rights.
const PASSAGE: u16 = 0o111;
const OWN_PASSAGE: u16 = 0o100;

/// While these are different, something is changing. Otherwise they are the number of the current state.
static STARTED: AtomicU64 = AtomicU64::new(0);
static ENDED: AtomicU64 = AtomicU64::new(0);

/// Ways can lead elsewhere from now on. It has happened when this is dropped.
pub(super) struct Change(());

impl Change {
    pub fn begin() -> Self {
        STARTED.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        ENDED.fetch_add(1, Ordering::SeqCst);
    }
}

/// The number of the current state, unless something is changing.
fn state() -> Option<u64> {
    // In the other order, a change could end in between and look as if there were none.
    let ended = ENDED.load(Ordering::SeqCst);
    (STARTED.load(Ordering::SeqCst) == ended).then_some(ended)
}

/// Who may go this way.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Who {
    Everybody,
    Only(UserId),
}

struct Known {
    state: u64,
    start: NodeRef,
    root: NodeRef,
    path: [u8; LONGEST],
    len: usize,
    who: Who,
    end: NodeRef,
    rights: NodeRights,
}

struct Ways {
    known: [Option<Known>; MOST],
    next: usize,
}

/// The ways that a CPU went last.
#[repr(align(64))]
struct Near(SpinLock<Ways>);

static NEAR: [Near; sched::MAX_CPUS] = [const {
    Near(SpinLock::new(Ways {
        known: [const { None }; MOST],
        next: 0,
    }))
}; sched::MAX_CPUS];

/// The path to a directory, for somebody who is not in a sandbox.
pub(super) struct Way<'a> {
    start: NodeRef,
    root: NodeRef,
    path: &'a str,
    state: u64,
    /// `None` if this cannot be told in a few words, or if names can change by themselves on the way.
    who: Option<Who>,
}

impl<'a> Way<'a> {
    /// Splits a path into the way and the name at its end, if it is worth remembering.
    pub fn split(start: NodeRef, root: NodeRef, path: &'a str) -> Option<(Self, &'a str)> {
        let (path, name) = path.rsplit_once('/')?;
        let is_useful = !path.is_empty() && path.len() <= LONGEST;
        if !is_useful || matches!(name, "" | "." | "..") {
            return None;
        }
        let way = Self {
            start,
            root,
            path,
            state: state()?,
            who: Some(Who::Everybody),
        };
        Some((way, name))
    }

    /// The directory at the end, and its rights, if somebody has gone this way before.
    pub fn end(&self, user: &Credentials) -> Option<(NodeRef, NodeRights)> {
        let near = NEAR[sched::current_cpu()].0.lock();
        let known = near.known.iter().flatten().find(|known| {
            known.state == self.state
                && known.start == self.start
                && known.root == self.root
                && known.path[..known.len] == *self.path.as_bytes()
        })?;
        let may_go = match known.who {
            Who::Everybody => true,
            Who::Only(id) => id == user.euid,
        };
        may_go.then_some((known.end, known.rights))
    }

    /// This user has gone through a directory. Names in one that is not steady change by themselves.
    pub fn pass(&mut self, user: &Credentials, rights: &NodeRights, is_steady: bool) {
        let mode = rights.metadata.mode.0;
        let is_owner = rights.metadata.owner == user.euid && mode & OWN_PASSAGE != 0;
        self.who = match self.who {
            _ if !is_steady => None,
            who if mode & PASSAGE == PASSAGE => who,
            Some(_) if user.is_superuser() || is_owner => Some(Who::Only(user.euid)),
            _ => None,
        };
    }

    /// Remembers where the way has led.
    pub fn keep(&self, end: NodeRef, rights: NodeRights) {
        let Some(who) = self.who else {
            return;
        };
        if rights.kind != NodeKind::Directory {
            return;
        }
        let mut path = [0; LONGEST];
        path[..self.path.len()].copy_from_slice(self.path.as_bytes());
        let known = Known {
            state: self.state,
            start: self.start,
            root: self.root,
            path,
            len: self.path.len(),
            who,
            end,
            rights,
        };
        let mut near = NEAR[sched::current_cpu()].0.lock();
        let place = near.next;
        near.known[place] = Some(known);
        near.next = (place + 1) % MOST;
    }
}
