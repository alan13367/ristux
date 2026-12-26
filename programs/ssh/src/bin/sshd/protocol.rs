//! The process that speaks with the network. It has no rights, and is in a sandbox.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    io::{self, ErrorKind, Write},
    net::{TcpListener, TcpStream},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    rc::Rc,
    time::{Duration, Instant},
};

use ristux_ssh::{
    config,
    connection::{CONNECT_FAILED, Connection, Event, UNKNOWN_KIND},
    keys::PublicKey,
    link::{self, Message},
    modes,
    relay::{IN, OUT, Polls, Relay, Relays, never_wait},
    transport::{Identity, Side, Transport, message as msg},
    wire::{Error, Put, Reader, Result},
};

use crate::monitor::{Request, Terminal, What, kind};

/// With more than this on its way, nothing more is read from somebody who does not read either.
const MOST_OUTPUT: usize = 4 << 20;
const MOST_VARIABLES: usize = 64;

/// The way to the other process.
struct Link {
    socket: UnixStream,
    /// What came while an answer was awaited.
    waiting: VecDeque<Message>,
}

impl Link {
    fn ask(&mut self, what: u8, data: &[u8]) -> Result<(bool, Vec<u8>, Vec<OwnedFd>)> {
        link::send(&self.socket, what, data, &[])?;
        loop {
            let mut message = link::receive(&self.socket)?;
            if message.kind != kind::ANSWER {
                self.waiting.push_back(message);
                continue;
            }
            if message.data.is_empty() {
                return Err(Error::Protocol("an answer is empty"));
            }
            let is_done = message.data.remove(0) != 0;
            return Ok((is_done, message.data, message.files));
        }
    }
}

struct Host {
    link: Rc<RefCell<Link>>,
    keys: Vec<PublicKey>,
}

impl Identity for Host {
    fn keys(&self) -> Vec<PublicKey> {
        self.keys.clone()
    }

    fn sign(&mut self, key: &PublicKey, way: &str, data: &[u8]) -> Result<Vec<u8>> {
        let mut question = Vec::new();
        question.put_bytes(key.blob());
        question.put_text(way);
        question.put_bytes(data);
        let (_, signature, _) = self.link.borrow_mut().ask(kind::SIGN, &question)?;
        Ok(signature)
    }
}

/// What the other process says at the start.
struct Hello {
    keys: Vec<PublicKey>,
    banner: String,
    has_keys: bool,
    has_passwords: bool,
    alive_interval: u64,
    alive_count: u64,
    environment: Vec<String>,
}

impl Hello {
    fn read(data: &[u8]) -> Result<Self> {
        let mut reader = Reader(data);
        let mut keys = Vec::new();
        for _ in 0..reader.u32()? {
            keys.push(PublicKey::parse(reader.bytes()?)?);
        }
        Ok(Self {
            keys,
            banner: reader.text()?.to_owned(),
            has_keys: reader.bool()?,
            has_passwords: reader.bool()?,
            alive_interval: reader.u64()?,
            alive_count: reader.u64()?,
            environment: {
                let mut names = Vec::new();
                for _ in 0..reader.u32()? {
                    names.push(reader.text()?.to_owned());
                }
                names
            },
        })
    }

    fn methods(&self) -> String {
        let ways = [
            ("publickey", self.has_keys),
            ("password", self.has_passwords),
        ];
        let ways: Vec<_> = ways
            .iter()
            .filter(|(_, is_on)| *is_on)
            .map(|(name, _)| *name)
            .collect();
        ways.join(",")
    }
}

#[derive(Default)]
struct Session {
    terminal: Option<Terminal>,
    environment: Vec<(String, String)>,
    is_started: bool,
    has_terminal: bool,
    /// To change its size
    file: Option<OwnedFd>,
    /// How the program has ended.
    status: Option<(u32, String, bool)>,
}

struct Server {
    link: Rc<RefCell<Link>>,
    hello: Hello,
    connection: Connection,
    sessions: HashMap<u32, Session>,
    relays: Relays,
    /// Where the client wants to get connections from, as it has named the place.
    listeners: Vec<(TcpListener, String, u32)>,
    /// Where programs here look for the agent of the client.
    agent: Option<UnixListener>,
}

