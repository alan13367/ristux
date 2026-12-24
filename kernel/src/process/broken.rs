//! Programs that have a broken system call, to find out whether tests notice it. The call
//! says that it worked, but does nothing. This is not part of a normal kernel.

use super::{with_current, with_current_read};

/// The number of a call that only exists for this.
pub const BREAK_CALL: u64 = 0x6272_6f6b;

/// Children inherit it.
#[derive(Clone, Copy, Default)]
pub(super) struct Broken {
    call: Option<u64>,
    /// The call that will be broken for the next program.
    next: Option<u64>,
}

impl Broken {
    pub(super) fn start_program(&mut self) {
        self.call = self.next.take().or(self.call);
    }
}

/// Breaks a call for the program that this process starts next, and all of its children.
pub fn break_call(number: u64) {
    let _ = with_current(|process| process.broken.next = Some(number));
}

pub fn is_broken(number: u64) -> bool {
    with_current_read(|process| process.broken.call == Some(number)).unwrap_or(false)
}
