//! The session of the desktop: gives a user the screen, the keyboards, and the mice.
//!
//! `seat [-f USER] [PROGRAM [ARGUMENT...]]`
//!
//! It is to the desktop what `login` is to a shell. The devices belong to root, because whoever
//! can open them can read what others type. So this opens them, starts the program as the user,
//! and passes the open files over a socket, which has the number in `$RISTUX_SEAT`. Each message
//! is one file with its name: `screen`, or `input event3`, also when a device is plugged in later.
//! When the program ends, all of these files become useless, whoever has them then.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};

use ristux_userland::{
    accounts::{self, Account, Environment, PASSWD, find_account, run_as},
    installer_support::{chmod, chown, cstr, eprint, read_file},
    sys,
};

const DESKTOP: &[u8] = b"/bin/desktop";
const DEVICES: &[u8] = b"/dev/input";
/// The number of the socket in the program.
const SEAT: i32 = 3;

const O_RDWR: i32 = 2;
const O_NONBLOCK: i32 = 0o4000;
const O_DIRECTORY: i32 = 0o200_000;
const O_CLOEXEC: i32 = 0o2_000_000;
const SOCK_SEQPACKET: i32 = 5;
const POLLIN: i16 = 1;
const WNOHANG: i32 = 1;
const POLLHUP: i16 = 16;
const IN_CREATE: u32 = 0x100;
const IN_DELETE: u32 = 0x200;
const DROP_MASTER: usize = 0x641f;
const GRAB: usize = 0x4004_4590;
const REVOKE: usize = 0x4004_4591;
const SIG_SETMASK: i32 = 2;
/// These arrive through a file, so that nothing gets lost between looking and waiting.
const SIGNALS: u64 = 1 << (sys::SIGCHLD - 1) | 1 << (sys::SIGTERM - 1) | 1 << (sys::SIGHUP - 1);

fn fail(what: &[u8]) -> i32 {
    eprint(&[b"seat: ", what, b"\n"].concat());
    1
}

fn open(path: &[u8], flags: i32) -> Option<i32> {
    let fd = sys::open(cstr(path).as_ptr(), flags | O_CLOEXEC, 0);
    (fd >= 0).then_some(fd as i32)
}

/// What the program of the user has.
struct Seat {
    socket: i32,
    screen: i32,
    /// The names in `/dev/input`, and the open files.
    inputs: Vec<(Vec<u8>, i32)>,
}

impl Seat {
    fn send(&self, name: &[u8], file: i32) {
        const MSG_DONTWAIT: i32 = 0x40;
        const MSG_NOSIGNAL: i32 = 0x4000;
        // A program that does not listen gets nothing, and must not keep this one from its work.
        let _ = sys::send_files(self.socket, name, &[file], MSG_DONTWAIT | MSG_NOSIGNAL);
    }

    /// Passes on the devices that are new, and closes those that are gone.
    fn look_for_inputs(&mut self) {
        self.inputs.retain(|(_, file)| {
            // Its name may already belong to another one.
            let is_there = !is_gone(*file);
            if !is_there {
                let _ = sys::close(*file);
            }
            is_there
        });
        for name in names_of_devices() {
            if self.inputs.iter().any(|(known, _)| *known == name) {
                continue;
            }
            let Some(file) = open(&path_of(&name), O_RDWR | O_NONBLOCK) else {
                continue;
            };
            // Otherwise the terminal behind the desktop would get what is typed.
            let _ = sys::ioctl(file, GRAB, 1);
            self.send(&[b"input ", &name[..]].concat(), file);
            self.inputs.push((name, file));
        }
    }
}

impl Drop for Seat {
    /// The user may have given the files to a program that is still there.
    fn drop(&mut self) {
        for (_, file) in &self.inputs {
            let _ = sys::ioctl(*file, REVOKE, 0);
        }
        let _ = sys::ioctl(self.screen, DROP_MASTER, 0);
    }
}

fn path_of(name: &[u8]) -> Vec<u8> {
    [DEVICES, b"/", name].concat()
}

fn is_gone(file: i32) -> bool {
    let mut poll = sys::PollFd {
        fd: file,
        events: 0,
        revents: 0,
    };
    sys::poll(&raw mut poll, 1, 0) == 1 && poll.revents & POLLHUP != 0
}

fn names_of_devices() -> Vec<Vec<u8>> {
    let mut names = Vec::new();
    let Some(directory) = open(DEVICES, O_DIRECTORY) else {
        return names;
    };
    let mut buffer = [0; 2048];
    loop {
        let len = sys::getdents64(directory, &mut buffer);
        if len <= 0 {
            break;
        }
        let mut entries = &buffer[..len as usize];
        while entries.len() > 19 {
            let size = usize::from(u16::from_le_bytes([entries[16], entries[17]]));
            let (entry, rest) = entries.split_at(size.clamp(19, entries.len()));
            let name = entry[19..].split(|byte| *byte == 0).next();
            names.extend(name.filter(|it| it.starts_with(b"event")).map(Vec::from));
            entries = rest;
        }
    }
    let _ = sys::close(directory);
    names
}

