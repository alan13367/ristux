//! What the arguments and the files with settings say.

use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use ristux_programs::accounts::Account;
use ristux_ssh::{
    agent,
    config::{self, Line},
};

/// Connections to one side that go on from the other one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Forward {
    pub address: Option<String>,
    pub port: u16,
    /// Where to, unless a program says it with SOCKS.
    pub to: Option<(String, u16)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Trust {
    /// Only computers that are known.
    Known,
    Ask,
    New,
    All,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WantsTerminal {
    No,
    Auto,
    Yes,
    Force,
}

#[derive(Debug)]
pub struct Options {
    /// As it was given.
    pub name: String,
    pub host: String,
    pub user: String,
    pub port: u16,
    pub command: Option<String>,
    pub is_subsystem: bool,
    pub no_command: bool,
    pub no_input: bool,
    pub goes_back: bool,
    pub verbose: u8,
    pub is_quiet: bool,
    pub terminal: WantsTerminal,
    pub escape: Option<u8>,
    pub key_files: Vec<PathBuf>,
    pub has_own_keys: bool,
    pub trust: Trust,
    pub known_files: Vec<PathBuf>,
    pub hides_names: bool,
    pub key_name: Option<String>,
    pub never_asks: bool,
    pub password_tries: u64,
    pub methods: Vec<String>,
    pub connect_timeout: Option<u64>,
    pub connect_tries: u64,
    pub alive_interval: u64,
    pub alive_count: u64,
    pub sends: Vec<String>,
    pub sets: Vec<(String, String)>,
    pub local: Vec<Forward>,
    pub remote: Vec<Forward>,
    pub needs_forwards: bool,
    pub others_can_use: bool,
    /// Whether only IPv6 is allowed, or only IPv4.
    pub wants_v6: Option<bool>,
    pub direct: Option<(String, u16)>,
    pub proxy: Option<String>,
    /// Where `ssh-agent` listens.
    pub agent: Option<PathBuf>,
    /// The agent that programs at the other side can use.
    pub forwarded_agent: Option<PathBuf>,
    /// Whether an agent may only offer the keys that are named here.
    pub only_own_keys: bool,
    /// Whether keys go to the agent after their password was typed, how long, and with questions.
    pub adds_keys: Option<(Option<u32>, bool)>,
}

pub const USAGE: &str = "\
usage: ssh [-46AaCfGgKkMNnqsTtVvXxYy] [-B bind_interface] [-b bind_address]
           [-c cipher_spec] [-D [bind_address:]port] [-E log_file]
           [-e escape_char] [-F configfile] [-I pkcs11] [-i identity_file]
           [-J destination] [-L address] [-l login_name] [-m mac_spec]
           [-O ctl_cmd] [-o option] [-P tag] [-p port] [-R address]
           [-S ctl_path] [-W host:port] [-w local_tun[:remote_tun]]
           destination [command [argument ...]]";

/// The arguments, of which many are the same as a line in the file.
#[derive(Default)]
pub struct Arguments {
    lines: Vec<Line>,
    config: Option<String>,
    destination: Option<String>,
    command: Vec<String>,
    terminals: u8,
    no_terminal: bool,
    is_subsystem: bool,
    no_command: bool,
    no_input: bool,
    goes_back: bool,
    is_quiet: bool,
    verbose: u8,
    others_can_use: bool,
    wants_v6: Option<bool>,
    direct: Option<String>,
    pub only_shows: bool,
    pub shows_version: bool,
    pub log: Option<String>,
}

fn home() -> String {
    env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .unwrap_or_else(|| "/".into())
}

impl Arguments {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut found = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if found.destination.is_some() && (!arg.starts_with('-') || !found.command.is_empty()) {
                found.command.push(arg.clone());
                found.command.extend(args.cloned());
                break;
            }
            if arg == "--" {
                if found.destination.is_none() {
                    found.destination = args.next().cloned();
                }
                found.command.extend(args.cloned());
                break;
            }
            let Some(letters) = arg.strip_prefix('-').filter(|letters| !letters.is_empty()) else {
                found.destination = Some(arg.clone());
                continue;
            };
            let mut letters = letters.chars();
            while let Some(letter) = letters.next() {
                if !"BbcDEeFIiJLlmOoPpRSWwQ".contains(letter) {
                    found.flag(letter)?;
                    continue;
                }
                let rest = letters.as_str().to_owned();
                let value = if rest.is_empty() {
                    args.next().cloned()
                } else {
                    Some(rest)
                };
                let missing = || format!("option requires an argument -- {letter}\n{USAGE}");
                found.option(letter, value.ok_or_else(missing)?)?;
                break;
            }
        }
        Ok(found)
    }

    fn flag(&mut self, letter: char) -> Result<(), String> {
        match letter {
            'T' => self.no_terminal = true,
            't' => self.terminals += 1,
            's' => self.is_subsystem = true,
            'N' => self.no_command = true,
            'n' => self.no_input = true,
            'f' => (self.goes_back, self.no_input) = (true, true),
            'q' => self.is_quiet = true,
            'v' => self.verbose += 1,
            'V' => self.shows_version = true,
            'G' => self.only_shows = true,
            'g' => self.others_can_use = true,
            '4' => self.wants_v6 = Some(false),
            '6' => self.wants_v6 = Some(true),
            'A' | 'a' => self.lines.push(Line {
                number: 0,
                keyword: "forwardagent".into(),
                values: vec![if letter == 'A' { "yes" } else { "no" }.into()],
            }),
            // There is nothing to turn on or off for these.
            'C' | 'K' | 'k' | 'X' | 'x' | 'Y' | 'y' => {}
            _ => return Err(format!("unknown option -- {letter}\n{USAGE}")),
        }
        Ok(())
    }

    fn option(&mut self, letter: char, value: String) -> Result<(), String> {
        let mut set = |keyword: &str| {
            let values = vec![value.clone()];
            let keyword = keyword.to_owned();
            self.lines.push(Line {
                number: 0,
                keyword,
                values,
            });
        };
        match letter {
            'p' => set("port"),
            'l' => set("user"),
            'i' => set("identityfile"),
            'J' => set("proxyjump"),
            'e' => set("escapechar"),
            'D' => set("dynamicforward"),
            'L' => set("localforward"),
            'R' => set("remoteforward"),
            'F' => self.config = Some(value),
            'E' => self.log = Some(value),
            'W' => self.direct = Some(value),
            'o' => {
                let line =
                    config::parse_line(&value, 0).map_err(|err| format!("command-line {err}"))?;
                self.lines.extend(line);
            }
            // The ciphers are the best ones anyway.
            'c' | 'm' | 'P' => {}
            _ => return Err(format!("-{letter} is not supported on Ristux")),
        }
        Ok(())
    }
}

