//! Pseudoterminals: a master that acts as the screen and keyboard, and a slave
//! that programs use as their terminal.

use alloc::{collections::VecDeque, vec::Vec};

use super::{
    node::{FsResult, VfsError},
    pipe,
};
use crate::{process::Pid, signal::Signal, sync::spinlock::SpinLock, tty::TERMIOS_SIZE};

const CAPACITY: usize = 4096;
/// Offsets in the terminal settings.
const IFLAG: usize = 0;
const OFLAG: usize = 4;
const LFLAG: usize = 12;
const CONTROL_CHARS: usize = 17;

/// Signals to send once the lock of the file layer is free.
static SIGNALS: SpinLock<Vec<(Pid, Signal)>> = SpinLock::new(Vec::new());

pub struct Pty {
    to_slave: VecDeque<u8>,
    to_master: VecDeque<u8>,
    /// The line that is being typed.
    line: Vec<u8>,
    /// Ends of input that were typed on an empty line.
    ends: usize,
    pub masters: usize,
    pub slaves: usize,
    pub locked: bool,
    pub termios: [u8; TERMIOS_SIZE],
    pub winsize: [u8; 8],
    pub foreground: Pid,
}

impl Pty {
    /// With an open master, and a slave that nobody may open yet.
    pub fn new() -> Self {
        let mut winsize = [0u8; 8];
        winsize[0..2].copy_from_slice(&24u16.to_le_bytes());
        winsize[2..4].copy_from_slice(&80u16.to_le_bytes());
        Self {
            to_slave: VecDeque::new(),
            to_master: VecDeque::new(),
            line: Vec::new(),
            ends: 0,
            masters: 1,
            slaves: 0,
            locked: true,
            termios: crate::tty::default_termios_bytes(),
            winsize,
            foreground: 1,
        }
    }

    pub fn read_master(&mut self, output: &mut [u8]) -> FsResult<usize> {
        if self.to_master.is_empty() && self.slaves > 0 && !output.is_empty() {
            return Err(VfsError::WouldBlock);
        }
        Ok(pipe::take(&mut self.to_master, output))
    }

