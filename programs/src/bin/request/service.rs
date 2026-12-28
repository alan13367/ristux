//! The service: it has the console, asks, and runs what was allowed.

use std::{
    collections::VecDeque,
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{UnixDatagram, UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ristux_programs::{
    describe,
    frames::send,
    peer::{Peer, without_terminal},
    terminal::{self, Keys},
};
use serde_json::{Value, json};

use crate::{
    MOST_INPUT, NOT_RUN, SOCKET,
    changes::{Changes, SETTINGS, State},
    screen::{Question, command_line},
    undone,
};

/// Its console. The kernel has it as the last one.
const CONSOLE: usize = 8;
const LOG: &str = "/var/log/requests.jsonl";
/// Where programs without a path are looked for. The one of the user does not matter.
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// How many requests of one user can wait.
const MOST_WAITING: usize = 8;
const NO_COMMAND: u8 = 127;
/// Larger files are not shown.
const MOST_SHOWN: u64 = 256 << 10;

/// What makes it noticeable that a file was changed.
#[derive(Debug, Eq, PartialEq)]
struct Stamp {
    path: PathBuf,
    numbers: [i64; 7],
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok().filter(fs::Metadata::is_file)?;
        Some(Self {
            path: path.to_owned(),
            numbers: [
                meta.dev() as i64,
                meta.ino() as i64,
                meta.size() as i64,
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            ],
        })
    }
}

struct Request {
    user: u32,
    name: String,
    /// The program that asks, and those that started it.
    programs: String,
    command: Vec<String>,
    program: PathBuf,
    reason: String,
    directory: String,
    input: Option<Vec<u8>>,
    /// Files in the command that others than root can change.
    files: Vec<Stamp>,
    until: Instant,
    stream: UnixStream,
}

/// How it ended for a request.
enum Decision {
    Allowed(String),
    Refused(String),
    /// Whoever asked has gone.
    Withdrawn,
    TooLate,
    /// It was allowed before, and has ended.
    Ended(End),
}

struct End {
    status: u8,
    /// The files in `/etc` that are different, and the number to undo that.
    changes: Vec<String>,
    number: Option<u32>,
}

#[derive(Default)]
struct Service {
    waiting: Mutex<VecDeque<Arc<Request>>>,
    log: Mutex<()>,
    /// Wakes the thread that has the console.
    bell: Option<UnixStream>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether somebody other than root can change what is at a path.
fn is_open(path: &Path) -> bool {
    const OTHERS: u32 = 0o022;
    const STICKY: u32 = 0o1000;
    let Ok(path) = path.canonicalize() else {
        return true;
    };
    path.ancestors().any(|part| match fs::metadata(part) {
        Ok(meta) => {
            let is_kept = meta.is_dir() && meta.mode() & STICKY != 0;
            meta.uid() != 0 || meta.mode() & OTHERS != 0 && !is_kept
        }
        Err(_) => true,
    })
}

fn find(name: &str, directory: &str) -> Option<PathBuf> {
    let is_program = |path: &PathBuf| {
        fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return Some(Path::new(directory).join(name)).filter(is_program);
    }
    let mut paths = PATH.split(':').map(|place| Path::new(place).join(name));
    paths.find(is_program).filter(|_| !name.is_empty())
}

/// The name of a user, and the groups that have a member.
fn name_of(user: u32) -> Option<String> {
    let text = fs::read_to_string("/etc/passwd").ok()?;
    text.lines().find_map(|line| {
        let fields: Vec<_> = line.split(':').collect();
        (fields.get(2)?.parse() == Ok(user)).then(|| fields[0].to_owned())
    })
}

fn account(name: &str) -> Option<(u32, u32)> {
    let text = fs::read_to_string("/etc/passwd").ok()?;
    text.lines().find_map(|line| {
        let fields: Vec<_> = line.split(':').collect();
        let numbers = (fields.get(2)?.parse().ok()?, fields.get(3)?.parse().ok()?);
        (fields[0] == name).then_some(numbers)
    })
}

/// Who may use `sudo`.
fn administrators() -> Vec<String> {
    let text = fs::read_to_string("/etc/group").unwrap_or_default();
    let line = text.lines().find(|line| line.starts_with("sudo:"));
    let members = line.and_then(|line| line.split(':').nth(3)).unwrap_or("");
    let members = members.split(',').filter(|name| !name.is_empty());
    members.map(str::to_owned).collect()
}

/// The names of a program and of those that started it, the first one last.
fn programs(mut process: u32) -> String {
    const MOST: usize = 5;
    let mut names = Vec::new();
    while process > 1 && names.len() < MOST {
        let Ok(text) = fs::read_to_string(format!("/proc/{process}/status")) else {
            break;
        };
        let field = |name: &str| {
            let mut lines = text.lines();
            lines.find_map(|line| Some(line.strip_prefix(name)?.trim()))
        };
        names.push(field("Name:").unwrap_or("?").to_owned());
        process = field("PPid:")
            .and_then(|text| text.parse().ok())
            .unwrap_or(0);
    }
    names.reverse();
    names.join(" > ")
}

/// Whether this is the password of somebody who may use `sudo`. That program decides.
fn is_right(name: &str, password: &str) -> bool {
    let Some((user, group)) = account(name) else {
        return false;
    };
    let mut command = Command::new("/bin/sudo");
    command.args(["-k", "-S", "-p", "", "-v"]).env_clear();
    command.uid(user).gid(group).current_dir("/");
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    without_terminal(&mut command);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(format!("{password}\n").as_bytes());
    }
    child.wait().is_ok_and(|status| status.success())
}

impl Request {
    /// Reads what a program wants. An error is for the program.
    fn read(head: &Value, mut rest: impl Read, stream: UnixStream) -> Result<Self, (u8, String)> {
        let wrong = |message: &str| (NOT_RUN, message.to_owned());
        let peer = Peer::of(&stream).ok_or_else(|| wrong("nobody is there"))?;
        let words = head["command"].as_array().into_iter().flatten();
        let command: Option<Vec<String>> = words.map(|word| Some(word.as_str()?.into())).collect();
        let command = command.filter(|words| !words.is_empty());
        let command = command.ok_or_else(|| wrong("a command is needed"))?;
        if command.iter().any(|word| word.contains('\0')) {
            return Err(wrong("there is a zero in the command"));
        }
        let directory = head["directory"].as_str().unwrap_or("/").to_owned();
        if !directory.starts_with('/') || !Path::new(&directory).is_dir() {
            return Err(wrong(
                "this directory does not exist outside of the sandbox",
            ));
        }
        let mut input = None;
        if let Some(len) = head["input"].as_u64() {
            let mut text = Vec::new();
            let read = rest
                .by_ref()
                .take(len.min(MOST_INPUT as u64))
                .read_to_end(&mut text);
            if read.ok().map(|read| read as u64) != Some(len) {
                return Err(wrong("the input is not complete"));
            }
            input = Some(text);
        }
        let program = find(&command[0], &directory)
            .ok_or_else(|| (NO_COMMAND, format!("{}: command not found", command[0])))?;
        let mut files = Vec::new();
        for word in &command[1..] {
            // It could also be the value of an option.
            let value = word.split_once('=').map(|(_, value)| value);
            for name in [Some(&**word), value].into_iter().flatten() {
                files.push(Path::new(&directory).join(name));
            }
        }
        files.insert(0, program.clone());
        files.dedup();
        let files = files
            .iter()
            .filter(|path| is_open(path))
            .filter_map(|path| Stamp::of(path));
        let seconds = head["seconds"]
            .as_u64()
            .unwrap_or(600)
            .clamp(1, 24 * 60 * 60);
        Ok(Self {
            user: peer.user,
            name: name_of(peer.user).unwrap_or_else(|| peer.user.to_string()),
            programs: programs(peer.process),
            files: files.collect(),
            command,
            program,
            reason: head["reason"].as_str().unwrap_or("").to_owned(),
            directory,
            input,
            until: Instant::now() + Duration::from_secs(seconds),
            stream,
        })
    }

    fn question(&self) -> Question<'_> {
        let files = self.files.iter().map(|stamp| {
            let is_short = stamp.numbers[2] as u64 <= MOST_SHOWN;
            let text = is_short.then(|| fs::read(&stamp.path).ok()).flatten();
            (stamp.path.display().to_string(), text)
        });
        Question {
            who: format!("{}, with {}", self.name, self.programs),
            reason: &self.reason,
            directory: &self.directory,
            command: &self.command,
            input: self.input.as_deref(),
            files: files.collect(),
            undone: self.undone().map(|changes| changes.explain()),
        }
    }

    /// What it would put back, if it is `request undo`.
    fn undone(&self) -> Option<Changes> {
        let is_own = self.program.file_name().is_some_and(|name| name == "request");
        let number = undone(self.command.get(1..)?).filter(|_| is_own)?;
        Changes::load(number).ok()
    }

    /// Whether the program still waits. It has nothing more to say, so any news is that it ended.
    fn is_there(&self) -> bool {
        !terminal::wait_for_input(self.stream.as_raw_fd(), 0)
    }

    fn end(&self, status: u8, message: &str) {
        let mut stream = &self.stream;
        if !message.is_empty() {
            let _ = send(&mut stream, b'm', message.as_bytes());
        }
        let _ = send(&mut stream, b'x', &[status]);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// Runs the command, passes on what it says, and gives its status.
    fn run(&self) -> Result<End, String> {
        if let Some(stamp) = self
            .files
            .iter()
            .find(|old| Stamp::of(&old.path).as_ref() != Some(*old))
        {
            let path = stamp.path.display();
            return Err(format!(
                "{path} was changed after it was shown, so nothing was run"
            ));
        }
        let mut command = Command::new(&self.program);
        command.arg0(&self.command[0]).args(&self.command[1..]);
        command.current_dir(&self.directory).env_clear();
        let user = self.user.to_string();
        for (name, value) in [
            ("PATH", PATH),
            ("HOME", "/root"),
            ("USER", "root"),
            ("LOGNAME", "root"),
            ("SHELL", "/bin/sh"),
            ("TERM", "dumb"),
            ("SUDO_USER", &self.name),
            ("SUDO_UID", &user),
        ] {
            command.env(name, value);
        }
        command.stdin(match self.input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        });
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        without_terminal(&mut command);
        let before = State::read(Path::new(SETTINGS));
        let mut child = command.spawn().map_err(|err| describe(&err))?;
        let output = Arc::new(Mutex::new(
            self.stream.try_clone().map_err(|err| describe(&err))?,
        ));
        let (end, ends) = mpsc::channel();
        let pass = |kind: u8, source: Option<Box<dyn Read + Send>>| {
            let (output, end) = (Arc::clone(&output), end.clone());
            thread::spawn(move || {
                let mut source = source;
                let mut buffer = vec![0; 16 << 10];
                while let Some(Ok(len @ 1..)) = source.as_mut().map(|it| it.read(&mut buffer)) {
                    // The command may finish its work also when nobody listens.
                    let _ = send(&mut *lock(&output), kind, &buffer[..len]);
                }
                let _ = end.send(());
            });
        };
        pass(b'o', child.stdout.take().map(|it| Box::new(it) as _));
        pass(b'e', child.stderr.take().map(|it| Box::new(it) as _));
        if let (Some(text), Some(mut input)) = (self.input.clone(), child.stdin.take()) {
            thread::spawn(move || input.write_all(&text));
        }
        let status = child.wait().map_err(|err| describe(&err))?;
        // A service that it started may keep the output open forever.
        for _ in 0..2 {
            let _ = ends.recv_timeout(Duration::from_millis(500));
        }
        // Nothing may come after the status, or in the middle of it.
        let output = lock(&output);
        let code = status.code().or(status.signal().map(|signal| 128 + signal));
        let code = code.unwrap_or(1) as u8;
        let changes = before.changes(State::read(Path::new(SETTINGS)));
        let mut end = End {
            status: code,
            changes: changes.paths().map(str::to_owned).collect(),
            number: None,
        };
        let mut message = String::new();
        if !changes.is_empty() {
            let paths = end.changes.join(", ");
            message = match changes.keep() {
                Ok(number) => {
                    end.number = Some(number);
                    format!("changed {paths}; 'request undo {number}' would put this back")
                }
                Err(err) => format!("changed {paths}; this cannot be undone: {}", describe(&err)),
            };
        }
        self.end(code, &message);
        drop(output);
        Ok(end)
    }
}

