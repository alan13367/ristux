//! `portal`: what programs for Linux ask of the desktop, over the D-Bus of their system.
//!
//! `linux run` starts it together with that bus. It runs outside of the sandbox, so it can do more
//! than the programs that ask: it lets the user choose a file and gives them just that one, opens
//! addresses, says whether the desktop is dark, and shows messages. `docs/linux.md` has the design.

mod bus;
mod documents;
mod message;

use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::PermissionsExt,
            net::UnixListener,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    sync::mpsc::{self, Sender},
    thread,
};

use bus::{BUS, Bus};
use documents::Documents;
use message::{Kind, Message, Value};
use ristux_programs::{describe, link, sandbox::Sandbox};
use ristux_settings::{Desktop, Watcher};

const HELP: &str = "\
Usage: portal --bus=SOCKET --socket=SOCKET --documents=DIRECTORY
Answers what programs for Linux ask of the desktop, until their D-Bus ends.
'linux run' starts it.
";

const NAMES: [&str; 2] = [
    "org.freedesktop.portal.Desktop",
    "org.freedesktop.Notifications",
];
const DESKTOP: &str = "/org/freedesktop/portal/desktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const FILE_CHOOSER: &str = "org.freedesktop.portal.FileChooser";
const OPEN_URI: &str = "org.freedesktop.portal.OpenURI";
const SETTINGS: &str = "org.freedesktop.portal.Settings";
const NOTIFICATION: &str = "org.freedesktop.portal.Notification";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const PEER: &str = "org.freedesktop.DBus.Peer";
const APPEARANCE: &str = "org.freedesktop.appearance";
/// A program cannot fill the screen with windows that ask for something.
const MOST_REQUESTS: usize = 4;
/// Longer texts have no place in a message or a title.
const LONGEST_TEXT: usize = 500;

enum Event {
    Message(Box<Message>),
    /// The bus has ended.
    End,
    /// A program has started in this sandbox.
    Start(u32, Sandbox),
    Stop(u32),
    /// What the user has chosen for a request.
    Chosen(String, Vec<PathBuf>),
    /// Files are complete.
    Written(Vec<(i32, OsString)>),
    Settings,
}

/// What happens with the files that somebody chooses.
enum Purpose {
    Open,
    Save,
    /// A directory for files with these names.
    SaveMany(Vec<OsString>),
}

struct Request {
    sender: String,
    purpose: Purpose,
    chooser: Child,
}

struct Portal {
    bus: Bus,
    documents: Documents,
    requests: HashMap<String, Request>,
    events: Sender<Event>,
    count: u32,
    settings: PathBuf,
    is_dark: bool,
    accent: u32,
}

/// Why a call failed: the name of the error, and a text for people.
type Failure = (&'static str, String);

const UNKNOWN: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const WRONG: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";
const REFUSED: &str = "org.freedesktop.portal.Error.NotAllowed";
const FAILED: &str = "org.freedesktop.portal.Error.Failed";

fn failed(error: &io::Error) -> Failure {
    (FAILED, describe(error))
}

/// A text for one line of a window.
fn shorten(text: &str) -> String {
    let usual = text.chars().filter(|it| !it.is_control() || *it == '\n');
    usual.take(LONGEST_TEXT).collect()
}

/// The last part of a name, because a program must not choose a directory.
fn last_name(bytes: Vec<u8>) -> Option<OsString> {
    let path = PathBuf::from(OsString::from_vec(bytes));
    path.file_name().map(Into::into)
}

/// The address of a file.
fn address(path: &Path) -> String {
    let mut address = String::from("file://");
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                address.push(char::from(*byte));
            }
            _ => {
                let _ = write!(address, "%{byte:02X}");
            }
        }
    }
    address
}

