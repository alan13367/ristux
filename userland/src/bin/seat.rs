//! The session of the desktop: gives a user the screen, the keyboards, and the mice.
//!
//! `seat [-f USER] [PROGRAM [ARGUMENT...]]`
//!
//! It is to the desktop what `login` is to a shell. The devices belong to root, because whoever
//! can open them can read what others type. So this opens them, starts the program as the user,
//! and passes the open files over a socket, which has the number in `$RISTUX_SEAT`. Each message
//! is one file with its name: `screen`, or `input event3`, also when a device is plugged in later.
//! When the program ends, all of these files become useless, whoever has them then.
//!
//! Without a user, it first does the same with `/bin/greeter`, as a user who has nothing. That
//! program shows who can log in, and sends what somebody types over a second socket, with the
//! number in `$RISTUX_LOGIN`. Only this program looks at passwords. When there is no `greeter`, or
//! it does not work, the terminal asks instead.
//!
//! The desktop of a user has such a socket, too, with the number in `$RISTUX_UNLOCK`. There, only
//! the password of this user is right, and nobody else gets anything.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};

use ristux_userland::{
    accounts::{self, Account, Environment, PASSWD, Refusal, Shadow, find_account, run_as},
    installer_support::{chmod, chown, cstr, eprint, read_file},
    sys,
};

const DESKTOP: &[u8] = b"/bin/desktop";
const GREETER: &[u8] = b"/bin/greeter";
/// The user that the greeter runs as.
const NOBODY: &[u8] = b"greeter";
const DEVICES: &[u8] = b"/dev/input";
/// The number of the socket in the program.
const SEAT: i32 = 3;
const LOGIN: i32 = 4;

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
            let _ = sys::close(*file);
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
fn start(account: &Account, sockets: Sockets, runtime: &[u8], command: &[&[u8]]) {
    const F_DUPFD: i32 = 0;
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, core::ptr::null_mut(), 8);
    // First out of the way of each other.
    let seat = sys::fcntl(sockets.seat, F_DUPFD, 16) as i32;
    let login = sockets.login.map(|it| sys::fcntl(it, F_DUPFD, 16) as i32);
    let _ = sys::dup2(seat, SEAT);
    let mut first_other = SEAT + 1;
    if let Some(login) = login {
        let _ = sys::dup2(login, LOGIN);
        first_other = LOGIN + 1;
    }
    let _ = sys::close_range(first_other as u32, u32::MAX, 0);
    if !accounts::enter(account, &account.home) {
        let _ = sys::chdir(c"/".as_ptr().cast());
    }
    let mut environment = Environment::clean();
    environment.set_user(account);
    environment.set_home(account);
    environment.set(b"RISTUX_SEAT", b"3");
    if login.is_some() {
        environment.set(sockets.name, b"4");
    }
    environment.set(b"XDG_RUNTIME_DIR", runtime);
    environment.set(b"XDG_SESSION_TYPE", b"wayland");
    run_as(account, command[0], command, &environment);
}

/// The ends that the program gets.
#[derive(Clone, Copy)]
struct Sockets {
    seat: i32,
    login: Option<i32>,
    /// The variable with the number of the second one.
    name: &'static [u8],
}

/// Whose passwords the program may ask for.
#[derive(Clone, Copy, PartialEq)]
enum Asks {
    /// Of everybody, and then that user gets a session.
    Everybody,
    /// Of its own user, whose screen is locked.
    User,
}

/// Whoever sits at the computer could press its button as well.
fn turn_off(wish: &[u8]) -> bool {
    let signal = match wish {
        b"power-off" => sys::SIGUSR2,
        b"restart" => sys::SIGTERM,
        _ => return false,
    };
    let _ = sys::kill(1, signal);
    true
}

/// Looks at what somebody has typed: a name, a password, and maybe a new password, with zeros
/// between them. Returns the user, or what the greeter should say.
/// With `only`, nobody learns anything about the password of another user.
fn log_in(request: &[u8], only: Option<&Account>) -> Result<Account, &'static [u8]> {
    let mut parts = request.split(|byte| *byte == 0);
    let (name, password) = (parts.next().unwrap_or(b""), parts.next().unwrap_or(b""));
    let account = find_account(&read_file(PASSWD).unwrap_or_default(), name);
    let account = account.filter(|it| only.is_none_or(|only| only.uid == it.uid));
    let entry = account.and_then(|account| Some((Shadow::find(&account.name)?, account)));
    // It takes as long with a name that nobody has.
    let result = entry.ok_or(Refusal::WrongPassword);
    let result = result
        .and_then(|(entry, account)| Ok((accounts::check_password(entry, password)?, account)));
    let (mut entry, account) = result.map_err(|refusal| match refusal {
        Refusal::Closed => &b"closed"[..],
        _ => {
            accounts::wait_after_mistake();
            b"wrong"
        }
    })?;
    if entry.needs_new_password() {
        match parts.next() {
            None => return Err(b"old"),
            Some(new) if new.is_empty() || new == password => return Err(b"refused"),
            Some(new) if !entry.set_password(new) => return Err(b"refused"),
            Some(_) => {}
        }
    }
    Ok(account)
}

