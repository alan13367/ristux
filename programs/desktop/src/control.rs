//! Lets other programs see and use the screen, such as an agent that works for the user, but only
//! after the user has allowed it.
//!
//! `screen` and others connect to a socket beside that for windows, and send a line for each thing
//! that they want. The answer is a line, too, with an open file when there is more to say:
//!
//! | Line | What it does |
//! | --- | --- |
//! | `ask look`, `ask use` | asks the user, and waits for the answer |
//! | `windows` | which windows there are |
//! | `describe` | in words, what can be seen |
//! | `picture` | the pixels of the screen, 4 bytes for each |
//! | `move X Y`, `click X Y BUTTON COUNT`, `drag X Y X Y`, `wheel X Y RIGHT DOWN` | the mouse |
//! | `key CODE MODIFIERS`, `type TEXT` | the keyboard |
//! | `activate KEY`, `close KEY` | does this with a window |
//! | `stop` | gives back what the user allowed |
//!
//! These rules keep the user in charge:
//!
//! - The question comes from a program that the desktop starts itself, and nothing that comes
//!   through the socket can answer it.
//! - While something is allowed, a frame around the screen and a text say so. Super+Escape, or a
//!   click on that text, ends it at once. So do the lock of the screen and half an hour without use.
//! - Nothing works while the screen is locked, and nobody learns what is in a field for passwords.

use std::{
    collections::VecDeque,
    env,
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write as _},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use ristux_drawing::shapes;
use ristux_keyboard::Layout;
use ristux_language::tr;
use wayland_server::DisplayHandle;

use crate::{
    desktop::Desktop,
    devices::Input,
    geometry::{Point, Rect},
    input::{ALT, ALT_GR, CTRL, KEY_ESCAPE, LEFT, SHIFT, SUPER, Target},
    keymap,
    paint::{Painter, Picture},
    panels::Layer,
    session::{self, Given, Running},
    shell::Size,
    surfaces::Key,
    system,
    text::Style,
};

/// The color of the frame around the screen. Nothing else on the desktop has it.
pub const COLOR: u32 = 0xffe0_7a1f;

const MOST_CLIENTS: usize = 16;
/// The longest line, which has text to type.
const MOST_BYTES: usize = 16 << 10;
/// Without use for so long, what was allowed ends.
const UNUSED: Duration = Duration::from_secs(30 * 60);
/// How long a program may take to say what its window shows.
const ANSWER_TIME: Duration = Duration::from_millis(700);
/// Keys and clicks come in steps, so that programs can follow.
const STEP_TIME: Duration = Duration::from_millis(8);
const KEYS_IN_STEP: usize = 8;
const ASKER: &str = "/bin/screen-asker";
/// What the program that asks ends with.
const MAY_LOOK: u8 = 10;
const MAY_USE: u8 = 11;

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
enum Right {
    #[default]
    Nothing,
    Look,
    Use,
}

/// One thing that is done with the mouse or the keyboard.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Input(Input),
    /// Programs get time to do something about what came before.
    Pause,
}

#[derive(Debug, PartialEq)]
enum Request<'a> {
    Ask(Right),
    Windows,
    Describe,
    Picture,
    Steps(Vec<Step>),
    Type(&'a str),
    Activate(Key),
    Close(Key),
    Stop,
}

/// What somebody waits for.
enum Waiting {
    /// The user has to decide.
    Decision(Right),
    /// The windows and panels from the top, with the numbers of the questions to them.
    Words(Vec<(Key, Option<u32>)>, Instant),
    /// The screen has to be drawn once more, for `tend`.
    Picture,
    /// All steps have to be done.
    Steps,
}

struct Client {
    stream: UnixStream,
    bytes: Vec<u8>,
    waiting: Option<Waiting>,
    is_gone: bool,
}

pub struct Control {
    listener: UnixListener,
    path: PathBuf,
    clients: Vec<Client>,
    right: Right,
    last_use: Instant,
    /// The program that asks the user, and what for.
    asker: Option<(Running, Right)>,
    steps: VecDeque<Step>,
    next_step: Option<Instant>,
    /// What was pressed here and not released yet.
    held: Vec<Input>,
    start: Instant,
}

