//! What happens after the login: a program at the other side, and forwarded connections.

use std::{
    collections::HashMap,
    env,
    io::{self, ErrorKind, IsTerminal, Read, Write},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    os::fd::{AsFd, AsRawFd, OwnedFd, RawFd},
    os::unix::net::UnixStream,
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};

use ristux_programs::{describe, signals, terminal};
use ristux_ssh::{
    config,
    connection::{CONNECT_FAILED, Connection, Event, UNKNOWN_KIND},
    modes,
    relay::{IN, OUT, Polls, Relay, Relays, never_wait},
    wire::{Error, Put, Reader, Result},
};

use crate::{
    login::Wire,
    options::{Forward, Options, WantsTerminal},
};

/// Where the handler of signals writes to.
static SIGNALS: AtomicI32 = AtomicI32::new(-1);

extern "C" fn note(signal: libc::c_int) {
    let byte = signal as u8;
    // SAFETY: `write` is allowed in handlers, and the byte is valid.
    unsafe { libc::write(SIGNALS.load(Ordering::Relaxed), (&raw const byte).cast(), 1) };
}

/// The settings of the terminal, which come back at the end.
struct Raw(libc::termios);

impl Raw {
    fn new() -> Option<Self> {
        let old = modes::settings(&io::stdin())?;
        let mut new = old;
        // SAFETY: The structures are valid during the calls.
        unsafe {
            libc::cfmakeraw(&mut new);
            (libc::tcsetattr(0, libc::TCSADRAIN, &new) == 0).then_some(Self(old))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // SAFETY: The structure is valid.
        unsafe { libc::tcsetattr(0, libc::TCSADRAIN, &self.0) };
    }
}

/// Finds `~.` at the start of a line, which ends a connection that hangs.
struct Escapes {
    letter: Option<u8>,
    is_new_line: bool,
    has_letter: bool,
    ends: bool,
    asks_for_help: bool,
}

impl Escapes {
    fn filter(&mut self, data: &mut Vec<u8>) {
        let Some(letter) = self.letter else {
            return;
        };
        let mut out = Vec::with_capacity(data.len());
        for byte in data.drain(..) {
            if std::mem::take(&mut self.has_letter) {
                match byte {
                    b'.' => self.ends = true,
                    b'?' => self.asks_for_help = true,
                    _ if byte == letter => out.push(letter),
                    _ => out.extend([letter, byte]),
                }
                self.is_new_line = byte == b'\r' || byte == b'\n' || byte == b'?';
            } else if self.is_new_line && byte == letter {
                self.has_letter = true;
            } else {
                self.is_new_line = byte == b'\r' || byte == b'\n';
                out.push(byte);
            }
        }
        *data = out;
    }
}

/// A program that still has to say with SOCKS where it wants to go.
struct Asking {
    stream: TcpStream,
    data: Vec<u8>,
    has_greeted: bool,
}

enum Asked {
    NotYet,
    Wrong,
    /// Where to, and what the program wants to hear when it works.
    To(String, u16, Vec<u8>),
}

impl Asking {
    fn go_on(&mut self) -> Asked {
        let mut buffer = [0; 512];
        match self.stream.read(&mut buffer) {
            Ok(0) => return Asked::Wrong,
            Ok(count) => self.data.extend(&buffer[..count]),
            Err(err) if err.kind() == ErrorKind::WouldBlock => return Asked::NotYet,
            Err(_) => return Asked::Wrong,
        }
        if self.data.len() > 1024 {
            return Asked::Wrong;
        }
        if self.data[0] == 5 && !self.has_greeted {
            let Some(count) = self.data.get(1).map(|count| usize::from(*count)) else {
                return Asked::NotYet;
            };
            if self.data.len() < 2 + count {
                return Asked::NotYet;
            }
            if !self.data[2..2 + count].contains(&0) || self.stream.write_all(&[5, 0]).is_err() {
                return Asked::Wrong;
            }
            self.has_greeted = true;
            self.data.drain(..2 + count);
        }
        match self.data.first() {
            None => Asked::NotYet,
            Some(4) => parse_socks4(&self.data),
            Some(5) => parse_socks5(&self.data),
            Some(_) => Asked::Wrong,
        }
    }
}

fn parse_socks4(data: &[u8]) -> Asked {
    let [_, command, p1, p2, address @ ..] = data else {
        return Asked::NotYet;
    };
    let Some(([a, b, c, d], rest)) = address.split_first_chunk() else {
        return Asked::NotYet;
    };
    let mut texts = rest
        .split_inclusive(|byte| *byte == 0)
        .filter_map(|text| text.strip_suffix(&[0]));
    if *command != 1 {
        return Asked::Wrong;
    }
    let Some(_user) = texts.next() else {
        return Asked::NotYet;
    };
    let host = match (a, b, c, d) {
        // The name comes at the end.
        (0, 0, 0, 1..) => match texts.next() {
            Some(name) => String::from_utf8_lossy(name).into_owned(),
            None => return Asked::NotYet,
        },
        _ => format!("{a}.{b}.{c}.{d}"),
    };
    Asked::To(
        host,
        u16::from_be_bytes([*p1, *p2]),
        vec![0, 90, 0, 0, 0, 0, 0, 0],
    )
}

fn parse_socks5(data: &[u8]) -> Asked {
    let [_, command, _, kind, rest @ ..] = data else {
        return Asked::NotYet;
    };
    if *command != 1 {
        return Asked::Wrong;
    }
    let (skip, len) = match kind {
        1 => (0, 4),
        3 => match rest.first() {
            Some(len) => (1, usize::from(*len)),
            None => return Asked::NotYet,
        },
        4 => (0, 16),
        _ => return Asked::Wrong,
    };
    let Some(rest) = rest.get(skip..).filter(|rest| rest.len() >= len + 2) else {
        return Asked::NotYet;
    };
    let (address, port) = rest.split_at(len);
    let host = match (kind, <[u8; 16]>::try_from(address)) {
        (1, _) => address
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join("."),
        (4, Ok(address)) => std::net::Ipv6Addr::from(address).to_string(),
        _ => String::from_utf8_lossy(address).into_owned(),
    };
    Asked::To(
        host,
        u16::from_be_bytes([port[0], port[1]]),
        vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
    )
}

struct Client<'a> {
    options: &'a Options,
    socket: std::fs::File,
    connection: Connection,
    relays: Relays,
    listeners: Vec<(TcpListener, Forward)>,
    asking: Vec<Asking>,
    /// What to say to a program when its connection is open.
    greetings: HashMap<u32, Vec<u8>>,
    /// The channel of the program, or of `-W`.
    main: Option<u32>,
    is_direct: bool,
    /// Requests for the program that were not answered yet.
    unanswered: Vec<&'static str>,
    has_terminal: bool,
    raw: Option<Raw>,
    status: Option<u8>,
    is_over: bool,
    /// How many places the server has not answered for yet.
    asked_forwards: usize,
}