impl Service {
    fn record(&self, request: &Request, decision: &Decision) {
        let _guard = lock(&self.log);
        let time = SystemTime::now().duration_since(UNIX_EPOCH);
        let (what, by) = match decision {
            Decision::Allowed(name) => ("allowed", Some(name)),
            Decision::Refused(name) => ("refused", Some(name).filter(|name| !name.is_empty())),
            Decision::Withdrawn => ("withdrawn", None),
            Decision::TooLate => ("too late", None),
            Decision::Ended(_) => ("ended", None),
        };
        let end = match decision {
            Decision::Ended(end) => Some(end),
            _ => None,
        };
        let input = request.input.as_deref().map(String::from_utf8_lossy);
        let entry = json!({
            "time": time.map_or(0, |time| time.as_secs()),
            "user": request.name,
            "uid": request.user,
            "programs": request.programs,
            "command": request.command,
            "directory": request.directory,
            "reason": request.reason,
            "input": input,
            "decision": what,
            "by": by,
            "status": end.map(|end| end.status),
            "changes": end.map(|end| &end.changes),
            "undo": end.and_then(|end| end.number),
        });
        let mut options = OpenOptions::new();
        let file = options.create(true).append(true).mode(0o600).open(LOG);
        let written = file.and_then(|mut file| {
            file.write_all(format!("{entry}\n").as_bytes())?;
            file.sync_all()
        });
        if let Err(err) = written {
            eprintln!("\r\nrequest: {LOG}: {}", describe(&err));
        }
    }