fn numbers<const COUNT: usize>(text: &str) -> Option<[i32; COUNT]> {
    let mut words = text.split_ascii_whitespace();
    let mut numbers = [0; COUNT];
    for number in &mut numbers {
        *number = words.next()?.parse().ok()?;
    }
    words.next().is_none().then_some(numbers)
}

impl<'a> Request<'a> {
    fn new(line: &'a str, size: (i32, i32)) -> Result<Self, &'static str> {
        const WRONG: &str = "this request is not understood";
        let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
        let place = |x: i32, y: i32| {
            let is_there = (0..size.0).contains(&x) && (0..size.1).contains(&y);
            let share = |at: i32, all: i32| f64::from(at) / f64::from((all - 1).max(1));
            let place = Input::Place(share(x, size.0), share(y, size.1));
            is_there
                .then_some(Step::Input(place))
                .ok_or("this place is not on the screen")
        };
        let button = |code: u16, is_pressed| Step::Input(Input::Button(code, is_pressed));
        Ok(match name {
            "ask" => Self::Ask(match rest {
                "look" => Right::Look,
                "use" => Right::Use,
                _ => return Err(WRONG),
            }),
            "windows" => Self::Windows,
            "describe" => Self::Describe,
            "picture" => Self::Picture,
            "stop" => Self::Stop,
            "move" => {
                let [x, y] = numbers(rest).ok_or(WRONG)?;
                Self::Steps(vec![place(x, y)?, Step::Pause])
            }
            "click" => {
                let [x, y, which, count] = numbers(rest).ok_or(WRONG)?;
                if !(0..=2).contains(&which) || !(1..=3).contains(&count) {
                    return Err(WRONG);
                }
                let code = LEFT + which as u16;
                let mut steps = vec![place(x, y)?, Step::Pause];
                for _ in 0..count {
                    steps.extend([button(code, true), Step::Pause]);
                    steps.extend([button(code, false), Step::Pause]);
                }
                Self::Steps(steps)
            }
            "drag" => {
                let [x, y, to_x, to_y] = numbers(rest).ok_or(WRONG)?;
                let mut steps = vec![place(x, y)?, Step::Pause, button(LEFT, true)];
                // Whoever is pulled only once would not notice that it is a pull.
                for part in 1..=8 {
                    let on_way = |from: i32, to: i32| from + (to - from) * part / 8;
                    steps.extend([Step::Pause, place(on_way(x, to_x), on_way(y, to_y))?]);
                }
                steps.extend([Step::Pause, Step::Pause, button(LEFT, false), Step::Pause]);
                Self::Steps(steps)
            }
            "wheel" => {
                let [x, y, right, down] = numbers(rest).ok_or(WRONG)?;
                let (right, down) = (right.clamp(-50, 50), down.clamp(-50, 50));
                let wheel = Step::Input(Input::Wheel(right, down));
                Self::Steps(vec![place(x, y)?, Step::Pause, wheel, Step::Pause])
            }
            "key" => {
                let [code, modifiers] = numbers(rest).ok_or(WRONG)?;
                if modifiers as u32 & (CTRL | ALT) == CTRL | ALT {
                    // Such as ending the session, or going to another console.
                    return Err("only the user can press Ctrl+Alt");
                }
                let code = u16::try_from(code).ok().filter(|it| (1..256).contains(it));
                Self::Steps(press(code.ok_or(WRONG)?, modifiers as u32))
            }
            "type" => Self::Type(rest),
            "activate" => Self::Activate(rest.parse().map_err(|_| WRONG)?),
            "close" => Self::Close(rest.parse().map_err(|_| WRONG)?),
            _ => return Err(WRONG),
        })
    }
}

/// Presses a key while others are held.
fn press(code: u16, modifiers: u32) -> Vec<Step> {
    const KEYS: [(u32, u16); 5] = [(CTRL, 29), (ALT, 56), (SHIFT, 42), (ALT_GR, 100), (SUPER, 125)];
    let held: Vec<u16> = KEYS
        .iter()
        .filter(|(modifier, _)| modifiers & modifier != 0)
        .map(|(_, code)| *code)
        .collect();
    let key = |code, is_pressed| Step::Input(Input::Key(code, is_pressed));
    let mut steps: Vec<Step> = held.iter().map(|code| key(*code, true)).collect();
    steps.extend([key(code, true), key(code, false)]);
    steps.extend(held.iter().rev().map(|code| key(*code, false)));
    steps.push(Step::Pause);
    steps
}

/// The keys that type a text. The answer to a character that no key has is that character.
fn type_text(layout: Layout, text: &str) -> Result<Vec<Step>, char> {
    const LEVELS: [u32; 4] = [0, SHIFT, ALT_GR, SHIFT | ALT_GR];
    let mut steps = Vec::new();
    for character in text.chars() {
        let mut add = |(code, level): (u16, usize)| steps.extend(press(code, LEVELS[level]));
        match character {
            '\n' => add((28, 0)),
            '\t' => add((15, 0)),
            character => {
                let (accent, key) = layout.keys_for(character).ok_or(character)?;
                accent.into_iter().chain([key]).for_each(add);
            }
        }
    }
    Ok(steps)
}

/// The text of a request, in which `\n`, `\t`, and `\\` stand for what cannot be in a line.
fn unescaped(text: &str) -> String {
    let mut result = String::new();
    let mut rest = text.chars();
    while let Some(character) = rest.next() {
        result.push(match character {
            '\\' => match rest.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some(other) => other,
                None => '\\',
            },
            character => character,
        });
    }
    result
}

