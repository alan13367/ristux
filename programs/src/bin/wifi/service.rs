//! `wifi serve`: has the radio, and joins networks for the people at the computer.
//!
//! What strangers send through the air is read here, and not in the kernel. So the service opens the
//! radio and its socket as root, and then becomes a user without rights. `ristux-wifi` has the logic,
//! and `docs/drivers.md` the design.

use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

use ristux_programs::{accounts::Account, describe, peer::Peer};
use ristux_wifi::{
    ask::{Access, Entry, Refusal, SOCKET, Stage, Status},
    saved::{self, Saved, unescaped},
    station::{self, State, Station},
};
use ristux_wireless::{
    Security,
    control::{Event, LONGEST},
};

use crate::keeper::Keeper;

const DEVICE: &str = "/dev/wifi";
const USER: &str = "wifi";
const MOST_CLIENTS: usize = 64;
/// The longest request.
const MOST_INPUT: usize = 1024;

/// What a program waits for.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Wish {
    /// It has not said it yet.
    Nothing,
    Search,
    Join,
    /// Every change.
    Watch,
}

struct Client {
    stream: UnixStream,
    may_change: bool,
    input: Vec<u8>,
    wish: Wish,
    is_done: bool,
}

struct Service {
    device: File,
    station: Station,
    keeper: Keeper,
    clients: Vec<Client>,
    begin: Instant,
    /// What the watching programs know already.
    told: String,
}

pub fn run() -> io::Result<ExitCode> {
    let Some(account) = Account::by_name(USER) else {
        eprintln!("wifi: there is no user '{USER}', so there is no service");
        // The unit says that this is not to be tried again.
        return Ok(ExitCode::from(78));
    };
    let mut options = OpenOptions::new();
    options.read(true).write(true).custom_flags(libc::O_NONBLOCK);
    let device = options.open(DEVICE)?;
    let saved = Saved::read(Path::new(saved::FILE)).unwrap_or_else(|err| {
        eprintln!("wifi: {}: {}", saved::FILE, describe(&err));
        Saved::default()
    });
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET)?;
    listener.set_nonblocking(true)?;
    // Everybody may ask what is there.
    fs::set_permissions(SOCKET, Permissions::from_mode(0o666))?;
    let keeper = Keeper::start()?;
    account.become_it()?;

    let mut service = Service {
        device,
        station: Station::new(saved, random),
        keeper,
        clients: Vec::new(),
        begin: Instant::now(),
        told: String::new(),
    };
    loop {
        service.send_requests()?;
        service.tell();
        service.clients.retain(|client| !client.is_done);
        service.wait(listener.as_raw_fd());
        service.read_events()?;
        let now = service.begin.elapsed();
        service.station.tick(now);
        service.accept(&listener);
        service.read_clients();
    }
}

fn random() -> [u8; 32] {
    let mut number = [0; 32];
    let result = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut number));
    // A number that others can guess would give them the keys.
    result.expect("the kernel has random numbers");
    number
}

/// Files that are ready to be read, or anything after this time.
fn wait_for(files: &[RawFd], limit: Option<Duration>) {
    let mut files: Vec<libc::pollfd> = files
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let limit = limit.map_or(-1, |limit| {
        i32::try_from(limit.as_millis().saturating_add(1)).unwrap_or(i32::MAX)
    });
    // SAFETY: The list is valid during the call.
    unsafe { libc::poll(files.as_mut_ptr(), files.len() as libc::nfds_t, limit) };
}

impl Service {
    fn wait(&self, listener: RawFd) {
        let mut files = vec![self.device.as_raw_fd(), listener];
        files.extend(self.clients.iter().map(|client| client.stream.as_raw_fd()));
        let deadline = self.station.deadline();
        let limit = deadline.map(|deadline| deadline.saturating_sub(self.begin.elapsed()));
        wait_for(&files, limit);
    }