    /// Handles one connection, up to where the request waits for an answer.
    fn accept(&self, stream: UnixStream) -> io::Result<()> {
        /// More than any system gives a program as arguments.
        const LONGEST: u64 = 4 << 20;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut input = BufReader::new(stream.try_clone()?);
        let mut line = Vec::new();
        input.by_ref().take(LONGEST).read_until(b'\n', &mut line)?;
        let head: Value = serde_json::from_slice(&line).unwrap_or_default();
        if head["log"] == true {
            return self.show_log(stream);
        }
        let refuse = |status: u8, message: &str| {
            send(&mut &stream, b'm', message.as_bytes())?;
            send(&mut &stream, b'x', &[status])
        };
        let request = match Request::read(&head, input, stream.try_clone()?) {
            Ok(request) => request,
            Err((status, message)) => return refuse(status, &message),
        };
        if administrators().is_empty() {
            return refuse(NOT_RUN, "nobody is in the group 'sudo' who could allow it");
        }
        let mut waiting = lock(&self.waiting);
        if waiting
            .iter()
            .filter(|other| other.user == request.user)
            .count()
            >= MOST_WAITING
        {
            drop(waiting);
            return refuse(NOT_RUN, "too many requests are waiting already");
        }
        let text = "waiting for the person at the computer, who has to press Ctrl+Alt+F8";
        send(&mut &stream, b'm', text.as_bytes())?;
        waiting.push_back(Arc::new(request));
        drop(waiting);
        self.bell
            .as_ref()
            .map_or(Ok(()), |mut bell| bell.write_all(&[1]))
    }