/// What the user sees of a text that a program could have chosen.
fn plain(text: &str, most: usize) -> String {
    let is_shown = |it: &char| !it.is_control() && !matches!(it, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}');
    let mut text: String = text
        .chars()
        .map(|it| if it.is_whitespace() || it == '\0' { ' ' } else { it })
        .filter(is_shown)
        .collect();
    if let Some((end, _)) = text.char_indices().nth(most) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// The command at the other end, and the programs that have started it, as the kernel knows them.
fn who_asks(stream: &UnixStream) -> [String; 2] {
    const SO_PEERCRED: libc::c_int = 17;
    let mut peer = [0u32; 3];
    let mut len = size_of_val(&peer) as libc::socklen_t;
    // SAFETY: there is room for the answer, and `len` says how much.
    unsafe {
        let place = (&raw mut peer).cast();
        let file = stream.as_raw_fd();
        libc::getsockopt(file, libc::SOL_SOCKET, SO_PEERCRED, place, &raw mut len);
    }
    let mut number = peer[0];
    let command = fs::read(format!("/proc/{number}/cmdline")).unwrap_or_default();
    let command = plain(String::from_utf8_lossy(&command).trim_end_matches('\0'), 160);
    let mut parents: Vec<String> = Vec::new();
    for _ in 0..12 {
        let status = fs::read_to_string(format!("/proc/{number}/status")).unwrap_or_default();
        let find = |name: &str| status.lines().find_map(|line| line.strip_prefix(name));
        let parent = find("PPid:").and_then(|it| it.trim().parse().ok());
        let Some(parent) = parent.filter(|parent| *parent > 1) else {
            break;
        };
        number = parent;
        let name = fs::read_to_string(format!("/proc/{number}/comm")).unwrap_or_default();
        let name = plain(name.trim(), 30);
        if !name.is_empty() && parents.last() != Some(&name) {
            parents.push(name);
        }
    }
    parents.truncate(5);
    [command, parents.join(" ← ")]
}

impl Client {
    /// Answers with a line, and maybe a file. One that does not read what it wanted is dropped.
    fn answer(&mut self, text: &str, file: Option<&File>) {
        let line = format!("{text}\n");
        let sent = system::send_file(&self.stream, line.as_bytes(), file.map(AsFd::as_fd));
        self.is_gone |= sent.ok() != Some(line.len());
    }

    fn answer_with(&mut self, text: &str, contents: &[u8]) {
        let file = keymap::memory(c"screen").and_then(|mut file| {
            file.write_all(contents)?;
            Ok(file)
        });
        match file {
            Ok(file) => self.answer(text, Some(&file)),
            Err(error) => self.answer(&format!("error {error}"), None),
        }
    }

    /// The next line, if all of it has come.
    fn line(&mut self) -> Option<String> {
        let end = self.bytes.iter().position(|byte| *byte == b'\n')?;
        let line = String::from_utf8_lossy(&self.bytes[..end]).into_owned();
        self.bytes.drain(..=end);
        Some(line)
    }

    fn read(&mut self) {
        let mut bytes = [0; 4096];
        loop {
            match self.stream.read(&mut bytes) {
                Ok(0) => self.is_gone = true,
                Ok(len) => {
                    self.bytes.extend(&bytes[..len]);
                    self.is_gone |= self.bytes.len() > MOST_BYTES;
                    if !self.is_gone {
                        continue;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => self.is_gone = true,
            }
            return;
        }
    }
}

impl Control {
    pub fn open(display: &OsStr) -> io::Result<Self> {
        let directory = env::var_os("XDG_RUNTIME_DIR").ok_or(io::ErrorKind::NotFound)?;
        let mut name = display.to_os_string();
        name.push("-control");
        let path = PathBuf::from(directory).join(name);
        // The name of the display is ours, so this is from a session that has ended.
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let now = Instant::now();
        Ok(Self {
            listener,
            path,
            clients: Vec::new(),
            right: Right::Nothing,
            last_use: now,
            asker: None,
            steps: VecDeque::new(),
            next_step: None,
            held: Vec::new(),
            start: now,
        })
    }

    /// What to wait for.
    pub fn files(&self) -> Vec<BorrowedFd<'_>> {
        let clients = self.clients.iter().map(|client| client.stream.as_fd());
        let asker = self.asker.iter().map(|(asker, _)| asker.end());
        [self.listener.as_fd()].into_iter().chain(clients).chain(asker).collect()
    }

    /// Looks at all of `files` that something has happened with.
    pub fn look(&mut self, ready: &[bool], desktop: &mut Desktop, display: &mut DisplayHandle) {
        let count = self.clients.len();
        for (client, _) in self.clients.iter_mut().zip(&ready[1..]).filter(|it| *it.1) {
            client.read();
        }
        if self.asker.is_some() && ready.get(count + 1) == Some(&true) {
            self.is_decided(desktop);
        }
        if ready[0] {
            while let Ok((stream, _)) = self.listener.accept() {
                if self.clients.len() < MOST_CLIENTS && stream.set_nonblocking(true).is_ok() {
                    self.clients.push(Client {
                        stream,
                        bytes: Vec::new(),
                        waiting: None,
                        is_gone: false,
                    });
                }
            }
        }
        for number in 0..self.clients.len() {
            // Whoever waits for something is not asked for more before that.
            while self.clients[number].waiting.is_none()
                && !self.clients[number].is_gone
                && let Some(line) = self.clients[number].line()
            {
                self.request(number, &line, desktop, display);
            }
        }
        self.clients.retain(|client| !client.is_gone);
        let is_asked = |client: &Client| matches!(client.waiting, Some(Waiting::Decision(_)));
        if let Some((asker, _)) = &self.asker
            && !self.clients.iter().any(is_asked)
        {
            // Nobody waits for the answer any more.
            asker.stop();
        }
    }

    /// The user has answered.
    fn is_decided(&mut self, desktop: &mut Desktop) {
        let Some((mut asker, wanted)) = self.asker.take() else {
            return;
        };
        let right = match asker.status() {
            MAY_USE => Right::Use.min(wanted),
            MAY_LOOK => Right::Look,
            _ => Right::Nothing,
        };
        if right > Right::Nothing && !desktop.is_locked {
            self.allow(self.right.max(right), desktop);
        }
        let now = self.right;
        for client in &mut self.clients {
            if let Some(Waiting::Decision(wanted)) = client.waiting {
                client.waiting = None;
                client.answer(answer_for(now, wanted), None);
            }
        }
    }

    fn allow(&mut self, right: Right, desktop: &mut Desktop) {
        self.right = right;
        self.last_use = Instant::now();
        desktop.sign = match right {
            Right::Nothing => None,
            right => Some(sign(desktop, right)),
        };
        desktop.wants_frame = true;
    }

    /// Takes back everything that was allowed.
    fn stop(&mut self, desktop: &mut Desktop) {
        self.steps.clear();
        self.next_step = None;
        let time = self.time();
        for input in std::mem::take(&mut self.held) {
            desktop.input(time, input);
        }
        self.allow(Right::Nothing, desktop);
        for client in &mut self.clients {
            if matches!(client.waiting, Some(Waiting::Steps | Waiting::Words(..) | Waiting::Picture)) {
                client.waiting = None;
                client.answer("error the user has stopped this", None);
            }
        }
    }

    /// Whether the user has stopped everything with this. Then nobody else hears of it.
    pub fn is_stopped_by(&mut self, desktop: &mut Desktop, input: Input) -> bool {
        if self.right == Right::Nothing {
            return false;
        }
        let is_meant = match input {
            Input::Key(KEY_ESCAPE, true) => desktop.keyboard.pressed() & SUPER != 0,
            Input::Button(LEFT, true) => {
                let place = desktop.pointer.place();
                desktop.sign.as_ref().is_some_and(|(_, area)| area.contains(place))
            }
            _ => false,
        };
        if is_meant {
            self.stop(desktop);
            if let Input::Key(code, _) = input {
                desktop.use_key(code);
            }
        }
        is_meant
    }

    fn time(&self) -> u32 {
        // Devices use the time since the start of the computer. Only differences count.
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: there is room for the answer.
        match unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) } {
            0 => (now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000) as u32,
            _ => self.start.elapsed().as_millis() as u32,
        }
    }

    fn request(
        &mut self,
        number: usize,
        line: &str,
        desktop: &mut Desktop,
        display: &mut DisplayHandle,
    ) {
        let request = match Request::new(line, desktop.size) {
            Ok(request) => request,
            Err(error) => return self.clients[number].answer(&format!("error {error}"), None),
        };
        if desktop.is_locked {
            return self.clients[number].answer("error the screen is locked", None);
        }
        let needed = match request {
            Request::Ask(wanted) => return self.ask(number, wanted, display),
            Request::Stop => {
                self.stop(desktop);
                return self.clients[number].answer("ok", None);
            }
            Request::Windows | Request::Describe | Request::Picture => Right::Look,
            _ => Right::Use,
        };
        if self.right < needed {
            let error = answer_for(self.right, needed);
            return self.clients[number].answer(error, None);
        }
        // Otherwise the question could be covered or answered, or its password be read.
        if self.asker.is_some() {
            return self.clients[number].answer("error the user is being asked something", None);
        }
        self.last_use = Instant::now();
        // The screen does not lock while somebody works on it.
        desktop.last_input = self.last_use;
        let steps = match request {
            Request::Ask(_) | Request::Stop => return,
            Request::Windows => {
                let text = windows(desktop);
                return self.clients[number].answer_with("ok", text.as_bytes());
            }
            Request::Describe => {
                let mut roots = desktop.order();
                roots.reverse();
                let asked = roots.into_iter().map(|key| (key, desktop.ask_for_words(key)));
                let end = Instant::now() + ANSWER_TIME;
                let waiting = Waiting::Words(asked.collect(), end);
                self.clients[number].waiting = Some(waiting);
                return;
            }
            Request::Picture => {
                self.clients[number].waiting = Some(Waiting::Picture);
                return;
            }
            Request::Steps(steps) => steps,
            Request::Type(text) => {
                let layout = Layout::from_name(desktop.keyboard.layout()).unwrap_or(Layout::US);
                match type_text(layout, &unescaped(text)) {
                    Ok(steps) => steps,
                    Err(character) => {
                        let error = format!("error the keyboard has no key for {character}");
                        return self.clients[number].answer(&error, None);
                    }
                }
            }
            Request::Activate(key) | Request::Close(key) if desktop.window(key).is_none() => {
                return self.clients[number].answer("error there is no such window", None);
            }
            Request::Activate(key) => {
                desktop.activate(key);
                vec![Step::Pause]
            }
            Request::Close(key) => {
                desktop.window(key).inspect(|window| window.close());
                vec![Step::Pause]
            }
        };
        self.steps.extend(steps);
        self.next_step.get_or_insert_with(Instant::now);
        self.clients[number].waiting = Some(Waiting::Steps);
    }

    fn ask(&mut self, number: usize, wanted: Right, display: &mut DisplayHandle) {
        if self.right >= wanted {
            return self.clients[number].answer("ok", None);
        }
        if let Some((_, asked)) = &self.asker {
            // One question at a time. The answer to it counts for all who want the same.
            return match *asked >= wanted {
                true => self.clients[number].waiting = Some(Waiting::Decision(wanted)),
                false => {
                    self.clients[number].answer("error the user is being asked something", None);
                }
            };
        }
        let what = if wanted == Right::Use { "use" } else { "look" };
        let [command, parents] = who_asks(&self.clients[number].stream);
        let command = [ASKER.into(), what.into(), command, parents].map(OsString::from);
        let given = Given {
            display: Some(display),
            ..Given::default()
        };
        match session::start(&command, given) {
            Ok(asker) => {
                self.asker = Some((asker, wanted));
                self.clients[number].waiting = Some(Waiting::Decision(wanted));
            }
            Err(error) => {
                eprintln!("desktop: {ASKER}: {error}");
                self.clients[number].answer("error the user cannot be asked", None);
            }
        }
    }

    /// Does what is due, and says when something is due again.
    pub fn tend(&mut self, desktop: &mut Desktop, painter: &mut dyn Painter) -> Option<Instant> {
        let now = Instant::now();
        if self.right > Right::Nothing
            && (desktop.is_locked || now.duration_since(self.last_use) >= UNUSED)
        {
            self.stop(desktop);
        }
        if desktop.is_locked
            && let Some((asker, _)) = &self.asker
        {
            asker.stop();
        }
        if self.next_step.is_some_and(|next| next <= now) {
            self.step(desktop);
        }
        for client in &mut self.clients {
            match &client.waiting {
                Some(Waiting::Picture) => {
                    client.waiting = None;
                    let picture = desktop.picture(painter);
                    let bytes: Vec<u8> = picture
                        .pixels
                        .iter()
                        .flat_map(|it| it.to_ne_bytes())
                        .collect();
                    let answer = format!("ok {} {}", picture.width, picture.height);
                    client.answer_with(&answer, &bytes);
                }
                Some(Waiting::Steps) if self.steps.is_empty() => {
                    client.waiting = None;
                    client.answer("ok", None);
                }
                Some(Waiting::Words(asked, end)) => {
                    let numbers = &mut asked.iter().filter_map(|it| it.1);
                    if *end > now && !numbers.all(|number| desktop.has_answer(number)) {
                        continue;
                    }
                    let Some(Waiting::Words(asked, _)) = client.waiting.take() else {
                        continue;
                    };
                    let text = describe(desktop, asked);
                    client.answer_with("ok", text.as_bytes());
                }
                _ => {}
            }
        }
        self.clients.retain(|client| !client.is_gone);
        let words = self.clients.iter().filter_map(|client| match &client.waiting {
            Some(Waiting::Words(_, end)) => Some(*end),
            Some(Waiting::Picture) => Some(now),
            // Something came after the last answer.
            None if client.bytes.contains(&b'\n') => Some(now),
            _ => None,
        });
        let unused = (self.right > Right::Nothing).then(|| self.last_use + UNUSED);
        words.chain(self.next_step).chain(unused).min()
    }

    /// Does the next steps until there is a pause.
    fn step(&mut self, desktop: &mut Desktop) {
        let time = self.time();
        for count in 0.. {
            match self.steps.pop_front() {
                Some(Step::Input(input)) => {
                    match input {
                        Input::Key(code, true) => self.held.push(Input::Key(code, false)),
                        Input::Button(code, true) => self.held.push(Input::Button(code, false)),
                        input => self.held.retain(|held| *held != input),
                    }
                    desktop.input(time, input);
                }
                Some(Step::Pause) => {
                    // Typed text goes on without one for some keys.
                    let is_key = matches!(self.steps.front(), Some(Step::Input(Input::Key(..))));
                    if !is_key || count >= KEYS_IN_STEP {
                        break;
                    }
                }
                None => break,
            }
        }
        self.next_step = match self.steps.is_empty() {
            true => None,
            false => Some(Instant::now() + STEP_TIME),
        };
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn answer_for(right: Right, wanted: Right) -> &'static str {
    match (right >= wanted, wanted) {
        (true, _) => "ok",
        (false, Right::Use) => "error the user has not allowed to use the screen",
        (false, _) => "error the user has not allowed to look at the screen",
    }
}

/// What tells the user that somebody else uses the screen, below its upper edge.
fn sign(desktop: &mut Desktop, right: Right) -> (Rc<Picture>, Rect) {
    let text = match right {
        Right::Use => tr!("A program uses this computer. Super+Esc or a click here stops it"),
        _ => tr!("A program sees this screen. Super+Esc or a click here stops it"),
    };
    let size = desktop.settings.text_size;
    let line = desktop.fonts.line(Style::Strong, size, text);
    let metrics = desktop.fonts.metrics(Style::Strong, size);
    let height = (size * 2.0).round();
    let mut picture = Picture::new((line.width + 2.0 * size).ceil() as i32, height as i32);
    let area = picture.area();
    shapes::fill(&mut picture, area, area, height / 2.0, COLOR);
    let base = (height + metrics.above - metrics.below) / 2.0;
    let place = (size, base.round());
    desktop.fonts.draw(&mut picture, area, &line, place, 0xff20_1000);
    let x = (desktop.size.0 - picture.width) / 2;
    let place = Point::new(x, desktop.work.y + 6);
    let area = area.moved(place);
    (Rc::new(picture), area)
}

fn quoted(text: &str) -> String {
    plain(text, 300).replace('"', "'")
}

/// A line for each window, from the top, also for those that cannot be seen.
fn windows(desktop: &Desktop) -> String {
    let mut text = String::new();
    for key in desktop.stack.iter().rev() {
        if let Some(line) = window_line(desktop, *key) {
            let _ = writeln!(text, "{line}");
        }
    }
    text
}

fn window_line(desktop: &Desktop, key: Key) -> Option<String> {
    let window = desktop.window(key)?;
    let area = desktop.area(key);
    let mut line = format!(
        "window {key} {} {} {} {} {} \"{}\"",
        area.x,
        area.y,
        area.width,
        area.height,
        if window.app.is_empty() { "-".into() } else { quoted(&window.app).replace(' ', "-") },
        quoted(&window.title),
    );
    if desktop.keyboard_window() == Some(key) {
        line.push_str(" active");
    }
    if window.is_minimized {
        line.push_str(" minimized");
    }
    match window.size {
        Size::Maximized => line.push_str(" maximized"),
        Size::Fullscreen => line.push_str(" fullscreen"),
        _ => {}
    }
    if window.space != desktop.spaces.current {
        let _ = write!(line, " workspace {}", window.space + 1);
    }
    Some(line)
}

/// All that can be seen, with its places on the screen: each window and panel from the top, and what
/// their programs say about them.
fn describe(desktop: &mut Desktop, asked: Vec<(Key, Option<u32>)>) -> String {
    let pointer = desktop.pointer.place();
    let mut text = format!(
        "screen {} {} pointer {} {}\n",
        desktop.size.0, desktop.size.1, pointer.x, pointer.y
    );
    for (key, number) in asked {
        let answer = number.and_then(|number| desktop.take_answer(number));
        let area = desktop.area(key);
        match window_line(desktop, key) {
            Some(line) => text.push_str(&line),
            None if desktop.panels.get(&key).is_some_and(|it| it.is_of_assistant) => continue,
            None if desktop.panels_in(Layer::Background..=Layer::Overlay).contains(&key) => {
                let _ = write!(
                    text,
                    "panel {key} {} {} {} {}",
                    area.x, area.y, area.width, area.height
                );
            }
            None => continue,
        }
        text.push('\n');
        let Some(answer) = answer else {
            text.push_str("  0 0 0 0 note \"this program cannot say what it shows\"\n");
            continue;
        };
        let origin = desktop.origin(key);
        for line in answer.lines() {
            if let Some(line) = on_screen(line, origin, area) {
                // What is behind another window can neither be seen nor clicked.
                let is_seen = |place| match desktop.target_at(place) {
                    Target::Surface(part, _) => {
                        desktop.shell_of(part).map(|it| desktop.root_of(it)) == Some(key)
                    }
                    _ => false,
                };
                if let Some(Rect { x, y, width, height }) = seen_part(line.0, is_seen) {
                    let _ = writeln!(text, "  {x} {y} {width} {height} {}", line.1);
                }
            }
        }
    }
    text
}

/// The part of something whose middle can be clicked: all of it, or else the largest free piece of
/// one of its rows.
fn seen_part(area: Rect, is_seen: impl Fn(Point) -> bool) -> Option<Rect> {
    const PARTS: i32 = 16;
    let middle = Point::new(area.x + area.width / 2, area.y + area.height / 2);
    if is_seen(middle) {
        return Some(area);
    }
    let along = |start: i32, len: i32, part: i32, parts| start + (2 * part + 1) * len / (2 * parts);
    let mut best: Option<(i32, Rect)> = None;
    for row in 0..3 {
        let y = along(area.y, area.height, row, 3);
        let mut free = 0;
        for part in 0..PARTS {
            free = match is_seen(Point::new(along(area.x, area.width, part, PARTS), y)) {
                true => free + 1,
                false => 0,
            };
            if free > best.map_or(0, |it| it.0) {
                let start = area.x + (part + 1 - free) * area.width / PARTS;
                let end = area.x + (part + 1) * area.width / PARTS;
                let top = area.y + row * area.height / 3;
                let part = Rect::new(start, top, (end - start).max(1), (area.height / 3).max(1));
                best = Some((free, part));
            }
        }
    }
    best.map(|it| it.1)
}

/// A line of a program, moved to its place on the screen, if it is in the window.
fn on_screen(line: &str, origin: Point, window: Rect) -> Option<(Rect, String)> {
    let mut words = line.splitn(5, ' ');
    let mut number = || words.next()?.parse::<i16>().ok().map(i32::from);
    let area = Rect::new(number()?, number()?, number()?, number()?);
    let area = area.moved(origin).intersection(window)?;
    let rest = words.next()?;
    Some((area, plain(rest, 4000)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (i32, i32) = (101, 51);

    #[test]
    fn requests_are_understood() {
        let read = |line| Request::new(line, SIZE);
        assert_eq!(read("ask use"), Ok(Request::Ask(Right::Use)));
        assert_eq!(read("type a b"), Ok(Request::Type("a b")));
        for wrong in ["", "ask", "ask root", "move 1", "move 1 2 3", "key 0 0", "key 700 0"] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
        for outside in ["move 101 0", "move 0 -1", "click 5 51 0 1", "click 1 1 3 1", "click 1 1 0 9"] {
            assert!(read(outside).is_err(), "{outside}");
        }
        let Ok(Request::Steps(steps)) = read("click 50 25 1 2") else {
            panic!("no click");
        };
        assert_eq!(steps[0], Step::Input(Input::Place(0.5, 0.5)));
        let presses = |steps: &[Step]| {
            let is_press = |it: &&Step| matches!(it, Step::Input(Input::Button(0x111, true)));
            steps.iter().filter(is_press).count()
        };
        assert_eq!(presses(&steps), 2);
    }

    #[test]
    fn text_becomes_keys() {
        let es = Layout::from_name("es").unwrap();
        // Everything that is pressed is released.
        for text in ["Hola, ¿qué tal? ñÑ\n", "{[@#€]}\t~", "Çàü"] {
            let mut held = Vec::new();
            for step in type_text(es, text).unwrap() {
                match step {
                    Step::Input(Input::Key(code, true)) => held.push(code),
                    Step::Input(Input::Key(code, false)) => held.retain(|it| *it != code),
                    _ => {}
                }
            }
            assert!(held.is_empty());
        }
        assert_eq!(type_text(es, "a→"), Err('→'));
        assert_eq!(unescaped(r"a\nb\\n\tc\"), "a\nb\\n\tc\\");
    }

    #[test]
    fn words_get_their_place_on_the_screen() {
        let window = Rect::new(100, 100, 50, 50);
        let origin = Point::new(90, 90);
        let read = |line| on_screen(line, origin, window);
        let (area, rest) = read("20 20 10 5 button \"Save it\" focused").unwrap();
        assert_eq!((area, &*rest), (Rect::new(110, 110, 10, 5), "button \"Save it\" focused"));
        assert!(read("500 0 10 10 button \"far away\"").is_none());
        assert!(read("1 2 3 button").is_none() && read("99999 0 1 1 text \"\"").is_none());
    }

    #[test]
    fn covered_things_have_a_place_to_click() {
        let area = Rect::new(0, 0, 160, 30);
        assert_eq!(seen_part(area, |_| true), Some(area));
        assert_eq!(seen_part(area, |_| false), None);
        let part = seen_part(area, |at| at.x < 40).unwrap();
        assert!(part.x == 0 && part.width == 40 && part.height == 10);
        let part = seen_part(area, |at| at.y >= 20 && at.x >= 80).unwrap();
        assert_eq!(part, Rect::new(80, 20, 80, 10));
    }

    #[test]
    fn nobody_can_hide_who_asks() {
        assert_eq!(plain("a\n\u{202e}b\x1b[0m", 100), "a b[0m");
        assert_eq!(plain("abcdef", 3), "abc…");
    }
}
