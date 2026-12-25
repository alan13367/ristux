//! The service: passes requests on to providers, with keys that nobody else sees, and counts
//! what was used.

use std::{
    collections::HashMap,
    fs,
    io::{self, BufReader, Read, Write},
    net::{SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    os::unix::{
        fs::{PermissionsExt, chown},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use ristux_programs::{
    dates, describe,
    http::{self, Body, Head, Times, Way, url::Url},
    models::{ADDRESS, DEFAULT, Lines, PASS_SOCKET, SOCKET, read_chunks},
    peer::Peer,
};
use serde_json::{Value, json};

use crate::{
    config::{Api, Config, Count, Model, PLACE, Provider, Usage},
    engine::{self, Engines},
    meter::{self, Meter},
};

/// The user that the service runs as.
const USER: &str = "models";
const MOST_CONNECTIONS: usize = 256;
const LONGEST_BODY: u64 = 64 << 20;
const CONNECT_TIME: Duration = Duration::from_secs(20);
/// The longest that an answer can take.
const ANSWER_TIME: Duration = Duration::from_secs(3600);
/// What these say is passed on to a provider.
const FIELDS: [&str; 4] = [
    "accept",
    "anthropic-version",
    "anthropic-beta",
    "openai-beta",
];

/// A message for a program, with the status of HTTP.
pub struct Refusal(pub u16, pub String);

pub type Answer<T> = Result<T, Refusal>;

struct Pass {
    user: u32,
    /// The full name of the only model.
    model: String,
    limit: Option<u64>,
    used: u64,
    /// What running requests will take at most, as far as one can say.
    reserved: u64,
}

#[derive(Default)]
struct State {
    config: Config,
    usage: Usage,
    passes: HashMap<String, Pass>,
    /// For each user, as in `Pass`.
    reserved: HashMap<u32, u64>,
}

#[derive(Default)]
struct Service {
    state: Mutex<State>,
    engines: Engines,
    connections: AtomicUsize,
}

/// Where a request came from.
#[derive(Clone, Copy)]
enum From {
    /// The socket for all, where the kernel says who it is.
    User(u32),
    /// An address of the network, where settings cannot be changed.
    Network(u32),
    /// The socket for sandboxes.
    Sandbox,
}

struct Request {
    method: String,
    path: String,
    lines: Lines,
    body: Vec<u8>,
}

pub fn refuse<T>(status: u16, message: impl Into<String>) -> Answer<T> {
    Err(Refusal(status, message.into()))
}

fn today() -> String {
    let now = dates::now();
    let text = dates::format(b"%Y-%m-%d", now, &dates::parts(now, true));
    String::from_utf8_lossy(&text).into_owned()
}

/// Gives up the rights of root, after preparing the places that need them. Returns false if
/// this system has no user for it.
fn become_user() -> Result<bool, String> {
    let failed = |what: &str| {
        let what = what.to_owned();
        move |err: io::Error| format!("{what}: {}", describe(&err))
    };
    // SAFETY: This only asks.
    if unsafe { libc::geteuid() } != 0 {
        return Err("only root can start this".into());
    }
    let users = fs::read_to_string("/etc/passwd").map_err(failed("/etc/passwd"))?;
    let of_line = |line: &str| {
        let mut parts = line.split(':');
        let is_it = parts.next() == Some(USER);
        let numbers = (
            parts.nth(1)?.parse::<u32>().ok()?,
            parts.next()?.parse::<u32>().ok()?,
        );
        is_it.then_some(numbers)
    };
    let Some((user, group)) = users.lines().find_map(of_line) else {
        return Ok(false);
    };
    for (place, mode) in [(PLACE, 0o700), ("/run/models", 0o755)] {
        fs::DirBuilder::new()
            .recursive(true)
            .create(place)
            .and_then(|()| chown(place, Some(user), Some(group)))
            .and_then(|()| fs::set_permissions(place, fs::Permissions::from_mode(mode)))
            .map_err(failed(place))?;
    }
    // SAFETY: These calls take no pointers that are used. The order matters.
    let is_done = unsafe {
        libc::setgroups(0, std::ptr::null()) == 0
            && libc::setgid(group) == 0
            && libc::setuid(user) == 0
    };
    match is_done {
        true => Ok(true),
        false => Err(failed("becoming another user")(io::Error::last_os_error())),
    }
}

/// Runs until the system stops.
pub fn serve() -> Result<(), String> {
    if !become_user()? {
        eprintln!("models: there is no user '{USER}', so there is no service");
        // The unit says that this is not to be tried again.
        std::process::exit(78);
    }
    let state = State {
        config: Config::load()?,
        usage: Usage::load()?,
        ..State::default()
    };
    let service = Arc::new(Service {
        state: Mutex::new(state),
        ..Service::default()
    });
    let other = Arc::clone(&service);
    thread::spawn(move || other.engines.watch());
    let listen = |place: &str| {
        let _ = fs::remove_file(place);
        let listener = UnixListener::bind(place)?;
        fs::set_permissions(place, fs::Permissions::from_mode(0o666))?;
        Ok(listener)
    };
    let failed = |err: io::Error| describe(&err);
    let all = listen(SOCKET).map_err(failed)?;
    let passes = listen(PASS_SOCKET).map_err(failed)?;
    match TcpListener::bind(ADDRESS) {
        Ok(listener) => {
            let service = Arc::clone(&service);
            thread::spawn(move || service.accept_network(&listener));
        }
        // The rest works without it.
        Err(err) => eprintln!("models: {ADDRESS}: {}", describe(&err)),
    }
    let other = Arc::clone(&service);
    thread::spawn(move || {
        for stream in passes.incoming() {
            other.start(stream, |_| Some(From::Sandbox));
        }
    });
    for stream in all.incoming() {
        service.start(stream, |stream| {
            Peer::of(stream).map(|peer| From::User(peer.user))
        });
    }
    Ok(())
}

/// Who has the other end of a connection on this computer, as the list of the kernel says.
fn user_in(list: &str, own: SocketAddrV4, other: SocketAddrV4) -> Option<u32> {
    let shown = |address: SocketAddrV4| {
        let ip = u32::from_le_bytes(address.ip().octets());
        format!("{ip:08X}:{:04X}", address.port())
    };
    let ends = [shown(other), shown(own)];
    list.lines().find_map(|line| {
        let words: Vec<_> = line.split_whitespace().collect();
        let is_it = words.get(1..3)? == ends;
        // One that is closed already belongs to nobody, and has no number.
        (is_it && *words.get(9)? != "0").then(|| words[7].parse().ok())?
    })
}

fn user_of_network(stream: &TcpStream) -> Option<u32> {
    let list = fs::read_to_string("/proc/net/tcp").ok()?;
    match (stream.local_addr().ok()?, stream.peer_addr().ok()?) {
        (SocketAddr::V4(own), SocketAddr::V4(other)) => user_in(&list, own, other),
        _ => None,
    }
}

impl Request {
    /// Nothing if there are no more.
    fn read<S: Read + Write>(input: &mut BufReader<S>) -> io::Result<Option<Self>> {
        let Some(lines) = Lines::read(input)? else {
            return Ok(None);
        };
        if lines.get("expect").is_some() {
            input
                .get_mut()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        let mut body = Vec::new();
        let is_chunked = lines.get("transfer-encoding").is_some();
        let len = match lines.get("content-length") {
            Some(text) => text.parse().map_err(io::Error::other)?,
            None => 0,
        };
        if is_chunked {
            read_chunks(input, &mut body, LONGEST_BODY)?;
        } else if len > LONGEST_BODY {
            return Err(io::Error::other("the request is too long"));
        } else if input.by_ref().take(len).read_to_end(&mut body)? as u64 != len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut words = lines.first.split(' ').map(str::to_owned);
        let (method, path) = (words.next(), words.next());
        Ok(Some(Self {
            method: method.unwrap_or_default(),
            path: path.unwrap_or_default(),
            lines,
            body,
        }))
    }

    /// What the program gives as its key.
    fn pass(&self) -> Option<&str> {
        let bearer = self.lines.get("authorization").and_then(|text| {
            let (kind, pass) = text.split_once(' ')?;
            kind.eq_ignore_ascii_case("bearer").then_some(pass.trim())
        });
        bearer.or_else(|| self.lines.get("x-api-key"))
    }

    fn json(&self) -> Answer<Value> {
        serde_json::from_slice(&self.body)
            .map_err(|err| Refusal(400, format!("the request is no JSON: {err}")))
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Other",
    }
}

fn reply(output: &mut impl Write, status: u16, body: &Value) -> io::Result<()> {
    let body = body.to_string();
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        reason(status),
        body.len()
    );
    output.write_all((head + &body).as_bytes())
}

/// Sends a request to a provider, and reads the beginning of the answer.
fn send(
    provider: &Provider,
    method: &str,
    path: &str,
    fields: &[(&str, &str)],
    body: &[u8],
) -> Answer<(Head, Body)> {
    let failed = |message: String| Refusal(502, format!("the provider does not answer: {message}"));
    let url = Url::parse(&format!("{}{path}", provider.address)).map_err(failed)?;
    let way = Way {
        connect_time: Some(CONNECT_TIME),
        max_time: Some(ANSWER_TIME),
        ..Way::default()
    };
    let connection = http::connect(&url, &way, Instant::now(), &mut Times::default());
    let mut connection = connection.map_err(|err| failed(err.message))?;
    let mut text = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: ristux-models\r\nConnection: close\r\n",
        url.path,
        url.place()
    );
    for (name, value) in fields {
        text += &format!("{name}: {value}\r\n");
    }
    if let Some(key) = &provider.key {
        text += &match provider.api {
            Api::OpenAi => format!("Authorization: Bearer {key}\r\n"),
            Api::Anthropic => format!("x-api-key: {key}\r\n"),
        };
    }
    if provider.api == Api::Anthropic && !fields.iter().any(|field| field.0 == "anthropic-version")
    {
        text += "anthropic-version: 2023-06-01\r\n";
    }
    if method == "POST" {
        let len = body.len();
        text += &format!("Content-Type: application/json\r\nContent-Length: {len}\r\n");
    }
    text += "\r\n";
    let mut bytes = text.into_bytes();
    bytes.extend_from_slice(body);
    connection
        .write_all(&bytes)
        .and_then(|()| connection.flush())
        .map_err(|err| failed(describe(&err)))?;
    let mut input = BufReader::new(connection);
    let head = Head::read(&mut input).map_err(|err| failed(err.message))?;
    let body = Body::new(input, &head, false);
    if matches!(head.status, 401 | 403) {
        // The answer can have a part of the key.
        return refuse(
            502,
            "the provider refuses the key; root can set it with 'models add'",
        );
    }
    Ok((head, body))
}

/// All models that a provider has.
pub fn models_of(provider: &Provider) -> Answer<Vec<String>> {
    let (head, body) = send(provider, "GET", "/models", &[], b"")?;
    let mut text = Vec::new();
    let read = body.take(LONGEST_BODY).read_to_end(&mut text);
    read.map_err(|err| Refusal(502, describe(&err)))?;
    let value: Value = serde_json::from_slice(&text).unwrap_or_default();
    let list = value["data"].as_array().filter(|_| head.status == 200);
    let Some(list) = list else {
        return refuse(
            502,
            "the provider does not say which models it has; name them",
        );
    };
    let ids = list.iter().filter_map(|model| model["id"].as_str());
    Ok(ids.map(str::to_owned).collect())
}

/// What a request will count for, once it has ended.
struct Ticket {
    user: u32,
    pass: Option<String>,
    reserved: u64,
    model: String,
}

impl Service {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn accept_network(self: &Arc<Self>, listener: &TcpListener) {
        for stream in listener.incoming() {
            self.start(stream, |stream| user_of_network(stream).map(From::Network));
        }
    }

    /// Answers a connection in a thread of its own.
    fn start<S: Read + Write + Send + 'static>(
        self: &Arc<Self>,
        stream: io::Result<S>,
        from: fn(&S) -> Option<From>,
    ) {
        let Ok(mut stream) = stream else {
            // Most likely there are too many files. That gets better when others have ended.
            return thread::sleep(Duration::from_millis(100));
        };
        if self.connections.fetch_add(1, Ordering::Relaxed) >= MOST_CONNECTIONS {
            self.connections.fetch_sub(1, Ordering::Relaxed);
            let message = json!({"error": {"message": "too many connections"}});
            let _ = reply(&mut stream, 503, &message);
            return;
        }
        let service = Arc::clone(self);
        thread::spawn(move || {
            if let Some(from) = from(&stream) {
                // Whoever has gone does not need an answer.
                let _ = service.answer(&mut BufReader::new(stream), from);
            }
            service.connections.fetch_sub(1, Ordering::Relaxed);
        });
    }

    fn answer<S: Read + Write>(&self, input: &mut BufReader<S>, from: From) -> io::Result<()> {
        // The passes that were made for this connection go with it.
        let mut passes = Vec::new();
        let result = loop {
            let request = match Request::read(input) {
                Ok(Some(request)) => request,
                Ok(None) => break Ok(()),
                Err(err) => {
                    let message = json!({"error": {"message": describe(&err)}});
                    break reply(input.get_mut(), 400, &message);
                }
            };
            let is_last = request.lines.first.ends_with("/1.0")
                || request.lines.get("connection") == Some("close");
            let result = match self.handle(&request, from, input.get_mut(), &mut passes) {
                Ok(Some(value)) => reply(input.get_mut(), 200, &value),
                Ok(None) => Ok(()),
                Err(Refusal(status, message)) => {
                    let kind = if status == 429 { "budget" } else { "refused" };
                    let error =
                        json!({"error": {"message": message, "type": kind, "code": status}});
                    reply(input.get_mut(), status, &error)
                }
            };
            if result.is_err() || is_last {
                break result;
            }
        };
        let mut state = self.state();
        passes
            .iter()
            .for_each(|pass| drop(state.passes.remove(pass)));
        result
    }

    /// Returns what to answer, unless that has already happened.
    fn handle(
        &self,
        request: &Request,
        from: From,
        output: &mut impl Write,
        passes: &mut Vec<String>,
    ) -> Answer<Option<Value>> {
        // A page in a browser must not use the models.
        if matches!(from, From::Network(_)) && request.lines.get("origin").is_some() {
            return refuse(403, "pages cannot use this");
        }
        let pass = request.pass();
        let pass = pass.filter(|pass| self.state().passes.contains_key(*pass));
        let user = match (from, pass) {
            (_, Some(pass)) => self.state().passes.get(pass).map(|pass| pass.user),
            (From::User(user) | From::Network(user), None) => Some(user),
            (From::Sandbox, None) => None,
        };
        let Some(user) = user else {
            return refuse(
                401,
                "a sandbox needs a pass; 'sandbox run --model' gives one",
            );
        };
        let (path, _) = request.path.split_once('?').unwrap_or((&request.path, ""));
        match (&*request.method, path, from) {
            ("GET", "/v1/models", _) => Ok(Some(self.list(pass))),
            ("POST", _, _) if path.starts_with("/v1/") => {
                self.pass_on(request, user, pass, output).map(|()| None)
            }
            ("GET", "/usage", From::User(_)) if pass.is_none() => Ok(Some(self.usage(user))),
            ("POST", "/pass", From::User(_)) if pass.is_none() => {
                let (name, value) = self.make_pass(user, &request.json()?)?;
                passes.push(name);
                Ok(Some(value))
            }
            ("POST", "/admin", From::User(0)) if pass.is_none() => {
                self.change(&request.json()?).map(Some)
            }
            ("POST", "/admin", _) => refuse(403, "only root can change this"),
            _ => refuse(404, format!("there is no {path} here")),
        }
    }

    fn list(&self, pass: Option<&str>) -> Value {
        let state = self.state();
        let only = pass
            .and_then(|pass| state.passes.get(pass))
            .map(|pass| &pass.model);
        let config = &state.config;
        let default = config.find(DEFAULT);
        let models = config
            .models
            .iter()
            .filter(|model| only.is_none_or(|only| *only == model.full_name()))
            .map(|model| {
                let api = config
                    .providers
                    .get(&model.provider)
                    .map(|provider| provider.api.name());
                json!({
                    "id": config.short_name(model),
                    "object": "model",
                    "owned_by": model.provider,
                    "api": api,
                    "is_default": default == Some(model),
                })
            });
        json!({"object": "list", "data": models.collect::<Vec<_>>()})
    }

    fn usage(&self, user: u32) -> Value {
        let state = self.state();
        json!({
            "today": today(),
            "used": state.usage.tokens(&today(), user),
            "budget": state.config.budget(user),
            "budgets": if user == 0 { json!(state.config.budgets) } else { Value::Null },
            "days": state.usage.to_json((user != 0).then_some(user)),
        })
    }

    fn make_pass(&self, user: u32, wanted: &Value) -> Answer<(String, Value)> {
        let mut bytes = [0; 16];
        let read = fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
        read.map_err(|err| Refusal(503, describe(&err)))?;
        let name: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let name = format!("pass-{name}");
        let mut state = self.state();
        let model = wanted["model"].as_str().unwrap_or(DEFAULT);
        let model = find(&state.config, model)?;
        let shown = state.config.short_name(&model);
        let pass = Pass {
            user,
            model: model.full_name(),
            limit: wanted["tokens"].as_u64(),
            used: 0,
            reserved: 0,
        };
        state.passes.insert(name.clone(), pass);
        let value = json!({"pass": name, "model": shown});
        Ok((name, value))
    }

    /// Changes the settings for root.
    fn change(&self, wanted: &Value) -> Answer<Value> {
        let text = |name: &str| wanted[name].as_str().unwrap_or_default().to_owned();
        let name = text("name");
        let mut answer = json!({});
        // Asking the provider takes time, so this comes before the lock.
        let new = match &*text("do") {
            "add" => Some(self.new_provider(&name, wanted)?),
            _ => None,
        };
        let mut state = self.state();
        let config = &mut state.config;
        let old = config.providers.get(&name).cloned();
        match &*text("do") {
            "add" => {
                let name = name.clone();
                if let Some((provider, ids)) = new {
                    answer["models"] = json!(ids.len());
                    config.models.retain(|model| model.provider != name);
                    config.models.extend(ids.into_iter().map(|id| Model {
                        provider: name.clone(),
                        id,
                    }));
                    config.providers.insert(name, provider);
                }
            }
            "remove" => {
                if config.providers.remove(&name).is_none() {
                    return refuse(404, format!("there is no provider '{name}'"));
                }
                config.models.retain(|model| model.provider != name);
            }
            "default" => config.default = Some(find(config, &name)?.full_name()),
            "budget" => match wanted["tokens"].as_u64() {
                Some(tokens) => drop(config.budgets.insert(name.clone(), tokens)),
                None => drop(config.budgets.remove(&name)),
            },
            other => return refuse(400, format!("unknown: '{other}'")),
        }
        config.save().map_err(|err| Refusal(503, err))?;
        let new = config.providers.get(&name).cloned();
        drop(state);
        if let Some(old) = old
            && !new.is_some_and(|new| new.is_same_file(&old))
        {
            self.engines.forget(&old);
        }
        Ok(answer)
    }

    fn new_provider(&self, name: &str, wanted: &Value) -> Answer<(Provider, Vec<String>)> {
        let is_usual = |char: char| char.is_ascii_alphanumeric() || "-_.".contains(char);
        if name.is_empty() || !name.chars().all(is_usual) {
            return refuse(
                400,
                "the name of a provider has letters, digits, '-', '_', and '.'",
            );
        }
        let address = wanted["address"].as_str().unwrap_or_default();
        if let Some(file) = address.strip_prefix(engine::SCHEME) {
            return self.new_file(file, wanted);
        }
        let address = address.trim_end_matches('/');
        let url = Url::parse(address).map_err(|err| Refusal(400, err))?;
        if !address.contains("://") || !matches!(&*url.scheme, "http" | "https") {
            return refuse(400, "the address has to begin with http:// or https://");
        }
        let api = wanted["api"].as_str().unwrap_or("openai");
        let api = Api::from_name(api);
        let api = api.ok_or_else(|| Refusal(400, "the API can be openai or anthropic".into()))?;
        let key = match wanted["key"].as_str() {
            Some(key) if key.chars().any(|char| char.is_control() || char == ' ') => {
                return refuse(400, "the key has characters that no key has");
            }
            Some(key) => Some(key.to_owned()).filter(|key| !key.is_empty()),
            // The old one stays, but must not go to another computer.
            None => {
                let old = self.state().config.providers.get(name).cloned();
                old.filter(|old| old.address == address)
                    .and_then(|old| old.key)
            }
        };
        let address = address.to_owned();
        let provider = Provider {
            address,
            api,
            key,
            context: None,
        };
        let named = wanted["models"].as_array().into_iter().flatten();
        let named: Vec<_> = named.filter_map(Value::as_str).map(str::to_owned).collect();
        let ids = match named.is_empty() {
            true => models_of(&provider)?,
            false => named,
        };
        Ok((provider, ids))
    }

    /// A model that runs on this computer. It is started, to see that it works.
    fn new_file(&self, file: &str, wanted: &Value) -> Answer<(Provider, Vec<String>)> {
        if !file.starts_with('/') {
            return refuse(400, "the file needs a path from the root directory");
        }
        if ["key", "api"].iter().any(|name| wanted[name].is_string()) {
            return refuse(400, "a file has neither a key nor another API");
        }
        let provider = Provider {
            address: format!("{}{file}", engine::SCHEME),
            api: Api::OpenAi,
            key: None,
            context: wanted["context"].as_u64().and_then(|n| n.try_into().ok()),
        };
        let mut named = wanted["models"].as_array().into_iter().flatten();
        let id = match (named.next().and_then(Value::as_str), named.next()) {
            (_, Some(_)) => return refuse(400, "a file has only one model"),
            (Some(id), None) => id.to_owned(),
            (None, None) => engine::name_of(file),
        };
        self.engines.get(&provider)?;
        Ok((provider, vec![id]))
    }

    /// Checks the budgets of a user and of a pass, and counts a request as running.
    fn begin(&self, user: u32, pass: Option<&str>, model: &Model, tokens: u64) -> Answer<Ticket> {
        let mut state = self.state();
        let state = &mut *state;
        let reserved = state.reserved.entry(user).or_default();
        // One request can always run if anything is left, because nobody knows how much it takes.
        let is_over = |used: u64, reserved: u64, limit: Option<u64>| {
            let left = limit.map(|limit| limit.saturating_sub(used));
            left.is_some_and(|left| {
                left == 0 || reserved > 0 && reserved.saturating_add(tokens) > left
            })
        };
        let used = state.usage.tokens(&today(), user);
        if is_over(used, *reserved, state.config.budget(user)) {
            return refuse(429, "the budget of this user for today is used up");
        }
        if let Some(pass) = pass.and_then(|pass| state.passes.get_mut(pass)) {
            if is_over(pass.used, pass.reserved, pass.limit) {
                return refuse(429, "the budget of this sandbox is used up");
            }
            pass.reserved = pass.reserved.saturating_add(tokens);
        }
        *reserved = reserved.saturating_add(tokens);
        Ok(Ticket {
            user,
            pass: pass.map(str::to_owned),
            reserved: tokens,
            model: model.full_name(),
        })
    }

    /// Counts what a request has taken, or nothing if it did not work.
    fn end(&self, ticket: &Ticket, count: Option<Count>) {
        let mut state = self.state();
        let taken = count.unwrap_or_default().tokens();
        if let Some(reserved) = state.reserved.get_mut(&ticket.user) {
            *reserved = reserved.saturating_sub(ticket.reserved);
        }
        let pass = ticket.pass.as_ref();
        if let Some(pass) = pass.and_then(|pass| state.passes.get_mut(pass)) {
            pass.reserved = pass.reserved.saturating_sub(ticket.reserved);
            pass.used = pass.used.saturating_add(taken);
        }
        if let Some(count) = count {
            state.usage.add(&today(), ticket.user, &ticket.model, count);
            if let Err(err) = state.usage.save() {
                eprintln!("models: {err}");
            }
        }
    }

    fn pass_on(
        &self,
        request: &Request,
        user: u32,
        pass: Option<&str>,
        output: &mut impl Write,
    ) -> Answer<()> {
        let rest = request.path.strip_prefix("/v1").unwrap_or_default();
        let is_usual = |char: char| char.is_ascii_alphanumeric() || "/_-?=&.".contains(char);
        if !rest.chars().all(is_usual) || rest.contains("..") {
            return refuse(404, "this path is not passed on");
        }
        let mut body = request.json()?;
        let (model, provider) = {
            let state = self.state();
            let only = pass
                .and_then(|pass| state.passes.get(pass))
                .map(|pass| &*pass.model);
            let name = body["model"].as_str().unwrap_or(DEFAULT);
            let model = match (only, name) {
                (Some(only), DEFAULT) => find(&state.config, only)?,
                _ => find(&state.config, name)?,
            };
            if only.is_some_and(|only| only != model.full_name()) {
                return refuse(403, format!("this sandbox may not use '{name}'"));
            }
            let provider = state.config.providers.get(&model.provider).cloned();
            (model, provider)
        };
        let Some(provider) = provider else {
            return refuse(503, "the provider is gone");
        };
        let is_messages = rest.starts_with("/messages");
        if is_messages != (provider.api == Api::Anthropic) {
            let path = match provider.api {
                Api::OpenAi => "/v1/chat/completions",
                Api::Anthropic => "/v1/messages",
            };
            return refuse(400, format!("'{}' has to be asked at {path}", model.id));
        }
        if !body.is_object() {
            return refuse(400, "the request is no JSON object");
        }
        body["model"] = json!(model.id);
        let is_stream = body["stream"] == json!(true);
        if is_stream && rest.starts_with("/chat/completions") {
            if !body["stream_options"].is_object() {
                body["stream_options"] = json!({});
            }
            // Otherwise nobody says how many tokens it was.
            body["stream_options"]["include_usage"] = json!(true);
        }
        let text = body.to_string();
        let ticket = self.begin(user, pass, &model, meter::estimate(&body, text.len()))?;
        let given = FIELDS
            .iter()
            .filter_map(|name| Some((*name, request.lines.get(name)?)));
        let fields: Vec<_> = given.collect();
        // The engine must stay until the answer has ended.
        let engine = provider.file().map(|_| self.engines.get(&provider));
        let sent = engine.transpose().and_then(|engine| {
            let provider = engine.as_ref().map_or(&provider, |engine| &engine.provider);
            let sent = send(provider, "POST", rest, &fields, text.as_bytes())?;
            Ok((sent, engine))
        });
        let ((head, mut answer), _engine) = match sent {
            Ok(sent) => sent,
            Err(refusal) => {
                self.end(&ticket, None);
                return Err(refusal);
            }
        };
        let mut meter = Meter::new(is_stream);
        let copied = copy(&head, &mut answer, output, &mut meter);
        let (input, out) = meter.finish(text.len());
        let count = Count {
            requests: 1,
            input,
            output: out,
        };
        self.end(&ticket, (head.status == 200).then_some(count));
        // The answer has begun, so it cannot become another one. The connection ends.
        copied.map_err(|_| Refusal(502, "the answer broke off".into()))
    }
}

fn find(config: &Config, name: &str) -> Answer<Model> {
    if config.models.is_empty() {
        return refuse(
            404,
            "there are no models yet; root can add some with 'models add'",
        );
    }
    let found = config.find(name).cloned();
    found.ok_or_else(|| {
        Refusal(
            404,
            format!("there is no model '{name}'; 'models' lists them"),
        )
    })
}

/// Passes an answer on while it comes.
fn copy(
    head: &Head,
    answer: &mut impl Read,
    output: &mut impl Write,
    meter: &mut Meter,
) -> io::Result<()> {
    let kind = head.get("content-type").unwrap_or("application/json");
    let mut text = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {kind}\r\nTransfer-Encoding: chunked\r\n",
        head.status,
        reason(head.status)
    );
    if let Some(time) = head.get("retry-after") {
        text += &format!("Retry-After: {time}\r\n");
    }
    output.write_all((text + "\r\n").as_bytes())?;
    let mut buffer = vec![0; 16 << 10];
    loop {
        let len = answer.read(&mut buffer)?;
        meter.feed(&buffer[..len]);
        let mut chunk = format!("{len:x}\r\n").into_bytes();
        chunk.extend_from_slice(&buffer[..len]);
        chunk.extend_from_slice(b"\r\n");
        output.write_all(&chunk)?;
        output.flush()?;
        if len == 0 {
            return Ok(());
        }
    }
}