/// Texts of messages may have marks as in HTML.
fn without_marks(text: &str) -> String {
    let mut plain = String::new();
    let mut is_inside = false;
    for character in text.chars() {
        match character {
            '<' => is_inside = true,
            '>' if is_inside => is_inside = false,
            _ if is_inside => {}
            _ => plain.push(character),
        }
    }
    [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(plain, |text, (from, to)| text.replace(from, to))
}

/// Starts a program that says nothing here, and does not wait for it.
fn start(command: &mut Command) -> Result<(), Failure> {
    let command = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|error| failed(&error))?;
    thread::spawn(move || child.wait());
    Ok(())
}

fn notify(title: &str, body: &str) -> Result<(), Failure> {
    let mut command = Command::new("/bin/notify-send");
    command.arg("--").arg(shorten(title));
    if !body.is_empty() {
        command.arg(shorten(body));
    }
    start(&mut command)
}

impl Portal {
    fn new(bus: Bus, documents: Documents, events: Sender<Event>) -> Self {
        let settings = ristux_settings::path();
        let mut portal = Self {
            bus,
            documents,
            requests: HashMap::new(),
            events,
            count: 0,
            settings,
            is_dark: true,
            accent: 0,
        };
        portal.read_settings();
        portal
    }

    /// Returns whether something is different now.
    fn read_settings(&mut self) -> bool {
        let desktop = Desktop::read_from(&[&self.settings]);
        let old = (self.is_dark, self.accent);
        (self.is_dark, self.accent) = (desktop.is_dark, desktop.accent);
        old != (self.is_dark, self.accent)
    }

    fn setting(&self, name: &str) -> Option<Value> {
        let part = |shift: u32| Value::F64(f64::from(self.accent >> shift & 0xff) / 255.0);
        Some(match name {
            "color-scheme" => Value::U32(if self.is_dark { 1 } else { 2 }),
            "accent-color" => Value::Struct(vec![part(16), part(8), part(0)]),
            "contrast" => Value::U32(0),
            _ => return None,
        })
    }

    fn all_settings(&self) -> Value {
        let names = ["color-scheme", "accent-color", "contrast"];
        Value::table(names.map(|name| (name, self.setting(name).unwrap_or(Value::U32(0)))))
    }