/// Runs the program, and returns its status, and who has logged in if it asks everybody.
fn run(account: &Account, command: &[&[u8]], asks: Asks) -> (i32, Option<Account>) {
    let failed = |what: &[u8]| (fail(what), None);
    let Some(runtime) = make_runtime_directory(account) else {
        return failed(b"cannot make a directory in /run/user");
    };
    let Some(screen) = open(b"/dev/dri/card0", O_RDWR | O_NONBLOCK) else {
        return failed(b"cannot open the screen");
    };
    let mut ends = [0; 2];
    if sys::socketpair(SOCK_SEQPACKET | O_CLOEXEC, &mut ends) < 0 {
        return failed(b"cannot make a socket");
    }
    let mut login = [-1; 2];
    if sys::socketpair(SOCK_SEQPACKET | O_CLOEXEC, &mut login) < 0 {
        return failed(b"cannot make a socket");
    }
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &SIGNALS, core::ptr::null_mut(), 8);
    let signals = sys::signalfd(-1, SIGNALS, O_CLOEXEC | O_NONBLOCK) as i32;
    // Before the first look, so that nothing gets lost.
    let notices = sys::inotify_init(O_CLOEXEC | O_NONBLOCK) as i32;
    let _ = sys::inotify_add_watch(notices, cstr(DEVICES).as_ptr(), IN_CREATE | IN_DELETE);

    let may_ask = asks == Asks::Everybody
        || Shadow::find(&account.name).is_some_and(|entry| entry.has_password());
    let child = sys::fork();
    if child == 0 {
        let sockets = Sockets {
            seat: ends[1],
            // Without a password, there is nothing that could be locked.
            login: may_ask.then_some(login[1]),
            name: match asks {
                Asks::Everybody => b"RISTUX_LOGIN",
                Asks::User => b"RISTUX_UNLOCK",
            },
        };
        start(account, sockets, &runtime, command);
        fail(&[b"cannot start ", command[0]].concat());
        sys::exit_group(127);
    }
    if child < 0 {
        return failed(b"cannot start a process");
    }
    let _ = sys::close(ends[1]);
    let _ = sys::close(login[1]);
    let mut seat = Seat {
        socket: ends[0],
        screen,
        inputs: Vec::new(),
    };
    seat.send(b"screen", screen);
    seat.look_for_inputs();
    let mut is_open = true;
    let mut login = login[0];
    let mut user = None;
    let status = loop {
        let mut status = 0;
        if sys::wait4(child, &raw mut status, WNOHANG, 0) == child {
            break sys::exit_code(status);
        }
        // A socket that is closed at the other end would always be ready.
        let socket = if is_open { seat.socket } else { -1 };
        let mut files = [signals, notices, socket, login].map(|fd| sys::PollFd {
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
            turn_off(&buffer[..len.max(0) as usize]);
        }
        if files[3].revents != 0 {
            let len = sys::read(login, &mut buffer);
            if len <= 0 {
                let _ = sys::close(login);
                login = -1;
            } else if !turn_off(&buffer[..len as usize]) && user.is_none() {
                let only = (asks == Asks::User).then_some(account);
                let answer = match log_in(&buffer[..len as usize], only) {
                    Ok(_) if asks == Asks::User => &b"welcome"[..],
                    Ok(account) => {
                        user = Some(account);
                        b"welcome"
                    }
                    Err(answer) => answer,
                };
                let _ = sys::write(login, answer);
            }
            buffer.fill(0);
        }
        // The first number of each entry is the signal.
        let len = sys::read(signals, &mut buffer).max(0) as usize;
        for entry in buffer[..len].chunks_exact(128) {
            if entry[0] != sys::SIGCHLD {
                let _ = sys::kill(child, entry[0]);
            }
        }
    };
    // There may be another session after this one.
    for file in [signals, notices, seat.socket, login] {
        let _ = sys::close(file);
    }
    drop(seat);
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, core::ptr::null_mut(), 8);
    let _ = sys::close(screen);
    (status, user)
}

/// Shows who can log in. Returns nothing if that ends without an answer, and an error if it does
/// not work.
fn greet() -> Result<Option<Account>, ()> {
    let passwd = read_file(PASSWD).unwrap_or_default();
    let account = find_account(&passwd, NOBODY).ok_or(())?;
    // Nothing should be seen between the pictures.
    let _ = sys::write(1, b"\x1b[H\x1b[2J\x1b[?25l");
    let (status, user) = run(&account, &[DESKTOP, GREETER], Asks::Everybody);
    let _ = sys::write(1, b"\x1b[?25h");
    match (user, status) {
        (Some(user), _) => Ok(Some(user)),
        (None, 0) => Ok(None),
        (None, _) => Err(()),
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
        None => match greet() {
            Ok(Some(account)) => Some(account),
            // It starts again.
            Ok(None) => return 0,
            Err(()) => accounts::log_in(),
        },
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
        Asks::User,
    )
    .0
}

ristux_userland::program_main!(main);
