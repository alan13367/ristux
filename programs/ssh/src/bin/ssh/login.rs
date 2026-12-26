//! Finds the computer, checks that it is the right one, and says who the user is.

use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Write},
    net::{IpAddr, TcpStream, ToSocketAddrs},
    os::{fd::OwnedFd, unix::fs::MetadataExt, unix::net::UnixStream},
    path::Path,
    process::Command,
    rc::Rc,
    time::Duration,
};

use ristux_programs::describe;
use ristux_ssh::{
    agent::Agent,
    keys::{BadFile, PrivateKey, PublicKey},
    known,
    prompt::ask,
    relay::{IN, OUT, Polls, never_wait},
    transport::{Check, Side, Transport, message as msg},
    wire::{Error, Put, Reader, Result, forget},
};

use crate::options::{Options, Trust};

/// The connection to the server, or to a program that leads there.
pub struct Wire {
    pub socket: File,
    pub transport: Transport,
}

fn connect(options: &Options) -> std::result::Result<TcpStream, String> {
    let place = (options.host.as_str(), options.port);
    let addresses = place.to_socket_addrs();
    let unknown = |_| {
        format!(
            "Could not resolve hostname {}: Name or service not known",
            options.host
        )
    };
    let addresses: Vec<_> = addresses
        .map_err(unknown)?
        .filter(|address| {
            options
                .wants_v6
                .is_none_or(|is_v6| is_v6 == address.is_ipv6())
        })
        .collect();
    let mut last = format!(
        "Could not resolve hostname {}: Name or service not known",
        options.host
    );
    for attempt in 0..options.connect_tries {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        for address in &addresses {
            if options.verbose > 0 {
                eprintln!(
                    "debug1: Connecting to {} [{}] port {}.",
                    options.host,
                    address.ip(),
                    options.port
                );
            }
            let result = match options.connect_timeout {
                Some(time) => TcpStream::connect_timeout(address, Duration::from_secs(time)),
                None => TcpStream::connect(address),
            };
            match result {
                Ok(stream) => return Ok(stream),
                Err(err) => {
                    let why = match err.kind() {
                        io::ErrorKind::TimedOut => "Connection timed out".to_owned(),
                        _ => describe(&err),
                    };
                    last = format!(
                        "connect to host {} port {}: {why}",
                        options.host, options.port
                    );
                }
            }
        }
    }
    Err(last)
}

fn start_proxy(command: &str) -> io::Result<OwnedFd> {
    let (ours, theirs) = UnixStream::pair()?;
    let theirs = OwnedFd::from(theirs);
    Command::new("sh")
        .args(["-c", &format!("exec {command}")])
        .stdin(theirs.try_clone()?)
        .stdout(theirs)
        .spawn()?;
    Ok(ours.into())
}

