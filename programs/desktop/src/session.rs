//! The programs that belong to the desktop, such as the panel and the launcher. They may see the
//! windows of others, and ask for what the user wants there with lines on their standard input,
//! which is a socket.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::{
            net::{UnixDatagram, UnixStream},
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use wayland_server::DisplayHandle;

use crate::{Program, geometry::Rect, keymap, paint::Picture};

/// Who lives longer has not crashed because of something that is always there.
const LONG: Duration = Duration::from_secs(20);
const MOST_FAILURES: u32 = 5;
const NOTICES: &[&str] = &["/bin/notices"];
const LOCKER: &[&str] = &["/bin/greeter", "--lock"];
/// The longest line that a program may send.
const MOST_BYTES: usize = 4096;

/// What a program of the desktop asks for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Wish {
    Launcher,
    /// A model does something on the screen, and the user can follow it.
    Task(String),
    Lock,
    /// The password was right. Only the program that asks for it can say so.
    Unlocked,
    LogOut,
    PowerOff,
    Restart,
}

impl Wish {
    fn new(line: &[u8]) -> Option<Self> {
        Some(match line {
            b"launcher" => Self::Launcher,
            b"lock" => Self::Lock,
            b"unlocked" => Self::Unlocked,
            b"log-out" => Self::LogOut,
            b"power-off" => Self::PowerOff,
            b"restart" => Self::Restart,
            line => Self::Task(String::from_utf8(line.strip_prefix(b"task ")?.into()).ok()?),
        })
    }
}

/// A program that was started, and what can be read when it has ended.
pub struct Running {
    end: UnixStream,
    number: u32,
    control: Option<UnixStream>,
    bytes: Vec<u8>,
}

/// Gives the program a file that others do not get. It has to be open until the program starts.
fn keep_open(program: &mut Command, fd: RawFd) {
    // SAFETY: the call is allowed between `fork` and `exec`.
    unsafe {
        program.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        });
    }
}

/// What a program gets that others do not have.
#[derive(Default)]
pub struct Given<'a> {
    /// It gets a connection of its own, which nobody else can use, and may do more.
    pub display: Option<&'a mut DisplayHandle>,
    /// It can send wishes.
    pub has_wishes: bool,
    /// Another open file, and the variable with its number.
    pub file: Option<(&'static str, BorrowedFd<'a>)>,
    pub is_locker: bool,
}

/// Starts a program that finds this desktop.
pub fn start(command: &[OsString], given: Given) -> io::Result<Running> {
    let (end, mut other_end) = UnixStream::pair()?;
    let mut program = Command::new(&command[0]);
    program.args(&command[1..]).process_group(0);
    if let Some(home) = env::var_os("HOME") {
        program.current_dir(home);
    }
    if let Some(language) = ristux_language::chosen() {
        program.env("LANG", language.locale);
    }
    let mut control = None;
    if given.has_wishes {
        let (ours, theirs) = UnixStream::pair()?;
        ours.set_nonblocking(true)?;
        program.stdin(Stdio::from(OwnedFd::from(theirs)));
        control = Some(ours);
    }
    if let Some((name, file)) = given.file {
        let fd = file.as_raw_fd();
        program.env(name, fd.to_string());
        keep_open(&mut program, fd);
    }
    let mut connection = None;
    if let Some(display) = given.display {
        let (ours, theirs) = UnixStream::pair()?;
        let fd = theirs.as_raw_fd();
        program.env("WAYLAND_SOCKET", fd.to_string());
        keep_open(&mut program, fd);
        ours.set_nonblocking(true)?;
        let data = Program {
            is_trusted: true,
            is_locker: given.is_locker,
        };
        display.insert_client(ours, Arc::new(data))?;
        connection = Some(theirs);
    }
    let mut child = program.spawn()?;
    drop((program, connection));
    let number = child.id();
    thread::Builder::new()
        .stack_size(32 * 1024)
        .spawn(move || {
            let status = child.wait().ok().and_then(|status| status.code());
            let _ = other_end.write_all(&[status.unwrap_or(1) as u8]);
        })?;
    Ok(Running {
        end,
        number,
        control,
        bytes: Vec::new(),
    })
}