fn split_place(text: &str) -> Option<(String, u16)> {
    let (host, port) = text.rsplit_once(':')?;
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    Some((host.to_owned(), port.parse().ok()?))
}

impl Forward {
    /// `[address:]port:host:port`, or `[address:]port` for SOCKS. The parts can come in two
    /// words, as in files.
    fn parse(values: &[String], has_target: bool) -> Option<Self> {
        let text = values.join(":");
        let mut parts = Vec::new();
        let mut rest = &text[..];
        loop {
            // Colons in brackets belong to an address.
            let (part, after) = match rest.strip_prefix('[') {
                Some(inner) => {
                    let (part, after) = inner.split_once(']')?;
                    (part, after.strip_prefix(':'))
                }
                None => rest
                    .split_once(':')
                    .map_or((rest, None), |(part, after)| (part, Some(after))),
            };
            parts.push(part.to_owned());
            match after {
                Some(after) => rest = after,
                None => break,
            }
        }
        let to = if has_target {
            let port = parts.pop()?.parse().ok()?;
            Some((parts.pop()?, port))
        } else {
            None
        };
        let port = parts.pop()?.parse().ok()?;
        let address = parts.pop();
        parts.is_empty().then_some(Self { address, port, to })
    }
}

/// What the files are about, before all is known.
struct Finder {
    name: String,
    user: Option<String>,
    lines: Vec<Line>,
}

