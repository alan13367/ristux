//! The process that is root. It trusts the other one with nothing: that one may be in the hands
//! of whoever sent it something evil.

use std::{
    collections::HashMap,
    env,
    fs::{self, DirBuilder},
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt},
            net::{UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use ristux_programs::{accounts::Account, describe, sandbox, signals};
use ristux_ssh::{
    config,
    keys::{PrivateKey, PublicKey},
    link::{self, Message},
    modes,
    relay::{IN, Polls},
    transport::message,
    wire::{Put, Reader, random},
};

use crate::{
    authorized::{self, Rights},
    password,
    settings::{RootLogin, Settings},
};

/// Whose rights the process for the network has: none.
pub const USER: &str = "sshd";

/// What the messages between both are about.
pub mod kind {
    /// The first message of the monitor: the keys of the computer, and what is allowed.
    pub const HELLO: u8 = 0;
    // Questions, each of which gets an `ANSWER`
    pub const SIGN: u8 = 1;
    pub const PASSWORD: u8 = 2;
    pub const KEY_IS_KNOWN: u8 = 3;
    pub const KEY: u8 = 4;
    pub const START: u8 = 5;
    pub const LISTEN: u8 = 6;
    // What has no answer, or a later one
    pub const SIGNAL: u8 = 7;
    pub const CONNECT: u8 = 8;
    /// Like the first ones: a place where programs find the agent of the client.
    pub const AGENT: u8 = 9;
    /// The first byte says whether it is done.
    pub const ANSWER: u8 = 16;
    pub const EXITED: u8 = 17;
    pub const CONNECTED: u8 = 18;
}

const MOST_CONNECTS: usize = 32;
/// After something wrong, so that nobody can try many passwords.
const PAUSE: Duration = Duration::from_secs(1);
const SAFE_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// What `localectl` has set for everybody.
fn system_language() -> Option<String> {
    let text = fs::read_to_string("/etc/locale.conf").ok()?;
    let value = text.lines().find_map(|line| line.strip_prefix("LANG="))?;
    (!value.is_empty() && !value.contains('\0')).then(|| value.to_owned())
}

pub fn account() -> Option<Account> {
    Account::by_name(USER)
}

pub fn load_host_keys(settings: &Settings) -> Result<Vec<PrivateKey>, String> {
    let mut keys = Vec::new();
    for path in &settings.host_keys {
        let load = || {
            let info = fs::metadata(path).map_err(|err| describe(&err))?;
            if info.mode() & 0o077 != 0 {
                return Err("others can read it".to_owned());
            }
            let text = fs::read_to_string(path).map_err(|err| describe(&err))?;
            PrivateKey::parse(&text, None).map_err(|err| format!("{err:?}"))
        };
        match load() {
            Ok(key) => keys.push(key),
            Err(why) => eprintln!("error: Unable to load host key \"{path}\": {why}"),
        }
    }
    if keys.is_empty() {
        return Err("no hostkeys available -- exiting. 'ssh-keygen -A' makes them.".into());
    }
    Ok(keys)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whoever came in.
struct Entered {
    account: Account,
    rights: Rights,
}

/// Where programs reach the agent at the other side. It goes with the connection.
struct AgentSocket(PathBuf);

/// Only root can change something here, so a path stays what it was.
const AGENTS: &str = "/run/sshd-agents";

impl AgentSocket {
    fn new(account: &Account) -> io::Result<(Self, UnixListener)> {
        match DirBuilder::new().mode(0o711).create(AGENTS) {
            Err(err) if err.kind() != io::ErrorKind::AlreadyExists => return Err(err),
            _ => {}
        }
        let bytes: [u8; 8] = random().map_err(|err| io::Error::other(err.to_string()))?;
        let path = Path::new(AGENTS).join(format!("{:016x}", u64::from_ne_bytes(bytes)));
        // SAFETY: This only changes the mask of new files.
        let mask = unsafe { libc::umask(0o177) };
        let listener = UnixListener::bind(&path);
        // SAFETY: As above.
        unsafe { libc::umask(mask) };
        let (listener, own) = (listener?, Self(path));
        std::os::unix::fs::chown(&own.0, Some(account.user), Some(account.group))?;
        Ok((own, listener))
    }
}

impl Drop for AgentSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct Monitor {
    settings: Settings,
    keys: Vec<PrivateKey>,
    link: Arc<Mutex<UnixStream>>,
    from: SocketAddr,
    here: SocketAddr,
    /// What the first signature was for, which names this connection.
    session: Option<Vec<u8>>,
    user: Option<String>,
    failures: u64,
    entered: Option<Entered>,
    /// The programs that run, with the numbers of their channels.
    running: Arc<Mutex<HashMap<u32, u32>>>,
    connects: Arc<Mutex<usize>>,
    agent: Option<AgentSocket>,
}

type Outcome = Result<(bool, Vec<u8>, Vec<OwnedFd>), String>;

fn no(why: impl Into<String>) -> Outcome {
    Ok((false, why.into().into_bytes(), Vec::new()))
}

fn yes(data: Vec<u8>) -> Outcome {
    Ok((true, data, Vec::new()))
}

/// Starts the process that speaks with the network.
fn start_protocol(connection: OwnedFd, link: UnixStream) -> io::Result<Child> {
    let missing = || io::Error::other(format!("there is no user {USER}"));
    let account = account().ok_or_else(missing)?;
    let program = env::current_exe()?;
    let fence = sandbox::Sandbox::new()?;
    fence.limit(sandbox::Limit::Network, 0)?;
    fence.limit(sandbox::Limit::Threads, 1)?;
    fence.limit(sandbox::Limit::Disk, 0)?;
    fence.limit(sandbox::Limit::Memory, 256 << 20)?;
    fence.allow(&program, sandbox::READ | sandbox::RUN, true)?;
    let mut command = Command::new(program);
    command
        .arg("--protocol")
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::from(connection))
        .stdout(Stdio::from(OwnedFd::from(link)));
    account.apply(&mut command);
    // The sandbox ends its programs when it is closed, so this process keeps it.
    let fence = Box::leak(Box::new(fence));
    // SAFETY: This is a system call, which may be made between `fork` and `exec`.
    unsafe { command.pre_exec(|| fence.enter()) };
    command.spawn()
}

pub fn run(settings: Settings) -> Result<(), String> {
    let failed = |err: io::Error| describe(&err);
    let connection = io::stdin().as_fd().try_clone_to_owned().map_err(failed)?;
    let connection = TcpStream::from(connection);
    let (from, here) = (
        connection.peer_addr().map_err(failed)?,
        connection.local_addr().map_err(failed)?,
    );
    let _ = connection.set_nodelay(true);
    let keys = load_host_keys(&settings)?;
    let (link, theirs) = UnixStream::pair().map_err(failed)?;
    let mut protocol = start_protocol(connection.into(), theirs).map_err(failed)?;

    let mut hello = Vec::new();
    hello.put_u32(keys.len() as u32);
    keys.iter()
        .for_each(|key| hello.put_bytes(key.public.blob()));
    let banner = settings.banner.as_deref().and_then(crate::read);
    hello.put_text(&banner.unwrap_or_default());
    hello.put_bool(settings.has_keys);
    hello.put_bool(settings.has_passwords);
    hello.put_u64(settings.alive_interval);
    hello.put_u64(settings.alive_count);
    hello.put_u32(settings.environment.len() as u32);
    settings
        .environment
        .iter()
        .for_each(|name| hello.put_text(name));
    link::send(&link, kind::HELLO, &hello, &[]).map_err(failed)?;

    let monitor = Monitor {
        settings,
        keys,
        link: Arc::new(Mutex::new(link.try_clone().map_err(failed)?)),
        from,
        here,
        session: None,
        user: None,
        failures: 0,
        entered: None,
        running: Arc::default(),
        connects: Arc::default(),
        agent: None,
    };
    let result = monitor.run(&link);
    let _ = protocol.kill();
    let _ = protocol.wait();
    result
}

impl Monitor {
    fn run(mut self, link: &UnixStream) -> Result<(), String> {
        let grace = Some(self.settings.grace).filter(|grace| *grace > 0);
        let deadline = grace.map(|grace| Instant::now() + Duration::from_secs(grace));
        loop {
            if let Some(deadline) = deadline.filter(|_| self.entered.is_none()) {
                let mut polls = Polls::default();
                polls.add(link, IN);
                let left = deadline.saturating_duration_since(Instant::now());
                polls
                    .wait(Some(left.as_millis() as u64))
                    .map_err(|err| describe(&err))?;
                if Instant::now() >= deadline {
                    return Err(format!("Timeout before authentication for {}", self.who()));
                }
                if !polls.is_ready(link, IN) {
                    continue;
                }
            }
            let Ok(message) = link::receive(link) else {
                return Ok(());
            };
            let answer = match self.answer(&message) {
                Ok(answer) => answer,
                Err(why) => return Err(format!("{why} from {}", self.who())),
            };
            let Some((is_done, data, files)) = answer else {
                continue;
            };
            let data = [&[u8::from(is_done)], &data[..]].concat();
            let files: Vec<_> = files.iter().map(AsFd::as_fd).collect();
            if self.send(kind::ANSWER, &data, &files).is_err() {
                return Ok(());
            }
        }
    }

    fn send(&self, kind: u8, data: &[u8], files: &[BorrowedFd]) -> io::Result<()> {
        link::send(&locked(&self.link), kind, data, files)
    }

    fn who(&self) -> String {
        format!("{} port {}", self.from.ip(), self.from.port())
    }

    fn answer(
        &mut self,
        message: &Message,
    ) -> Result<Option<(bool, Vec<u8>, Vec<OwnedFd>)>, String> {
        let mut reader = Reader(&message.data);
        let outcome = match (message.kind, self.entered.is_some()) {
            (kind::SIGN, _) => self.sign(&mut reader),
            (kind::PASSWORD, false) => self.check_password(&mut reader),
            (kind::KEY_IS_KNOWN, false) => self.check_key(&mut reader, false),
            (kind::KEY, false) => self.check_key(&mut reader, true),
            (kind::START, true) => self.start(&mut reader),
            (kind::LISTEN, true) => self.listen(&mut reader),
            (kind::AGENT, true) => self.listen_for_agent(),
            (kind::SIGNAL, true) => return self.signal(&mut reader).map(|()| None),
            (kind::CONNECT, true) => return self.connect(&mut reader).map(|()| None),
            _ => Err("a message that does not belong here came".into()),
        };
        outcome.map(Some)
    }

    // Who it is

    fn sign(&mut self, reader: &mut Reader) -> Outcome {
        let read = |reader: &mut Reader| {
            let key = PublicKey::parse(reader.bytes()?)?;
            Ok::<_, ristux_ssh::wire::Error>((
                key,
                reader.text()?.to_owned(),
                reader.bytes()?.to_vec(),
            ))
        };
        let (key, way, hash) = read(reader).map_err(|err| err.to_string())?;
        // Nothing else than a hash, so that the signature is good for nothing else.
        if hash.len() != 32 {
            return Err("something else than a hash should be signed".into());
        }
        let own = self
            .keys
            .iter()
            .find(|own| own.public == key)
            .ok_or("there is no such key")?;
        let signature = own.sign(&way, &hash).map_err(|err| err.to_string())?;
        self.session.get_or_insert(hash);
        yes(signature)
    }

    /// The account, if it may come in at all.
    fn allowed(&self, name: &str) -> Option<Account> {
        let account = Account::by_name(name)?;
        let host = self.from.ip().to_string();
        let is_listed = |patterns: &[String]| {
            patterns
                .iter()
                .any(|pattern| match pattern.rsplit_once('@') {
                    Some((user, from)) => config::fits(user, name) && config::fits(from, &host),
                    None => config::fits(pattern, name),
                })
        };
        let groups = account.groups();
        let is_in = |names: &[String]| {
            let numbers = names
                .iter()
                .filter_map(|name| ristux_programs::accounts::group(name));
            numbers.into_iter().any(|group| groups.contains(&group))
        };
        let settings = &self.settings;
        let is_allowed = !is_listed(&settings.denied_users)
            && (settings.allowed_users.is_empty() || is_listed(&settings.allowed_users))
            && !is_in(&settings.denied_groups)
            && (settings.allowed_groups.is_empty() || is_in(&settings.allowed_groups))
            && (account.user != 0 || settings.root_login != RootLogin::No);
        is_allowed.then_some(account)
    }

    /// Everything for one connection is about the same user.
    fn user(&mut self, reader: &mut Reader) -> Result<String, String> {
        let user = reader.text().map_err(|err| err.to_string())?.to_owned();
        if user.chars().any(char::is_control) || user.len() > 256 {
            return Err("a strange name of a user came".into());
        }
        if *self.user.get_or_insert_with(|| user.clone()) != user {
            return Err("Change of username is not allowed".into());
        }
        Ok(user)
    }

    fn failed(&mut self, way: &str, user: &str) -> Outcome {
        self.failures += 1;
        let invalid = if Account::by_name(user).is_none() {
            "invalid user "
        } else {
            ""
        };
        eprintln!("Failed {way} for {invalid}{user} from {} ssh2", self.who());
        if self.failures >= self.settings.most_tries {
            return Err("Too many authentication failures".into());
        }
        no("")
    }

    fn enter(&mut self, account: Account, rights: Rights, way: &str) -> Outcome {
        eprintln!("Accepted {way}");
        self.entered = Some(Entered { account, rights });
        // The one that listens counts those who are not in yet.
        let mut notice = io::stdout();
        let _ = notice.write_all(b"+").and_then(|()| notice.flush());
        yes(Vec::new())
    }

    fn check_password(&mut self, reader: &mut Reader) -> Outcome {
        let user = self.user(reader)?;
        let password = reader.text().map_err(|err| err.to_string())?;
        if !self.settings.has_passwords {
            return no("");
        }
        let account = self.allowed(&user);
        let account = account
            .filter(|account| account.user != 0 || self.settings.root_login == RootLogin::Yes);
        let is_right = password::is_right(account.as_ref().map(|account| &*account.name), password);
        match account.filter(|_| is_right) {
            Some(account) => {
                let way = format!("password for {user} from {} ssh2", self.who());
                self.enter(account, Rights::default(), &way)
            }
            None => {
                thread::sleep(PAUSE);
                self.failed("password", &user)
            }
        }
    }

    fn check_key(&mut self, reader: &mut Reader, has_signature: bool) -> Outcome {
        let user = self.user(reader)?;
        if !self.settings.has_keys {
            return no("");
        }
        let wrong = |err: ristux_ssh::wire::Error| err.to_string();
        let way = reader.text().map_err(wrong)?.to_owned();
        let blob = reader.bytes().map_err(wrong)?;
        let found = PublicKey::parse(blob).ok().and_then(|key| {
            let account = self.allowed(&user)?;
            let rights = as_user(&account, || {
                authorized::find(&self.settings, &account, &key)
            })??;
            Some((key, account, rights))
        });
        let Some((key, account, rights)) = found else {
            return self.failed("publickey", &user);
        };
        if !has_signature {
            return yes(Vec::new());
        }
        let session = self
            .session
            .as_ref()
            .ok_or("a key came before there was a session")?;
        let mut signed = Vec::new();
        signed.put_bytes(session);
        signed.push(message::USERAUTH_REQUEST);
        signed.put_text(&user);
        signed.put_text("ssh-connection");
        signed.put_text("publickey");
        signed.put_bool(true);
        signed.put_text(&way);
        signed.put_bytes(blob);
        if key
            .verify(&way, reader.bytes().map_err(wrong)?, &signed)
            .is_err()
        {
            return self.failed("publickey", &user);
        }
        let kind = key.short_kind();
        let way = format!(
            "publickey for {user} from {} ssh2: {kind} {}",
            self.who(),
            key.fingerprint()
        );
        self.enter(account, rights, &way)
    }

    // What they do

    fn start(&mut self, reader: &mut Reader) -> Outcome {
        let request = Request::read(reader).map_err(|err| err.to_string())?;
        let Some(Entered { account, rights }) = &self.entered else {
            return no("");
        };
        let mut running = locked(&self.running);
        if running.len() as u64 >= self.settings.most_sessions || running.contains_key(&request.id)
        {
            return no("too many sessions");
        }
        if request.terminal.is_some() && !(rights.has_terminal && self.settings.allows_terminals) {
            return no("terminals are not allowed");
        }
        let own = match &request.what {
            What::Shell => None,
            What::Command(command) => Some(command.clone()),
            What::Subsystem(name) => {
                let mut known = self.settings.subsystems.iter();
                let command = known
                    .find(|(own, _)| own == name)
                    .map(|(_, command)| command.as_str());
                match (name.as_str(), command) {
                    ("sftp", None | Some("internal-sftp")) => Some("/bin/sftp-server".to_owned()),
                    (_, Some(command)) => Some(command.to_owned()),
                    _ => {
                        eprintln!("subsystem request for {name} failed, subsystem not found");
                        return no("there is no such subsystem");
                    }
                }
            }
        };
        let forced = self
            .settings
            .forced_command
            .as_ref()
            .or(rights.command.as_ref());
        let program = Program {
            account,
            command: forced.or(own.as_ref()),
            original: own.as_ref().filter(|_| forced.is_some()),
            from: self.from,
            here: self.here,
            request: &request,
            agent: self.agent.as_ref().map(|agent| &*agent.0),
        };
        match program.start() {
            Ok((mut child, files)) => {
                running.insert(request.id, child.id());
                let (id, link, running) = (request.id, self.link.clone(), self.running.clone());
                thread::spawn(move || {
                    let status = child.wait();
                    // Its number can belong to another program from now on.
                    locked(&running).remove(&id);
                    let mut data = Vec::new();
                    data.put_u32(id);
                    let status = status.unwrap_or_else(|_| ExitStatusExt::from_raw(255 << 8));
                    data.put_u32(status.code().unwrap_or(0) as u32);
                    let signal = status
                        .signal()
                        .and_then(|signal| signals::NAMES.get(signal as usize - 1));
                    data.put_text(signal.unwrap_or(&""));
                    data.put_bool(status.core_dumped());
                    let _ = link::send(&locked(&link), kind::EXITED, &data, &[]);
                });
                Ok((true, Vec::new(), files))
            }
            Err(err) => {
                eprintln!(
                    "error: cannot start a program for {}: {}",
                    account.name,
                    describe(&err)
                );
                no(describe(&err))
            }
        }
    }

    fn signal(&self, reader: &mut Reader) -> Result<(), String> {
        let mut read = || Ok::<_, ristux_ssh::wire::Error>((reader.u32()?, reader.text()?));
        let (id, name) = read().map_err(|err| err.to_string())?;
        let running = locked(&self.running);
        if let (Some(process), Some(signal)) = (running.get(&id), signals::number(name)) {
            // SAFETY: This is a system call. The program has not been waited for yet, so the
            // number is still that of its group.
            unsafe { libc::kill(-(*process as i32), signal) };
        }
        Ok(())
    }

    fn can_forward(&self) -> bool {
        self.settings.allows_forwarding
            && self
                .entered
                .as_ref()
                .is_some_and(|entered| entered.rights.can_forward)
    }

    /// Makes a connection for the other process, which cannot. This can take long.
    fn connect(&self, reader: &mut Reader) -> Result<(), String> {
        let mut read =
            || Ok::<_, ristux_ssh::wire::Error>((reader.u32()?, reader.text()?, reader.u32()?));
        let (id, host, port) = read().map_err(|err| err.to_string())?;
        let answer = move |link: &Mutex<UnixStream>, result: Result<TcpStream, String>| {
            let mut data = Vec::new();
            data.put_u32(id);
            data.put_text(result.as_ref().err().map_or("", |why| why));
            let files: Vec<_> = result.iter().map(AsFd::as_fd).collect();
            let _ = link::send(&locked(link), kind::CONNECTED, &data, &files);
        };
        if !self.can_forward() {
            answer(&self.link, Err("administratively prohibited".into()));
            return Ok(());
        }
        let mut connects = locked(&self.connects);
        if *connects >= MOST_CONNECTS {
            answer(&self.link, Err("too many connections".into()));
            return Ok(());
        }
        *connects += 1;
        let (link, connects) = (self.link.clone(), self.connects.clone());
        let host = host.to_owned();
        thread::spawn(move || {
            let connect = || {
                let port = u16::try_from(port).map_err(|_| "there is no such port".to_owned())?;
                let mut last = "the name is not known".to_owned();
                for address in (&*host, port)
                    .to_socket_addrs()
                    .map_err(|err| describe(&err))?
                {
                    match TcpStream::connect_timeout(&address, Duration::from_secs(30)) {
                        Ok(stream) => return Ok(stream),
                        Err(err) => last = describe(&err),
                    }
                }
                Err(last)
            };
            answer(&link, connect());
            *locked(&connects) -= 1;
        });
        Ok(())
    }

    fn listen_for_agent(&mut self) -> Outcome {
        let entered = self.entered.as_ref();
        let entered = entered.filter(|it| it.rights.can_use_agent && self.settings.allows_agents);
        let Some(entered) = entered.filter(|_| self.agent.is_none()) else {
            return no("not allowed");
        };
        match AgentSocket::new(&entered.account) {
            Ok((socket, listener)) => {
                self.agent = Some(socket);
                Ok((true, Vec::new(), vec![listener.into()]))
            }
            Err(err) => no(describe(&err)),
        }
    }

    fn listen(&self, reader: &mut Reader) -> Outcome {
        let mut read = || Ok::<_, ristux_ssh::wire::Error>((reader.text()?, reader.u32()?));
        let (address, port) = read().map_err(|err| err.to_string())?;
        let is_root = self
            .entered
            .as_ref()
            .is_some_and(|entered| entered.account.user == 0);
        let port = u16::try_from(port)
            .ok()
            .filter(|port| is_root || *port == 0 || *port >= 1024);
        let Some(port) = port.filter(|_| self.can_forward()) else {
            return no("not allowed");
        };
        let is_open =
            self.settings.is_gateway && !["localhost", "127.0.0.1", "::1"].contains(&address);
        let address = if is_open {
            Ipv4Addr::UNSPECIFIED
        } else {
            Ipv4Addr::LOCALHOST
        };
        let result = TcpListener::bind((IpAddr::V4(address), port));
        match result.and_then(|listener| Ok((listener.local_addr()?.port(), listener))) {
            Ok((port, listener)) => {
                let mut data = Vec::new();
                data.put_u32(port.into());
                Ok((true, data, vec![listener.into()]))
            }
            Err(err) => no(describe(&err)),
        }
    }
}

/// Does something with the rights of a user. This process has only one thread at that time.
fn as_user<T>(account: &Account, work: impl FnOnce() -> T) -> Option<T> {
    // SAFETY: These calls only change the rights of this process.
    let change = |user, group| unsafe { libc::setegid(group) == 0 && libc::seteuid(user) == 0 };
    let is_changed = change(account.user, account.group);
    let result = is_changed.then(work);
    // In the other order, because only root can change the group.
    // SAFETY: As above.
    let is_back = unsafe { libc::seteuid(0) == 0 && libc::setegid(0) == 0 };
    // Something that goes on with half of its rights would be worse than an end.
    assert!(is_back, "cannot get the rights back");
    result
}

pub enum What {
    Shell,
    Command(String),
    Subsystem(String),
}

pub struct Terminal {
    pub name: String,
    pub columns: u32,
    pub rows: u32,
    pub modes: Vec<u8>,
}

/// What a client wants to run.
pub struct Request {
    pub id: u32,
    pub terminal: Option<Terminal>,
    pub environment: Vec<(String, String)>,
    pub what: What,
}

impl Request {
    pub fn write(&self) -> Vec<u8> {
        let mut data = Vec::new();
        data.put_u32(self.id);
        data.put_bool(self.terminal.is_some());
        if let Some(terminal) = &self.terminal {
            data.put_text(&terminal.name);
            data.put_u32(terminal.columns);
            data.put_u32(terminal.rows);
            data.put_bytes(&terminal.modes);
        }
        data.put_u32(self.environment.len() as u32);
        for (name, value) in &self.environment {
            data.put_text(name);
            data.put_text(value);
        }
        let (kind, text) = match &self.what {
            What::Shell => (0, ""),
            What::Command(command) => (1, &**command),
            What::Subsystem(name) => (2, &**name),
        };
        data.push(kind);
        data.put_text(text);
        data
    }

    fn read(reader: &mut Reader) -> ristux_ssh::wire::Result<Self> {
        let id = reader.u32()?;
        let terminal = match reader.bool()? {
            true => Some(Terminal {
                name: reader.text()?.to_owned(),
                columns: reader.u32()?,
                rows: reader.u32()?,
                modes: reader.bytes()?.to_vec(),
            }),
            false => None,
        };
        let mut environment = Vec::new();
        for _ in 0..reader.u32()? {
            environment.push((reader.text()?.to_owned(), reader.text()?.to_owned()));
        }
        let what = match (reader.u8()?, reader.text()?.to_owned()) {
            (0, _) => What::Shell,
            (1, command) => What::Command(command),
            (_, name) => What::Subsystem(name),
        };
        Ok(Self {
            id,
            terminal,
            environment,
            what,
        })
    }
}

struct Program<'a> {
    account: &'a Account,
    command: Option<&'a String>,
    original: Option<&'a String>,
    from: SocketAddr,
    here: SocketAddr,
    request: &'a Request,
    agent: Option<&'a Path>,
}