    fn show_log(&self, mut stream: UnixStream) -> io::Result<()> {
        let Some(peer) = Peer::of(&stream) else {
            return Ok(());
        };
        let Ok(file) = File::open(LOG) else {
            return Ok(());
        };
        for line in BufReader::new(file).lines() {
            let line = line?;
            let entry: Value = serde_json::from_str(&line).unwrap_or_default();
            if peer.user == 0 || entry["uid"] == peer.user {
                stream.write_all(format!("{line}\n").as_bytes())?;
            }
        }
        Ok(())
    }

    /// Takes a request out of the list, if it is still there.
    fn take(&self, request: &Arc<Request>) {
        lock(&self.waiting).retain(|other| !Arc::ptr_eq(other, request));
    }

    /// Ends the requests that nobody waits for any more, and those that waited for too long.
    fn clean(&self) {
        let mut gone = Vec::new();
        lock(&self.waiting).retain(|request| {
            let decision = if !request.is_there() {
                Decision::Withdrawn
            } else if request.until <= Instant::now() {
                Decision::TooLate
            } else {
                return true;
            };
            gone.push((Arc::clone(request), decision));
            false
        });
        for (request, decision) in gone {
            self.record(&request, &decision);
            request.end(NOT_RUN, "nobody has answered in time, so nothing was run");
        }
    }
}

