//! The server: it has the programs with their terminals, and the clients that look at them.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsString,
    fs,
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use ristux_programs::{dates, frames};
use ristux_pty::{Decoder, Shell};
use ristux_terminal::{Cell, Cursor, Modes, Terminal};
use serde_json::Value;

use crate::{
    commands::{self, Context, Flow},
    draw::{self, Picture},
    formats, keys,
    layout::{self, Area, Node},
    options, words,
};

/// The size of a session that nobody has looked at.
const USUAL_SIZE: (usize, usize) = (24, 80);
/// The time between two pictures.
const FRAME: Duration = Duration::from_millis(15);
/// How often the clock at the bottom is drawn.
const CLOCK: Duration = Duration::from_secs(15);
const MESSAGE_TIME: Duration = Duration::from_secs(3);
/// A client that takes nothing any more does not get more than this.
const MOST_OUTPUT: usize = 64 << 20;

pub type SessionId = usize;
pub type WindowId = usize;
pub type ClientId = usize;
pub type PaneId = layout::Pane;

#[derive(Clone, Copy)]
pub enum Kind {
    Session,
    Window,
    Pane,
    Client,
}

/// What happens after the end of a program that a command has started.
pub enum Then {
    /// Shows what it has written, and its status.
    Show,
    /// Runs the first commands if it was successful, and otherwise the others.
    Choose(Vec<Vec<String>>, Vec<Vec<String>>),
}

struct Done {
    client: Option<ClientId>,
    output: Vec<u8>,
    status: u8,
    then: Then,
}

pub struct Pane {
    pub shell: Shell,
    pub terminal: Terminal,
    decoder: Decoder,
    /// The command as it was given, or nothing for a shell.
    pub start_command: String,
    /// The status of the program, if the pane stays after its end.
    pub dead: Option<u8>,
    is_ended: bool,
    /// How many lines the view is above the end, while somebody looks at what was before.
    pub scroll: Option<usize>,
    /// Another program that gets everything, too.
    pub pipe: Option<(Child, mpsc::Sender<Vec<u8>>)>,
}

pub struct Window {
    pub session: SessionId,
    pub name: String,
    pub has_own_name: bool,
    pub layout: Node,
    pub active: PaneId,
    pub last_active: Option<PaneId>,
    pub is_zoomed: bool,
    /// Rows and columns.
    pub size: (usize, usize),
    pub options: BTreeMap<String, String>,
}

pub struct Session {
    pub name: String,
    /// By the number that the user sees.
    pub windows: BTreeMap<usize, WindowId>,
    pub current: usize,
    pub last: Option<usize>,
    pub created: i64,
    pub used_at: i64,
    pub activity: u64,
    pub directory: String,
    pub environment: BTreeMap<String, String>,
    pub options: BTreeMap<String, String>,
    pub size: (usize, usize),
}

/// A question in the last line.
pub enum Prompt {
    /// Runs the command if the answer is `y`.
    Confirm(String, Vec<Vec<String>>),
    /// Puts the answer in place of `%%`.
    Line {
        title: String,
        text: String,
        command: String,
    },
}

pub struct Client {
    stream: UnixStream,
    input: Vec<u8>,
    output: VecDeque<u8>,
    /// Everything was said, so the connection ends after the output.
    is_ending: bool,
    pub session: Option<SessionId>,
    pub last_session: Option<SessionId>,
    /// Rows and columns.
    pub size: (usize, usize),
    pub is_read_only: bool,
    typed: Vec<u8>,
    has_prefix: bool,
    is_pasting: bool,
    pub shown: Option<Picture>,
    pub prompt: Option<Prompt>,
    message: Option<(String, Instant)>,
    /// Lines over everything else, such as the list of keys.
    pub view: Option<Vec<String>>,
    /// Where a command belongs that a key runs, or what was asked before a wait.
    pub context: Context,
    pub rest: VecDeque<Vec<String>>,
    pub status: u8,
}

pub struct Server {
    pub path: String,
    pub sessions: BTreeMap<SessionId, Session>,
    pub windows: BTreeMap<WindowId, Window>,
    pub panes: BTreeMap<PaneId, Pane>,
    pub clients: BTreeMap<ClientId, Client>,
    pub options: BTreeMap<String, String>,
    /// By whether the prefix comes before, and the key.
    pub bindings: BTreeMap<(bool, String), Vec<Vec<String>>>,
    pub buffers: Vec<(String, Vec<u8>)>,
    /// Who waits for which name, and the names that came before somebody waited.
    pub waiting: Vec<(String, ClientId)>,
    pub signals: BTreeSet<String>,
    pub environment: BTreeMap<String, String>,
    pub mistakes: Vec<String>,
    pub is_ending: bool,
    next: [usize; 4],
    buffer_count: usize,
    /// How many configurations are being read inside of each other.
    pub depth: usize,
    /// Programs that somebody waits for tell their end here, and wake the server.
    done: (mpsc::Sender<Done>, mpsc::Receiver<Done>),
    bell: (UnixStream, UnixStream),
    ticks: u64,
    is_changed: bool,
}

impl Client {
    pub fn send(&mut self, kind: u8, data: &[u8]) {
        if self.output.len() + data.len() < MOST_OUTPUT {
            let _ = frames::send(&mut self.output, kind, data);
        }
        self.write();
    }

    fn write(&mut self) {
        while !self.output.is_empty() {
            match self.stream.write(self.output.as_slices().0) {
                Ok(len) => drop(self.output.drain(..len)),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.output.clear();
                    self.is_ending = true;
                }
            }
        }
    }
}

impl Window {
    pub fn new(
        session: SessionId,
        name: Option<String>,
        pane: PaneId,
        size: (usize, usize),
    ) -> Self {
        Self {
            session,
            has_own_name: name.is_some(),
            name: name.unwrap_or_default(),
            layout: Node::Pane(pane),
            active: pane,
            last_active: None,
            is_zoomed: false,
            size,
            options: BTreeMap::new(),
        }
    }

