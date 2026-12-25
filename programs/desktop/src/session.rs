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

use crate::Program;

/// Who lives longer has not crashed because of something that is always there.
const LONG: Duration = Duration::from_secs(20);
const MOST_FAILURES: u32 = 5;
const NOTICES: &str = "/bin/notices";
/// The longest line that a program may send.
const MOST_BYTES: usize = 256;

/// What a program of the desktop asks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wish {
    Launcher,
    LogOut,
    PowerOff,
    Restart,
}

impl Wish {
    fn new(line: &[u8]) -> Option<Self> {
        Some(match line {
            b"launcher" => Self::Launcher,
            b"log-out" => Self::LogOut,
            b"power-off" => Self::PowerOff,
            b"restart" => Self::Restart,
            _ => return None,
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

/// Starts a program that finds this desktop. With `display`, it gets a connection of its own, which
/// nobody else can use, and may do more. With `has_wishes`, it can also send some.
pub fn start(
    command: &[OsString],
    display: Option<&mut DisplayHandle>,
    has_wishes: bool,
    notices: Option<&UnixDatagram>,
) -> io::Result<Running> {
    let (end, mut other_end) = UnixStream::pair()?;
    let mut program = Command::new(&command[0]);
    program.args(&command[1..]).process_group(0);
    if let Some(home) = env::var_os("HOME") {
        program.current_dir(home);
    }
    let mut control = None;
    if has_wishes {
        let (ours, theirs) = UnixStream::pair()?;
        ours.set_nonblocking(true)?;
        program.stdin(Stdio::from(OwnedFd::from(theirs)));
        control = Some(ours);
    }
    if let Some(notices) = notices {
        let fd = notices.as_raw_fd();
        program.env("RISTUX_NOTICES", fd.to_string());
        keep_open(&mut program, fd);
    }
    let mut connection = None;
    if let Some(display) = display {
        let (ours, theirs) = UnixStream::pair()?;
        let fd = theirs.as_raw_fd();
        program.env("WAYLAND_SOCKET", fd.to_string());
        keep_open(&mut program, fd);
        ours.set_nonblocking(true)?;
        display.insert_client(ours, Arc::new(Program { is_trusted: true }))?;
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
    fn stop(&self) {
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
    command: &'static str,
    /// It starts again when it ends.
    is_always_there: bool,
    running: Option<Running>,
    started: Instant,
    failures: u32,
    /// When it starts again.
    next: Option<Instant>,
}

impl Part {
    fn new(command: &'static str, is_always_there: bool) -> Self {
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

    fn start(&mut self, display: &mut DisplayHandle, notices: Option<&UnixDatagram>) {
        self.next = None;
        self.started = Instant::now();
        match start(&[self.command.into()], Some(display), true, notices) {
            Ok(running) => self.running = Some(running),
            Err(error) => {
                eprintln!("desktop: {}: {error}", self.command);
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
        if self.failures > MOST_FAILURES {
            eprintln!("desktop: {} always ends, so it stays away", self.command);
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
    panel: Part,
    launcher: Part,
    /// It only runs while there is something to show.
    notices: Part,
    socket: Option<UnixDatagram>,
}

impl Session {
    pub fn new(socket: Option<UnixDatagram>) -> Self {
        Self {
            panel: Part::new("/bin/panel", true),
            launcher: Part::new("/bin/launcher", false),
            notices: Part::new(NOTICES, false),
            socket,
        }
    }

    /// Starts what is due, and returns when something is due again.
    pub fn tend(&mut self, display: &mut DisplayHandle) -> Option<Instant> {
        let now = Instant::now();
        let part = &mut self.panel;
        if part.next.is_some_and(|next| next <= now) {
            part.start(display, None);
        }
        part.next
    }

    /// The launcher comes, or goes if it is there.
    pub fn toggle_launcher(&mut self, display: &mut DisplayHandle) {
        match &self.launcher.running {
            Some(running) => running.stop(),
            None => self.launcher.start(display, None),
        }
    }

    /// What to wait for.
    pub fn files(&self) -> Vec<BorrowedFd<'_>> {
        let running = [&self.panel, &self.launcher, &self.notices]
            .into_iter()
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
            self.notices.start(display, self.socket.as_ref());
            if self.notices.running.is_none() {
                self.forget_notice();
            }
        }
        let mut wishes = Vec::new();
        let mut has_failed = false;
        for part in [&mut self.panel, &mut self.launcher, &mut self.notices] {
            let Some(running) = &mut part.running else {
                continue;
            };
            // What it wanted last still counts.
            wishes.extend(running.wishes());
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
        theirs.write_all(&[b'x'; 1000]).unwrap();
        (0..5).for_each(|_| assert_eq!(running.wishes(), []));
        assert!(running.bytes.len() < MOST_BYTES);
        drop(theirs);
        running.wishes();
        assert!(running.control.is_none());
    }

    #[test]
    fn who_always_crashes_stays_away() {
        let mut part = Part::new("/nowhere", true);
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
