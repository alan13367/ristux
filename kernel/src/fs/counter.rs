//! Counters that threads and programs use to wake each other, as with `eventfd`.

use super::{FsResult, PollReady, VfsError, special::new_id};
use crate::{
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

const SIZE: usize = 8;
/// The highest value.
const MAX: u64 = u64::MAX - 1;

pub struct Counter {
    pub id: usize,
    value: SpinLock<u64>,
    /// Whether reading takes only 1 away instead of everything.
    is_semaphore: bool,
}

impl Counter {
    pub fn new(value: u32, is_semaphore: bool) -> Self {
        Self {
            id: new_id(),
            value: SpinLock::new(value.into()),
            is_semaphore,
        }
    }

    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        let output = output.get_mut(..SIZE).ok_or(VfsError::Invalid)?;
        let taken = {
            let mut value = self.value.lock();
            let taken = if self.is_semaphore {
                1.min(*value)
            } else {
                *value
            };
            *value -= taken;
            taken
        };
        if taken == 0 {
            return Err(VfsError::WouldBlock);
        }
        output.copy_from_slice(&taken.to_le_bytes());
        sched::notify(Event::Special(self.id));
        Ok(SIZE)
    }

    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        let bytes = input.first_chunk::<SIZE>().ok_or(VfsError::Invalid)?;
        let added = u64::from_le_bytes(*bytes);
        if added > MAX {
            return Err(VfsError::Invalid);
        }
        {
            let mut value = self.value.lock();
            if added > MAX - *value {
                return Err(VfsError::WouldBlock);
            }
            *value += added;
        }
        sched::notify(Event::Special(self.id));
        Ok(SIZE)
    }

    pub fn poll(&self) -> PollReady {
        let value = *self.value.lock();
        PollReady {
            read: value > 0,
            write: value < MAX,
            ..PollReady::default()
        }
    }
}