impl Running {
    /// It can be read when the program has ended.
    pub fn end(&self) -> BorrowedFd<'_> {
        self.end.as_fd()
    }

    /// The status of a program that has ended.
    pub fn status(&mut self) -> u8 {
        let mut status = [1];
        let _ = self.end.read(&mut status);
        status[0]
    }

    /// Asks it to end. It may be about to do so already, but its number is still its own until
    /// `end` can be read.
    pub fn stop(&self) {
        // SAFETY: this only sends a signal.
        unsafe { libc::kill(self.number as i32, libc::SIGTERM) };
    }

    fn wishes(&mut self) -> Vec<Wish> {
        let mut wishes = Vec::new();
        let Some(control) = &mut self.control else {
            return wishes;
        };
        let mut bytes = [0; MOST_BYTES];
        match control.read(&mut bytes) {
            Ok(0) => self.control = None,
            Ok(len) => self.bytes.extend(&bytes[..len]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => self.control = None,
        }
        while let Some(end) = self.bytes.iter().position(|byte| *byte == b'\n') {
            wishes.extend(Wish::new(&self.bytes[..end]));
            self.bytes.drain(..=end);
        }
        if self.bytes.len() >= MOST_BYTES {
            self.bytes.clear();
        }
        wishes
    }
}

/// A program of the desktop.
struct Part {
    command: &'static [&'static str],
    /// It starts again when it ends.
    is_always_there: bool,
    running: Option<Running>,
    started: Instant,
    failures: u32,
    /// When it starts again.
    next: Option<Instant>,
}

/// One program for each of them, so that a mistake in one leaves the others alone.
const PANELS: [&[&str]; 3] = [&["/bin/panel"], &["/bin/panel", "2"], &["/bin/panel", "3"]];

impl Part {
    fn new(command: &'static [&'static str], is_always_there: bool) -> Self {
        let now = Instant::now();
        Self {
            command,
            is_always_there,
            running: None,
            started: now,
            failures: 0,
            next: is_always_there.then_some(now),
        }
    }

    fn start(&mut self, display: &mut DisplayHandle, file: Option<(&'static str, BorrowedFd)>) {
        self.next = None;
        self.started = Instant::now();
        let command: Vec<OsString> = self.command.iter().map(OsString::from).collect();
        let given = Given {
            display: Some(display),
            has_wishes: true,
            file,
            is_locker: self.command == LOCKER,
        };
        match start(&command, given) {
            Ok(running) => self.running = Some(running),
            Err(error) => {
                eprintln!("desktop: {}: {error}", self.command[0]);
                self.has_ended();
            }
        }
    }

    fn has_ended(&mut self) {
        self.running = None;
        if !self.is_always_there {
            return;
        }
        let now = Instant::now();
        self.failures = match now - self.started > LONG {
            true => 1,
            false => self.failures + 1,
        };
        if self.command == LOCKER {
            // Without it, nobody could go on.
            self.failures = self.failures.min(MOST_FAILURES);
        } else if self.failures > MOST_FAILURES {
            eprintln!("desktop: {} always ends, so it stays away", self.command[0]);
            return;
        }
        let pause = Duration::from_millis(100 << self.failures);
        self.next = Some(now + pause);
    }
}

/// Opens the file with what the programs of the session complain about, as a terminal would show
/// it. The one of the session before stays beside it.
pub fn open_log() -> io::Result<File> {
    let set = |name| env::var_os(name).filter(|value| !value.is_empty());
    let state = set("XDG_STATE_HOME").map(PathBuf::from);
    let state = state.or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/state")));
    let directory = state.ok_or(io::ErrorKind::NotFound)?.join("ristux");
    fs::create_dir_all(&directory)?;
    let path = directory.join("desktop.log");
    let _ = fs::rename(&path, directory.join("desktop.log.old"));
    // Programs add to its end, wherever others are.
    File::options().append(true).create(true).open(path)
}