    pub fn area(&self) -> Area {
        let (rows, columns) = self.size;
        Area {
            row: 0,
            column: 0,
            rows,
            columns,
        }
    }

    /// Where each pane is. One that is zoomed hides the others.
    pub fn places(&mut self) -> Vec<(PaneId, Area)> {
        let all = self.area();
        if self.is_zoomed {
            return vec![(self.active, all)];
        }
        let mut places = Vec::new();
        self.layout.place(all, &mut places);
        places
    }

    pub fn select(&mut self, pane: PaneId) {
        if pane != self.active {
            self.last_active = Some(self.active);
            self.active = pane;
            self.is_zoomed = false;
        }
    }
}

impl Server {
    pub fn new(path: String) -> io::Result<Self> {
        let bell = UnixStream::pair()?;
        bell.0.set_nonblocking(true)?;
        let mut server = Self {
            path,
            sessions: BTreeMap::new(),
            windows: BTreeMap::new(),
            panes: BTreeMap::new(),
            clients: BTreeMap::new(),
            options: options::usual(),
            bindings: options::bindings(),
            buffers: Vec::new(),
            waiting: Vec::new(),
            signals: BTreeSet::new(),
            environment: std::env::vars_os()
                .filter_map(|(name, value)| {
                    Some((name.into_string().ok()?, value.into_string().ok()?))
                })
                .collect(),
            mistakes: Vec::new(),
            is_ending: false,
            next: [0; 4],
            buffer_count: 0,
            depth: 0,
            done: mpsc::channel(),
            bell,
            ticks: 0,
            is_changed: false,
        };
        // It belongs to whoever has started the server.
        server
            .environment
            .retain(|name, _| name != "TMUX" && name != "TMUX_PANE");
        Ok(server)
    }

    /// A new number for a session, a window, and so on. Each kind counts by itself.
    pub fn next_id(&mut self, kind: Kind) -> usize {
        let next = &mut self.next[kind as usize];
        *next += 1;
        *next - 1
    }

    pub fn count_buffer(&mut self) -> usize {
        self.buffer_count += 1;
        self.buffer_count - 1
    }

    /// Reads the configurations of the system and of the user, or another one.
    pub fn configure(&mut self, path: Option<&str>) {
        let home = self.environment.get("HOME").cloned().unwrap_or_default();
        let usual = [
            "/etc/tmux.conf".to_owned(),
            format!("{home}/.tmux.conf"),
            format!("{home}/.config/tmux/tmux.conf"),
        ];
        let paths = path.map_or_else(|| usual.to_vec(), |path| vec![path.to_owned()]);
        for own in paths {
            match fs::read_to_string(&own) {
                Ok(text) => self.run_text(&Context::default(), usize::MAX, &own, &text),
                Err(err) if path.is_some() => {
                    self.mistakes
                        .push(format!("{own}: {}", ristux_programs::describe(&err)));
                }
                Err(_) => {}
            }
        }
    }

    /// A number that grows with everything that is used.
    pub fn tick(&mut self) -> u64 {
        self.ticks += 1;
        self.ticks
    }

    pub fn changed(&mut self) {
        self.is_changed = true;
    }

    /// The value of an option for a window, a session, or all.
    pub fn option(
        &self,
        name: &str,
        session: Option<SessionId>,
        window: Option<WindowId>,
    ) -> String {
        let window = window.and_then(|id| self.windows.get(&id)?.options.get(name));
        let session = || session.and_then(|id| self.sessions.get(&id)?.options.get(name));
        let value = window.or_else(session).or_else(|| self.options.get(name));
        value.cloned().unwrap_or_default()
    }

    pub fn number(&self, name: &str, session: Option<SessionId>) -> usize {
        self.option(name, session, None).parse().unwrap_or(0)
    }

    pub fn window_of(&self, pane: PaneId) -> Option<WindowId> {
        let mut windows = self.windows.iter();
        windows
            .find(|(_, window)| window.layout.panes().contains(&pane))
            .map(|(id, _)| *id)
    }

    /// The number that the user sees for a window.
    pub fn index_of(&self, window: WindowId) -> Option<usize> {
        let session = self.sessions.get(&self.windows.get(&window)?.session)?;
        session
            .windows
            .iter()
            .find(|(_, id)| **id == window)
            .map(|(index, _)| *index)
    }

    // What programs run

    /// Starts a program for a new pane.
    pub fn start(
        &mut self,
        session: SessionId,
        command: &[String],
        directory: &str,
        extra: &[String],
        size: (usize, usize),
    ) -> Result<PaneId, String> {
        let id = self.next_id(Kind::Pane);
        let shell = self.shell(session);
        let usual = self.option("default-command", Some(session), None);
        let (mut program, start_command) = match command {
            [] if usual.is_empty() => {
                // A shell as after logging in.
                let name = shell.rsplit('/').next().unwrap_or_default();
                let mut program = Command::new(&shell);
                program.arg0(format!("-{name}"));
                (program, String::new())
            }
            [] => (
                ristux_pty::command(&[&shell, "-c", &*usual].map(OsString::from), None),
                usual,
            ),
            [text] => {
                let words = [&shell, "-c", &**text].map(OsString::from);
                (ristux_pty::command(&words, None), text.clone())
            }
            words => {
                let all: Vec<_> = words.iter().map(OsString::from).collect();
                (ristux_pty::command(&all, None), words.join(" "))
            }
        };
        let own = self
            .sessions
            .get(&session)
            .map(|session| &session.environment);
        program
            .env_clear()
            .envs(&self.environment)
            .envs(own.into_iter().flatten());
        program.env(
            "TMUX",
            format!("{},{},{session}", self.path, std::process::id()),
        );
        program
            .env("TMUX_PANE", format!("%{id}"))
            .env("SHELL", &shell);
        for pair in extra {
            if let Some((name, value)) = pair.split_once('=') {
                program.env(name, value);
            }
        }
        let home = self.environment.get("HOME").map_or("/", String::as_str);
        let is_there = Path::new(directory).is_dir();
        program.current_dir(if is_there { directory } else { home });
        let name = program.get_program().to_string_lossy().into_owned();
        let shell = Shell::start(program, size)
            .map_err(|err| format!("{name}: {}", ristux_programs::describe(&err)))?;
        let mut terminal = Terminal::new(size.0, size.1);
        terminal.returns_at_line_end = false;
        terminal.most_history = self.number("history-limit", Some(session));
        self.panes.insert(
            id,
            Pane {
                shell,
                terminal,
                decoder: Decoder::default(),
                start_command,
                dead: None,
                is_ended: false,
                scroll: None,
                pipe: None,
            },
        );
        Ok(id)
    }