/// The number of the console in front.
fn front() -> usize {
    const VT_GETSTATE: libc::c_ulong = 0x5603;
    let mut state = [0u16; 3];
    // SAFETY: The structure has room for the answer.
    let result = unsafe { libc::ioctl(0, VT_GETSTATE as _, state.as_mut_ptr()) };
    if result == 0 { state[0].into() } else { 0 }
}

fn show_console(number: usize) {
    const VT_ACTIVATE: libc::c_ulong = 0x5606;
    // SAFETY: This request takes a number.
    unsafe { libc::ioctl(0, VT_ACTIVATE as _, number) };
}

/// Tells the person that somebody asks, wherever they are.
fn announce(request: &Request, front: usize) {
    const DESKTOP: usize = 7;
    if (1..DESKTOP).contains(&front) {
        let text = format!(
            " {} asks to run something as root: Ctrl+Alt+F8 ",
            request.name
        );
        // In the first line, without moving what is there or the cursor.
        let text = format!("\x1b7\x1b[1;1H\x1b[0;30;43m{text}\x1b[0m\x1b8\x07");
        let file = OpenOptions::new()
            .write(true)
            .open(format!("/dev/tty{front}"));
        let _ = file.and_then(|mut file| file.write_all(text.as_bytes()));
    }
    // The format is that of `programs/shell/src/notices.rs`.
    let text = format!(
        "icon lock\ntime 60000\n\n{} asks to run something as root\nPress Ctrl+Alt+F8 to see it.",
        request.name
    );
    let list = |path: &Path| fs::read_dir(path).into_iter().flatten().flatten();
    let socket = UnixDatagram::unbound().and_then(|it| it.set_nonblocking(true).map(|()| it));
    for user in list(Path::new("/run/user")) {
        for entry in list(&user.path()) {
            let name = entry.file_name();
            if name.to_string_lossy().ends_with("-notices")
                && let Ok(socket) = &socket
            {
                let _ = socket.send_to(text.as_bytes(), entry.path());
            }
        }
    }
}

enum Key {
    Letter(char),
    Enter,
    Back,
    NextPage,
    LastPage,
}

/// The console with its keys.
struct Screen<'a> {
    keys: Keys,
    /// Something to read means that there is a new request.
    bell: UnixStream,
    service: &'a Service,
    /// Where the person was before.
    before: usize,
    announced: Vec<Arc<Request>>,
    /// What happened last.
    news: String,
}

