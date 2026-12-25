//! `ioctl` for terminals.

use super::*;
use crate::{
    console,
    fs::{FsResult, Terminal},
    process::{ForegroundError, Pid, TerminalUse},
    sched::{self, Event},
    signal::Signal,
    tty::{self, Discipline, OLD_TERMIOS_SIZE, TERMIOS_SIZE, WINDOW_SIZE},
};

const TCGETS: u64 = 0x5401;
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;
const TCSBRK: u64 = 0x5409;
const TCXONC: u64 = 0x540a;
const TCFLSH: u64 = 0x540b;
const TIOCSCTTY: u64 = 0x540e;
const TIOCGPGRP: u64 = 0x540f;
const TIOCSPGRP: u64 = 0x5410;
const TIOCOUTQ: u64 = 0x5411;
const TIOCGWINSZ: u64 = 0x5413;
const TIOCSWINSZ: u64 = 0x5414;
pub(super) const FIONREAD: u64 = 0x541b;
const TIOCNOTTY: u64 = 0x5422;
const TIOCGSID: u64 = 0x5429;
const TIOCGPTN: u64 = 0x8004_5430;
const TIOCSPTLCK: u64 = 0x4004_5431;
const TCGETS2: u64 = 0x802c_542a;
const TCSETS2: u64 = 0x402c_542b;
const TCSETSW2: u64 = 0x402c_542c;
const TCSETSF2: u64 = 0x402c_542d;
const VT_OPENQRY: u64 = 0x5600;
const VT_GETSTATE: u64 = 0x5603;
const VT_ACTIVATE: u64 = 0x5606;
const VT_WAITACTIVE: u64 = 0x5607;

/// Handles a request if it is one for terminals.
pub(super) fn ioctl(file: &File, request: u64, argp: usize) -> Option<Result<u64, i64>> {
    let terminal = file.terminal()?;
    let result = match request {
        TCGETS => with(file, |terminal| terminal.termios())
            .and_then(|termios| write_bytes(argp, &termios[..OLD_TERMIOS_SIZE])),
        TCGETS2 => with(file, |terminal| terminal.termios())
            .and_then(|termios| write_bytes(argp, &termios)),
        TCSETS | TCSETSW | TCSETSF => uaccess::read_array::<OLD_TERMIOS_SIZE>(argp)
            .map_err(i64::from)
            .and_then(|new| set_settings(file, terminal, &new, request == TCSETSF)),
        TCSETS2 | TCSETSW2 | TCSETSF2 => uaccess::read_array::<TERMIOS_SIZE>(argp)
            .map_err(i64::from)
            .and_then(|new| set_settings(file, terminal, &new, request == TCSETSF2)),
        // Output never waits here, so there is nothing to finish.
        TCSBRK => with(file, |_| 0),
        TCXONC => hold(file, terminal, argp),
        TCFLSH => flush(file, terminal, argp),
        TIOCSCTTY => match file.adopt_terminal() {
            Ok(true) => Ok(0),
            Ok(false) => Err(EPERM),
            Err(err) => Err(files::errno(err)),
        },
        TIOCNOTTY if process::is_own_terminal(terminal) => {
            process::leave_terminal();
            Ok(0)
        }
        TIOCNOTTY => Err(ENOTTY),
        TIOCGPGRP => owner(file, terminal, |terminal| terminal.foreground)
            .and_then(|group| write_number(argp, group.unwrap_or(0))),
        TIOCGSID => owner(file, terminal, |terminal| terminal.session)
            .and_then(|session| write_number(argp, session.ok_or(ENOTTY)?)),
        TIOCSPGRP => set_foreground(file, terminal, argp),
        TIOCGWINSZ => {
            with(file, |terminal| terminal.window).and_then(|window| write_bytes(argp, &window))
        }
        TIOCSWINSZ => set_window(file, argp),
        FIONREAD => file
            .readable_bytes()
            .map_err(files::errno)
            .and_then(|count| write_bytes(argp, &(count as u32).to_le_bytes())),
        TIOCOUTQ => write_bytes(argp, &[0; 4]),
        TIOCGPTN => match terminal {
            Terminal::Pty(number) if file.is_pty_master() => {
                write_bytes(argp, &(number as u32).to_le_bytes())
            }
            _ => Err(ENOTTY),
        },
        TIOCSPTLCK => uaccess::read_array::<4>(argp)
            .map_err(i64::from)
            .and_then(|locked| {
                file.set_pty_lock(locked != [0; 4])
                    .map(|()| 0)
                    .map_err(files::errno)
            }),
        VT_OPENQRY | VT_GETSTATE | VT_ACTIVATE | VT_WAITACTIVE => {
            let Terminal::Console(_) = terminal else {
                return Some(Err(ENOTTY));
            };
            switch(terminal, request, argp)
        }
        _ => return None,
    };
    Some(result)
}

