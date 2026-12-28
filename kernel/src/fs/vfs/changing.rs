//! Who changes which file. Whoever shares the file system may change a file or a directory with its
//! lock from here, while others work with the rest. Who has the file system alone needs none.
//!
//! Several files can have the same lock. A thread takes all it needs at once, in their order, or
//! only shares one to read what is not in memory yet. So no two wait for each other.

use super::NodeRef;
use crate::sync::{
    mutex::Rank,
    shared_mutex::{AloneGuard, SharedGuard, SharedMutex},
};

const LOCKS: usize = 1024;
/// Two directories, what moves, and what it replaces.
const MOST: usize = 4;

static FILES: [SharedMutex<()>; LOCKS] = [const { SharedMutex::new(Rank::File, ()) }; LOCKS];

/// Until this is dropped, nobody else changes these files.
pub(super) struct Changing {
    _locks: [Option<AloneGuard<'static, ()>>; MOST],
}

fn place(node: NodeRef) -> usize {
    // Files that were made one after the other get locks next to each other.
    (node.ino as usize).wrapping_add(node.mount.wrapping_mul(389)) % LOCKS
}

/// At most four files.
pub(super) fn change(nodes: impl IntoIterator<Item = NodeRef>) -> Changing {
    let mut places = [usize::MAX; MOST];
    for (slot, node) in places.iter_mut().zip(nodes) {
        *slot = place(node);
    }
    places.sort_unstable();
    let mut locks = [const { None }; MOST];
    let mut last = usize::MAX;
    for (lock, place) in locks.iter_mut().zip(places) {
        if place == usize::MAX {
            break;
        }
        if place != last {
            *lock = Some(match last {
                usize::MAX => FILES[place].lock(),
                _ => FILES[place].lock_next(),
            });
        }
        last = place;
    }
    Changing { _locks: locks }
}

/// Until this is dropped, nobody changes this file.
pub(super) fn hold(node: NodeRef) -> SharedGuard<'static, ()> {
    FILES[place(node)].share()
}