    fn handle(&mut self, event: Event) -> io::Result<()> {
        match event {
            Event::Message(message) => self.receive(&message)?,
            Event::End => {}
            Event::Start(number, sandbox) => self.documents.add_sandbox(number, sandbox),
            Event::Stop(number) => self.documents.remove_sandbox(number),
            Event::Chosen(handle, paths) => {
                if let Some(request) = self.requests.remove(&handle) {
                    self.finish(&handle, request, &paths)?;
                }
            }
            Event::Written(news) => {
                for (watch, name) in news {
                    let Some(save) = self.documents.save_for(watch, &name) else {
                        continue;
                    };
                    // It can be large, and go to a slow disk.
                    thread::spawn(move || {
                        if let Err(error) = save.keep() {
                            let title = format!("{} was not saved", save.target().display());
                            let _ = notify(&title, &describe(&error));
                        }
                    });
                }
            }
            Event::Settings => {
                if self.read_settings() {
                    for name in ["color-scheme", "accent-color"] {
                        let value = self.setting(name).unwrap_or(Value::U32(0));
                        let value = Value::Variant(Box::new(value));
                        let body = vec![Value::text(APPEARANCE), Value::text(name), value];
                        let signal = Message::signal(DESKTOP, SETTINGS, "SettingChanged", body);
                        self.bus.send(&signal)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn receive(&mut self, message: &Message) -> io::Result<()> {
        match message.kind {
            Kind::Call => {
                let answer = match self.call(message) {
                    Ok(body) => message.answer(body),
                    Err((name, text)) => message.failure(name, &text),
                };
                if message.wants_answer {
                    self.bus.send(&answer)?;
                }
            }
            Kind::Signal if message.sender == BUS && message.member == "NameOwnerChanged" => {
                // Nobody waits any more for what this program has asked.
                if let [name, _, Value::Text(new)] = &message.body[..]
                    && new.is_empty()
                {
                    let name = name.as_text().unwrap_or_default().to_string();
                    let handles = self.requests.iter().filter(|(_, it)| it.sender == name);
                    let handles: Vec<_> = handles.map(|(handle, _)| handle.clone()).collect();
                    handles.iter().for_each(|handle| self.cancel(handle));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn cancel(&mut self, handle: &str) {
        if let Some(mut request) = self.requests.remove(handle) {
            let _ = request.chooser.kill();
            let _ = request.chooser.wait();
        }
    }

    fn call(&mut self, message: &Message) -> Result<Vec<Value>, Failure> {
        let text = |index: usize| {
            let value = message.body.get(index).and_then(Value::as_text);
            value.ok_or_else(|| (WRONG, "a text is missing".to_string()))
        };
        let options = |index: usize| message.body.get(index).cloned();
        match (&*message.interface, &*message.member) {
            (FILE_CHOOSER, "OpenFile") => {
                let options = options(2).ok_or((WRONG, "there are no options".into()))?;
                self.choose(message, text(1)?, &options, Purpose::Open)
            }
            (FILE_CHOOSER, "SaveFile") => {
                let options = options(2).ok_or((WRONG, "there are no options".into()))?;
                self.choose(message, text(1)?, &options, Purpose::Save)
            }
            (FILE_CHOOSER, "SaveFiles") => {
                let options = options(2).ok_or((WRONG, "there are no options".into()))?;
                let files = options.get("files").and_then(Value::as_list);
                let names = files.into_iter().flatten();
                let names = names.filter_map(|it| last_name(it.as_bytes()?)).collect();
                self.choose(message, text(1)?, &options, Purpose::SaveMany(names))
            }
            (REQUEST, "Close") => {
                let is_own = self.requests.get(&message.path);
                if is_own.is_some_and(|request| request.sender == message.sender) {
                    self.cancel(&message.path);
                }
                Ok(Vec::new())
            }
            (OPEN_URI, "OpenURI") => {
                let uri = text(1)?;
                // Anything else could start a program with a file that the sandbox has made.
                let is_page = ["http://", "https://", "mailto:"].iter().any(|start| {
                    let own = uri.get(..start.len());
                    own.is_some_and(|own| own.eq_ignore_ascii_case(start))
                });
                if !is_page {
                    return Err((REFUSED, "only pages can be opened from here".into()));
                }
                let handle = self.handle_for(message, options(2).as_ref())?;
                start(Command::new("/bin/xdg-open").arg(uri))?;
                let response = self.response(&handle, &message.sender, 0, Value::table([]));
                self.bus.send(&response).map_err(|error| failed(&error))?;
                Ok(vec![Value::Path(handle)])
            }
            (SETTINGS, "Read" | "ReadOne") => {
                let value = Some(text(0)?).filter(|space| *space == APPEARANCE);
                let value = value.and_then(|_| self.setting(text(1).ok()?));
                let value = value.ok_or((NOT_FOUND, "there is no such setting".to_string()))?;
                let value = Value::Variant(Box::new(value));
                // The older one has two shells around the value.
                Ok(vec![match &*message.member {
                    "Read" => Value::Variant(Box::new(value)),
                    _ => value,
                }])
            }
            (SETTINGS, "ReadAll") => {
                let spaces = message.body.first().and_then(Value::as_list);
                let mut spaces = spaces.unwrap_or_default().iter().filter_map(Value::as_text);
                let is_wanted = spaces.clone().next().is_none()
                    || spaces.any(|space| match space.strip_suffix('*') {
                        Some(start) => APPEARANCE.starts_with(start),
                        None => space.is_empty() || space == APPEARANCE,
                    });
                let entry = (Value::text(APPEARANCE), self.all_settings());
                let entry = Value::Entry(Box::new(entry));
                let entries = is_wanted.then_some(entry).into_iter().collect();
                Ok(vec![Value::Array("{sa{sv}}".into(), entries)])
            }
            (NOTIFICATION, "AddNotification") => {
                let notice = options(1).ok_or((WRONG, "there is no message".to_string()))?;
                let part = |name| {
                    notice
                        .get(name)
                        .and_then(Value::as_text)
                        .unwrap_or_default()
                };
                notify(part("title"), part("body"))?;
                Ok(Vec::new())
            }
            (NOTIFICATION, "RemoveNotification") | (NOTIFICATIONS, "CloseNotification") => {
                Ok(Vec::new())
            }
            (NOTIFICATIONS, "Notify") => {
                notify(text(3)?, &without_marks(text(4)?))?;
                self.count = self.count.wrapping_add(1).max(1);
                Ok(vec![Value::U32(self.count)])
            }
            (NOTIFICATIONS, "GetCapabilities") => Ok(vec![Value::texts(["body"])]),
            (NOTIFICATIONS, "GetServerInformation") => {
                let version = env!("CARGO_PKG_VERSION");
                Ok(["Ristux", "Ristux", version, "1.2"].map(Value::text).into())
            }
            (PROPERTIES, "Get") => {
                let version = Self::version(text(0)?).filter(|_| text(1) == Ok("version"));
                let version = version.ok_or((WRONG, "there is no such property".to_string()))?;
                Ok(vec![Value::Variant(Box::new(Value::U32(version)))])
            }
            (PROPERTIES, "GetAll") => {
                let version = Self::version(text(0)?).map(|it| ("version", Value::U32(it)));
                Ok(vec![Value::table(version)])
            }
            (PEER, "Ping") => Ok(Vec::new()),
            _ => {
                let what = format!("there is no {}.{}", message.interface, message.member);
                Err((UNKNOWN, shorten(&what)))
            }
        }
    }

    fn version(interface: &str) -> Option<u32> {
        Some(match interface {
            FILE_CHOOSER => 3,
            OPEN_URI => 1,
            SETTINGS => 2,
            NOTIFICATION => 1,
            _ => return None,
        })
    }

    /// The object for a request, whose name the program can know before it asks.
    fn handle_for(
        &mut self,
        message: &Message,
        options: Option<&Value>,
    ) -> Result<String, Failure> {
        let token = options.and_then(|it| it.get("handle_token"));
        let token = token.and_then(Value::as_text).map(str::to_string);
        let is_right = |token: &String| {
            let mut bytes = token.bytes();
            (1..=100).contains(&token.len())
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        };
        let token = token.filter(is_right).unwrap_or_else(|| {
            self.count = self.count.wrapping_add(1);
            format!("r{}", self.count)
        });
        let sender = message.sender.trim_start_matches(':').replace('.', "_");
        let handle = format!("{DESKTOP}/request/{sender}/{token}");
        if self.requests.contains_key(&handle) {
            return Err((WRONG, "this token is in use".into()));
        }
        Ok(handle)
    }

    fn response(&self, handle: &str, sender: &str, code: u32, results: Value) -> Message {
        Message {
            destination: sender.into(),
            ..Message::signal(handle, REQUEST, "Response", vec![Value::U32(code), results])
        }
    }

    /// Lets the user choose something. The answer comes later.
    fn choose(
        &mut self,
        message: &Message,
        title: &str,
        options: &Value,
        purpose: Purpose,
    ) -> Result<Vec<Value>, Failure> {
        if self.requests.len() >= MOST_REQUESTS {
            return Err((REFUSED, "too many windows ask for something".into()));
        }
        let handle = self.handle_for(message, Some(options))?;
        let has = |name| options.get(name).and_then(Value::as_bool) == Some(true);
        let mut command = Command::new("/bin/files");
        command.arg("--choose").arg(match purpose {
            Purpose::Open if has("directory") => "directory",
            Purpose::Open => "open",
            Purpose::Save => "save",
            Purpose::SaveMany(_) => "directory",
        });
        if matches!(purpose, Purpose::Open) && has("multiple") {
            command.arg("--many");
        }
        if !title.trim().is_empty() {
            command.arg(format!("--title={}", shorten(title)));
        }
        let folder = options.get("current_folder").and_then(Value::as_bytes);
        let folder = folder.map(|it| PathBuf::from(OsString::from_vec(it)));
        // The home directory of the program is another one, so it can know places that do not exist.
        let folder = folder.filter(|it| it.is_absolute() && it.is_dir());
        let home = || env::var_os("HOME").map(PathBuf::from);
        let folder = folder.or_else(home).unwrap_or_else(|| "/".into());
        let name = options.get("current_name").and_then(Value::as_text);
        let name = name.and_then(|name| last_name(name.into()));
        command.arg(match name {
            Some(name) if matches!(purpose, Purpose::Save) => folder.join(name),
            _ => folder,
        });
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut chooser = command.spawn().map_err(|error| failed(&error))?;
        let output = chooser.stdout.take();
        let request = Request {
            sender: message.sender.clone(),
            purpose,
            chooser,
        };
        self.requests.insert(handle.clone(), request);
        let (events, name) = (self.events.clone(), handle.clone());
        thread::spawn(move || {
            let mut data = Vec::new();
            let result = output.map(|mut output| output.read_to_end(&mut data));
            let paths = data.split(|byte| *byte == 0).filter(|it| !it.is_empty());
            let paths = paths.map(|it| PathBuf::from(OsString::from_vec(it.into())));
            let paths = match result {
                Some(Ok(_)) => paths.collect(),
                _ => Vec::new(),
            };
            let _ = events.send(Event::Chosen(name, paths));
        });
        Ok(vec![Value::Path(handle)])
    }

    /// Gives the program what the user has chosen, and tells it so.
    fn finish(&mut self, handle: &str, mut request: Request, paths: &[PathBuf]) -> io::Result<()> {
        let _ = request.chooser.wait();
        let documents = &mut self.documents;
        let places: io::Result<Vec<PathBuf>> = match (&request.purpose, paths) {
            (Purpose::Open, _) => paths.iter().map(|path| documents.open(path)).collect(),
            (Purpose::Save, [path]) => documents.save(path).map(|place| vec![place]),
            (Purpose::SaveMany(names), [path]) => {
                let targets = names.iter().map(|name| path.join(name));
                targets.map(|target| documents.save(&target)).collect()
            }
            _ => Ok(Vec::new()),
        };
        let places = places.unwrap_or_else(|error| {
            let _ = notify("The file cannot be used", &describe(&error));
            Vec::new()
        });
        let uris = Value::texts(places.iter().map(|place| address(place)));
        // 1 is for a user who does not want to.
        let code = u32::from(places.is_empty());
        let results = match code {
            0 => Value::table([("uris", uris), ("writable", Value::Bool(false))]),
            _ => Value::table([]),
        };
        let response = self.response(handle, &request.sender, code, results);
        self.bus.send(&response)
    }
}

/// Waits for the command `sandbox`, which gives its sandboxes to this program.
fn listen(listener: &UnixListener, events: &Sender<Event>) {
    for (number, stream) in (0..).zip(listener.incoming()) {
        let Ok(stream) = stream else {
            return;
        };
        let events = events.clone();
        thread::spawn(move || {
            let sandbox = link::receive(&stream).ok();
            let sandbox = sandbox.and_then(|mut message| message.files.pop());
            let Some(sandbox) = sandbox.map(Sandbox::from) else {
                return;
            };
            let _ = events.send(Event::Start(number, sandbox));
            // It ends when the command does.
            let _ = link::receive(&stream);
            let _ = events.send(Event::Stop(number));
        });
    }
}

/// Blocks until there is something to read.
fn wait_for(file: &impl AsRawFd) -> bool {
    let mut wanted = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: there is one structure.
    unsafe { libc::poll(&raw mut wanted, 1, -1) > 0 }
}

fn read_news(mut watch: File, events: &Sender<Event>) {
    let mut data = [0; 4096];
    while let Ok(count) = watch.read(&mut data) {
        let news = documents::news(&data[..count]);
        if count == 0 || events.send(Event::Written(news)).is_err() {
            return;
        }
    }
}

struct Wanted {
    bus: PathBuf,
    socket: PathBuf,
    documents: PathBuf,
}

fn read(words: impl Iterator<Item = OsString>) -> Option<Wanted> {
    let (mut bus, mut socket, mut documents) = (None, None, None);
    for word in words {
        let split = word.as_bytes().iter().position(|byte| *byte == b'=')?;
        let (name, value) = word.as_bytes().split_at(split);
        let place = match name {
            b"--bus" => &mut bus,
            b"--socket" => &mut socket,
            b"--documents" => &mut documents,
            _ => return None,
        };
        *place = Some(ristux_programs::path(&value[1..]));
    }
    Some(Wanted {
        bus: bus?,
        socket: socket?,
        documents: documents?,
    })
}

fn run(wanted: Wanted) -> io::Result<()> {
    let shared = env::var_os("HOME").map(|home| Path::new(&home).join("Downloads"));
    // `linux` makes it for the first program, which can be later than this.
    let shared = shared.and_then(|place| {
        fs::create_dir_all(&place).ok()?;
        fs::canonicalize(place).ok()
    });
    let documents = Documents::new(wanted.documents, shared)?;
    let (bus, mut incoming) = Bus::connect(&wanted.bus, &NAMES)?;
    let (events, received) = mpsc::channel();
    match fs::remove_file(&wanted.socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // This is last, because programs wait for the socket.
    let listener = UnixListener::bind(&wanted.socket)?;
    fs::set_permissions(&wanted.socket, fs::Permissions::from_mode(0o600))?;
    let sender = events.clone();
    thread::spawn(move || listen(&listener, &sender));
    let (sender, watch) = (events.clone(), documents.watch()?);
    thread::spawn(move || read_news(watch, &sender));
    let sender = events.clone();
    if let Ok(watcher) = Watcher::new(&ristux_settings::path()) {
        thread::spawn(move || {
            while wait_for(&std::os::fd::AsFd::as_fd(&watcher)) {
                watcher.clear();
                if sender.send(Event::Settings).is_err() {
                    return;
                }
            }
        });
    }
    let sender = events.clone();
    thread::spawn(move || {
        while let Ok(message) = incoming.next() {
            if sender.send(Event::Message(Box::new(message))).is_err() {
                return;
            }
        }
        let _ = sender.send(Event::End);
    });
    let mut portal = Portal::new(bus, documents, events);
    for event in received {
        if matches!(event, Event::End) {
            break;
        }
        portal.handle(event)?;
    }
    let handles: Vec<_> = portal.requests.keys().cloned().collect();
    handles.iter().for_each(|handle| portal.cancel(handle));
    let _ = fs::remove_file(&wanted.socket);
    Ok(())
}

fn main() -> ExitCode {
    if env::args_os().nth(1).is_some_and(|word| word == "--help") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let Some(wanted) = read(env::args_os().skip(1)) else {
        eprint!("{HELP}");
        return ExitCode::from(2);
    };
    match run(wanted) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("portal: {}", describe(&error));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_addresses() {
        let path = Path::new("/home/a/Ärger & co/x#1.txt");
        assert_eq!(
            address(path),
            "file:///home/a/%C3%84rger%20%26%20co/x%231.txt"
        );
        assert_eq!(
            last_name(b"../../etc/passwd".to_vec()),
            Some("passwd".into())
        );
        assert_eq!(last_name(b"..".to_vec()), None);
        assert_eq!(shorten("a\x1b[1mb"), "a[1mb");
        assert_eq!(without_marks("<b>1 &lt; 2</b> &amp;lt;"), "1 < 2 &lt;");
    }

    #[test]
    fn arguments_are_read() {
        let words = ["--bus=/a", "--socket=/b=c", "--documents=/d"].map(OsString::from);
        let wanted = read(words.clone().into_iter()).unwrap();
        assert_eq!(wanted.socket, Path::new("/b=c"));
        assert!(read(words[..2].iter().cloned()).is_none());
        assert!(read(["--other=x".into()].into_iter()).is_none());
    }
}