fn copy_of(file: &impl AsFd) -> io::Result<OwnedFd> {
    file.as_fd().try_clone_to_owned()
}

/// Goes on in the background. There is only one thread.
fn go_back() -> io::Result<()> {
    // SAFETY: These are system calls, and no other thread could hold a lock.
    unsafe {
        match libc::fork() {
            0 => {}
            process if process > 0 => libc::_exit(0),
            _ => return Err(io::Error::last_os_error()),
        }
        libc::setsid();
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        for file in 0..3 {
            // Errors can still be seen if they go to a file.
            if file < 2 || io::stderr().is_terminal() {
                libc::dup2(null, file);
            }
        }
    }
    Ok(())
}

/// Runs everything, and gives the status for the end.
pub fn run(options: &Options, wire: Wire) -> Result<u8> {
    let wants = match options.terminal {
        WantsTerminal::No => false,
        WantsTerminal::Auto => {
            options.command.is_none() && io::stdin().is_terminal() && !options.no_input
        }
        WantsTerminal::Yes => io::stdin().is_terminal(),
        WantsTerminal::Force => true,
    };
    if options.terminal == WantsTerminal::Yes && !wants {
        eprintln!("Pseudo-terminal will not be allocated because stdin is not a terminal.");
    }
    let mut client = Client {
        options,
        socket: wire.socket,
        connection: Connection::new(wire.transport),
        relays: Relays::default(),
        listeners: Vec::new(),
        asking: Vec::new(),
        greetings: HashMap::new(),
        main: None,
        is_direct: options.direct.is_some(),
        unanswered: Vec::new(),
        has_terminal: wants && options.direct.is_none() && !options.no_command,
        raw: None,
        status: None,
        is_over: false,
        asked_forwards: 0,
    };
    client.start()?;
    if options.goes_back {
        go_back()?;
    }
    let result = client.talk();
    // Before anything else is said
    client.raw = None;
    if client.has_terminal && !options.is_quiet && client.is_over {
        eprintln!("Connection to {} closed.", options.host);
    }
    result
}