/// Opens the socket for messages at the corner of the screen, beside that for windows.
pub fn open_notices(display: &OsStr) -> io::Result<UnixDatagram> {
    let directory = env::var_os("XDG_RUNTIME_DIR").ok_or(io::ErrorKind::NotFound)?;
    let mut name = display.to_os_string();
    name.push("-notices");
    let path = PathBuf::from(directory).join(name);
    // The name of the display is ours, so this is from a session that has ended.
    let _ = fs::remove_file(&path);
    let socket = UnixDatagram::bind(path)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

pub struct Session {
    panels: [Part; PANELS.len()],
    launcher: Part,
    /// It only runs while there is something to show.
    notices: Part,
    socket: Option<UnixDatagram>,
    /// It asks for the password while the screen is locked, and `seat` looks at it.
    locker: Part,
    unlock: Option<OwnedFd>,
}

impl Session {
    pub fn new(socket: Option<UnixDatagram>, unlock: Option<OwnedFd>) -> Self {
        Self {
            panels: PANELS.map(|command| Part::new(command, false)),
            launcher: Part::new(&["/bin/launcher"], false),
            notices: Part::new(NOTICES, false),
            socket,
            locker: Part::new(LOCKER, false),
            unlock,
        }
    }

    /// Without somebody who can look at passwords, the screen would stay locked.
    pub fn can_lock(&self) -> bool {
        self.unlock.is_some()
    }

    pub fn lock(&mut self) {
        if !self.locker.is_always_there {
            self.locker.is_always_there = true;
            self.locker.failures = 0;
            self.locker.next = Some(Instant::now());
        }
    }

    /// Starts the panels that are wanted now, and stops the others.
    pub fn choose_panels(&mut self, wanted: [bool; PANELS.len()]) {
        for (panel, is_wanted) in self.panels.iter_mut().zip(wanted) {
            if panel.is_always_there == is_wanted {
                continue;
            }
            panel.is_always_there = is_wanted;
            panel.failures = 0;
            panel.next = is_wanted.then(Instant::now);
            if let Some(running) = &panel.running {
                // If it is wanted again, it comes back once this one has ended.
                running.stop();
                panel.next = None;
            }
        }
    }

    /// Starts what is due, and returns when something is due again.
    pub fn tend(&mut self, display: &mut DisplayHandle) -> Option<Instant> {
        let now = Instant::now();
        for panel in &mut self.panels {
            if panel.next.is_some_and(|next| next <= now) {
                panel.start(display, None);
            }
        }
        if self.locker.next.is_some_and(|next| next <= now) {
            let unlock = self.unlock.as_ref().map(|it| ("RISTUX_LOGIN", it.as_fd()));
            self.locker.start(display, unlock);
        }
        let panels = self.panels.iter().map(|panel| panel.next);
        panels.chain([self.locker.next]).flatten().min()
    }

    /// The launcher comes, or goes if it is there.
    pub fn toggle_launcher(&mut self, display: &mut DisplayHandle) {
        match &self.launcher.running {
            Some(running) => running.stop(),
            None => self.launcher.start(display, None),
        }
    }

    /// Starts what shows the steps of a model. It asks the user for the screen as any other program.
    pub fn start_task(&self, display: &mut DisplayHandle, task: String) -> io::Result<()> {
        let given = Given {
            display: Some(display),
            ..Given::default()
        };
        start(&["/bin/assistant".into(), task.into()], given).map(drop)
    }

    /// Gives a picture of the screen to the program that saves it. No other program can see one.
    pub fn take_picture(
        &mut self,
        display: &mut DisplayHandle,
        picture: &Picture,
        part: Option<Rect>,
    ) -> io::Result<()> {
        let mut file = keymap::memory(c"screen")?;
        let bytes: Vec<u8> = picture
            .pixels
            .iter()
            .flat_map(|it| it.to_ne_bytes())
            .collect();
        file.write_all(&bytes)?;
        let mut command = vec!["/bin/screenshot".to_owned()];
        command.push(format!("{}x{}", picture.width, picture.height));
        command.extend(part.map(|it| format!("{},{},{},{}", it.x, it.y, it.width, it.height)));
        let command: Vec<OsString> = command.into_iter().map(OsString::from).collect();
        let given = Given {
            display: Some(display),
            file: Some(("RISTUX_PICTURE", file.as_fd())),
            ..Given::default()
        };
        start(&command, given).map(drop)
    }

    /// What to wait for.
    pub fn files(&self) -> Vec<BorrowedFd<'_>> {
        let running = self
            .panels
            .iter()
            .chain([&self.launcher, &self.notices, &self.locker])
            .filter_map(|part| part.running.as_ref());
        let files = running.flat_map(|running| {
            let control = running.control.as_ref().map(|control| control.as_fd());
            [Some(running.end.as_fd()), control]
        });
        files
            .flatten()
            .chain(self.waiting().map(AsFd::as_fd))
            .collect()
    }

    /// The socket for messages, while nobody else reads it.
    fn waiting(&self) -> Option<&UnixDatagram> {
        self.socket
            .as_ref()
            .filter(|_| self.notices.running.is_none())
    }

    /// Looks at all programs after one of the files was ready. These are in the order of `files`.
    pub fn look(&mut self, ready: &[bool], display: &mut DisplayHandle) -> Vec<Wish> {
        if self.waiting().is_some() && ready.last() == Some(&true) {
            let socket = self.socket.as_ref();
            let socket = socket.map(|it| ("RISTUX_NOTICES", it.as_fd()));
            self.notices.start(display, socket);
            if self.notices.running.is_none() {
                self.forget_notice();
            }
        }
        let mut wishes = Vec::new();
        let mut has_failed = false;
        let parts = [&mut self.launcher, &mut self.notices, &mut self.locker];
        for part in self.panels.iter_mut().chain(parts) {
            let Some(running) = &mut part.running else {
                continue;
            };
            // What it wanted last still counts.
            let is_locker = part.command == LOCKER;
            for wish in running.wishes() {
                match wish {
                    Wish::Unlocked if !is_locker => {}
                    Wish::Unlocked => {
                        part.is_always_there = false;
                        wishes.push(wish);
                    }
                    wish => wishes.push(wish),
                }
            }
            let _ = running.end.set_nonblocking(true);
            let mut status = [0];
            if matches!(running.end.read(&mut status), Ok(_)) {
                has_failed |= part.command == NOTICES && status[0] != 0;
                part.has_ended();
            }
        }
        if has_failed {
            self.forget_notice();
        }
        wishes
    }

    /// A message that cannot be shown must not start the program again and again.
    fn forget_notice(&self) {
        if let Some(socket) = &self.socket {
            let _ = socket.recv(&mut [0]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wishes_come_in_lines() {
        let (control, mut theirs) = UnixStream::pair().unwrap();
        control.set_nonblocking(true).unwrap();
        let mut running = Running {
            end: UnixStream::pair().unwrap().0,
            number: 0,
            control: Some(control),
            bytes: Vec::new(),
        };
        theirs.write_all(b"launcher\nnonsense\nlog").unwrap();
        assert_eq!(running.wishes(), [Wish::Launcher]);
        assert_eq!(running.wishes(), []);
        theirs.write_all(b"-out\n").unwrap();
        assert_eq!(running.wishes(), [Wish::LogOut]);
        theirs.write_all(b"task do it\ntask \xff\n").unwrap();
        assert_eq!(running.wishes(), [Wish::Task("do it".into())]);
        theirs.write_all(&[b'x'; 1000]).unwrap();
        (0..5).for_each(|_| assert_eq!(running.wishes(), []));
        assert!(running.bytes.len() < MOST_BYTES);
        drop(theirs);
        running.wishes();
        assert!(running.control.is_none());
    }

    #[test]
    fn who_always_crashes_stays_away() {
        let mut part = Part::new(&["/nowhere"], true);
        for _ in 0..MOST_FAILURES {
            part.has_ended();
            assert!(part.next.take().is_some());
        }
        part.has_ended();
        assert!(part.next.is_none());
        part.started = Instant::now().checked_sub(2 * LONG).unwrap_or(part.started);
        if part.started.elapsed() > LONG {
            part.has_ended();
            assert!(part.next.is_some());
        }
    }
}