    pub fn read_slave(&mut self, output: &mut [u8]) -> FsResult<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.to_slave.is_empty() {
            if self.ends > 0 {
                self.ends -= 1;
                return Ok(0);
            }
            if self.masters > 0 {
                return Err(VfsError::WouldBlock);
            }
        }
        if !self.has_flag(LFLAG, 0x2) {
            return Ok(pipe::take(&mut self.to_slave, output));
        }
        // One line at a time.
        let line = self.to_slave.iter().position(|byte| *byte == b'\n');
        let len = line.map_or(self.to_slave.len(), |end| end + 1);
        let count = len.min(output.len());
        Ok(pipe::take(&mut self.to_slave, &mut output[..count]))
    }

    pub fn can_read_master(&self) -> bool {
        !self.to_master.is_empty() || self.slaves == 0
    }

    pub fn can_read_slave(&self) -> bool {
        !self.to_slave.is_empty() || self.ends > 0 || self.masters == 0
    }

    pub fn can_write_master(&self) -> bool {
        self.slaves > 0 && self.to_slave.len() < CAPACITY
    }

    pub fn can_write_slave(&self) -> bool {
        self.masters > 0 && self.to_master.len() < CAPACITY
    }

    pub fn has_output(&self) -> bool {
        !self.to_master.is_empty()
    }

    fn has_flag(&self, offset: usize, flag: u32) -> bool {
        let bytes = [0, 1, 2, 3].map(|index| self.termios[offset + index]);
        u32::from_le_bytes(bytes) & flag != 0
    }

    fn is_control(&self, byte: u8, index: usize) -> bool {
        byte != 0 && self.termios.get(CONTROL_CHARS + index) == Some(&byte)
    }

    /// Output of a program.
    pub fn write_slave(&mut self, input: &[u8]) -> FsResult<usize> {
        const OPOST: u32 = 0x1;
        const ONLCR: u32 = 0x4;

        if input.is_empty() {
            return Ok(0);
        }
        if self.masters == 0 {
            return Err(VfsError::Io);
        }
        let adds_return = self.has_flag(OFLAG, OPOST) && self.has_flag(OFLAG, ONLCR);
        let mut written = 0;
        for byte in input {
            let is_newline = adds_return && *byte == b'\n';
            if self.to_master.len() + 1 + usize::from(is_newline) > CAPACITY {
                break;
            }
            if is_newline {
                self.to_master.push_back(b'\r');
            }
            self.to_master.push_back(*byte);
            written += 1;
        }
        if written == 0 {
            return Err(VfsError::WouldBlock);
        }
        Ok(written)
    }

    /// Keys that somebody typed.
    pub fn write_master(&mut self, input: &[u8]) -> FsResult<usize> {
        const ICRNL: u32 = 0x100;
        const ISIG: u32 = 0x1;
        const ICANON: u32 = 0x2;
        const ECHO: u32 = 0x8;
        const VINTR: usize = 0;
        const VQUIT: usize = 1;
        const VERASE: usize = 2;
        const VKILL: usize = 3;
        const VEOF: usize = 4;
        const VSUSP: usize = 10;

        if input.is_empty() {
            return Ok(0);
        }
        if self.slaves == 0 {
            return Err(VfsError::Io);
        }
        let changes_return = self.has_flag(IFLAG, ICRNL);
        let has_signals = self.has_flag(LFLAG, ISIG);
        let has_lines = self.has_flag(LFLAG, ICANON);
        let echoes = self.has_flag(LFLAG, ECHO);
        let mut written = 0;
        for byte in input {
            let byte = match *byte {
                b'\r' if changes_return => b'\n',
                byte => byte,
            };
            let signal = [
                (VINTR, Signal::Int),
                (VQUIT, Signal::Quit),
                (VSUSP, Signal::Tstp),
            ]
            .into_iter()
            .find(|(index, _)| has_signals && self.is_control(byte, *index));
            if let Some((_, signal)) = signal {
                self.line.clear();
                SIGNALS.lock().push((self.foreground, signal));
            } else if !has_lines {
                if self.to_slave.len() == CAPACITY {
                    break;
                }
                self.to_slave.push_back(byte);
                if echoes {
                    let _ = self.write_slave(&[byte]);
                }
            } else if self.is_control(byte, VERASE) || matches!(byte, 0x08 | 0x7f) {
                self.erase(1, echoes);
            } else if self.is_control(byte, VKILL) {
                self.erase(usize::MAX, echoes);
            } else if self.is_control(byte, VEOF) {
                if self.line.is_empty() {
                    self.ends += 1;
                } else if !self.finish_line() {
                    break;
                }
            } else {
                if self.line.len() == CAPACITY {
                    break;
                }
                self.line.push(byte);
                if byte == b'\n' && !self.finish_line() {
                    self.line.pop();
                    break;
                }
                if echoes {
                    let _ = self.write_slave(&[byte]);
                }
            }
            written += 1;
        }
        if written == 0 {
            return Err(VfsError::WouldBlock);
        }
        Ok(written)
    }

    /// Passes the line on, unless there is no room for it yet.
    fn finish_line(&mut self) -> bool {
        if self.to_slave.len() + self.line.len() > CAPACITY && !self.to_slave.is_empty() {
            return false;
        }
        self.to_slave.extend(self.line.drain(..));
        true
    }

    /// Removes characters from the end of the line. One can have several bytes.
    fn erase(&mut self, count: usize, echoes: bool) {
        for _ in 0..count {
            while self.line.last().is_some_and(|byte| byte & 0xc0 == 0x80) {
                self.line.pop();
            }
            if self.line.pop().is_none() {
                break;
            }
            if echoes {
                let _ = self.write_slave(b"\x08 \x08");
            }
        }
    }
}

/// Sends what keys such as Ctrl+C asked for.
pub fn deliver_signals() {
    let signals = core::mem::take(&mut *SIGNALS.lock());
    for (group, signal) in signals {
        let _ = crate::process::send_signal_to_group(group, signal);
    }
}