impl Screen<'_> {
    /// Looks after the requests, for a moment or until there is a key.
    fn next(&mut self) -> Option<Key> {
        const PAUSE: libc::c_int = 500;
        let is_idle = lock(&self.service.waiting).is_empty();
        let mut files = [0, self.bell.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // SAFETY: The list is valid during the call.
        unsafe { libc::poll(files.as_mut_ptr(), 2, if is_idle { -1 } else { PAUSE }) };
        if files[1].revents != 0 {
            let _ = self.bell.read(&mut [0; 64]);
        }
        let byte = self.keys.next(0);
        self.service.clean();
        self.look();
        let key = match byte? {
            b'\r' | b'\n' => Key::Enter,
            0x7f | 8 => Key::Back,
            0x1b => {
                let mut code = Vec::new();
                while let Some(byte) = self.keys.next(20) {
                    code.push(byte);
                    if code.len() > 1 && (byte.is_ascii_alphabetic() || byte == b'~') {
                        break;
                    }
                }
                match &*code {
                    b"[6~" | b"[B" => Key::NextPage,
                    b"[5~" | b"[A" => Key::LastPage,
                    _ => return None,
                }
            }
            byte @ 0x20..0x7f => Key::Letter(byte.into()),
            // The first byte says how many follow.
            byte @ 0xc2.. => {
                let mut bytes = vec![byte];
                let more = byte.leading_ones() as usize - 1;
                bytes.extend((0..more).filter_map(|_| self.keys.next(20)));
                Key::Letter(String::from_utf8(bytes).ok()?.chars().next()?)
            }
            _ => return None,
        };
        Some(key)
    }

    /// Announces what is new.
    fn look(&mut self) {
        let waiting: Vec<_> = lock(&self.service.waiting).iter().cloned().collect();
        let is_known = |list: &[Arc<Request>], it: &Arc<Request>| {
            list.iter().any(|other| Arc::ptr_eq(other, it))
        };
        let front = front();
        if front != CONSOLE {
            self.before = front;
        }
        for request in &waiting {
            if !is_known(&self.announced, request) {
                announce(request, front);
            }
        }
        self.announced = waiting;
    }

    /// What was typed while something else was here does not count.
    fn forget_keys(&self) {
        // SAFETY: This takes no pointers.
        unsafe { libc::tcflush(0, libc::TCIFLUSH) };
    }

    fn print(&self, text: &str) {
        let mut output = io::stdout().lock();
        let _ = output.write_all(text.replace('\n', "\r\n").as_bytes());
        let _ = output.flush();
    }

    fn head(&self) {
        let title = " Ristux: may this run as root? ";
        let text = "This is really the system if you came here with Ctrl+Alt+F8.";
        self.print(&format!(
            "\x1b[0m\x1b[2J\x1b[H\x1b[0;30;43m{title}\x1b[0m\n {text}\n\n"
        ));
    }

    fn wait_for_request(&mut self) -> Arc<Request> {
        self.head();
        let news = std::mem::take(&mut self.news);
        let text = " Nothing waits for an answer. Ctrl+Alt+F1 to F7 go to the other consoles.\n\n";
        self.print(&format!("{text} {news}\n"));
        loop {
            if let Some(request) = lock(&self.service.waiting).front() {
                return Arc::clone(request);
            }
            self.next();
        }
    }

    fn is_waiting(&self, request: &Arc<Request>) -> bool {
        let waiting = lock(&self.service.waiting);
        waiting.iter().any(|other| Arc::ptr_eq(other, request))
    }

    /// Reads a line, or nothing if the request went away or the person does not want to.
    fn read_line(&mut self, request: &Arc<Request>, is_shown: bool) -> Option<String> {
        let mut line = String::new();
        loop {
            let key = self.next();
            if !self.is_waiting(request) {
                return None;
            }
            match key {
                Some(Key::Letter(letter)) => {
                    line.push(letter);
                    if is_shown {
                        self.print(&letter.to_string());
                    }
                }
                Some(Key::Back) => {
                    if line.pop().is_some() && is_shown {
                        self.print("\x08 \x08");
                    }
                }
                Some(Key::Enter) => {
                    self.print("\n");
                    return Some(line);
                }
                _ => {}
            }
        }
    }

    /// Shows a request, and gives what the person decided, or nothing if it went away.
    fn ask(&mut self, request: &Arc<Request>) -> Option<Decision> {
        const MOST_MISTAKES: usize = 3;
        /// Nobody reads faster than this, so an earlier key was meant for something else.
        const PAUSE: Duration = Duration::from_millis(1500);
        let question = request.question();
        let (rows, columns) = terminal::size(0).unwrap_or((25, 80));
        let lines = question.lines(columns.saturating_sub(1).max(40));
        let pages: Vec<_> = lines.chunks(rows.saturating_sub(8).max(5)).collect();
        let mut page = 0;
        let mut has_seen_all = pages.len() < 2;
        let shown_at = Instant::now();
        self.forget_keys();
        'pages: loop {
            has_seen_all |= page + 1 >= pages.len();
            self.head();
            self.print(
                &pages
                    .get(page)
                    .map_or(String::new(), |lines| lines.join("\n")),
            );
            let others = lock(&self.service.waiting).len().saturating_sub(1);
            let mut keys = match has_seen_all {
                true => "y: allow it once    n: refuse it".to_owned(),
                false => "n: refuse it".to_owned(),
            };
            if pages.len() > 1 {
                keys += &format!("    space: next page ({} of {})", page + 1, pages.len());
            }
            if others > 0 {
                keys += &format!("    {others} more after this");
            }
            self.print(&format!("\n\n \x1b[1m{keys}\x1b[0m\n"));
            loop {
                let key = self.next();
                if !self.is_waiting(request) {
                    return None;
                }
                if shown_at.elapsed() < PAUSE {
                    continue;
                }
                match key {
                    Some(Key::Letter('y' | 'Y')) if has_seen_all => break 'pages,
                    Some(Key::Letter('n' | 'N')) => {
                        self.print(" Why not? The program is told, or press Enter: ");
                        return self.read_line(request, true).map(Decision::Refused);
                    }
                    Some(Key::Letter(' ') | Key::NextPage | Key::Enter) if pages.len() > 1 => {
                        page = (page + 1) % pages.len();
                        continue 'pages;
                    }
                    Some(Key::LastPage) if page > 0 => {
                        page -= 1;
                        continue 'pages;
                    }
                    _ => {}
                }
            }
        }
        let administrators = administrators();
        let is_one = administrators.contains(&request.name);
        let name = if is_one {
            &request.name
        } else {
            administrators.first()?
        }
        .clone();
        for _ in 0..MOST_MISTAKES {
            self.print(&format!(" Password of {name}: "));
            let password = self.read_line(request, false)?;
            if is_right(&name, &password) {
                // It may have been withdrawn while the password was checked.
                self.service.clean();
                return self.is_waiting(request).then_some(Decision::Allowed(name));
            }
            self.print(" That is not right.\n");
            self.forget_keys();
        }
        Some(Decision::Refused("the password was wrong".into()))
    }
}

