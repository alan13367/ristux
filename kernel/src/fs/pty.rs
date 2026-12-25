//! Pseudoterminals: a master that acts as the screen and keyboard, and a slave
//! that programs use as their terminal.

use alloc::collections::VecDeque;

use super::{
    node::{FsResult, VfsError},
    pipe,
};
use crate::{
    process,
    security::sandbox::SandboxId,
    tty::{Discipline, Input},
};

const CAPACITY: usize = 4096;

pub struct Pty {
    pub terminal: Discipline,
    to_master: VecDeque<u8>,
    pub masters: usize,
    pub slaves: usize,
    /// Before a program has opened the slave, the master waits for it.
    was_used: bool,
    pub locked: bool,
    /// Where the program that made it is.
    pub sandbox: Option<SandboxId>,
}

impl Pty {
    /// With an open master, and a slave that nobody may open yet.
    pub fn new(sandbox: Option<SandboxId>) -> Self {
        Self {
            terminal: Discipline::new(24, 80),
            to_master: VecDeque::new(),
            masters: 1,
            slaves: 0,
            was_used: false,
            locked: true,
            sandbox,
        }
    }

    pub fn add_slave(&mut self) {
        self.slaves += 1;
        self.was_used = true;
    }

    /// Whether all programs that used the slave have closed it.
    pub fn is_deserted(&self) -> bool {
        self.slaves == 0 && self.was_used
    }

    pub fn read_master(&mut self, output: &mut [u8]) -> FsResult<usize> {
        if self.to_master.is_empty() && !output.is_empty() {
            return Err(if self.is_deserted() {
                VfsError::Io
            } else {
                VfsError::WouldBlock
            });
        }
        Ok(pipe::take(&mut self.to_master, output))
    }

    pub fn can_read_master(&self) -> bool {
        !self.to_master.is_empty() || self.is_deserted()
    }

    pub fn can_read_slave(&self) -> bool {
        self.terminal.has_input() || self.masters == 0
    }

    pub fn can_write_master(&self) -> bool {
        !self.is_deserted() && self.terminal.has_room()
    }

    pub fn can_write_slave(&self) -> bool {
        self.masters > 0 && self.to_master.len() < CAPACITY && !self.terminal.is_held()
    }

    /// Whether output has to wait until somebody lets it go on.
    pub fn is_held(&self) -> bool {
        self.masters > 0 && self.terminal.is_held()
    }

    pub fn forget_output(&mut self) {
        self.to_master.clear();
    }

    pub fn has_output(&self) -> bool {
        !self.to_master.is_empty()
    }

    pub fn output_len(&self) -> usize {
        self.to_master.len()
    }

    /// Output of a program.
    pub fn write_slave(&mut self, input: &[u8]) -> FsResult<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        if self.masters == 0 {
            return Err(VfsError::Io);
        }
        match show(&mut self.to_master, input, self.terminal.adds_returns()) {
            0 => Err(VfsError::WouldBlock),
            written => Ok(written),
        }
    }

    /// Keys that somebody typed.
    pub fn write_master(&mut self, input: &[u8]) -> FsResult<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        if self.is_deserted() {
            return Err(VfsError::Io);
        }
        let adds_returns = self.terminal.adds_returns();
        for (index, byte) in input.iter().enumerate() {
            let result = self.terminal.input(*byte, |echo| {
                // Without room for it, nobody looks at the screen anyway.
                show(&mut self.to_master, echo, adds_returns);
            });
            match result {
                Input::Taken => {}
                Input::Full if index == 0 => return Err(VfsError::WouldBlock),
                Input::Full => return Ok(index),
                Input::Signal(signal) => {
                    if let Some(group) = self.terminal.foreground {
                        process::send_signal_to_group(group, signal);
                    }
                }
            }
        }
        Ok(input.len())
    }
}

/// Adds output as far as there is room. Returns how much of the input this is.
fn show(screen: &mut VecDeque<u8>, output: &[u8], adds_returns: bool) -> usize {
    for (index, byte) in output.iter().enumerate() {
        let is_newline = adds_returns && *byte == b'\n';
        if screen.len() + 1 + usize::from(is_newline) > CAPACITY {
            return index;
        }
        if is_newline {
            screen.push_back(b'\r');
        }
        screen.push_back(*byte);
    }
    output.len()
}