    pub fn shell(&self, session: SessionId) -> String {
        let wanted = self.option("default-shell", Some(session), None);
        let own = || self.environment.get("SHELL").cloned();
        let shell = Some(wanted).filter(|shell| !shell.is_empty()).or_else(own);
        let shell = shell.filter(|shell| Path::new(shell).is_file());
        shell.unwrap_or_else(|| "/bin/sh".into())
    }

    /// The name of the program in front of a pane, and its number.
    pub fn front_of(&self, pane: PaneId) -> Option<(String, u32)> {
        let pane = self.panes.get(&pane)?;
        // SAFETY: This takes no pointers.
        let group = unsafe { libc::tcgetpgrp(pane.shell.terminal().as_raw_fd()) };
        let own = pane.shell.process();
        let candidates = [u32::try_from(group).unwrap_or(own), own];
        candidates
            .into_iter()
            .filter(|process| *process > 0)
            .find_map(|process| {
                let name = fs::read_to_string(format!("/proc/{process}/comm")).ok()?;
                Some((name.trim().to_owned(), process))
            })
    }

    pub fn directory_of(&self, pane: PaneId) -> Option<String> {
        let (_, process) = self.front_of(pane)?;
        let path = fs::read_link(format!("/proc/{process}/cwd")).ok()?;
        path.into_os_string().into_string().ok()
    }

    /// Makes a window with one pane.
    pub fn open_window(
        &mut self,
        session: SessionId,
        index: usize,
        name: Option<String>,
        command: &[String],
        directory: &str,
        extra: &[String],
    ) -> Result<WindowId, String> {
        let size = self
            .sessions
            .get(&session)
            .map_or(USUAL_SIZE, |session| session.size);
        let pane = self.start(session, command, directory, extra, size)?;
        let id = self.next_id(Kind::Window);
        self.windows
            .insert(id, Window::new(session, name, pane, size));
        if let Some(session) = self.sessions.get_mut(&session) {
            session.windows.insert(index, id);
        }
        self.name_windows();
        self.changed();
        Ok(id)
    }

    /// Windows are called like the program in front, unless somebody gave them a name.
    pub fn name_windows(&mut self) {
        let names: Vec<_> = self
            .windows
            .iter()
            .filter(|(id, window)| {
                let is_wanted = self.option("automatic-rename", Some(window.session), Some(**id));
                !window.has_own_name && is_wanted != "off"
            })
            .filter_map(|(id, window)| Some((*id, self.front_of(window.active)?.0)))
            .collect();
        for (id, name) in names {
            if let Some(window) = self
                .windows
                .get_mut(&id)
                .filter(|window| window.name != name)
            {
                window.name = name;
                self.is_changed = true;
            }
        }
    }

    /// Tells the programs of a window how much room they have.
    pub fn arrange(&mut self, window: WindowId) {
        let Some(window) = self.windows.get_mut(&window) else {
            return;
        };
        for (pane, area) in window.places() {
            let size = (area.rows, area.columns);
            if let Some(pane) = self.panes.get_mut(&pane)
                && (pane.terminal.rows, pane.terminal.columns) != size
            {
                pane.terminal.resize(area.rows, area.columns);
                let _ = pane.shell.set_size(size);
            }
        }
        self.is_changed = true;
    }

    /// Gives a session the size of the smallest client that looks at it.
    pub fn fit(&mut self, session: SessionId) {
        let has_line = self.option("status", Some(session), None) != "off";
        let clients = self
            .clients
            .values()
            .filter(|client| client.session == Some(session));
        let sizes: Vec<_> = clients.map(|client| client.size).collect();
        let (Some(rows), Some(columns)) = (
            sizes.iter().map(|size| size.0).min(),
            sizes.iter().map(|size| size.1).min(),
        ) else {
            return;
        };
        self.resize(
            session,
            (rows.saturating_sub(has_line.into()).max(1), columns.max(2)),
        );
    }

    pub fn resize(&mut self, session: SessionId, size: (usize, usize)) {
        let Some(session) = self.sessions.get_mut(&session) else {
            return;
        };
        session.size = size;
        let windows: Vec<_> = session.windows.values().copied().collect();
        for id in windows {
            if let Some(window) = self.windows.get_mut(&id) {
                window.size = size;
            }
            self.arrange(id);
        }
    }

    // What ends

    /// Takes a pane away. Its window and session go with the last one.
    pub fn close_pane(&mut self, pane: PaneId) {
        let window = self.window_of(pane);
        // Closing its terminal ends the programs in it.
        self.panes.remove(&pane);
        self.is_changed = true;
        let Some((id, window)) = window.and_then(|id| Some((id, self.windows.get_mut(&id)?)))
        else {
            return;
        };
        window.is_zoomed = false;
        if window.layout.remove(pane) {
            self.close_window(id);
            return;
        }
        if window.active == pane {
            let panes = window.layout.panes();
            let last = window.last_active.filter(|last| panes.contains(last));
            window.active = last.unwrap_or(panes[0]);
        }
        window.last_active = window
            .last_active
            .filter(|last| *last != window.active && *last != pane);
        self.arrange(id);
    }