pub fn serve() -> Result<(), String> {
    // SAFETY: This takes no pointers.
    if unsafe { libc::geteuid() } != 0 || env::args_os().len() != 2 {
        return Err("only the system starts this".into());
    }
    let failed = |err: io::Error| describe(&err);
    let _ = fs::create_dir_all("/var/log");
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(failed)?;
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o666)).map_err(failed)?;
    let (bell, other_end) = UnixStream::pair().map_err(failed)?;
    let service = Arc::new(Service {
        bell: Some(other_end),
        ..Service::default()
    });
    let acceptor = Arc::clone(&service);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let service = Arc::clone(&acceptor);
            thread::spawn(move || service.accept(stream));
        }
    });
    let mut screen = Screen {
        keys: Keys::new().map_err(failed)?,
        bell,
        service: &service,
        before: 1,
        announced: Vec::new(),
        news: String::new(),
    };
    loop {
        let request = screen.wait_for_request();
        let Some(decision) = screen.ask(&request) else {
            screen.news = "The program that asked last does not wait any more.".into();
            continue;
        };
        service.take(&request);
        let command = command_line(&request.command);
        let command: String = command.chars().take(60).collect();
        if let Decision::Refused(reason) = &decision {
            screen.news = format!("Refused: {command}");
            service.record(&request, &decision);
            let reason = match reason.trim() {
                "" => "refused".to_owned(),
                reason => format!("refused: {reason}"),
            };
            request.end(NOT_RUN, &reason);
        } else {
            screen.news = format!("Allowed: {command}");
            let service = Arc::clone(&service);
            thread::spawn(move || {
                // The command could turn the computer off.
                service.record(&request, &decision);
                match request.run() {
                    Ok(end) => service.record(&request, &Decision::Ended(end)),
                    Err(message) => request.end(NOT_RUN, &message),
                }
            });
        }
        if lock(&service.waiting).is_empty() && front() == CONSOLE {
            show_console(screen.before);
        }
    }
}