/// The requests for the virtual consoles, which programs count from 1.
fn switch(terminal: Terminal, request: u64, argp: usize) -> Result<u64, i64> {
    let is_used = |number: usize| tty::with_console(number, |console| console.session.is_some());
    match request {
        VT_OPENQRY => {
            let free = (0..console::COUNT).find(|number| !is_used(*number));
            let number = free.map_or(-1, |number| number as i32 + 1);
            write_bytes(argp, &number.to_le_bytes())
        }
        VT_GETSTATE => {
            let used = (0..console::COUNT)
                .filter(|number| is_used(*number))
                .fold(1u16, |used, number| used | 2 << number);
            let state = [console::front() as u16 + 1, 0, used].map(u16::to_le_bytes);
            write_bytes(argp, state.as_flattened())
        }
        _ => {
            let user = files::user();
            let is_own = process::is_own_terminal(terminal) && user.sandbox.is_none();
            if !is_own && !user.may_administer() {
                return Err(EPERM);
            }
            let number = argp
                .checked_sub(1)
                .filter(|number| *number < console::COUNT)
                .ok_or(ENXIO)?;
            if request == VT_ACTIVATE {
                if user.may_administer() {
                    tty::show(number);
                } else if let Terminal::Console(own) = terminal
                    && !tty::show_instead_of(own, number)
                {
                    return Err(EPERM);
                }
                return Ok(0);
            }
            sched::wait_for(&[Event::Terminal], None, || {
                (console::front() == number).then_some(0)
            })
            .map_err(|_| EINTR)
        }
    }
}

fn with<T>(file: &File, f: impl FnOnce(&mut Discipline) -> T) -> Result<T, i64> {
    file.with_terminal(f).map_err(files::errno)
}

fn write_bytes(argp: usize, bytes: &[u8]) -> Result<u64, i64> {
    uaccess::write_bytes(argp, bytes)?;
    Ok(0)
}

fn write_number(argp: usize, number: Pid) -> Result<u64, i64> {
    write_bytes(argp, &(number as u32).to_le_bytes())
}

/// Changes a terminal, unless the process is in the background and has to stop.
fn change<T>(
    file: &File,
    terminal: Terminal,
    f: impl FnOnce(&mut Discipline) -> T,
) -> Result<T, i64> {
    let result: FsResult<FsResult<T>> = file.with_terminal(|discipline| {
        process::check_foreground(terminal, discipline.foreground, TerminalUse::Change)?;
        Ok(f(discipline))
    });
    result.and_then(|result| result).map_err(files::errno)
}

/// Changes the settings to `new`, and keeps what that does not have.
fn set_settings(
    file: &File,
    terminal: Terminal,
    new: &[u8],
    forgets_input: bool,
) -> Result<u64, i64> {
    change(file, terminal, |terminal| {
        if forgets_input {
            terminal.flush();
        }
        let mut termios = terminal.termios();
        termios[..new.len()].copy_from_slice(new);
        terminal.set_termios(&termios);
        0
    })
}

fn flush(file: &File, terminal: Terminal, queue: usize) -> Result<u64, i64> {
    const INPUT: usize = 0;
    const OUTPUT: usize = 1;
    const BOTH: usize = 2;
    if queue > BOTH {
        return Err(EINVAL);
    }
    change(file, terminal, |_| ())?;
    file.flush_terminal(queue != OUTPUT, queue != INPUT)
        .map(|()| 0)
        .map_err(files::errno)
}

/// Stops the output and lets it go on, or asks the other end to do so.
fn hold(file: &File, terminal: Terminal, action: usize) -> Result<u64, i64> {
    const OUTPUT_OFF: usize = 0;
    const OUTPUT_ON: usize = 1;
    const INPUT_OFF: usize = 2;
    const INPUT_ON: usize = 3;
    match action {
        OUTPUT_OFF | OUTPUT_ON => change(file, terminal, |terminal| {
            terminal.hold(action == OUTPUT_OFF);
            0
        }),
        INPUT_OFF | INPUT_ON => {
            let key = change(file, terminal, |terminal| {
                terminal.flow_key(action == INPUT_OFF)
            })?;
            // Only somebody at the other end of a pseudoterminal can make use of it.
            if matches!(terminal, Terminal::Pty(_)) && key != 0 {
                files::write_bytes(file, &[key])?;
            }
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

/// Programs may only ask about their own terminal, but the master about its slave.
fn owner(
    file: &File,
    terminal: Terminal,
    f: impl FnOnce(&Discipline) -> Option<Pid>,
) -> Result<Option<Pid>, i64> {
    if !file.is_pty_master() && !process::is_own_terminal(terminal) {
        return Err(ENOTTY);
    }
    with(file, |terminal| f(terminal))
}

fn set_foreground(file: &File, terminal: Terminal, argp: usize) -> Result<u64, i64> {
    let group = i32::from_le_bytes(uaccess::read_array::<4>(argp)?);
    if !process::is_own_terminal(terminal) {
        return Err(ENOTTY);
    }
    let group = Pid::try_from(group).map_err(|_| EINVAL)?;
    change(file, terminal, |discipline| {
        process::set_foreground(terminal, discipline, group)
    })?
    .map(|()| 0)
    .map_err(|err| match err {
        ForegroundError::NotOwnTerminal => ENOTTY,
        ForegroundError::NoSuchGroup => ESRCH,
        ForegroundError::OtherSession => EPERM,
    })
}

/// Tells the programs in the foreground if the size is a different one.
fn set_window(file: &File, argp: usize) -> Result<u64, i64> {
    let window = uaccess::read_array::<WINDOW_SIZE>(argp)?;
    let group = with(file, |terminal| {
        let old = core::mem::replace(&mut terminal.window, window);
        terminal.foreground.filter(|_| old != window)
    })?;
    if let Some(group) = group {
        process::send_signal_to_group(group, Signal::Winch);
    }
    Ok(0)
}