impl Client<'_> {
    fn start(&mut self) -> Result<()> {
        for forward in &self.options.local {
            let address = forward.address.as_deref();
            let address = match address {
                None if !self.options.others_can_use => "127.0.0.1",
                None | Some("" | "*") => "0.0.0.0",
                Some(address) => address,
            };
            let listener = TcpListener::bind((address, forward.port)).and_then(|listener| {
                listener.set_nonblocking(true)?;
                Ok(listener)
            });
            match listener {
                Ok(listener) => self.listeners.push((listener, forward.clone())),
                Err(err) => {
                    eprintln!("bind [{address}]:{}: {}", forward.port, describe(&err));
                    eprintln!(
                        "channel_setup_fwd_listener_tcpip: cannot listen to port: {}",
                        forward.port
                    );
                    if self.options.needs_forwards {
                        return Err(Error::Refused("Could not request local forwarding.".into()));
                    }
                }
            }
        }
        for forward in &self.options.remote {
            let mut data = Vec::new();
            data.put_text(forward.address.as_deref().unwrap_or("localhost"));
            data.put_u32(forward.port.into());
            self.connection
                .global_request("tcpip-forward", true, &data)?;
            self.asked_forwards += 1;
        }
        if let Some((host, port)) = &self.options.direct {
            self.main = Some(self.open_direct(host, *port, None)?);
        } else if !self.options.no_command {
            self.main = Some(self.connection.open("session", &[])?);
        }
        Ok(())
    }

    fn open_direct(&mut self, host: &str, port: u16, from: Option<&TcpStream>) -> Result<u32> {
        let from = from.and_then(|stream| stream.peer_addr().ok());
        let mut data = Vec::new();
        data.put_text(host);
        data.put_u32(port.into());
        data.put_text(&from.map_or("127.0.0.1".into(), |from| from.ip().to_string()));
        data.put_u32(from.map_or(65535, |from| from.port()).into());
        self.connection.open("direct-tcpip", &data)
    }

    /// Asks for the program, when there is a channel for it.
    fn start_program(&mut self, id: u32) -> Result<()> {
        let connection = &mut self.connection;
        if self.options.forwarded_agent.is_some() {
            connection.request(id, "auth-agent-req@openssh.com", false, &[])?;
        }
        if self.has_terminal {
            let (rows, columns) = terminal::size(0).unwrap_or((24, 80));
            let mut data = Vec::new();
            data.put_text(&env::var("TERM").unwrap_or_else(|_| "dumb".into()));
            data.put_u32(columns as u32);
            data.put_u32(rows as u32);
            data.put_u64(0);
            let settings = modes::settings(&io::stdin());
            data.put_bytes(&settings.map_or(vec![0], |settings| modes::encode(&settings)));
            connection.request(id, "pty-req", true, &data)?;
            self.unanswered.push("PTY allocation");
        }
        let own = env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        });
        let own = own.filter(|(name, _)| {
            config::fits_one(self.options.sends.iter().map(|name| &**name), name)
        });
        for (name, value) in own.chain(self.options.sets.iter().cloned()) {
            let mut data = Vec::new();
            data.put_text(&name);
            data.put_text(&value);
            connection.request(id, "env", false, &data)?;
        }
        let mut data = Vec::new();
        let (kind, what) = match (&self.options.command, self.options.is_subsystem) {
            (None, _) => ("shell", "shell"),
            (Some(command), true) => {
                data.put_text(command);
                ("subsystem", "subsystem")
            }
            (Some(command), false) => {
                data.put_text(command);
                ("exec", "exec")
            }
        };
        connection.request(id, kind, true, &data)?;
        self.unanswered.push(what);
        self.connect_files(id)?;
        if self.has_terminal {
            self.raw = Raw::new();
        }
        Ok(())
    }

    /// Connects a channel with the input and output of this program.
    fn connect_files(&mut self, id: u32) -> Result<()> {
        let mut relay = Relay::default()
            .write_to(copy_of(&io::stdout())?, false, true)
            .write_to(copy_of(&io::stderr())?, true, true);
        if !self.options.no_input {
            relay = relay.read_from(copy_of(&io::stdin())?, false);
        }
        self.relays.0.insert(id, relay);
        Ok(())
    }

    fn talk(&mut self) -> Result<u8> {
        let (mut signals, writer) = io::pipe()?;
        never_wait(&writer)?;
        SIGNALS.store(writer.as_raw_fd() as RawFd, Ordering::Relaxed);
        for signal in [libc::SIGWINCH, libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            // SAFETY: The handler only does what handlers may do.
            unsafe { libc::signal(signal, note as *const () as libc::sighandler_t) };
        }
        let mut escapes = Escapes {
            letter: self.options.escape.filter(|_| self.has_terminal),
            is_new_line: true,
            has_letter: false,
            ends: false,
            asks_for_help: false,
        };
        let interval = Some(self.options.alive_interval)
            .filter(|time| *time > 0)
            .map(Duration::from_secs);
        let (mut last, mut missed) = (Instant::now(), 0);
        loop {
            while let Some(event) = self.connection.next()? {
                self.handle(event)?;
            }
            if let Some(status) = self.end() {
                let _ = self
                    .connection
                    .transport
                    .disconnect(11, "disconnected by user");
                let _ = self.flush();
                return Ok(status);
            }
            self.flush()?;
            let mut polls = Polls::default();
            polls.add(&self.socket, IN);
            if !self.connection.transport.output().is_empty() {
                polls.add(&self.socket, OUT);
            }
            polls.add(&signals, IN);
            self.listeners
                .iter()
                .for_each(|(listener, _)| polls.add(listener, IN));
            self.asking
                .iter()
                .for_each(|asking| polls.add(&asking.stream, IN));
            self.relays.add_polls(&self.connection, &mut polls);
            polls.wait(
                interval.map(|time| time.saturating_sub(last.elapsed()).as_millis() as u64),
            )?;

            if polls.is_ready(&signals, IN) {
                let mut signal = [0];
                signals.read_exact(&mut signal)?;
                match signal[0].into() {
                    libc::SIGWINCH => self.tell_size()?,
                    signal => return Ok((128 + signal) as u8),
                }
            }
            if polls.is_ready(&self.socket, IN) {
                self.fill()?;
                (last, missed) = (Instant::now(), 0);
            } else if interval.is_some_and(|time| last.elapsed() >= time) {
                if missed >= self.options.alive_count {
                    let host = &self.options.host;
                    return Err(Error::Refused(format!(
                        "Timeout, server {host} not responding."
                    )));
                }
                self.connection
                    .global_request("keepalive@openssh.com", true, &[])?;
                (last, missed) = (Instant::now(), missed + 1);
            }
            self.accept(&polls)?;
            let main = self.main;
            let mut filter = |id: u32, data: &mut Vec<u8>| {
                if Some(id) == main {
                    escapes.filter(data);
                }
            };
            self.relays.run(&mut self.connection, &polls, &mut filter)?;
            self.finish()?;
            if escapes.ends {
                self.raw = None;
                eprintln!("Connection to {} closed.", self.options.host);
                return Ok(255);
            }
            if std::mem::take(&mut escapes.asks_for_help) {
                eprint!(
                    "~?\r\nSupported escape sequences:\r\n ~.   - terminate connection\r\n ~?   - this message\r\n ~~   - send the escape character by typing it twice\r\n(Note that escapes are only recognized immediately after newline.)\r\n"
                );
            }
        }
    }

    /// The status, if everything is done.
    fn end(&mut self) -> Option<u8> {
        let main = self.main?;
        if self.connection.is_open(main) {
            return None;
        }
        // What has arrived must be written first.
        if self
            .relays
            .0
            .get(&main)
            .is_some_and(|relay| !relay.is_written())
        {
            return None;
        }
        // Forwarded connections that others still use keep it open, as with OpenSSH.
        self.relays.0.remove(&main);
        if !self.relays.0.is_empty() {
            return None;
        }
        self.is_over = true;
        Some(self.status.unwrap_or(if self.is_direct { 0 } else { 255 }))
    }

    fn flush(&mut self) -> Result<()> {
        let output = self.connection.transport.output();
        while !output.is_empty() {
            match self.socket.write(output) {
                Ok(count) => drop(output.drain(..count)),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn fill(&mut self) -> Result<()> {
        match self.connection.transport.receive_from(&mut self.socket) {
            Ok(0) => Err(Error::Refused(format!(
                "Connection to {} closed by remote host.",
                self.options.host
            ))),
            Ok(_) => Ok(()),
            Err(err) if [ErrorKind::WouldBlock, ErrorKind::Interrupted].contains(&err.kind()) => {
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    fn tell_size(&mut self) -> Result<()> {
        if let (Some(main), true, Some((rows, columns))) =
            (self.main, self.has_terminal, terminal::size(0))
        {
            let mut data = Vec::new();
            data.put_u32(columns as u32);
            data.put_u32(rows as u32);
            data.put_u64(0);
            self.connection
                .request(main, "window-change", false, &data)?;
        }
        Ok(())
    }

    /// Takes connections of programs here.
    fn accept(&mut self, polls: &Polls) -> Result<()> {
        let mut new = Vec::new();
        for (listener, forward) in self
            .listeners
            .iter()
            .filter(|(listener, _)| polls.is_ready(listener, IN))
        {
            if let Ok((stream, _)) = listener.accept() {
                new.push((stream, forward.to.clone()));
            }
        }
        for (stream, to) in new {
            match to {
                Some((host, port)) => {
                    let id = self.open_direct(&host, port, Some(&stream))?;
                    self.relays.0.insert(id, Relay::of_socket(stream)?);
                }
                None => {
                    stream.set_nonblocking(true)?;
                    self.asking.push(Asking {
                        stream,
                        data: Vec::new(),
                        has_greeted: false,
                    });
                }
            }
        }
        let mut at = 0;
        while at < self.asking.len() {
            if !polls.is_ready(&self.asking[at].stream, IN) {
                at += 1;
                continue;
            }
            match self.asking[at].go_on() {
                Asked::NotYet => at += 1,
                Asked::Wrong => drop(self.asking.swap_remove(at)),
                Asked::To(host, port, greeting) => {
                    let stream = self.asking.swap_remove(at).stream;
                    let id = self.open_direct(&host, port, Some(&stream))?;
                    self.greetings.insert(id, greeting);
                    self.relays.0.insert(id, Relay::of_socket(stream)?);
                }
            }
        }
        Ok(())
    }

    /// Closes forwarded connections that are done.
    fn finish(&mut self) -> Result<()> {
        let main = self.main;
        let is_program = |id: &u32| Some(*id) == main && !self.is_direct;
        let done = self
            .relays
            .0
            .iter()
            .filter(|(id, relay)| !is_program(id) && relay.is_done());
        let done: Vec<_> = done.map(|(id, _)| *id).collect();
        for id in done {
            self.connection.close(id)?;
            self.relays.0.remove(&id);
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Opened(id) => {
                if let Some(greeting) = self.greetings.remove(&id)
                    && let Some(relay) = self.relays.0.get_mut(&id)
                {
                    relay.show(&greeting);
                }
                match self.main == Some(id) {
                    true if self.is_direct => self.connect_files(id)?,
                    true => self.start_program(id)?,
                    false => {}
                }
            }
            Event::OpenFailed(id, why) => {
                if self.main == Some(id) {
                    let what = if self.is_direct {
                        "stdio forwarding failed"
                    } else {
                        "session open failed"
                    };
                    return Err(Error::Refused(format!("{what}: {why}")));
                }
                eprintln!("channel {id}: open failed: connect failed: {why}\r");
                self.relays.0.remove(&id);
                self.greetings.remove(&id);
            }
            Event::Open { id, kind, data } => self.take_connection(id, &kind, &data)?,
            Event::Data(id, is_error, data) => {
                self.relays
                    .receive(&mut self.connection, id, is_error, &data)?;
            }
            Event::Eof(id) => self.relays.end(id),
            Event::Closed(id) => {
                if self.main == Some(id) {
                    if let Some(relay) = self.relays.0.get_mut(&id) {
                        relay.stop_reading_all();
                    }
                } else {
                    self.relays.end(id);
                    if let Some(relay) = self.relays.0.get_mut(&id) {
                        relay.stop_reading_all();
                    }
                }
            }
            Event::Request {
                id,
                kind,
                wants_reply,
                data,
            } => {
                let mut reader = Reader(&data);
                match kind.as_str() {
                    "exit-status" if self.main == Some(id) => {
                        self.status = Some(reader.u32()? as u8)
                    }
                    "exit-signal" if self.main == Some(id) => {
                        let name = reader.text()?;
                        self.status =
                            Some(signals::number(name).map_or(255, |signal| 128 + signal as u8));
                    }
                    "eow@openssh.com" => {
                        if let Some(relay) = self.relays.0.get_mut(&id) {
                            relay.stop_reading_all();
                        }
                    }
                    _ => {}
                }
                if wants_reply {
                    self.connection.reply(id, false)?;
                }
            }
            Event::Reply(id, is_done) if self.main == Some(id) && !self.unanswered.is_empty() => {
                let what = self.unanswered.remove(0);
                if is_done {
                    return Ok(());
                }
                self.raw = None;
                if what != "PTY allocation" {
                    let host = &self.options.host;
                    return Err(Error::Refused(format!("{what} request failed on {host}")));
                }
                eprintln!("PTY allocation request failed on channel {id}");
            }
            Event::Global { wants_reply, .. } => {
                if wants_reply {
                    self.connection.global_reply(None)?;
                }
            }
            Event::GlobalReply(is_done, _) if self.asked_forwards > 0 => {
                let at = self.options.remote.len() - self.asked_forwards;
                self.asked_forwards -= 1;
                if !is_done {
                    let port = self.options.remote[at].port;
                    let text = format!("remote port forwarding failed for listen port {port}");
                    if self.options.needs_forwards {
                        return Err(Error::Refused(format!("Error: {text}")));
                    }
                    eprintln!("Warning: {text}\r");
                }
            }
            Event::Other(_) => self.connection.transport.refuse_last()?,
            Event::Reply(..) | Event::GlobalReply(..) => {}
        }
        Ok(())
    }

    /// Somebody has connected at the other side, to a port that we wanted to get.
    fn take_connection(&mut self, id: u32, kind: &str, data: &[u8]) -> Result<()> {
        if kind == "auth-agent@openssh.com"
            && let Some(path) = &self.options.forwarded_agent
        {
            return match UnixStream::connect(path) {
                Ok(stream) => {
                    self.relays.0.insert(id, Relay::of_socket(stream)?);
                    self.connection.confirm(id)
                }
                Err(err) => self.connection.refuse(id, CONNECT_FAILED, &describe(&err)),
            };
        }
        if kind != "forwarded-tcpip" {
            return self
                .connection
                .refuse(id, UNKNOWN_KIND, "unknown channel type");
        }
        let mut reader = Reader(data);
        let (_, port) = (reader.text()?, reader.u32()?);
        let mut forwards = self.options.remote.iter();
        let forward = forwards.find(|forward| u32::from(forward.port) == port || forward.port == 0);
        let Some((host, port)) = forward.and_then(|forward| forward.to.as_ref()) else {
            return self
                .connection
                .refuse(id, CONNECT_FAILED, "nobody has asked for this");
        };
        let connect = || {
            let address = (host.as_str(), *port).to_socket_addrs()?.next();
            let address = address.ok_or(ErrorKind::NotFound)?;
            TcpStream::connect_timeout(&address, Duration::from_secs(10))
        };
        match connect() {
            Ok(stream) => {
                self.relays.0.insert(id, Relay::of_socket(stream)?);
                self.connection.confirm(id)
            }
            Err(err) => {
                eprintln!("connect_to {host} port {port}: failed.\r");
                self.connection.refuse(id, CONNECT_FAILED, &describe(&err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes() {
        let filter = |parts: &[&str]| {
            let mut escapes = Escapes {
                letter: Some(b'~'),
                is_new_line: true,
                has_letter: false,
                ends: false,
                asks_for_help: false,
            };
            let mut out = Vec::new();
            for part in parts {
                let mut data = part.as_bytes().to_vec();
                escapes.filter(&mut data);
                out.extend(data);
            }
            (String::from_utf8(out).unwrap(), escapes.ends)
        };
        assert_eq!(filter(&["a~.\r"]), ("a~.\r".into(), false));
        assert_eq!(filter(&["ls\r~", "."]), ("ls\r".into(), true));
        assert_eq!(filter(&["~~x~/"]), ("~x~/".into(), false));
        assert_eq!(filter(&["~a"]), ("~a".into(), false));
    }

    #[test]
    fn socks() {
        let place = |asked| match asked {
            Asked::To(host, port, _) => Some((host, port)),
            _ => None,
        };
        let name = b"\x05\x01\x00\x03\x0bexample.org\x00\x50";
        assert_eq!(place(parse_socks5(name)), Some(("example.org".into(), 80)));
        assert!(matches!(parse_socks5(&name[..12]), Asked::NotYet));
        assert_eq!(
            place(parse_socks5(b"\x05\x01\x00\x01\x7f\x00\x00\x01\x1f\x90")),
            Some(("127.0.0.1".into(), 8080))
        );
        assert!(matches!(parse_socks5(b"\x05\x02\x00\x01"), Asked::Wrong));
        assert_eq!(
            place(parse_socks4(b"\x04\x01\x00\x50\x01\x02\x03\x04me\0")),
            Some(("1.2.3.4".into(), 80))
        );
        assert_eq!(
            place(parse_socks4(b"\x04\x01\x00\x50\x00\x00\x00\x01\0a.b\0")),
            Some(("a.b".into(), 80))
        );
        assert!(matches!(
            parse_socks4(b"\x04\x01\x00\x50\x00\x00\x00\x01\0a.b"),
            Asked::NotYet
        ));
    }
}