/// Passes connections from the network of a sandbox on to the service.
pub fn relay() -> Result<(), String> {
    let failed = |err: io::Error| format!("{ADDRESS}: {}", describe(&err));
    let listener = TcpListener::bind(ADDRESS).map_err(failed)?;
    // Whoever has started this waits for the line.
    println!("ready");
    for stream in listener.incoming().flatten() {
        thread::spawn(move || {
            let Ok(service) = UnixStream::connect(Path::new(PASS_SOCKET)) else {
                return;
            };
            let (Ok(mut from), Ok(mut to)) = (stream.try_clone(), service.try_clone()) else {
                return;
            };
            thread::spawn(move || {
                let _ = io::copy(&mut from, &mut to);
                let _ = to.shutdown(std::net::Shutdown::Write);
            });
            let (mut service, mut stream) = (service, stream);
            let _ = io::copy(&mut service, &mut stream);
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_users() {
        let list = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
            0: 0100007F:102D 0100007F:C000 01 00000000:00000000 00:00000000 00000000    61        0 7 1\n   \
            1: 0100007F:C000 0100007F:102D 01 00000000:00000000 00:00000000 00000000  1000        0 9 1\n   \
            2: 0100007F:C001 0100007F:102D 04 00000000:00000000 00:00000000 00000000     0        0 0 1\n";
        let at = |port| SocketAddrV4::new([127, 0, 0, 1].into(), port);
        assert_eq!(user_in(list, at(0x102d), at(0xc000)), Some(1000));
        assert_eq!(user_in(list, at(0x102d), at(0xc001)), None);
        assert_eq!(user_in(list, at(0x102d), at(0xc002)), None);
    }

    fn service() -> Service {
        let mut state = State::default();
        let model = Model {
            provider: "p".into(),
            id: "m".into(),
        };
        state.config.models.push(model);
        state.config.budgets.insert("5".into(), 1000);
        Service {
            state: Mutex::new(state),
            ..Service::default()
        }
    }

    #[test]
    fn budgets() {
        let service = service();
        let model = service.state().config.models[0].clone();
        let (pass, _) = service.make_pass(6, &json!({"tokens": 100})).ok().unwrap();
        let begin = |user, pass, tokens| service.begin(user, pass, &model, tokens);
        // The first may be big, but nothing beside it that does not fit.
        let first = begin(5, None, 5000).ok().unwrap();
        assert!(matches!(begin(5, None, 10), Err(Refusal(429, _))));
        service.end(
            &first,
            Some(Count {
                requests: 1,
                input: 900,
                output: 50,
            }),
        );
        let small = begin(5, None, 10).ok().unwrap();
        assert!(begin(5, None, 30).is_ok());
        assert!(begin(5, None, 30).is_err());
        service.end(
            &small,
            Some(Count {
                requests: 1,
                input: 50,
                output: 0,
            }),
        );
        assert!(begin(5, None, 1).is_err());
        // Others have no limit, but their sandboxes can.
        assert!(begin(6, None, 5000).is_ok());
        let inside = begin(6, Some(&pass), 60).ok().unwrap();
        assert!(begin(6, Some(&pass), 60).is_err());
        service.end(
            &inside,
            Some(Count {
                requests: 1,
                input: 100,
                output: 1,
            }),
        );
        assert!(begin(6, Some(&pass), 1).is_err());
    }

    #[test]
    fn answers() {
        struct Both(io::Cursor<Vec<u8>>, Vec<u8>);
        impl Read for Both {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.0.read(buffer)
            }
        }
        impl Write for Both {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.1.write(data)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let service = service();
        let ask = |text: &str, from| {
            let both = Both(io::Cursor::new(text.as_bytes().to_vec()), Vec::new());
            let mut input = BufReader::new(both);
            service.answer(&mut input, from).unwrap();
            String::from_utf8(input.into_inner().1).unwrap()
        };
        let get = "GET /v1/models HTTP/1.1\r\n\r\n";
        let twice = ask(&get.repeat(2), From::User(5));
        assert_eq!(twice.matches("\"id\":\"m\"").count(), 2);
        assert!(ask(get, From::Sandbox).starts_with("HTTP/1.1 401 "));
        let admin = "POST /admin HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        assert!(ask(admin, From::User(5)).starts_with("HTTP/1.1 403 "));
        // Somebody could reach that with a page in a browser.
        assert!(ask(admin, From::Network(0)).starts_with("HTTP/1.1 403 "));
        let post = "POST /v1/../x HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        assert!(ask(post, From::User(5)).starts_with("HTTP/1.1 404 "));
        let pass = "POST /pass HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        assert!(ask(pass, From::User(5)).contains("\"pass\":\"pass-"));
        assert!(service.state().passes.is_empty());
    }
}