pub fn run() -> std::result::Result<(), String> {
    match serve() {
        Ok(()) | Err(Error::Disconnected(_)) => Ok(()),
        Err(Error::Io(err)) if err.kind() == ErrorKind::UnexpectedEof => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

fn serve() -> Result<()> {
    let mut socket = TcpStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let link = UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?);
    let hello = Hello::read(&link::receive(&link)?.data)?;
    never_wait(&socket)?;
    let link = Rc::new(RefCell::new(Link {
        socket: link,
        waiting: VecDeque::new(),
    }));
    let host = Host {
        link: link.clone(),
        keys: hello.keys.clone(),
    };
    let transport = Transport::new(Side::Server(Box::new(host)))?;
    let mut server = Server {
        link,
        hello,
        connection: Connection::new(transport),
        sessions: HashMap::new(),
        relays: Relays::default(),
        listeners: Vec::new(),
        agent: None,
    };
    let result = server
        .log_in(&mut socket)
        .and_then(|()| server.run(&mut socket));
    if let Err(err) = &result
        && !matches!(err, Error::Disconnected(_) | Error::Io(_))
    {
        const PROTOCOL_ERROR: u32 = 2;
        let transport = &mut server.connection.transport;
        transport.disconnect(PROTOCOL_ERROR, &err.to_string())?;
        let _ = socket.write(transport.output());
    }
    result
}

/// Writes as much as goes without waiting.
fn flush(socket: &mut TcpStream, transport: &mut Transport) -> Result<()> {
    while !transport.output().is_empty() {
        match socket.write(transport.output()) {
            Ok(count) => drop(transport.output().drain(..count)),
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Takes what has arrived.
fn fill(socket: &mut TcpStream, transport: &mut Transport) -> Result<()> {
    match transport.receive_from(socket) {
        Ok(0) => Err(Error::Io(ErrorKind::UnexpectedEof.into())),
        Ok(_) => Ok(()),
        Err(err) if [ErrorKind::WouldBlock, ErrorKind::Interrupted].contains(&err.kind()) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

impl Server {
    // Who it is

    /// The other process decides, and also counts and ends it when it takes too long.
    fn log_in(&mut self, socket: &mut TcpStream) -> Result<()> {
        let mut has_banner = !self.hello.banner.is_empty();
        loop {
            while let Some(message) = self.connection.transport.next()? {
                let mut reader = Reader(&message[1..]);
                match message[0] {
                    msg::SERVICE_REQUEST => {
                        if reader.text()? != "ssh-userauth" {
                            return Err(Error::Protocol("there is no such service"));
                        }
                        let mut answer = vec![msg::SERVICE_ACCEPT];
                        answer.put_text("ssh-userauth");
                        self.connection.transport.send(answer)?;
                    }
                    msg::USERAUTH_REQUEST => {
                        if std::mem::take(&mut has_banner) {
                            let mut banner = vec![msg::USERAUTH_BANNER];
                            banner.put_text(&self.hello.banner);
                            banner.put_text("");
                            self.connection.transport.send(banner)?;
                        }
                        if self.is_let_in(reader)? {
                            self.connection
                                .transport
                                .send(vec![msg::USERAUTH_SUCCESS])?;
                            return Ok(());
                        }
                    }
                    msg::EXT_INFO => {}
                    50.. => return Err(Error::Protocol("a message came too early")),
                    _ => self.connection.transport.refuse_last()?,
                }
            }
            flush(socket, &mut self.connection.transport)?;
            let mut polls = Polls::default();
            polls.add(socket, IN);
            polls.add(&self.link.borrow().socket, IN);
            if !self.connection.transport.output().is_empty() {
                polls.add(socket, OUT);
            }
            polls.wait(None)?;
            // It has nothing to say now, so it is gone.
            if polls.is_ready(&self.link.borrow().socket, IN) {
                return Err(ErrorKind::UnexpectedEof.into_error());
            }
            if polls.is_ready(socket, IN) {
                fill(socket, &mut self.connection.transport)?;
            }
        }
    }

    fn is_let_in(&mut self, mut reader: Reader) -> Result<bool> {
        let (user, service, method) = (reader.text()?, reader.text()?, reader.text()?);
        if service != "ssh-connection" {
            return Err(Error::Protocol("there is no such service"));
        }
        let mut question = Vec::new();
        question.put_text(user);
        let is_right = match method {
            "password" if self.hello.has_passwords => {
                // Nobody can change a password this way.
                if reader.bool()? {
                    false
                } else {
                    question.put_bytes(reader.bytes()?);
                    self.link.borrow_mut().ask(kind::PASSWORD, &question)?.0
                }
            }
            "publickey" if self.hello.has_keys => {
                let has_signature = reader.bool()?;
                let (way, blob) = (reader.text()?, reader.bytes()?);
                question.put_text(way);
                question.put_bytes(blob);
                if has_signature {
                    question.put_bytes(reader.bytes()?);
                    self.link.borrow_mut().ask(kind::KEY, &question)?.0
                } else {
                    if self.link.borrow_mut().ask(kind::KEY_IS_KNOWN, &question)?.0 {
                        let mut answer = vec![msg::USERAUTH_60];
                        answer.put_text(way);
                        answer.put_bytes(blob);
                        self.connection.transport.send(answer)?;
                        return Ok(false);
                    }
                    false
                }
            }
            _ => false,
        };
        if !is_right {
            let mut answer = vec![msg::USERAUTH_FAILURE];
            answer.put_text(&self.hello.methods());
            answer.put_bool(false);
            self.connection.transport.send(answer)?;
        }
        Ok(is_right)
    }

    // What they do

    fn run(&mut self, socket: &mut TcpStream) -> Result<()> {
        let interval = Some(self.hello.alive_interval)
            .filter(|time| *time > 0)
            .map(Duration::from_secs);
        let (mut last, mut missed) = (Instant::now(), 0);
        loop {
            while let Some(event) = self.connection.next()? {
                self.handle(event)?;
            }
            loop {
                let message = self.link.borrow_mut().waiting.pop_front();
                let Some(message) = message else { break };
                self.hear(message)?;
            }
            let was_seen: Vec<_> = self
                .sessions
                .iter()
                .filter(|(_, session)| session.status.is_some())
                .map(|(id, _)| *id)
                .collect();
            flush(socket, &mut self.connection.transport)?;

            let mut polls = Polls::default();
            let waiting = self.connection.transport.output().len();
            if waiting < MOST_OUTPUT {
                polls.add(socket, IN);
            }
            if waiting > 0 {
                polls.add(socket, OUT);
            }
            polls.add(&self.link.borrow().socket, IN);
            self.listeners
                .iter()
                .for_each(|(listener, ..)| polls.add(listener, IN));
            if let Some(agent) = &self.agent {
                polls.add(agent, IN);
            }
            self.relays.add_polls(&self.connection, &mut polls);
            // What a program that has ended has written to its terminal is there already.
            let is_drained = |id: &u32| self.connection.room(*id) > 0;
            let mut timeout =
                interval.map(|time| time.saturating_sub(last.elapsed()).as_millis() as u64);
            if was_seen
                .iter()
                .any(|id| self.sessions[id].has_terminal && is_drained(id))
            {
                timeout = Some(0);
            }
            polls.wait(timeout)?;

            if polls.is_ready(&self.link.borrow().socket, IN) {
                let message = link::receive(&self.link.borrow().socket)?;
                self.hear(message)?;
            }
            if polls.is_ready(socket, IN) {
                fill(socket, &mut self.connection.transport)?;
                (last, missed) = (Instant::now(), 0);
            } else if interval.is_some_and(|time| last.elapsed() >= time) {
                if missed >= self.hello.alive_count {
                    return Err(Error::Protocol("the client does not answer any more"));
                }
                self.connection
                    .global_request("keepalive@openssh.com", true, &[])?;
                (last, missed) = (Instant::now(), missed + 1);
            }
            for id in was_seen {
                let can_read = self.connection.room(id) > 0;
                if let (Some(session), Some(relay)) =
                    (self.sessions.get(&id), self.relays.0.get_mut(&id))
                    && session.has_terminal
                    && can_read
                    && session
                        .file
                        .as_ref()
                        .is_some_and(|file| !polls.is_ready(file, IN))
                {
                    relay.stop_reading_all();
                }
            }
            self.accept(&polls)?;
            self.relays
                .run(&mut self.connection, &polls, &mut |_, _| {})?;
            self.finish()?;
        }
    }

    /// Something from the other process that is no answer.
    fn hear(&mut self, message: Message) -> Result<()> {
        let mut reader = Reader(&message.data);
        let id = reader.u32()?;
        match message.kind {
            kind::EXITED => {
                let status = (reader.u32()?, reader.text()?.to_owned(), reader.bool()?);
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.status = Some(status);
                }
            }
            kind::CONNECTED => match message.files.into_iter().next() {
                Some(file) if self.connection.is_open(id) => {
                    self.relays.0.insert(id, Relay::of_socket(file)?);
                    self.connection.confirm(id)?;
                }
                Some(_) => {}
                None => self.connection.refuse(id, CONNECT_FAILED, reader.text()?)?,
            },
            _ => return Err(Error::Protocol("a message does not belong here")),
        }
        Ok(())
    }

    /// Takes connections for the client.
    fn accept(&mut self, polls: &Polls) -> Result<()> {
        if let Some(agent) = self
            .agent
            .as_ref()
            .filter(|agent| polls.is_ready(*agent, IN))
            && let Ok((stream, _)) = agent.accept()
        {
            let id = self.connection.open("auth-agent@openssh.com", &[])?;
            self.relays.0.insert(id, Relay::of_socket(stream)?);
        }
        for (listener, address, port) in &self.listeners {
            if !polls.is_ready(listener, IN) {
                continue;
            }
            let Ok((stream, from)) = listener.accept() else {
                continue;
            };
            let mut data = Vec::new();
            data.put_text(address);
            data.put_u32(*port);
            data.put_text(&from.ip().to_string());
            data.put_u32(from.port().into());
            let id = self.connection.open("forwarded-tcpip", &data)?;
            self.relays.0.insert(id, Relay::of_socket(stream)?);
        }
        Ok(())
    }

    /// Closes the channels that are done.
    fn finish(&mut self) -> Result<()> {
        let mut done = Vec::new();
        for (id, relay) in &self.relays.0 {
            match self.sessions.get(id) {
                Some(session) => {
                    let Some((code, signal, has_core)) = &session.status else {
                        continue;
                    };
                    if !relay.is_read() {
                        continue;
                    }
                    self.connection.eof(*id)?;
                    let mut data = Vec::new();
                    if signal.is_empty() {
                        data.put_u32(*code);
                        self.connection.request(*id, "exit-status", false, &data)?;
                    } else {
                        data.put_text(signal);
                        data.put_bool(*has_core);
                        data.put_text("");
                        data.put_text("");
                        self.connection.request(*id, "exit-signal", false, &data)?;
                    }
                }
                None if relay.is_done() => {}
                None => continue,
            }
            self.connection.close(*id)?;
            done.push(*id);
        }
        for id in done {
            self.relays.0.remove(&id);
            self.sessions.remove(&id);
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Open { id, kind, data } => match kind.as_str() {
                "session" => {
                    self.sessions.insert(id, Session::default());
                    self.connection.confirm(id)?;
                }
                "direct-tcpip" => {
                    let mut reader = Reader(&data);
                    let (host, port) = (reader.text()?, reader.u32()?);
                    let mut question = Vec::new();
                    question.put_u32(id);
                    question.put_text(host);
                    question.put_u32(port);
                    link::send(&self.link.borrow().socket, kind::CONNECT, &question, &[])?;
                }
                _ => self
                    .connection
                    .refuse(id, UNKNOWN_KIND, "unknown channel type")?,
            },
            Event::Opened(_) => {}
            Event::OpenFailed(id, _) | Event::Closed(id) => {
                // Without its terminal, or when it writes next, the program ends.
                self.relays.0.remove(&id);
                self.sessions.remove(&id);
            }
            Event::Data(id, is_error, data) => {
                self.relays
                    .receive(&mut self.connection, id, is_error, &data)?;
            }
            Event::Eof(id) => {
                let has_terminal = self
                    .sessions
                    .get(&id)
                    .is_some_and(|session| session.has_terminal);
                // Only the program closes a terminal.
                if !has_terminal {
                    self.relays.end(id);
                }
            }
            Event::Request {
                id,
                kind,
                wants_reply,
                data,
            } => {
                let is_done = self.request(id, &kind, Reader(&data))?;
                if wants_reply {
                    self.connection.reply(id, is_done)?;
                }
            }
            Event::Global {
                kind,
                wants_reply,
                data,
            } => {
                let answer = self.global(&kind, Reader(&data))?;
                if wants_reply {
                    self.connection.global_reply(answer.as_deref())?;
                }
            }
            // Who somebody is does not change any more.
            Event::Other(message) if message[0] == msg::USERAUTH_REQUEST => {}
            Event::Other(_) => self.connection.transport.refuse_last()?,
            Event::Reply(..) | Event::GlobalReply(..) => {}
        }
        Ok(())
    }

    fn request(&mut self, id: u32, kind: &str, mut reader: Reader) -> Result<bool> {
        if kind == "eow@openssh.com" {
            if let Some(relay) = self.relays.0.get_mut(&id) {
                relay.stop_reading(false);
            }
            return Ok(true);
        }
        if kind == "auth-agent-req@openssh.com" && self.sessions.contains_key(&id) {
            let (is_done, _, files) = self.link.borrow_mut().ask(kind::AGENT, &[])?;
            if let Some(file) = files.into_iter().next().filter(|_| is_done) {
                let listener = UnixListener::from(file);
                listener.set_nonblocking(true)?;
                self.agent = Some(listener);
            }
            return Ok(self.agent.is_some());
        }
        let Some(session) = self.sessions.get_mut(&id) else {
            return Ok(false);
        };
        let what = match kind {
            "pty-req" if !session.is_started => {
                let name = reader.text()?.to_owned();
                let (columns, rows) = (reader.u32()?, reader.u32()?);
                reader.u64()?;
                let modes = reader.bytes()?.to_vec();
                session.terminal = Some(Terminal {
                    name,
                    columns,
                    rows,
                    modes,
                });
                return Ok(true);
            }
            "env" if !session.is_started => {
                let (name, value) = (reader.text()?, reader.text()?);
                let is_wanted =
                    config::fits_one(self.hello.environment.iter().map(|name| &**name), name);
                if is_wanted && session.environment.len() < MOST_VARIABLES {
                    session
                        .environment
                        .push((name.to_owned(), value.to_owned()));
                }
                return Ok(is_wanted);
            }
            "window-change" => {
                let (columns, rows) = (reader.u32()?, reader.u32()?);
                if let Some(file) = &session.file {
                    modes::set_size(file, columns, rows);
                }
                return Ok(true);
            }
            "signal" => {
                let mut question = Vec::new();
                question.put_u32(id);
                question.put_text(reader.text()?);
                link::send(&self.link.borrow().socket, kind::SIGNAL, &question, &[])?;
                return Ok(true);
            }
            "shell" => What::Shell,
            "exec" => What::Command(reader.text()?.to_owned()),
            "subsystem" => What::Subsystem(reader.text()?.to_owned()),
            _ => return Ok(false),
        };
        if std::mem::replace(&mut session.is_started, true) {
            return Ok(false);
        }
        let request = Request {
            id,
            terminal: session.terminal.take(),
            environment: std::mem::take(&mut session.environment),
            what,
        };
        session.has_terminal = request.terminal.is_some();
        let (is_done, _, files) = self.link.borrow_mut().ask(kind::START, &request.write())?;
        let mut files = files.into_iter();
        let mut relay = Relay::default().keep_open();
        match (is_done, files.next(), files.next(), files.next()) {
            (true, Some(terminal), None, None) if session.has_terminal => {
                never_wait(&terminal)?;
                session.file = Some(terminal.try_clone()?);
                relay = relay
                    .read_from(terminal.try_clone()?, false)
                    .write_to(terminal, false, false);
            }
            (true, Some(input), Some(output), Some(errors)) => {
                for file in [&input, &output, &errors] {
                    never_wait(file)?;
                }
                relay = relay
                    .write_to(input, false, false)
                    .read_from(output, false)
                    .read_from(errors, true);
            }
            _ => return Ok(false),
        }
        self.relays.0.insert(id, relay);
        Ok(true)
    }

    fn global(&mut self, kind: &str, mut reader: Reader) -> Result<Option<Vec<u8>>> {
        match kind {
            "tcpip-forward" => {
                let (address, port) = (reader.text()?.to_owned(), reader.u32()?);
                let mut question = Vec::new();
                question.put_text(&address);
                question.put_u32(port);
                let (is_done, data, files) = self.link.borrow_mut().ask(kind::LISTEN, &question)?;
                let Some(file) = files.into_iter().next().filter(|_| is_done) else {
                    return Ok(None);
                };
                let listener = TcpListener::from(file);
                listener.set_nonblocking(true)?;
                let own = Reader(&data).u32()?;
                self.listeners.push((listener, address, own));
                Ok(Some(if port == 0 { data } else { Vec::new() }))
            }
            "cancel-tcpip-forward" => {
                let (address, port) = (reader.text()?, reader.u32()?);
                let before = self.listeners.len();
                self.listeners
                    .retain(|(_, own, own_port)| own != address || *own_port != port);
                Ok((self.listeners.len() < before).then(Vec::new))
            }
            _ => Ok(None),
        }
    }
}

trait IntoError {
    fn into_error(self) -> Error;
}

impl IntoError for ErrorKind {
    fn into_error(self) -> Error {
        Error::Io(self.into())
    }
}