impl Finder {
    fn load(&mut self, path: &Path, depth: usize) -> Result<(), String> {
        let Ok(text) = fs::read(path) else {
            return Ok(());
        };
        let place = |err: String| format!("{} {err}", path.display());
        let lines = config::parse(&String::from_utf8_lossy(&text)).map_err(place)?;
        let mut is_for_us = true;
        for line in lines {
            match line.keyword.as_str() {
                "host" => {
                    is_for_us =
                        config::fits_one(line.values.iter().map(|value| &**value), &self.name);
                }
                "match" => is_for_us = self.matches(&line).map_err(place)?,
                "include" if is_for_us && depth < 16 => {
                    for name in &line.values {
                        for path in included(name, path) {
                            self.load(&path, depth + 1)?;
                        }
                    }
                }
                _ if is_for_us => {
                    if line.keyword == "user" && self.user.is_none() {
                        self.user = line.values.first().cloned();
                    }
                    self.lines.push(line);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn matches(&self, line: &Line) -> Result<bool, String> {
        let mut words = line.values.iter();
        let mut is_right = true;
        while let Some(word) = words.next() {
            let word = word.to_lowercase();
            let (is_not, word) = word
                .strip_prefix('!')
                .map_or((false, &*word), |word| (true, word));
            if ["all", "final", "canonical"].contains(&word) {
                is_right &= (word != "canonical") != is_not;
                continue;
            }
            let value = words
                .next()
                .ok_or_else(|| format!("line {}: missing argument.", line.number))?;
            let own = users_name();
            let host = self.lines.iter().find(|line| line.keyword == "hostname");
            let host = host
                .and_then(|line| line.values.first())
                .unwrap_or(&self.name);
            let fits = match word {
                "host" => config::fits_one(value.split(','), host),
                "originalhost" => config::fits_one(value.split(','), &self.name),
                "user" => config::fits_one(value.split(','), self.user.as_ref().unwrap_or(&own)),
                "localuser" => config::fits_one(value.split(','), &own),
                "exec" => {
                    let command = value.replace("%h", host).replace("%n", &self.name);
                    is_right
                        && Command::new("sh")
                            .args(["-c", &command])
                            .status()
                            .is_ok_and(|status| status.success())
                }
                _ => {
                    return Err(format!(
                        "line {}: Match {word} is not supported on Ristux",
                        line.number
                    ));
                }
            };
            is_right &= fits != is_not;
        }
        Ok(is_right)
    }
}

/// The files that `Include` names. Only the last part can have a pattern.
fn included(name: &str, from: &Path) -> Vec<PathBuf> {
    let path = PathBuf::from(name.replacen("~/", &format!("{}/", home()), 1));
    let path = if path.is_absolute() {
        path
    } else {
        from.parent().unwrap_or(Path::new("/")).join(path)
    };
    let pattern = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    if !pattern.contains(['*', '?']) {
        return vec![path];
    }
    let entries = path
        .parent()
        .and_then(|directory| fs::read_dir(directory).ok());
    let entries = entries.into_iter().flatten().flatten();
    let is_wanted = |path: &PathBuf| {
        path.file_name()
            .is_some_and(|name| config::fits(&pattern, &name.to_string_lossy()))
    };
    let mut paths: Vec<_> = entries
        .map(|entry| entry.path())
        .filter(is_wanted)
        .collect();
    paths.sort();
    paths
}

pub fn users_name() -> String {
    // SAFETY: This only asks.
    let user = unsafe { libc::getuid() };
    let name = Account::by_id(user).map(|account| account.name);
    name.or_else(|| env::var("USER").ok())
        .unwrap_or_else(|| user.to_string())
}

/// Settings of OpenSSH that have no effect here, which is no problem.
const HARMLESS: &str = " canonicaldomains canonicalizehostname checkhostip \
ciphers compression controlmaster controlpath controlpersist enableescapecommandline \
forwardx11 forwardx11trusted gssapiauthentication gssapidelegatecredentials hostbasedauthentication \
hostkeyalgorithms ipqos kexalgorithms loglevel macs permitlocalcommand localcommand \
pubkeyacceptedalgorithms pubkeyacceptedkeytypes rekeylimit syslogfacility tcpkeepalive tag \
updatehostkeys usekeychain visualhostkey verifyhostkeydns warnweakcrypto xauthlocation ignoreunknown \
streamlocalbindmask streamlocalbindunlink fingerprinthash certificatefile casignaturealgorithms \
sessiontype ";

impl Options {
    pub fn new(arguments: &Arguments) -> Result<Self, String> {
        let destination = arguments.destination.as_deref().ok_or(USAGE)?;
        let is_address = destination.strip_prefix("ssh://");
        let text = is_address.unwrap_or(destination).trim_end_matches('/');
        let (user, mut name) = text
            .rsplit_once('@')
            .map_or((None, text), |(user, name)| (Some(user), name));
        let mut port = None;
        let place = split_place(name).filter(|_| is_address.is_some());
        if let Some((host, own)) = &place {
            (name, port) = (host, Some(*own));
        }
        let name = name
            .strip_prefix('[')
            .and_then(|name| name.strip_suffix(']'))
            .unwrap_or(name);
        // It would be taken for an option by programs that get it.
        if name.is_empty()
            || name.starts_with('-')
            || name.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("hostname contains invalid characters".into());
        }

        let mut lines = arguments.lines.clone();
        let mut set = |keyword: &str, value: String| {
            let line = Line {
                number: 0,
                keyword: keyword.to_owned(),
                values: vec![value],
            };
            // `-l` and `-p` come before what is in the name.
            lines.push(line);
        };
        user.into_iter()
            .for_each(|user| set("user", user.to_owned()));
        port.into_iter()
            .for_each(|port| set("port", port.to_string()));
        let known_user = lines
            .iter()
            .find(|line| line.keyword == "user")
            .and_then(|line| line.values.first().cloned());
        let mut finder = Finder {
            name: name.to_owned(),
            user: known_user,
            lines,
        };
        match arguments.config.as_deref() {
            Some("none") => {}
            Some(path) if fs::metadata(path).is_err() => {
                return Err(format!(
                    "Can't open user config file {path}: No such file or directory"
                ));
            }
            Some(path) => finder.load(Path::new(path), 0)?,
            None => {
                finder.load(&Path::new(&home()).join(".ssh/config"), 0)?;
                finder.load(Path::new("/etc/ssh/ssh_config"), 0)?;
            }
        }
        let mut options = Self {
            name: name.to_owned(),
            host: name.to_owned(),
            user: users_name(),
            port: 22,
            command: (!arguments.command.is_empty()).then(|| arguments.command.join(" ")),
            is_subsystem: arguments.is_subsystem,
            no_command: arguments.no_command,
            no_input: arguments.no_input,
            goes_back: arguments.goes_back,
            verbose: arguments.verbose,
            is_quiet: arguments.is_quiet,
            terminal: WantsTerminal::Auto,
            escape: Some(b'~'),
            key_files: Vec::new(),
            has_own_keys: false,
            trust: Trust::Ask,
            known_files: Vec::new(),
            hides_names: false,
            key_name: None,
            never_asks: false,
            password_tries: 3,
            methods: ["publickey", "keyboard-interactive", "password"]
                .map(str::to_owned)
                .to_vec(),
            connect_timeout: None,
            connect_tries: 1,
            alive_interval: 0,
            alive_count: 3,
            sends: Vec::new(),
            sets: Vec::new(),
            local: Vec::new(),
            remote: Vec::new(),
            needs_forwards: false,
            others_can_use: arguments.others_can_use,
            wants_v6: arguments.wants_v6,
            direct: None,
            proxy: None,
            agent: agent::socket(),
            forwarded_agent: None,
            only_own_keys: false,
            adds_keys: None,
        };
        options.read(&finder.lines)?;
        match (arguments.terminals, arguments.no_terminal) {
            (_, true) => options.terminal = WantsTerminal::No,
            (0, _) => {}
            (1, _) => options.terminal = WantsTerminal::Yes,
            _ => options.terminal = WantsTerminal::Force,
        }
        if let Some(place) = &arguments.direct {
            let place = split_place(place)
                .ok_or_else(|| format!("Bad stdio forwarding specification '{place}'"))?;
            options.direct = Some(place);
        }
        if options.is_subsystem && options.command.is_none() {
            return Err("You must specify a subsystem to invoke.".into());
        }
        Ok(options)
    }

    fn read(&mut self, lines: &[Line]) -> Result<(), String> {
        let mut seen = HashSet::new();
        let ignored: Vec<_> = lines
            .iter()
            .filter(|line| line.keyword == "ignoreunknown")
            .collect();
        let ignored: Vec<_> = ignored
            .iter()
            .flat_map(|line| &line.values)
            .flat_map(|value| value.split(','))
            .collect();
        let is_first_host = lines.iter().find(|line| line.keyword == "hostname");
        if let Some(line) = is_first_host {
            self.host = line.value()?.replace("%h", &self.name).replace("%%", "%");
        }
        let (mut jump, mut known, mut switches) = (None, None, [None; 2]);
        let mut forwards = None;
        for line in lines {
            let keyword = line.keyword.as_str();
            const LISTS: [&str; 6] = [
                "identityfile",
                "localforward",
                "remoteforward",
                "dynamicforward",
                "sendenv",
                "setenv",
            ];
            if !LISTS.contains(&keyword) && !seen.insert(keyword) {
                continue;
            }
            let wrong = || {
                format!(
                    "line {}: bad value for {keyword}: \"{}\"",
                    line.number,
                    line.values.join(" ")
                )
            };
            let words = || {
                line.values
                    .iter()
                    .flat_map(|value| value.split(','))
                    .map(str::to_owned)
            };
            match keyword {
                "hostname" => {}
                "user" => self.user = line.value()?.to_owned(),
                "port" => {
                    self.port = line
                        .value()?
                        .parse()
                        .map_err(|_| format!("Bad port '{}'", line.values[0]))?
                }
                "identityfile" => {
                    self.has_own_keys = true;
                    if line.value()? != "none" {
                        self.key_files.push(line.value()?.into());
                    }
                }
                "stricthostkeychecking" => {
                    self.trust = match line.value()?.to_lowercase().as_str() {
                        "yes" => Trust::Known,
                        "ask" => Trust::Ask,
                        "accept-new" => Trust::New,
                        "no" | "off" => Trust::All,
                        _ => return Err(wrong()),
                    }
                }
                "userknownhostsfile" => known = Some(line.values.clone()),
                "globalknownhostsfile" => {}
                "hashknownhosts" => self.hides_names = line.is_yes()?,
                "hostkeyalias" => self.key_name = Some(line.value()?.to_owned()),
                "batchmode" => self.never_asks = line.is_yes()?,
                "numberofpasswordprompts" => self.password_tries = line.number()?,
                "preferredauthentications" => self.methods = words().collect(),
                "passwordauthentication" if !line.is_yes()? => switches[0] = Some("password"),
                "kbdinteractiveauthentication" | "challengeresponseauthentication"
                    if !line.is_yes()? =>
                {
                    self.methods
                        .retain(|method| method != "keyboard-interactive");
                }
                "pubkeyauthentication" if line.value()? == "no" => switches[1] = Some("publickey"),
                "passwordauthentication"
                | "kbdinteractiveauthentication"
                | "challengeresponseauthentication"
                | "pubkeyauthentication" => {}
                "identitiesonly" => self.only_own_keys = line.is_yes()?,
                "identityagent" => {
                    self.agent = match line.value()? {
                        "none" => None,
                        agent::VARIABLE => agent::socket(),
                        value => self.place(value),
                    }
                }
                "forwardagent" => {
                    forwards = Some(line.value()?.to_owned()).filter(|value| value != "no")
                }
                "addkeystoagent" => {
                    let mut values = line.values.iter().map(String::as_str).peekable();
                    self.adds_keys =
                        match values.next_if(|it| ["yes", "no", "ask", "confirm"].contains(it)) {
                            Some("no") => None,
                            Some("ask" | "confirm") => Some((None, true)),
                            _ => Some((None, false)),
                        };
                    if let (Some(text), Some(adds)) = (values.next(), &mut self.adds_keys) {
                        adds.0 = Some(agent::seconds(text).ok_or_else(wrong)?);
                    }
                }
                "connecttimeout" => {
                    self.connect_timeout = Some(line.time()?).filter(|time| *time > 0)
                }
                "connectionattempts" => self.connect_tries = line.number()?.max(1),
                "serveraliveinterval" => self.alive_interval = line.time()?,
                "serveralivecountmax" => self.alive_count = line.number()?,
                "sendenv" => self.sends.extend(line.values.clone()),
                "setenv" => {
                    let parts = line.values.iter().map(|value| value.split_once('='));
                    for part in parts {
                        let (name, value) = part.ok_or_else(wrong)?;
                        self.sets.push((name.to_owned(), value.to_owned()));
                    }
                }
                "localforward" => self
                    .local
                    .push(Forward::parse(&line.values, true).ok_or_else(wrong)?),
                "dynamicforward" => self
                    .local
                    .push(Forward::parse(&line.values, false).ok_or_else(wrong)?),
                "remoteforward" => self
                    .remote
                    .push(Forward::parse(&line.values, true).ok_or_else(wrong)?),
                "clearallforwardings" => {}
                "exitonforwardfailure" => self.needs_forwards = line.is_yes()?,
                "addressfamily" if self.wants_v6.is_none() => {
                    self.wants_v6 = match line.value()?.to_lowercase().as_str() {
                        "any" => None,
                        "inet" => Some(false),
                        "inet6" => Some(true),
                        _ => return Err(wrong()),
                    };
                }
                "addressfamily" => {}
                "gatewayports" => self.others_can_use |= line.is_yes()?,
                "requesttty" => {
                    self.terminal = match line.value()?.to_lowercase().as_str() {
                        "no" => WantsTerminal::No,
                        "auto" => WantsTerminal::Auto,
                        "yes" => WantsTerminal::Yes,
                        "force" => WantsTerminal::Force,
                        _ => return Err(wrong()),
                    }
                }
                "remotecommand" => {
                    if self.command.is_none() && line.value()? != "none" {
                        self.command = Some(line.value()?.to_owned());
                    }
                }
                "stdinnull" => self.no_input |= line.is_yes()?,
                "forkafterauthentication" => self.goes_back |= line.is_yes()?,
                "escapechar" => {
                    self.escape = match line.value()?.as_bytes() {
                        b"none" => None,
                        [byte] => Some(*byte),
                        [b'^', byte] => Some(byte & 0x1f),
                        _ => return Err("Bad escape character".into()),
                    }
                }
                "proxycommand" => {
                    self.proxy = Some(line.value()?.to_owned()).filter(|value| value != "none")
                }
                "proxyjump" => {
                    jump = Some(line.value()?.to_owned()).filter(|value| value != "none")
                }
                _ if HARMLESS.split(' ').any(|own| own == keyword) => {}
                _ if ignored
                    .iter()
                    .any(|pattern| config::fits(&pattern.to_lowercase(), keyword)) => {}
                _ => {
                    return Err(format!(
                        "line {}: Bad configuration option: {keyword}",
                        line.number
                    ));
                }
            }
        }
        if lines
            .iter()
            .any(|line| line.keyword == "clearallforwardings" && line.values == ["yes"])
        {
            (self.local, self.remote) = (Vec::new(), Vec::new());
        }
        self.forwarded_agent = match forwards.as_deref() {
            None => None,
            Some("yes") => self.agent.clone(),
            Some(value) => self.place(value),
        };
        for method in switches.into_iter().flatten() {
            self.methods.retain(|own| own != method);
        }
        if self.key_files.is_empty() && !self.has_own_keys {
            self.key_files = ["ed25519", "ecdsa", "rsa"]
                .map(|kind| format!("~/.ssh/id_{kind}").into())
                .to_vec();
        }
        let known = known
            .unwrap_or_else(|| vec!["~/.ssh/known_hosts".into(), "~/.ssh/known_hosts2".into()]);
        self.known_files = known.iter().map(PathBuf::from).collect();
        let files = |own: &Self, list: &[PathBuf]| -> Vec<PathBuf> {
            list.iter()
                .map(|path| own.expand(&path.to_string_lossy()).into())
                .collect()
        };
        self.key_files = files(self, &self.key_files);
        self.known_files = files(self, &self.known_files);
        if let (Some(jump), None) = (jump, &self.proxy) {
            self.proxy = Some(proxy_for(&jump)?);
        }
        self.proxy = self.proxy.as_ref().map(|proxy| self.expand(proxy));
        Ok(())
    }

    /// The path of a socket, which `$NAME` takes from the environment.
    fn place(&self, value: &str) -> Option<PathBuf> {
        match value.strip_prefix('$') {
            Some(name) => env::var_os(name).map(PathBuf::from),
            None => Some(self.expand(value).into()),
        }
    }

    /// Fills in names of the user and the computers.
    fn expand(&self, text: &str) -> String {
        let text = match text.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", home()),
            None => text.to_owned(),
        };
        let mut out = String::new();
        let mut letters = text.chars();
        while let Some(letter) = letters.next() {
            if letter != '%' {
                out.push(letter);
                continue;
            }
            match letters.next() {
                Some('h') => out += &self.host,
                Some('n') => out += &self.name,
                Some('p') => out += &self.port.to_string(),
                Some('r') => out += &self.user,
                Some('u') => out += &users_name(),
                Some('d') => out += &home(),
                Some('%') | None => out.push('%'),
                Some(other) => out.extend(['%', other]),
            }
        }
        out
    }

    /// The lines of `-G`, which other programs read.
    pub fn show(&self) {
        println!(
            "host {}\nuser {}\nhostname {}\nport {}",
            self.name, self.user, self.host, self.port
        );
        println!("batchmode {}", if self.never_asks { "yes" } else { "no" });
        self.key_files
            .iter()
            .for_each(|path| println!("identityfile {}", path.display()));
        let known: Vec<_> = self
            .known_files
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        println!("userknownhostsfile {}", known.join(" "));
        self.sends
            .iter()
            .for_each(|name| println!("sendenv {name}"));
        self.proxy
            .iter()
            .for_each(|proxy| println!("proxycommand {proxy}"));
    }
}

/// Goes through other computers: `ssh -W` on the last one before the destination.
fn proxy_for(jump: &str) -> Result<String, String> {
    let (before, last) = jump
        .rsplit_once(',')
        .map_or((None, jump), |(before, last)| (Some(before), last));
    let last = last.strip_prefix("ssh://").unwrap_or(last);
    let (user, place) = last
        .rsplit_once('@')
        .map_or((None, last), |(user, place)| (Some(user), place));
    let (host, port) = match split_place(place) {
        Some((host, port)) => (host, Some(port)),
        None => (place.to_owned(), None),
    };
    // These words go to a shell.
    let is_plain = |text: &str| {
        !text.is_empty()
            && !text.starts_with('-')
            && text
                .chars()
                .all(|c| c.is_alphanumeric() || "._-:,@[]".contains(c))
    };
    if !is_plain(&host) || !user.is_none_or(is_plain) || !before.is_none_or(is_plain) {
        return Err(format!("Invalid -J argument {jump}"));
    }
    let mut command = "ssh".to_owned();
    before
        .into_iter()
        .for_each(|before| command += &format!(" -J {before}"));
    user.into_iter()
        .for_each(|user| command += &format!(" -l {user}"));
    port.into_iter()
        .for_each(|port| command += &format!(" -p {port}"));
    Ok(command + &format!(" -W '[%h]:%p' {host}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Result<Options, String> {
        let args: Vec<_> = ["-F", "none"]
            .iter()
            .chain(args)
            .map(|arg| (*arg).to_owned())
            .collect();
        Options::new(&Arguments::parse(&args)?)
    }

    #[test]
    fn arguments() {
        let found = options(&[
            "-p", "2222", "-tt", "ana@host", "-v", "ls", "-l", "--", "a b",
        ])
        .unwrap();
        assert_eq!(
            (&*found.user, &*found.host, found.port),
            ("ana", "host", 2222)
        );
        assert_eq!(found.command.as_deref(), Some("ls -l -- a b"));
        assert_eq!((found.terminal, found.verbose), (WantsTerminal::Force, 1));
        let found = options(&[
            "ssh://bob@[::1]:7",
            "-oBatchMode=yes",
            "-o",
            "StrictHostKeyChecking no",
        ])
        .unwrap();
        assert_eq!((&*found.user, &*found.host, found.port), ("bob", "::1", 7));
        assert!(found.never_asks && found.trust == Trust::All && found.command.is_none());
        assert_eq!(options(&["-l", "a", "b@c"]).unwrap().user, "a");
        for wrong in [
            &["-z", "a"][..],
            &["-p"],
            &[],
            &["-oproxycommand=x"],
            &["--", "-oa"],
            &["-o", "nothing=1", "a"],
        ] {
            assert!(options(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn forwards() {
        let found = options(&[
            "-L",
            "80:a:81",
            "-L*:80:[::1]:81",
            "-D",
            "1080",
            "-R",
            "9:b:10",
            "h",
        ])
        .unwrap();
        let to = |host: &str, port| Some((host.to_owned(), port));
        assert_eq!(
            found.local[0],
            Forward {
                address: None,
                port: 80,
                to: to("a", 81)
            }
        );
        assert_eq!(
            found.local[1],
            Forward {
                address: Some("*".into()),
                port: 80,
                to: to("::1", 81)
            }
        );
        assert_eq!(
            found.local[2],
            Forward {
                address: None,
                port: 1080,
                to: None
            }
        );
        assert_eq!(found.remote[0].to, to("b", 10));
        assert!(options(&["-L", "80", "h"]).is_err());
    }

    #[test]
    fn files() {
        let directory = env::temp_dir().join(format!("ristux-ssh-options-{}", std::process::id()));
        fs::create_dir_all(directory.join("d")).unwrap();
        let path = directory.join("config");
        fs::write(directory.join("d/a.conf"), "Host web*\n  User included\n").unwrap();
        let text = "Include d/*.conf\nHost web !web2\n  HostName %h.example.org\n  Port 23\n  IdentityFile /k/%r\n\
                    Match originalhost web,x\n  ProxyJump a@j1:5,j2\nHost *\n  User other\n  Port 24\n";
        fs::write(&path, text).unwrap();
        let load = |host: &str| {
            let args = ["-F", path.to_str().unwrap(), host].map(str::to_owned);
            Options::new(&Arguments::parse(&args).unwrap()).unwrap()
        };
        let web = load("web");
        assert_eq!(
            (&*web.host, web.port, &*web.user),
            ("web.example.org", 23, "included")
        );
        assert_eq!(web.key_files, [Path::new("/k/included")]);
        assert_eq!(
            web.proxy.as_deref(),
            Some("ssh -J a@j1:5 -W '[web.example.org]:23' j2")
        );
        let other = load("web2");
        assert_eq!(
            (&*other.host, other.port, &*other.user),
            ("web2", 24, "included")
        );
        assert_eq!(load("z").user, "other");
        fs::remove_dir_all(directory).unwrap();
        assert!(proxy_for("$(reboot)").is_err() && proxy_for("-oX").is_err());
    }
}