    pub fn close_window(&mut self, id: WindowId) {
        let index = self.index_of(id);
        let Some(window) = self.windows.remove(&id) else {
            return;
        };
        for pane in window.layout.panes() {
            self.panes.remove(&pane);
        }
        self.is_changed = true;
        let renumbers = self.option("renumber-windows", Some(window.session), None) == "on";
        let base = self.number("base-index", Some(window.session));
        let Some((session, index)) = self.sessions.get_mut(&window.session).zip(index) else {
            return;
        };
        session.windows.remove(&index);
        if session.windows.is_empty() {
            self.close_session(window.session);
            return;
        }
        if session.current == index {
            let last = session
                .last
                .filter(|last| session.windows.contains_key(last));
            let before = session
                .windows
                .range(..index)
                .next_back()
                .map(|(index, _)| *index);
            let first = session.windows.keys().next().copied();
            session.current = last.or(before).or(first).unwrap_or(0);
            session.last = None;
        }
        if renumbers {
            let current = session
                .windows
                .keys()
                .position(|index| *index == session.current);
            session.windows = (base..).zip(session.windows.values().copied()).collect();
            session.current = base + current.unwrap_or(0);
            session.last = None;
        }
    }

    pub fn close_session(&mut self, id: SessionId) {
        let Some(session) = self.sessions.remove(&id) else {
            return;
        };
        for window in session.windows.values() {
            if let Some(window) = self.windows.remove(window) {
                window
                    .layout
                    .panes()
                    .iter()
                    .for_each(|pane| drop(self.panes.remove(pane)));
            }
        }
        let clients: Vec<_> = self.clients_of(id);
        for client in clients {
            self.release(client, "[exited]");
        }
        self.is_changed = true;
    }

    pub fn clients_of(&self, session: SessionId) -> Vec<ClientId> {
        let clients = self.clients.iter();
        clients
            .filter(|(_, client)| client.session == Some(session))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Lets a client go back to where it came from.
    pub fn release(&mut self, id: ClientId, message: &str) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let session = client.session.take();
        client.send(b'd', message.as_bytes());
        client.send(b'x', &[0]);
        client.is_ending = true;
        if let Some(session) = session {
            self.fit(session);
        }
    }

    // What clients get

