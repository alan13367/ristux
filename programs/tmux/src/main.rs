//! `tmux`: terminals that stay when nobody looks at them, and that programs can read and use. It
//! has the commands, formats, and messages of tmux, as far as they are here.
//!
//! The first `tmux new-session` starts a server, which has the terminals. Everything else tells it
//! what to do through a socket, which only the user can reach.

mod commands;
mod draw;
mod formats;
mod keys;
mod layout;
mod options;
mod server;
mod words;

use std::{
    ffi::OsString,
    fs::{self, DirBuilder, File},
    io::{self, ErrorKind, IsTerminal, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::atomic::{AtomicI32, Ordering},
};

use ristux_programs::{describe, frames, terminal};
use serde_json::json;

/// The version of tmux whose commands these are.
const VERSION: &str = "3.5a";
/// The first argument of the server.
const SERVE: &str = "--serve";
const USAGE: &str =
    "usage: tmux [-V] [-f file] [-L socket-name] [-S socket-path] [command [flags]]";

fn user() -> u32 {
    // SAFETY: This takes no arguments and always works.
    unsafe { libc::getuid() }
}

/// The directory for the sockets of this user, which nobody else may change.
fn socket_directory() -> Result<PathBuf, String> {
    let base = std::env::var_os("TMUX_TMPDIR").filter(|path| !path.is_empty());
    let base = base.map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let path = base.join(format!("tmux-{}", user()));
    let problem = |err: io::Error| {
        format!(
            "couldn't create directory {} ({})",
            path.display(),
            describe(&err)
        )
    };
    match DirBuilder::new().mode(0o700).create(&path) {
        Err(err) if err.kind() != ErrorKind::AlreadyExists => return Err(problem(err)),
        _ => {}
    }
    // Somebody else could have made it first, or a link in its place.
    let found = fs::symlink_metadata(&path).map_err(problem)?;
    if !found.is_dir() || found.uid() != user() || found.mode() & 0o077 != 0 {
        return Err(format!(
            "directory {} has unsafe permissions",
            path.display()
        ));
    }
    Ok(path)
}

/// Connects to the server. Only one of several clients starts it.
fn connect(path: &Path, starts: bool, configuration: Option<&str>) -> Result<UnixStream, String> {
    let shown = path.display();
    let failed = |err: io::Error| match err.kind() {
        ErrorKind::ConnectionRefused => format!("no server running on {shown}"),
        _ => format!("error connecting to {shown} ({})", describe(&err)),
    };
    let err = match UnixStream::connect(path) {
        Ok(stream) => return Ok(stream),
        Err(err) => err,
    };
    if !starts
        || !matches!(
            err.kind(),
            ErrorKind::ConnectionRefused | ErrorKind::NotFound
        )
    {
        return Err(failed(err));
    }
    let lock = File::create(path.with_extension("lock")).map_err(failed)?;
    lock.lock().map_err(failed)?;
    if let Ok(stream) = UnixStream::connect(path) {
        return Ok(stream);
    }
    // Nobody listens there any more.
    let _ = fs::remove_file(path);
    // SAFETY: This only changes which permissions new files get.
    let mask = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(path);
    // SAFETY: As before.
    unsafe { libc::umask(mask) };
    let listener = listener.map_err(failed)?;

    let mut server = Command::new(std::env::current_exe().map_err(failed)?);
    server
        .arg0("tmux: server")
        .arg(SERVE)
        .arg(path)
        .args(configuration);
    server
        .stdin(OwnedFd::from(listener))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: Both calls are allowed between `fork` and `exec`. The parent of the server ends at
    // once, so that nobody has to wait for the server.
    unsafe {
        server.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    let mut child = server.spawn().map_err(failed)?;
    let _ = child.wait();
    UnixStream::connect(path).map_err(failed)
}

/// The server. Its standard input is the socket on which it listens.
fn serve(path: &str, configuration: Option<&str>) -> io::Result<()> {
    // SAFETY: The descriptor is the listener that `connect` has put there, and nothing else uses
    // it. A program that has ended must not end the server.
    let listener = unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        let fd = libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        UnixListener::from(OwnedFd::from_raw_fd(fd))
    };
    listener.set_nonblocking(true)?;
    let mut server = server::Server::new(path.to_owned())?;
    // No directory should be busy because of the server.
    std::env::set_current_dir("/")?;
    server.configure(configuration);
    server.serve(&listener);
    Ok(())
}

/// Where signals are told.
static BELL: AtomicI32 = AtomicI32::new(-1);

extern "C" fn ring(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: This is allowed in a signal handler, and the byte is valid.
    unsafe { libc::write(BELL.load(Ordering::Relaxed), (&raw const byte).cast(), 1) };
}

/// The terminal while a session is shown on it.
struct Screen {
    before: libc::termios,
    bell: UnixStream,
}

impl Screen {
    fn open() -> io::Result<Self> {
        let (bell, end) = UnixStream::pair()?;
        bell.set_nonblocking(true)?;
        end.set_nonblocking(true)?;
        // SAFETY: The kernel fills in the structures, and the bell stays open until the end.
        unsafe {
            let mut before: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut before) < 0 {
                return Err(io::Error::last_os_error());
            }
            let screen = Self { before, bell };
            BELL.store(end.into_raw_fd(), Ordering::Relaxed);
            for signal in [libc::SIGWINCH, libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = ring as extern "C" fn(libc::c_int) as usize;
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
            let mut raw = before;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSADRAIN, &raw);
            print!("\x1b[?1049h\x1b[H\x1b[2J");
            io::stdout().flush()?;
            Ok(screen)
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let reset = "\x1b[0m\x1b[?2026l\x1b[?1l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\
            \x1b[?1006l\x1b[0 q\x1b[?25h\x1b[?1049l";
        print!("{reset}");
        let _ = io::stdout().flush();
        // SAFETY: The settings are those from before.
        unsafe { libc::tcsetattr(0, libc::TCSADRAIN, &self.before) };
    }
}

fn wait(files: &mut [libc::pollfd]) -> io::Result<()> {
    // SAFETY: The list is valid during the call.
    match unsafe { libc::poll(files.as_mut_ptr(), files.len() as _, -1) } {
        -1 if io::Error::last_os_error().kind() != ErrorKind::Interrupted => {
            Err(io::Error::last_os_error())
        }
        -1 => {
            files.iter_mut().for_each(|file| file.revents = 0);
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Does what the server says until it is done. Returns the status.
fn talk(mut stream: UnixStream) -> io::Result<u8> {
    let mut screen: Option<Screen> = None;
    loop {
        let bell = screen.as_ref().map_or(-1, |screen| screen.bell.as_raw_fd());
        // Without a session, what is typed is for somebody else.
        let keys = if screen.is_some() { 0 } else { -1 };
        let mut files = [stream.as_raw_fd(), bell, keys].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        wait(&mut files)?;
        if files[0].revents != 0 {
            let (kind, data) = match frames::receive(&mut stream) {
                Err(err) if err.kind() == ErrorKind::UnexpectedEof => {
                    drop(screen);
                    eprintln!("[lost server]");
                    return Ok(1);
                }
                other => other?,
            };
            match kind {
                b'o' => {
                    let mut output = io::stdout().lock();
                    output.write_all(&data)?;
                    output.flush()?;
                }
                b'e' => io::stderr().write_all(&data)?,
                b'a' if screen.is_none() => screen = Some(Screen::open()?),
                b'd' => {
                    screen = None;
                    println!("{}", String::from_utf8_lossy(&data));
                }
                b'x' => return Ok(data.first().copied().unwrap_or(1)),
                _ => {}
            }
        }
        let mut signals = [0; 16];
        if files[1].revents != 0
            && let Some(screen) = &mut screen
            && let Ok(len) = screen.bell.read(&mut signals)
        {
            if signals[..len]
                .iter()
                .any(|signal| i32::from(*signal) != libc::SIGWINCH)
            {
                return Ok(1);
            }
            if let Some((rows, columns)) = terminal::size(0) {
                let size = [(rows as u16).to_le_bytes(), (columns as u16).to_le_bytes()].concat();
                frames::send(&mut stream, b'r', &size)?;
            }
        }
        if files[2].revents != 0 && screen.is_some() {
            let mut bytes = [0; 4096];
            match io::stdin().read(&mut bytes) {
                Ok(0) => return Ok(1),
                Ok(len) => frames::send(&mut stream, b'i', &bytes[..len])?,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Ok(1),
            }
        }
    }
}

/// The path of the terminal, if there is one.
fn terminal_path() -> Option<String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return None;
    }
    let path = fs::read_link("/proc/self/fd/0").ok()?;
    path.into_os_string().into_string().ok()
}

fn start(arguments: Vec<OsString>) -> Result<u8, String> {
    let words = arguments
        .into_iter()
        .map(|word| word.to_string_lossy().into_owned());
    let words: Vec<_> = words.collect();
    let (mut name, mut path, mut configuration) = ("default".to_owned(), None, None);
    let mut rest = &words[..];
    while let [word, others @ ..] = rest
        && let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty())
    {
        rest = others;
        for (at, letter) in letters.char_indices() {
            match letter {
                'V' => {
                    println!("tmux {VERSION}");
                    return Ok(0);
                }
                // About colors, characters, logs, and shells, where there is no choice here
                '2' | 'u' | 'v' | 'l' | 'N' => {}
                'L' | 'S' | 'f' | 'c' | 'T' => {
                    let value = match &letters[at + 1..] {
                        "" => {
                            let (value, others) = rest.split_first().ok_or(USAGE)?;
                            rest = others;
                            value.clone()
                        }
                        value => value.to_owned(),
                    };
                    match letter {
                        'L' => name = value,
                        'S' => path = Some(PathBuf::from(value)),
                        'f' => configuration = Some(value),
                        'c' => {
                            let err = Command::new("/bin/sh").args(["-c", &value]).exec();
                            return Err(describe(&err));
                        }
                        _ => {}
                    }
                    break;
                }
                _ => return Err(format!("tmux: unknown option -- {letter}\n{USAGE}")),
            }
        }
    }
    let inside = std::env::var("TMUX").ok().filter(|value| !value.is_empty());
    let own_server = inside
        .as_deref()
        .and_then(|value| value.split(',').next())
        .map(PathBuf::from);
    let path = match path {
        Some(path) => path,
        None if name == "default" && own_server.is_some() => own_server.clone().unwrap_or_default(),
        None => socket_directory()?.join(name),
    };
    let path = std::path::absolute(&path).map_err(|err| describe(&err))?;
    let command = rest.first().map_or("new-session", String::as_str);
    let configuration = configuration
        .map(std::path::absolute)
        .transpose()
        .map_err(|err| describe(&err))?;
    let configuration = configuration.as_deref().and_then(Path::to_str);
    let mut stream = connect(&path, commands::starts_server(command), configuration)?;

    // The number of a pane only means something for the server that has it.
    let pane = std::env::var("TMUX_PANE")
        .ok()
        .filter(|_| own_server.as_ref() == Some(&path));
    let mut input = Vec::new();
    if words::split(rest)
        .iter()
        .any(|command| commands::reads_input(command))
    {
        io::stdin()
            .read_to_end(&mut input)
            .map_err(|err| describe(&err))?;
    }
    let directory = std::env::current_dir().unwrap_or_else(|_| "/".into());
    let head = json!({
        "arguments": rest,
        "size": terminal::size(0).map(|(rows, columns)| [rows, columns]),
        "directory": directory.to_string_lossy(),
        "terminal": terminal_path(),
        "pane": pane.and_then(|pane| pane.strip_prefix('%')?.parse::<usize>().ok()),
        "is_inside": inside.is_some(),
        "input": String::from_utf8_lossy(&input),
    });
    let talked =
        frames::send(&mut stream, b'c', head.to_string().as_bytes()).and_then(|()| talk(stream));
    talked.map_err(|err| describe(&err))
}

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.first().is_some_and(|word| word == SERVE)
        && let [_, path, configuration @ ..] = &arguments[..]
    {
        let configuration = configuration.first().and_then(|path| path.to_str());
        return match serve(&path.to_string_lossy(), configuration) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    match start(arguments) {
        Ok(status) => ExitCode::from(status),
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