/// The directory for the sockets of the user. Nobody else can look into it.
fn make_runtime_directory(account: &Account) -> Option<Vec<u8>> {
    let _ = sys::mkdir(c"/run/user".as_ptr().cast(), 0o755);
    let path = format!("/run/user/{}", account.uid).into_bytes();
    let _ = sys::mkdir(cstr(&path).as_ptr(), 0o700);
    // It may be there from the last session.
    (chown(&path, account.uid, account.gid) && chmod(&path, 0o700)).then_some(path)
}

/// Becomes the program of the user.
fn start(account: &Account, socket: i32, runtime: &[u8], command: &[&[u8]]) {
    const F_SETFD: i32 = 2;
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, core::ptr::null_mut(), 8);
    if socket == SEAT {
        let _ = sys::fcntl(SEAT, F_SETFD, 0);
    } else {
        let _ = sys::dup2(socket, SEAT);
    }
    let _ = sys::close_range(SEAT as u32 + 1, u32::MAX, 0);
    if !accounts::enter(account, &account.home) {
        let _ = sys::chdir(c"/".as_ptr().cast());
    }
    let mut environment = Environment::clean();
    environment.set_user(account);
    environment.set_home(account);
    environment.set(b"RISTUX_SEAT", b"3");
    environment.set(b"XDG_RUNTIME_DIR", runtime);
    environment.set(b"XDG_SESSION_TYPE", b"wayland");
    run_as(account, command[0], command, &environment);
}

/// Runs the program and returns its status.
fn run(account: &Account, command: &[&[u8]]) -> i32 {
    let Some(runtime) = make_runtime_directory(account) else {
        return fail(b"cannot make a directory in /run/user");
    };
    let Some(screen) = open(b"/dev/dri/card0", O_RDWR | O_NONBLOCK) else {
        return fail(b"cannot open the screen");
    };
    let mut ends = [0; 2];
    if sys::socketpair(SOCK_SEQPACKET | O_CLOEXEC, &mut ends) < 0 {
        return fail(b"cannot make a socket");
    }
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &SIGNALS, core::ptr::null_mut(), 8);
    let signals = sys::signalfd(-1, SIGNALS, O_CLOEXEC | O_NONBLOCK) as i32;
    // Before the first look, so that nothing gets lost.
    let notices = sys::inotify_init(O_CLOEXEC | O_NONBLOCK) as i32;
    let _ = sys::inotify_add_watch(notices, cstr(DEVICES).as_ptr(), IN_CREATE | IN_DELETE);

    let child = sys::fork();
    if child == 0 {
        start(account, ends[1], &runtime, command);
        fail(&[b"cannot start ", command[0]].concat());
        sys::exit_group(127);
    }
    if child < 0 {
        return fail(b"cannot start a process");
    }
    let _ = sys::close(ends[1]);
    let mut seat = Seat {
        socket: ends[0],
        screen,
        inputs: Vec::new(),
    };
    seat.send(b"screen", screen);
    seat.look_for_inputs();
    let mut is_open = true;
    loop {
        let mut status = 0;
        if sys::wait4(child, &raw mut status, WNOHANG, 0) == child {
            return sys::exit_code(status);
        }
        // A socket that is closed at the other end would always be ready.
        let socket = if is_open { seat.socket } else { -1 };
        let mut files = [signals, notices, socket].map(|fd| sys::PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        });
        let _ = sys::poll(files.as_mut_ptr(), files.len(), -1);
        let mut buffer = [0; 1024];
        if files[1].revents != 0 {
            while sys::read(notices, &mut buffer) > 0 {}
            seat.look_for_inputs();
        }
        if files[2].revents != 0 {
            let len = sys::read(seat.socket, &mut buffer);
            is_open = len > 0;
            // Whoever sits at the computer could press its button as well.
            match &buffer[..len.max(0) as usize] {
                b"power-off" => _ = sys::kill(1, sys::SIGUSR2),
                b"restart" => _ = sys::kill(1, sys::SIGTERM),
                _ => {}
            }
        }
        // The first number of each entry is the signal.
        let len = sys::read(signals, &mut buffer).max(0) as usize;
        for entry in buffer[..len].chunks_exact(128) {
            if entry[0] != sys::SIGCHLD {
                let _ = sys::kill(child, entry[0]);
            }
        }
    }
}

fn main(args: &[&[u8]]) -> i32 {
    let (name, command) = match args.get(1..).unwrap_or_default() {
        [b"-f", name, command @ ..] => (Some(*name), command),
        [option, ..] if option.starts_with(b"-") => {
            eprint(b"usage: seat [-f USER] [PROGRAM [ARGUMENT...]]\n");
            return 2;
        }
        command => (None, command),
    };
    if sys::geteuid() != 0 {
        return fail(b"only root can give the screen to somebody");
    }
    let account = match name {
        Some(name) => find_account(&read_file(PASSWD).unwrap_or_default(), name),
        None => accounts::log_in(),
    };
    let Some(account) = account else {
        return fail(b"there is no such user");
    };
    let desktop = [DESKTOP];
    run(
        &account,
        if command.is_empty() {
            &desktop
        } else {
            command
        },
    )
}

ristux_userland::program_main!(main);