    pub fn say(&mut self, id: ClientId, text: &str) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        if client.session.is_none() {
            client.send(b'o', format!("{text}\n").as_bytes());
        } else if text.contains('\n') || client.view.is_some() {
            let lines = client.view.get_or_insert_default();
            lines.extend(text.lines().map(str::to_owned));
        } else {
            client.message = Some((text.to_owned(), Instant::now() + MESSAGE_TIME));
        }
        self.is_changed = true;
    }

    pub fn complain(&mut self, id: ClientId, text: &str) {
        match self.clients.get_mut(&id) {
            Some(client) if client.session.is_none() => {
                client.send(b'e', format!("{text}\n").as_bytes());
                client.status = 1;
            }
            _ => self.say(id, text),
        }
    }

    /// Shows a session to a client from now on.
    pub fn attach(&mut self, id: ClientId, session: SessionId) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let before = client.session.replace(session);
        client.shown = None;
        client.context.session = Some(session);
        client.context.pane = None;
        match before {
            None => client.send(b'a', &[]),
            Some(before) if before != session => client.last_session = Some(before),
            _ => {}
        }
        let tick = self.tick();
        if let Some(session) = self.sessions.get_mut(&session) {
            session.activity = tick;
            session.used_at = dates::now();
        }
        self.fit(session);
        if let Some(before) = before.filter(|before| *before != session) {
            self.fit(before);
        }
        self.changed();
    }

    /// Runs the commands that a client still has, until one has to wait.
    pub fn go_on(&mut self, id: ClientId) {
        loop {
            let Some(client) = self.clients.get_mut(&id) else {
                return;
            };
            let Some(words) = client.rest.pop_front() else {
                break;
            };
            let context = client.context.clone();
            match self.run(&context, id, &words) {
                Ok(Flow::GoOn) => {}
                Ok(Flow::Wait) => return,
                Err(message) => {
                    if let Some(client) = self.clients.get_mut(&id) {
                        client.rest.clear();
                    }
                    self.complain(id, &message);
                }
            }
        }
        if let Some(client) = self.clients.get_mut(&id)
            && client.session.is_none()
            && !client.is_ending
        {
            let status = client.status;
            client.send(b'x', &[status]);
            client.is_ending = true;
        }
    }

    fn picture(&mut self, id: ClientId) -> Option<Picture> {
        let client = self.clients.get(&id)?;
        let (rows, columns) = client.size;
        let session_id = client.session?;
        let session = self.sessions.get(&session_id)?;
        let window_id = *session.windows.get(&session.current)?;
        let has_line = self.option("status", Some(session_id), None) != "off";
        let styles = ["pane-border-style", "pane-active-border-style"]
            .map(|name| self.option(name, Some(session_id), Some(window_id)));
        let mut picture = Picture::new(rows, columns);
        if let Some(lines) = &client.view {
            let room = rows.saturating_sub(1);
            for (row, text) in lines.iter().take(room).enumerate() {
                let area = Area {
                    row,
                    column: 0,
                    rows: 1,
                    columns,
                };
                picture.put(
                    area,
                    [draw::line(&text.replace("#[", "# ["), "", columns)].into_iter(),
                );
            }
            let text = format!("{} lines, space: next page, q: back", lines.len());
            let area = Area {
                row: rows - 1,
                column: 0,
                rows: 1,
                columns,
            };
            picture.put(area, [draw::line(&text, "reverse", columns)].into_iter());
            return Some(picture);
        }
        let window = self.windows.get_mut(&window_id)?;
        let places = window.places();
        let active = window.active;
        for (id, area) in &places {
            let Some(pane) = self.panes.get(id) else {
                continue;
            };
            let terminal = &pane.terminal;
            let lines = terminal
                .cells()
                .chunks(terminal.columns)
                .map(<[Cell]>::to_vec);
            match pane.scroll {
                None => picture.put(*area, lines),
                Some(up) => {
                    let history = terminal.history();
                    let start = history.len() - up.min(history.len());
                    let full = |line: &Vec<Cell>| {
                        let mut line = line.clone();
                        line.resize(area.columns, Cell::default());
                        line
                    };
                    picture.put(*area, history.range(start..).map(full).chain(lines));
                    let text = format!("[{up}/{}]", history.len());
                    let width = draw::width(&text).min(area.columns);
                    let corner = Area {
                        column: area.column + area.columns - width,
                        rows: 1,
                        columns: width,
                        ..*area
                    };
                    picture.put(
                        corner,
                        [draw::line(&text, "bg=yellow,fg=black", width)].into_iter(),
                    );
                }
            }
            if *id == active {
                picture.modes = terminal.modes;
                // The place of the mouse is only right if the pane starts where the window does.
                if places.len() > 1 {
                    picture.modes.mouse = ristux_terminal::Mouse::Nothing;
                }
                picture.modes.is_drawing = false;
                picture.cursor =
                    terminal
                        .cursor()
                        .filter(|_| pane.scroll.is_none())
                        .map(|cursor| Cursor {
                            row: area.row + cursor.row,
                            column: area.column + cursor.column,
                            ..cursor
                        });
            }
        }
        picture.add_lines(&places, active, [&styles[0], &styles[1]]);
        let line = self.last_line(id, session_id, columns, &mut picture);
        let area = Area {
            row: rows - 1,
            column: 0,
            rows: 1,
            columns,
        };
        if let Some(line) = line.or_else(|| has_line.then(|| self.status_line(session_id, columns)))
        {
            picture.put(area, [line].into_iter());
        }
        picture.cursor = picture
            .cursor
            .filter(|at| at.row < rows && at.column < columns);
        Some(picture)
    }

    /// A question or a message, which goes over the usual last line.
    fn last_line(
        &self,
        id: ClientId,
        session: SessionId,
        columns: usize,
        picture: &mut Picture,
    ) -> Option<Vec<Cell>> {
        let client = self.clients.get(&id)?;
        let text = match (&client.prompt, &client.message) {
            (Some(Prompt::Confirm(text, _)), _) => format!("{text} "),
            (Some(Prompt::Line { title, text, .. }), _) => format!("{title} {text}"),
            (None, Some((text, _))) => text.clone(),
            _ => return None,
        };
        let text = text.replace("#[", "# [");
        if client.prompt.is_some() {
            picture.modes = Modes::default();
            picture.cursor = Some(Cursor {
                row: picture.rows - 1,
                column: draw::width(&text).min(columns - 1),
                shape: ristux_terminal::Shape::Block,
            });
        }
        let style = self.option("message-style", Some(session), None);
        Some(draw::line(&text, &style, columns))
    }

    fn status_line(&self, session_id: SessionId, columns: usize) -> Vec<Cell> {
        let option = |name: &str| self.option(name, Some(session_id), None);
        let time = dates::now();
        let parts = dates::parts(time, false);
        let expand = |text: &str, window: Option<WindowId>| {
            // Times first, because names could have a `%`.
            let text = dates::format(text.as_bytes(), time, &parts);
            let text = String::from_utf8_lossy(&text).into_owned();
            let window = window
                .and_then(|window| self.windows.get(&window))
                .map(|window| window.active);
            formats::expand(&text, &|name| {
                self.look(name, Some(session_id), window, None)
            })
        };
        let usual = option("status-style");
        let Some(session) = self.sessions.get(&session_id) else {
            return draw::line("", &usual, columns);
        };
        let current = session.windows.get(&session.current).copied();
        let mut left = expand(&option("status-left"), current);
        let separator = option("window-status-separator");
        for (at, (index, window)) in session.windows.iter().enumerate() {
            let is_current = *index == session.current;
            let [format, style] = match is_current {
                true => [
                    "window-status-current-format",
                    "window-status-current-style",
                ],
                false => ["window-status-format", "window-status-style"],
            }
            .map(option);
            if at > 0 {
                left += &separator;
            }
            left += &format!("#[{style}]{}#[default]", expand(&format, Some(*window)));
        }
        let right = expand(&option("status-right"), current);
        let room = columns.saturating_sub(draw::width(&left));
        let right_width = draw::width(&right);
        if right_width < room {
            left += &" ".repeat(room - right_width);
            left += &right;
        }
        draw::line(&left, &usual, columns)
    }

    fn draw(&mut self) {
        let ids: Vec<_> = self.clients.keys().copied().collect();
        for id in ids {
            // One that is slow gets the next picture when it has the last one.
            if self
                .clients
                .get(&id)
                .is_none_or(|client| client.session.is_none() || !client.output.is_empty())
            {
                continue;
            }
            let Some(picture) = self.picture(id) else {
                continue;
            };
            if let Some(client) = self.clients.get_mut(&id) {
                let bytes = picture.changes(client.shown.as_ref());
                if !bytes.is_empty() {
                    client.send(b'o', &bytes);
                }
                client.shown = Some(picture);
            }
        }
    }

    // What comes in

    /// Handles a message of a client. Returns false if it makes no sense.
    fn receive(&mut self, id: ClientId, kind: u8, data: &[u8]) -> bool {
        match kind {
            b'c' => {
                let Ok(head) = serde_json::from_slice::<Value>(data) else {
                    return false;
                };
                let mistakes = std::mem::take(&mut self.mistakes);
                let Some(client) = self.clients.get_mut(&id) else {
                    return false;
                };
                let arguments = head["arguments"].as_array().into_iter().flatten();
                let arguments: Vec<_> = arguments
                    .filter_map(|word| word.as_str().map(str::to_owned))
                    .collect();
                client.context = Context::new(&head);
                if let Some([rows, columns]) =
                    head["size"].as_array().map(|size| [&size[0], &size[1]])
                {
                    let number = |value: &Value| value.as_u64().unwrap_or(0) as usize;
                    client.size = (number(rows).clamp(2, 1000), number(columns).clamp(2, 1000));
                }
                client.rest = words::split(&arguments).into();
                if client.rest.is_empty() {
                    client.rest.push_back(vec!["new-session".into()]);
                }
                for mistake in mistakes {
                    client.send(b'e', format!("{mistake}\n").as_bytes());
                }
                self.go_on(id);
            }
            b'i' => self.type_keys(id, data),
            b'r' => {
                let Some(([a, b], [c, d])) = data
                    .first_chunk()
                    .zip(data.get(2..).and_then(<[u8]>::first_chunk))
                else {
                    return false;
                };
                let number = |bytes| usize::from(u16::from_le_bytes(bytes)).clamp(2, 1000);
                let mut session = None;
                if let Some(client) = self.clients.get_mut(&id) {
                    client.size = (number([*a, *b]), number([*c, *d]));
                    client.shown = None;
                    session = client.session;
                }
                if let Some(session) = session {
                    self.fit(session);
                }
                self.is_changed = true;
            }
            _ => return false,
        }
        true
    }

    fn active_of(&self, client: ClientId) -> Option<PaneId> {
        let session = self.sessions.get(&self.clients.get(&client)?.session?)?;
        let window = session.windows.get(&session.current)?;
        Some(self.windows.get(window)?.active)
    }

    /// Finds the keys that are for this program, and gives the others to the one in front.
    fn type_keys(&mut self, id: ClientId, data: &[u8]) {
        const START: &[u8] = b"\x1b[200~";
        const END: &[u8] = b"\x1b[201~";
        let tick = self.tick();
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        client.typed.extend(data);
        let mut typed = std::mem::take(&mut client.typed);
        if let Some(session) = client.session.and_then(|id| self.sessions.get_mut(&id)) {
            session.activity = tick;
            session.used_at = dates::now();
        }
        let mut plain = Vec::new();
        while !typed.is_empty() {
            let Some(client) = self.clients.get_mut(&id) else {
                return;
            };
            let Some(session) = client.session else {
                return;
            };
            if client.is_pasting || typed.starts_with(START) {
                let end = typed.windows(END.len()).position(|part| part == END);
                client.is_pasting = end.is_none();
                let len = end.map_or(typed.len(), |end| end + END.len());
                plain.extend(typed.drain(..len));
                continue;
            }
            // A single Escape is the key, because nobody types the rest of a sequence that slowly.
            let (key, len) = match keys::first(&typed) {
                Some(key) => key,
                None if typed.len() < 32 => {
                    client.typed = typed;
                    break;
                }
                None => ("Unknown".into(), 1),
            };
            let bytes: Vec<_> = typed.drain(..len).collect();
            client.message = None;
            let is_busy = client.prompt.is_some() || client.view.is_some();
            let has_prefix = std::mem::take(&mut client.has_prefix);
            let is_scrolled = self
                .active_of(id)
                .and_then(|pane| self.panes.get(&pane))
                .is_some_and(|pane| pane.scroll.is_some());
            let prefix = keys::normal(&self.option("prefix", Some(session), None));
            if is_busy {
                self.answer(id, &key, &bytes);
            } else if has_prefix || self.bindings.contains_key(&(false, key.clone())) {
                self.flush(id, &mut plain);
                self.run_key(id, has_prefix, &key);
            } else if key == prefix {
                if let Some(client) = self.clients.get_mut(&id) {
                    client.has_prefix = true;
                }
            } else if is_scrolled {
                self.scroll(id, &key);
            } else {
                plain.extend(bytes);
            }
            self.is_changed = true;
        }
        self.flush(id, &mut plain);
    }

    fn flush(&mut self, id: ClientId, plain: &mut Vec<u8>) {
        let bytes = std::mem::take(plain);
        let is_read_only = self
            .clients
            .get(&id)
            .is_none_or(|client| client.is_read_only);
        if !bytes.is_empty()
            && !is_read_only
            && let Some(pane) = self
                .active_of(id)
                .and_then(|pane| self.panes.get_mut(&pane))
        {
            pane.shell.type_text(&bytes);
        }
    }

    fn run_key(&mut self, id: ClientId, has_prefix: bool, key: &str) {
        let Some(commands) = self.bindings.get(&(has_prefix, key.to_owned())).cloned() else {
            return;
        };
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let is_allowed = |command: &Vec<String>| {
            command
                .first()
                .is_some_and(|name| commands::whole_name(name) == "detach-client")
        };
        if client.is_read_only && !commands.iter().all(is_allowed) {
            return;
        }
        client.rest = commands.into();
        self.go_on(id);
    }

    /// Gives a key to a question or to a text over the window.
    fn answer(&mut self, id: ClientId, key: &str, bytes: &[u8]) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        if let Some(view) = &mut client.view {
            let page = client.size.0.saturating_sub(1);
            if key == "Space" && view.len() > page {
                view.drain(..page);
            } else {
                client.view = None;
            }
            return;
        }
        match client.prompt.take() {
            Some(Prompt::Confirm(_, commands)) if key == "y" || key == "Y" => {
                client.rest = commands.into();
                self.go_on(id);
            }
            Some(Prompt::Line {
                title,
                mut text,
                command,
            }) => {
                match key {
                    "Enter" => {
                        let quoted = text.replace('\\', "\\\\").replace('"', "\\\"");
                        // In a command by itself, it is one.
                        let whole = match command == "%%" {
                            true => text,
                            false => command.replace("%%", &quoted),
                        };
                        match words::parse(&whole) {
                            Ok(commands) => {
                                client.rest = commands.into();
                                self.go_on(id);
                            }
                            Err(message) => self.complain(id, &message),
                        }
                        return;
                    }
                    "Escape" | "C-c" | "C-g" => return,
                    "BSpace" => drop(text.pop()),
                    "C-u" => text.clear(),
                    _ => {
                        let typed = std::str::from_utf8(bytes).unwrap_or("");
                        text.extend(typed.chars().filter(|letter| !letter.is_control()));
                    }
                }
                client.prompt = Some(Prompt::Line {
                    title,
                    text,
                    command,
                });
            }
            _ => {}
        }
    }

    /// Moves the view of what was before.
    fn scroll(&mut self, id: ClientId, key: &str) {
        let Some(pane) = self
            .active_of(id)
            .and_then(|pane| self.panes.get_mut(&pane))
        else {
            return;
        };
        let (most, page) = (
            pane.terminal.history().len(),
            pane.terminal.rows.saturating_sub(1).max(1),
        );
        let up = pane.scroll.unwrap_or(0);
        pane.scroll = match key {
            "Up" | "k" | "C-p" | "C-y" => Some(up + 1),
            "Down" | "j" | "C-n" | "C-e" => Some(up.saturating_sub(1)),
            "PageUp" | "C-b" | "M-v" => Some(up + page),
            "PageDown" | "C-f" | "Space" | "C-v" => Some(up.saturating_sub(page)),
            "C-u" => Some(up + page / 2),
            "C-d" => Some(up.saturating_sub(page / 2)),
            "Home" | "g" | "M-<" => Some(most),
            "End" | "G" | "M->" => Some(0),
            "q" | "Escape" | "Enter" | "C-c" | "C-g" => None,
            _ => Some(up),
        }
        .map(|up| up.min(most));
    }

    /// Takes everything that is there now, but not for ever.
    pub fn read_all(&mut self, id: PaneId) {
        for _ in 0..64 {
            if !self.read_pane(id) {
                break;
            }
        }
    }

    /// Takes a part of what a program has written. Returns whether there was something.
    fn read_pane(&mut self, id: PaneId) -> bool {
        let Some(pane) = self.panes.get_mut(&id).filter(|pane| !pane.is_ended) else {
            return false;
        };
        let mut buffer = [0; 64 << 10];
        // Others have a turn between the parts.
        match pane.shell.read(&mut buffer) {
            Some(0) => return false,
            None => {
                pane.is_ended = true;
                return false;
            }
            Some(len) => {
                draw::feed(&mut pane.terminal, &mut pane.decoder, &buffer[..len]);
                if let Some((_, pipe)) = &pane.pipe {
                    let _ = pipe.send(buffer[..len].to_vec());
                }
                if let Some(up) = pane.scroll {
                    pane.scroll = Some(up.min(pane.terminal.history().len()));
                }
            }
        }
        let replies = pane.terminal.take_replies();
        if !replies.is_empty() {
            pane.shell.type_text(&replies);
        }
        self.is_changed = true;
        true
    }

    /// The program of a pane has ended.
    fn end_pane(&mut self, id: PaneId) {
        // What it said last can still be there.
        self.read_all(id);
        self.is_changed = true;
        let window = self.window_of(id);
        let session = window.and_then(|id| Some(self.windows.get(&id)?.session));
        let stays = self.option("remain-on-exit", session, window);
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        let status = pane.shell.status();
        if stays == "on" || stays == "failed" && status != 0 {
            pane.dead = Some(status);
            let text = format!("\r\nPane is dead (status {status})");
            draw::feed(&mut pane.terminal, &mut pane.decoder, text.as_bytes());
            return;
        }
        self.close_pane(id);
    }

    /// Runs a command of the shell without stopping everything else.
    pub fn run_program(&self, mut program: Command, client: Option<ClientId>, then: Then) {
        let sender = self.done.0.clone();
        let bell = self.bell.1.try_clone();
        program.stdin(Stdio::null());
        thread::spawn(move || {
            let (output, status) = match program.output() {
                Ok(result) => {
                    let mut output = result.stdout;
                    output.extend(result.stderr);
                    (output, result.status.code().unwrap_or(1) as u8)
                }
                Err(err) => (ristux_programs::describe(&err).into_bytes(), 127),
            };
            let done = Done {
                client,
                output,
                status,
                then,
            };
            if sender.send(done).is_ok()
                && let Ok(mut bell) = bell
            {
                let _ = bell.write_all(&[0]);
            }
        });
    }

    fn finish_programs(&mut self) {
        let _ = self.bell.0.read(&mut [0; 64]);
        while let Ok(done) = self.done.1.try_recv() {
            // Without anybody who waits, only the commands matter.
            let id = done.client.unwrap_or(usize::MAX);
            match done.then {
                Then::Show => {
                    let text = String::from_utf8_lossy(&done.output);
                    if !text.is_empty() {
                        self.say(id, text.trim_end_matches('\n'));
                    }
                    if let Some(client) = self.clients.get_mut(&id) {
                        client.status = done.status;
                    }
                }
                Then::Choose(one, other) => {
                    let commands = if done.status == 0 { one } else { other };
                    match self.clients.get_mut(&id) {
                        Some(client) => commands
                            .into_iter()
                            .rev()
                            .for_each(|command| client.rest.push_front(command)),
                        None => self.run_all(&Context::default(), id, commands),
                    }
                }
            }
            self.go_on(id);
        }
    }

    /// Runs commands for which nobody waits, such as those of a configuration.
    pub fn run_all(&mut self, context: &Context, id: ClientId, commands: Vec<Vec<String>>) {
        for words in commands {
            if let Err(message) = self.run(context, id, &words) {
                self.mistakes.push(message);
            }
        }
    }

    pub fn pipe_to(&mut self, id: PaneId, command: &str) -> Result<(), String> {
        let Some(pane) = self.panes.get_mut(&id) else {
            return Ok(());
        };
        pane.pipe = None;
        if command.is_empty() {
            return Ok(());
        }
        let mut program = Command::new("/bin/sh");
        program.args(["-c", command]).stdin(Stdio::piped());
        program.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = program
            .spawn()
            .map_err(|err| ristux_programs::describe(&err))?;
        let input = child.stdin.take();
        let (sender, receiver) = mpsc::channel::<Vec<u8>>();
        // It may be slow, which must not stop everything else.
        thread::spawn(move || {
            let Some(mut input) = input else {
                return;
            };
            while let Ok(bytes) = receiver.recv() {
                if input.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
        pane.pipe = Some((child, sender));
        Ok(())
    }

    /// Runs until the last session has ended.
    pub fn serve(mut self, listener: &UnixListener) {
        let mut drawn_at = Instant::now();
        let mut was_used = false;
        loop {
            let is_done = was_used && self.sessions.is_empty() || self.is_ending;
            if is_done && self.clients.values().all(|client| client.output.is_empty()) {
                return;
            }
            let ready = self.wait(listener, drawn_at);
            was_used |= !self.sessions.is_empty();
            if ready.contains_key(&listener.as_raw_fd())
                && let Ok((stream, _)) = listener.accept()
                && stream.set_nonblocking(true).is_ok()
            {
                let id = self.next_id(Kind::Client);
                self.clients.insert(id, Client::new(stream));
            }
            if ready.contains_key(&self.bell.0.as_raw_fd()) {
                self.finish_programs();
            }
            let clients: Vec<_> = self.clients.keys().copied().collect();
            for id in clients {
                self.serve_client(id, &ready);
            }
            let panes: Vec<_> = self
                .panes
                .iter()
                .map(|(id, pane)| {
                    (
                        *id,
                        pane.shell.terminal().as_raw_fd(),
                        pane.shell.end().as_raw_fd(),
                    )
                })
                .collect();
            for (id, terminal, end) in panes {
                if let Some(events) = ready.get(&terminal) {
                    if events & libc::POLLOUT != 0
                        && let Some(pane) = self.panes.get_mut(&id)
                    {
                        pane.shell.write();
                    }
                    if events & !libc::POLLOUT != 0 {
                        self.read_pane(id);
                    }
                }
                if ready.contains_key(&end) {
                    self.end_pane(id);
                }
            }
            let now = Instant::now();
            for client in self.clients.values_mut() {
                if client
                    .message
                    .as_ref()
                    .is_some_and(|(_, until)| *until <= now)
                {
                    client.message = None;
                    self.is_changed = true;
                }
            }
            let has_clients = self.clients.values().any(|client| client.session.is_some());
            let since = now - drawn_at;
            if has_clients && (self.is_changed && since >= FRAME || since >= CLOCK) {
                self.name_windows();
                self.is_changed = false;
                drawn_at = now;
                self.draw();
            }
        }
    }

    fn serve_client(&mut self, id: ClientId, ready: &BTreeMap<RawFd, libc::c_short>) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        let Some(events) = ready.get(&client.stream.as_raw_fd()) else {
            return;
        };
        let mut is_gone = false;
        if events & libc::POLLOUT != 0 {
            client.write();
        }
        if events & !libc::POLLOUT != 0 {
            let mut buffer = [0; 16 << 10];
            match client.stream.read(&mut buffer) {
                Ok(0) => is_gone = true,
                Ok(len) => client.input.extend(&buffer[..len]),
                Err(err) => {
                    is_gone = !matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
                }
            }
        }
        while !is_gone && let Some(client) = self.clients.get_mut(&id) {
            match frames::take(&mut client.input) {
                Ok(Some((kind, data))) => is_gone = !self.receive(id, kind, &data),
                Ok(None) => break,
                Err(_) => is_gone = true,
            }
        }
        if is_gone && let Some(client) = self.clients.remove(&id) {
            self.waiting.retain(|(_, other)| *other != id);
            if let Some(session) = client.session {
                self.fit(session);
            }
        }
    }

    /// Waits until something happens, and says what for each file.
    fn wait(
        &mut self,
        listener: &UnixListener,
        drawn_at: Instant,
    ) -> BTreeMap<RawFd, libc::c_short> {
        let mut files = vec![
            (listener.as_raw_fd(), libc::POLLIN),
            (self.bell.0.as_raw_fd(), libc::POLLIN),
        ];
        for client in self.clients.values() {
            let more = if client.output.is_empty() {
                0
            } else {
                libc::POLLOUT
            };
            files.push((client.stream.as_raw_fd(), libc::POLLIN | more));
        }
        for pane in self.panes.values() {
            let more = if pane.shell.has_input() {
                libc::POLLOUT
            } else {
                0
            };
            if !pane.is_ended {
                files.push((pane.shell.terminal().as_raw_fd(), libc::POLLIN | more));
            }
            if pane.dead.is_none() {
                files.push((pane.shell.end().as_raw_fd(), libc::POLLIN));
            }
        }
        let mut files: Vec<_> = files
            .into_iter()
            .map(|(fd, events)| libc::pollfd {
                fd,
                events,
                revents: 0,
            })
            .collect();
        let has_clients = self.clients.values().any(|client| client.session.is_some());
        let pause = if self.is_changed { FRAME } else { CLOCK };
        let until = has_clients.then(|| drawn_at + pause);
        let messages = self
            .clients
            .values()
            .filter_map(|client| Some(client.message.as_ref()?.1));
        let millis = match messages.chain(until).min() {
            // Rounded up, or the last part of a millisecond would be spent without a pause.
            Some(until) => until
                .saturating_duration_since(Instant::now())
                .as_micros()
                .div_ceil(1000) as libc::c_int,
            None => -1,
        };
        // SAFETY: The list is valid during the call.
        unsafe { libc::poll(files.as_mut_ptr(), files.len() as _, millis) };
        let ready = files.into_iter().filter(|file| file.revents != 0);
        ready.map(|file| (file.fd, file.revents)).collect()
    }
}

impl Client {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            input: Vec::new(),
            output: VecDeque::new(),
            is_ending: false,
            session: None,
            last_session: None,
            size: USUAL_SIZE,
            is_read_only: false,
            typed: Vec::new(),
            has_prefix: false,
            is_pasting: false,
            shown: None,
            prompt: None,
            message: None,
            view: None,
            context: Context::default(),
            rest: VecDeque::new(),
            status: 0,
        }
    }
}