impl Program<'_> {
    fn start(&self) -> io::Result<(Child, Vec<OwnedFd>)> {
        let account = self.account;
        let shell = Path::new(&account.shell);
        let name = shell.file_name().unwrap_or_default().to_string_lossy();
        let mut command = Command::new(shell);
        match self.command {
            Some(text) => command.arg0(&*name).arg("-c").arg(text),
            // The hyphen says that it is the first shell.
            None => command.arg0(format!("-{name}")),
        };
        let nul = |text: &str| text.contains('\0');
        command.env_clear();
        // Unless the other side says something else.
        if let Some(language) = system_language() {
            command.env("LANG", language);
        }
        let environment = self.request.environment.iter();
        for (name, value) in
            environment.filter(|(name, value)| !nul(name) && !nul(value) && !name.contains('='))
        {
            command.env(name, value);
        }
        let (from, here) = (self.from, self.here);
        command
            .env("PATH", SAFE_PATH)
            .env("USER", &account.name)
            .env("LOGNAME", &account.name)
            .env("HOME", &account.home)
            .env("SHELL", &account.shell)
            .env(
                "SSH_CLIENT",
                format!("{} {} {}", from.ip(), from.port(), here.port()),
            )
            .env(
                "SSH_CONNECTION",
                format!(
                    "{} {} {} {}",
                    from.ip(),
                    from.port(),
                    here.ip(),
                    here.port()
                ),
            );
        if let Some(agent) = self.agent {
            command.env("SSH_AUTH_SOCK", agent);
        }
        if let Some(original) = self.original.filter(|original| !nul(original)) {
            command.env("SSH_ORIGINAL_COMMAND", original);
        }
        let mut files = Vec::new();
        let has_terminal = self.request.terminal.is_some();
        if let Some(terminal) = &self.request.terminal {
            let (ours, theirs, path) = ristux_pty::open()?;
            std::os::unix::fs::fchown(&theirs, Some(account.user), Some(account.group))?;
            modes::apply(&theirs, &terminal.modes);
            modes::set_size(&theirs, terminal.columns, terminal.rows);
            if !nul(&terminal.name) {
                command.env("TERM", &terminal.name);
            }
            command.env("SSH_TTY", path);
            command
                .stdin(theirs.try_clone()?)
                .stdout(theirs.try_clone()?)
                .stderr(theirs);
            files.push(ours.into());
        } else {
            let (theirs, ours) = io::pipe()?;
            command.stdin(theirs);
            files.push(ours.into());
            for is_error in [false, true] {
                let (ours, theirs) = io::pipe()?;
                if is_error {
                    command.stderr(theirs);
                } else {
                    command.stdout(theirs);
                }
                files.push(ours.into());
            }
        }
        account.apply(&mut command);
        let home = std::ffi::CString::new(account.home.as_str())?;
        // SAFETY: These are system calls, which may be made between `fork` and `exec`.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || has_terminal && libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                if libc::chdir(home.as_ptr()) < 0 {
                    libc::chdir(c"/".as_ptr());
                }
                Ok(())
            });
        }
        Ok((command.spawn()?, files))
    }
}