/// Decides about the key of a server.
fn check_for(
    options: &Options,
    address: Option<IpAddr>,
    forbids_passwords: Rc<Cell<bool>>,
) -> Check {
    let name = options.key_name.clone();
    let shown = name.unwrap_or_else(|| known::name_of(&options.host, options.port));
    let (trust, own_files) = (options.trust, options.known_files.clone());
    let (never_asks, hides, is_quiet) = (options.never_asks, options.hides_names, options.is_quiet);
    let mut files = own_files.clone();
    files.push("/etc/ssh/ssh_known_hosts".into());
    let failed = || Error::Refused("Host key verification failed.".into());
    Box::new(move |key: &PublicKey| {
        let entries = known::find(&files, &shown);
        let kind = key.short_kind();
        if entries
            .iter()
            .any(|entry| entry.is_revoked && entry.key == *key)
        {
            eprintln!("WARNING: the {kind} host key of {shown} is marked as revoked.");
            return Err(failed());
        }
        if entries
            .iter()
            .any(|entry| !entry.is_revoked && entry.key == *key)
        {
            return Ok(());
        }
        let fingerprint = key.fingerprint();
        // Another kind of key is only a key that is not known yet.
        let changed = entries
            .iter()
            .find(|entry| !entry.is_revoked && entry.key.kind() == key.kind());
        if let Some(entry) = changed {
            let line = "@".repeat(59);
            eprintln!(
                "{line}\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n{line}"
            );
            eprintln!("IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!");
            eprintln!(
                "Someone could be eavesdropping on you right now (man-in-the-middle attack)!"
            );
            eprintln!("It is also possible that a host key has just been changed.");
            eprintln!(
                "The fingerprint for the {kind} key sent by the remote host is\n{fingerprint}."
            );
            eprintln!("Please contact your system administrator.");
            eprintln!(
                "Offending {kind} key in {}:{}",
                entry.path.display(),
                entry.line
            );
            eprintln!(
                "  remove with:\n  ssh-keygen -f '{}' -R '{shown}'",
                entry.path.display()
            );
            if trust != Trust::All {
                return Err(failed());
            }
            eprintln!("Password authentication is disabled to avoid man-in-the-middle attacks.");
            forbids_passwords.set(true);
            return Ok(());
        }
        match trust {
            Trust::Known => {
                eprintln!(
                    "No {kind} host key is known for {shown} and you have requested strict checking."
                );
                return Err(failed());
            }
            Trust::Ask => {
                let place = address.map_or(String::new(), |address| format!(" ({address})"));
                let mut question = format!(
                    "The authenticity of host '{shown}{place}' can't be established.\n\
                     {kind} key fingerprint is {fingerprint}.\n\
                     This key is not known by any other names.\n\
                     Are you sure you want to continue connecting (yes/no/[fingerprint])? "
                );
                loop {
                    let answer = if never_asks {
                        None
                    } else {
                        ask(&question, true)
                    };
                    match answer.as_deref().map(str::trim) {
                        Some("yes") => break,
                        Some(answer) if answer == fingerprint => break,
                        Some("no") | None => return Err(failed()),
                        Some(_) => question = "Please type 'yes', 'no' or the fingerprint: ".into(),
                    }
                }
            }
            Trust::New | Trust::All => {}
        }
        if let Some(path) = own_files.first() {
            match known::add(path, &shown, key, hides) {
                Ok(()) if is_quiet => {}
                Ok(()) => eprintln!(
                    "Warning: Permanently added '{shown}' ({kind}) to the list of known hosts."
                ),
                Err(err) => eprintln!(
                    "Failed to add the host to the list of known hosts ({}): {}.",
                    path.display(),
                    describe(&err)
                ),
            }
        }
        Ok(())
    })
}