    fn send_requests(&mut self) -> io::Result<()> {
        for request in self.station.take_requests() {
            loop {
                match self.device.write(&request.to_bytes()) {
                    Ok(_) => break,
                    // The thread of the radio is behind.
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(())
    }

    fn read_events(&mut self) -> io::Result<()> {
        let mut bytes = [0; LONGEST];
        loop {
            match self.device.read(&mut bytes) {
                Ok(count) => {
                    if let Some(event) = Event::parse(&bytes[..count]) {
                        let before = self.station.state().clone();
                        self.station.receive(event, self.begin.elapsed());
                        self.note(&before);
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Writes into the log what changes. Names of networks stay out of it, because they tell
    /// where somebody was.
    fn note(&self, before: &State) {
        let state = self.station.state();
        match (before, state) {
            (State::Joined(_), State::Joined(_)) => {}
            (_, State::Joined(_)) => println!("Joined a network."),
            (State::Joined(_), _) => println!("Left the network."),
            (before, State::Broken(reason)) if before != state => println!("The radio: {reason}."),
            _ => {}
        }
    }

    fn accept(&mut self, listener: &UnixListener) {
        while let Ok((stream, _)) = listener.accept() {
            let is_ready = stream.set_nonblocking(true).is_ok();
            if self.clients.len() >= MOST_CLIENTS || !is_ready {
                continue;
            }
            self.clients.push(Client {
                may_change: Peer::of(&stream).is_some_and(|peer| peer.is_here()),
                stream,
                input: Vec::new(),
                wish: Wish::Nothing,
                is_done: false,
            });
        }
    }

    fn read_clients(&mut self) {
        for index in 0..self.clients.len() {
            let Some(line) = self.clients[index].read_line() else {
                continue;
            };
            let may_change = self.clients[index].may_change;
            match self.answer(&line, may_change) {
                Ok((text, wish)) => {
                    let client = &mut self.clients[index];
                    client.wish = wish;
                    client.say(&text);
                    client.is_done |= wish == Wish::Nothing;
                }
                Err(refusal) => self.clients[index].refuse(&refusal),
            }
        }
    }

    fn answer(&mut self, line: &str, may_change: bool) -> Result<(String, Wish), Refusal> {
        let now = self.begin.elapsed();
        let fields: Vec<&str> = line.split('\t').collect();
        let has_radio = self.station.has_radio();
        match fields[..] {
            ["status"] => return Ok((self.status().to_line() + "\n", Wish::Nothing)),
            ["list"] => return Ok((self.list(), Wish::Nothing)),
            ["search"] if has_radio => {
                self.station.search(now);
                return Ok((String::new(), Wish::Search));
            }
            ["search"] => return Ok((String::new(), Wish::Nothing)),
            ["watch"] => return Ok((self.status().to_line() + "\n", Wish::Watch)),
            _ => {}
        }
        if !may_change {
            return Err(Refusal::NotAllowed);
        }
        match fields[..] {
            ["join", name, password, hidden] => {
                if !has_radio {
                    return Err(Refusal::NoRadio);
                }
                let name = unescaped(name).ok_or(Refusal::Unknown)?;
                // Without a password, the one that is known counts.
                let old = self.station.saved.find(&name).cloned();
                let known = match old {
                    Some(old) if password.is_empty() => old,
                    _ => {
                        let password = (!password.is_empty()).then_some(password);
                        station::known(&name, password, hidden == "1")
                            .ok_or(Refusal::BadPassword)?
                    }
                };
                self.tell();
                // Only one program can wait for it.
                for client in &mut self.clients {
                    if client.wish == Wish::Join {
                        client.refuse(&Refusal::Problem(station::Problem::Lost));
                    }
                }
                self.station.join(known, now);
                return Ok((String::new(), Wish::Join));
            }
            ["leave"] => self.station.disconnect(),
            ["forget", name] => {
                let name = unescaped(name).ok_or(Refusal::Unknown)?;
                if !self.station.forget(&name) {
                    return Err(Refusal::Problem(station::Problem::NotFound));
                }
                self.save();
            }
            ["on"] => {
                self.station.turn_on(true);
                self.save();
            }
            ["off"] => {
                self.station.turn_on(false);
                self.save();
            }
            _ => return Err(Refusal::Unknown),
        }
        Ok(("ok\n".to_owned(), Wish::Nothing))
    }

    fn save(&mut self) {
        if let Err(err) = self.keeper.save(&self.station.saved) {
            eprintln!("wifi: {}: {}", saved::FILE, describe(&err));
        }
    }

    /// Tells the programs that wait what has happened.
    fn tell(&mut self) {
        let results = self.station.take_results();
        for result in results {
            if result.is_ok() {
                self.save();
            }
            let waiting = self.clients.iter_mut().find(|client| client.wish == Wish::Join);
            if let Some(client) = waiting {
                match result {
                    Ok(()) => client.say("ok\n"),
                    Err(problem) => client.refuse(&Refusal::Problem(problem)),
                }
                client.wish = Wish::Nothing;
                client.is_done = true;
            }
        }
        if !self.station.is_searching() {
            let list = self.list();
            for client in &mut self.clients {
                if client.wish == Wish::Search {
                    client.say(&list);
                    client.is_done = true;
                }
            }
        }
        let line = self.status().to_line() + "\n";
        if line != self.told {
            for client in &mut self.clients {
                if client.wish == Wish::Watch {
                    client.say(&line);
                }
            }
            self.told = line;
        }
    }

    fn status(&self) -> Status {
        let (stage, name, problem) = match self.station.state() {
            State::Off => (Stage::Off, None, ""),
            State::Broken(reason) => (Stage::Broken, None, reason.as_str()),
            State::Free => (Stage::Free, None, ""),
            State::Joining(name) => (Stage::Joining, Some(name), ""),
            State::Joined(name) => (Stage::Joined, Some(name), ""),
        };
        let joined = self.station.joined();
        Status {
            stage,
            name: name.cloned().unwrap_or_default(),
            problem: problem.to_owned(),
            signal: joined.map_or(0, |network| network.signal),
            channel: joined.map_or(0, |network| network.channel.number),
            country: String::from_utf8_lossy(&self.station.country()).into_owned(),
            is_searching: self.station.is_searching(),
        }
    }

    fn list(&self) -> String {
        let joined = self.station.joined();
        let networks = self.station.networks().into_iter();
        let lines = networks.map(|network| {
            let entry = Entry {
                name: network.name.clone(),
                signal: network.signal,
                channel: network.channel.number,
                access: match &network.security {
                    Security::Open => Access::Open,
                    security if security.takes_password() => Access::Password,
                    _ => Access::Unsupported,
                },
                is_known: self.station.saved.find(&network.name).is_some(),
                is_joined: joined.is_some_and(|joined| joined.name == network.name),
            };
            entry.to_line() + "\n"
        });
        lines.collect()
    }
}

impl Client {
    /// The request, once all of it is there.
    fn read_line(&mut self) -> Option<String> {
        let mut bytes = [0; 512];
        loop {
            match self.stream.read(&mut bytes) {
                Ok(0) => {
                    self.is_done = true;
                    return None;
                }
                Ok(count) => self.input.extend_from_slice(&bytes[..count]),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => {
                    self.is_done = true;
                    return None;
                }
            }
            if self.input.len() > MOST_INPUT {
                self.is_done = true;
                return None;
            }
        }
        let end = self.input.iter().position(|byte| *byte == b'\n')?;
        // One request for each connection.
        if self.wish != Wish::Nothing {
            return None;
        }
        let line = String::from_utf8(self.input.drain(..=end).collect()).ok()?;
        Some(line.trim_end_matches('\n').to_owned())
    }

    /// Whoever does not read what comes is left out.
    fn say(&mut self, text: &str) {
        if self.stream.write_all(text.as_bytes()).is_err() {
            self.is_done = true;
        }
    }

    fn refuse(&mut self, refusal: &Refusal) {
        self.say(&format!("error\t{}\n", refusal.to_word()));
        self.wish = Wish::Nothing;
        self.is_done = true;
    }
}