impl Wire {
    pub fn flush(&mut self) -> Result<()> {
        while !self.transport.output().is_empty() {
            match self.socket.write(self.transport.output()) {
                Ok(count) => drop(self.transport.output().drain(..count)),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    pub fn fill(&mut self) -> Result<()> {
        match self.transport.receive_from(&mut self.socket) {
            Ok(0) => Err(Error::Io(io::ErrorKind::UnexpectedEof.into())),
            Ok(_) => Ok(()),
            Err(err)
                if [io::ErrorKind::WouldBlock, io::ErrorKind::Interrupted]
                    .contains(&err.kind()) =>
            {
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Waits for something to do. Without a time, for ever.
    fn wait(&mut self, time: Option<u64>) -> Result<()> {
        self.flush()?;
        let mut polls = Polls::default();
        polls.add(&self.socket, IN);
        if !self.transport.output().is_empty() {
            polls.add(&self.socket, OUT);
        }
        polls.wait(time.map(|time| time * 1000))?;
        if polls.is_ready(&self.socket, IN) {
            return self.fill();
        }
        match time {
            Some(_) if !polls.is_ready(&self.socket, OUT) => {
                Err(Error::Io(io::ErrorKind::TimedOut.into()))
            }
            _ => Ok(()),
        }
    }

    fn next(&mut self) -> Result<Vec<u8>> {
        loop {
            match self.transport.next()? {
                Some(message) if message[0] == msg::EXT_INFO => {}
                Some(message) if message[0] == msg::USERAUTH_BANNER => {
                    let text = Reader(&message[1..]).text()?.to_owned();
                    let is_fine =
                        |letter: &char| !letter.is_control() || ['\n', '\t'].contains(letter);
                    eprint!("{}", text.chars().filter(is_fine).collect::<String>());
                }
                Some(message) => return Ok(message),
                None => self.wait(None)?,
            }
        }
    }
}

/// A key that may open the account.
struct Candidate {
    path: String,
    public: Option<PublicKey>,
    is_in_agent: bool,
}

struct Login<'a> {
    wire: Wire,
    options: &'a Options,
    session: Vec<u8>,
    /// What the server takes, as it has said last.
    methods: String,
}

pub fn log_in(options: &Options) -> Result<Wire> {
    let (socket, address) = match &options.proxy {
        Some(proxy) => (start_proxy(proxy)?, None),
        None => {
            let stream = connect(options).map_err(Error::Refused)?;
            let _ = stream.set_nodelay(true);
            let address = stream.peer_addr().ok().map(|address| address.ip());
            (stream.into(), address)
        }
    };
    never_wait(&socket)?;
    let shown = options
        .key_name
        .clone()
        .unwrap_or_else(|| known::name_of(&options.host, options.port));
    let kinds = known::find(&options.known_files, &shown);
    let kinds = kinds
        .iter()
        .filter(|entry| !entry.is_revoked)
        .map(|entry| entry.key.kind().to_owned())
        .collect();
    let forbids_passwords = Rc::new(Cell::new(false));
    let check = check_for(options, address, forbids_passwords.clone());
    let mut wire = Wire {
        socket: File::from(socket),
        transport: Transport::new(Side::Client { check, kinds })?,
    };
    while wire.transport.session().is_none() {
        if wire.transport.next()?.is_none() && wire.transport.session().is_none() {
            wire.wait(options.connect_timeout)?;
        }
    }
    if options.verbose > 0 {
        eprintln!("debug1: Remote version: {}", wire.transport.their_version());
    }
    let mut request = vec![msg::SERVICE_REQUEST];
    request.put_text("ssh-userauth");
    wire.transport.send(request)?;
    if wire.next()?[0] != msg::SERVICE_ACCEPT {
        return Err(Error::Protocol("a message does not belong here"));
    }
    let session = wire
        .transport
        .session()
        .map(|session| session.to_vec())
        .unwrap_or_default();
    let mut login = Login {
        wire,
        options,
        session,
        methods: String::new(),
    };
    if !login.run(&forbids_passwords)? {
        let (user, host) = (&options.user, &options.host);
        return Err(Error::Refused(format!(
            "{user}@{host}: Permission denied ({}).",
            login.methods
        )));
    }
    Ok(login.wire)
}

impl Login<'_> {
    fn request(&self, method: &str) -> Vec<u8> {
        let mut request = vec![msg::USERAUTH_REQUEST];
        request.put_text(&self.options.user);
        request.put_text("ssh-connection");
        request.put_text(method);
        request
    }

    fn debug(&self, text: &str) {
        if self.options.verbose > 0 {
            eprintln!("debug1: {text}");
        }
    }

    /// Whether the server is content. Other messages belong to the method.
    fn answer(&mut self) -> Result<std::result::Result<bool, Vec<u8>>> {
        let message = self.wire.next()?;
        Ok(match message[0] {
            msg::USERAUTH_SUCCESS => Ok(true),
            msg::USERAUTH_FAILURE => {
                let mut reader = Reader(&message[1..]);
                self.methods = reader.text()?.to_owned();
                if reader.bool()? {
                    self.debug("Authenticated using a part; more is needed");
                }
                Ok(false)
            }
            _ => Err(message),
        })
    }

    /// The same for methods without other messages.
    fn is_done(&mut self) -> Result<bool> {
        let answer = self.answer()?;
        answer.map_err(|_| Error::Protocol("a message does not belong here"))
    }

    fn run(&mut self, forbids_passwords: &Cell<bool>) -> Result<bool> {
        let request = self.request("none");
        self.wire.transport.send(request)?;
        if self.is_done()? {
            return Ok(true);
        }
        for method in &self.options.methods {
            if !self.methods.split(',').any(|own| own == method) {
                continue;
            }
            self.debug(&format!("Next authentication method: {method}"));
            let is_done = match method.as_str() {
                "publickey" => self.try_keys()?,
                _ if self.options.never_asks || forbids_passwords.get() => false,
                "password" => self.try_password()?,
                "keyboard-interactive" => self.try_questions()?,
                _ => false,
            };
            if is_done {
                self.debug(&format!(
                    "Authenticated to {} using \"{method}\".",
                    self.options.host
                ));
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Keys

    fn candidates(&self) -> Vec<Candidate> {
        let mut found = Vec::new();
        for path in &self.options.key_files {
            let path = path.to_string_lossy().into_owned();
            let path = path.strip_suffix(".pub").map(str::to_owned).unwrap_or(path);
            if !Path::new(&path).exists() {
                if self.options.has_own_keys {
                    eprintln!(
                        "Warning: Identity file {path} not accessible: No such file or directory."
                    );
                }
                continue;
            }
            let public = fs::read_to_string(format!("{path}.pub"))
                .ok()
                .and_then(|text| {
                    let mut words = text.split_whitespace();
                    PublicKey::from_text(words.next()?, words.next()?)
                });
            found.push(Candidate {
                path,
                public,
                is_in_agent: false,
            });
        }
        found
    }

    fn load(&self, path: &str) -> Option<PrivateKey> {
        let info = fs::metadata(path).ok()?;
        // SAFETY: This only asks.
        let own = unsafe { libc::getuid() };
        if info.mode() & 0o077 != 0 && info.uid() == own {
            let line = "@".repeat(59);
            eprintln!(
                "{line}\n@         WARNING: UNPROTECTED PRIVATE KEY FILE!          @\n{line}"
            );
            eprintln!(
                "Permissions 0{:o} for '{path}' are too open.",
                info.mode() & 0o777
            );
            eprintln!("It is required that your private key files are NOT accessible by others.");
            eprintln!("This private key will be ignored.");
            return None;
        }
        let mut text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("Load key \"{path}\": {}", describe(&err));
                return None;
            }
        };
        let mut password: Option<String> = None;
        let mut left = self.options.password_tries;
        let key = loop {
            match PrivateKey::parse(&text, password.as_deref()) {
                Ok(key) => break Some(key),
                Err(BadFile::NotSupported(why)) => {
                    eprintln!("Load key \"{path}\": {why}");
                    break None;
                }
                Err(BadFile::NeedsPassword) if self.options.never_asks || left == 0 => break None,
                Err(BadFile::NeedsPassword) => {
                    left -= 1;
                    let new = ask(&format!("Enter passphrase for key '{path}': "), false);
                    match new.filter(|new| !new.is_empty()) {
                        Some(new) => password = Some(new),
                        None => break None,
                    }
                }
            }
        };
        if let Some(password) = password {
            forget(&mut password.into_bytes());
        }
        forget(&mut std::mem::take(&mut text).into_bytes());
        key
    }

    /// Puts the keys of an agent before those in files: first the ones that are named here.
    fn with_agent(&self, files: Vec<Candidate>, agent: Option<&mut Agent>) -> Vec<Candidate> {
        let keys = agent.and_then(|agent| match agent.keys() {
            Ok(keys) => Some(keys),
            Err(err) => {
                self.debug(&format!("the agent does not answer: {err}"));
                None
            }
        });
        let mut keys = keys.unwrap_or_default();
        let is_named = |key: &PublicKey| files.iter().any(|it| it.public.as_ref() == Some(key));
        // `false` comes first.
        keys.sort_by_key(|(key, _)| !is_named(key));
        if self.options.only_own_keys {
            keys.retain(|(key, _)| is_named(key));
        }
        let mut found: Vec<_> = keys
            .into_iter()
            .map(|(key, comment)| {
                let file = files.iter().find(|it| it.public.as_ref() == Some(&key));
                Candidate {
                    path: file.map_or(comment, |file| file.path.clone()),
                    public: Some(key),
                    is_in_agent: true,
                }
            })
            .collect();
        for file in files {
            let is_there = |it: &Candidate| it.public.is_some() && it.public == file.public;
            if !found.iter().any(is_there) {
                found.push(file);
            }
        }
        found
    }

    fn try_keys(&mut self) -> Result<bool> {
        let mut agent = self.options.agent.as_deref().and_then(|path| {
            Agent::connect(path)
                .inspect_err(|err| self.debug(&format!("no agent: {}", describe(err))))
                .ok()
        });
        for candidate in self.with_agent(self.candidates(), agent.as_mut()) {
            let mut private = None;
            let public = match candidate.public {
                Some(public) => public,
                // The key itself says which one it is.
                None => match self.load(&candidate.path) {
                    Some(key) => private.insert(key).public.clone(),
                    None => continue,
                },
            };
            let kind = public.short_kind();
            self.debug(&format!(
                "Offering public key: {} {kind} {}{}",
                candidate.path,
                public.fingerprint(),
                if candidate.is_in_agent { " agent" } else { "" }
            ));
            for way in public.signatures() {
                let mut request = self.request("publickey");
                request.put_bool(false);
                request.put_text(way);
                request.put_bytes(public.blob());
                self.wire.transport.send(request)?;
                match self.answer()? {
                    Ok(true) => return Ok(true),
                    // Perhaps the server wants to have it signed in another way.
                    Ok(false) => continue,
                    Err(message) if message[0] == msg::USERAUTH_60 => {}
                    Err(_) => return Err(Error::Protocol("a message does not belong here")),
                }
                self.debug(&format!(
                    "Server accepts key: {} {kind} {}",
                    candidate.path,
                    public.fingerprint()
                ));
                if private.is_none() && !candidate.is_in_agent {
                    private = self.load(&candidate.path);
                    if let (Some(key), Some((life, confirms)), Some(agent)) =
                        (&private, self.options.adds_keys, &mut agent)
                        && let Err(err) = agent.add(key, life, confirms)
                    {
                        self.debug(&format!("the key was not added to the agent: {err}"));
                    }
                }
                let mut request = self.request("publickey");
                request.put_bool(true);
                request.put_text(way);
                request.put_bytes(public.blob());
                let mut signed = Vec::new();
                signed.put_bytes(&self.session);
                signed.extend(&request);
                let signature = match (&private, &mut agent) {
                    (Some(key), _) if key.public == public => key.sign(way, &signed),
                    (None, Some(agent)) if candidate.is_in_agent => {
                        agent.sign(&public, way, &signed)
                    }
                    _ => break,
                };
                let signature = match signature {
                    Ok(signature) => signature,
                    Err(err) => {
                        let path = &candidate.path;
                        eprintln!(
                            "sign_and_send_pubkey: signing failed for {kind} \"{path}\": {err}"
                        );
                        break;
                    }
                };
                request.put_bytes(&signature);
                self.wire.transport.send(request)?;
                if self.is_done()? {
                    return Ok(true);
                }
                break;
            }
        }
        Ok(false)
    }

    // Passwords

    fn try_password(&mut self) -> Result<bool> {
        for attempt in 0..self.options.password_tries {
            if attempt > 0 {
                eprintln!("Permission denied, please try again.");
            }
            let question = format!("{}@{}'s password: ", self.options.user, self.options.host);
            let Some(password) = ask(&question, false) else {
                return Ok(false);
            };
            let mut request = self.request("password");
            request.put_bool(false);
            request.put_text(&password);
            forget(&mut password.into_bytes());
            self.wire.transport.send(request)?;
            match self.answer()? {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(_) => {
                    eprintln!("The password has expired, and has to be changed on the server.");
                    return Ok(false);
                }
            }
        }
        Ok(false)
    }

    fn try_questions(&mut self) -> Result<bool> {
        for _ in 0..self.options.password_tries {
            let mut request = self.request("keyboard-interactive");
            request.put_text("");
            request.put_text("");
            self.wire.transport.send(request)?;
            loop {
                let message = match self.answer()? {
                    Ok(true) => return Ok(true),
                    Ok(false) => break,
                    Err(message) if message[0] == msg::USERAUTH_60 => message,
                    Err(_) => return Err(Error::Protocol("a message does not belong here")),
                };
                let mut reader = Reader(&message[1..]);
                let is_fine = |letter: &char| !letter.is_control() || *letter == '\n';
                let mut text = || {
                    reader
                        .text()
                        .map(|text| text.chars().filter(is_fine).collect::<String>())
                };
                let (name, what, _) = (text()?, text()?, text()?);
                for line in [name, what] {
                    if !line.is_empty() {
                        eprintln!("{line}");
                    }
                }
                let count = reader.u32()?;
                let mut answers = vec![msg::USERAUTH_INFO_RESPONSE];
                answers.put_u32(count);
                for _ in 0..count {
                    let question: String = reader.text()?.chars().filter(is_fine).collect();
                    let shows = reader.bool()?;
                    // So that one sees who asks
                    let who = format!("({}@{}) {question}", self.options.user, self.options.host);
                    let Some(answer) = ask(&who, shows) else {
                        return Ok(false);
                    };
                    answers.put_text(&answer);
                }
                self.wire.transport.send(answers)?;
            }
        }
        Ok(false)
    }
}
