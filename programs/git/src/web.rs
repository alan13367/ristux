//! Repositories that are reached over HTTP, and who one is there.

use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
    time::Instant,
};

use gix::bstr::ByteSlice;
use ristux_programs::http::{
    Body, Connection, Failure, Head, Times, Way, connect, tls::Trust, url::Url,
};

use crate::{
    settings::Settings,
    stop::{Result, fatal},
};

/// A server with a repository.
pub struct Web {
    url: Url,
    way: Way,
    /// Sent with each request, as `http.extraHeader` asks.
    fields: Vec<(String, String)>,
    login: Option<Login>,
    settings: Settings,
    idle: Option<BufReader<Connection>>,
}

/// An answer, whose connection can be used again after all of it was read.
pub struct Answer<'a> {
    web: &'a mut Web,
    body: Option<BufReader<Body>>,
    can_stay: bool,
}

impl Read for Answer<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.body.as_mut().map_or(Ok(0), |body| body.read(buffer))
    }
}

impl BufRead for Answer<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.body.as_mut().map_or(Ok(&[]), BufRead::fill_buf)
    }

    fn consume(&mut self, count: usize) {
        if let Some(body) = &mut self.body {
            body.consume(count);
        }
    }
}

impl Drop for Answer<'_> {
    fn drop(&mut self) {
        if let Some(mut body) = self.body.take().filter(|_| self.can_stay)
            && matches!(body.read(&mut [0]), Ok(0))
        {
            self.web.idle = body.into_inner().into_connection();
        }
    }
}

fn base64(bytes: &[u8]) -> String {
    const SIGNS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let mut number = 0u32;
        for at in 0..3 {
            number = number << 8 | u32::from(chunk.get(at).copied().unwrap_or(0));
        }
        for at in 0..4 {
            let sign = SIGNS[(number >> (18 - 6 * at) & 63) as usize];
            text.push(if at > chunk.len() {
                '='
            } else {
                char::from(sign)
            });
        }
    }
    text
}

impl Web {
    pub fn new(address: &str, settings: Settings) -> Result<Self> {
        let url = match Url::parse(address) {
            Ok(url) => url,
            Err(why) => return fatal(format!("unable to access '{address}': {why}")),
        };
        let is_checked = settings.flag("http.sslVerify", true)
            && std::env::var_os("GIT_SSL_NO_VERIFY").is_none();
        let fields = settings.all("http.extraHeader");
        let fields = fields.iter().filter_map(|field| {
            let (name, value) = field.split_once(':')?;
            Some((name.to_owned(), value.trim().to_owned()))
        });
        let login = url.user.clone().filter(|(_, word)| !word.is_empty());
        Ok(Self {
            way: Way {
                trust: Trust {
                    accepts_all: !is_checked,
                    authorities: settings.get("http.sslCAInfo"),
                    certificate: None,
                },
                ..Way::default()
            },
            fields: fields.collect(),
            login: login.map(|(user, word)| Login {
                user,
                word,
                is_new: false,
            }),
            url,
            settings,
            idle: None,
        })
    }

    /// The address without what is secret.
    fn shown(&self) -> String {
        let place = self.url.place();
        format!(
            "{}://{place}{}/",
            self.url.scheme,
            self.url.path.trim_end_matches('/')
        )
    }

    fn failed<T>(&self, why: &str) -> Result<T> {
        fatal(format!("unable to access '{}': {why}", self.shown()))
    }

    fn exchange(
        &mut self,
        url: &Url,
        head: &[u8],
        content: &[u8],
    ) -> std::result::Result<(Head, BufReader<Connection>), Failure> {
        let once = |mut input: BufReader<Connection>| {
            let output = input.get_mut();
            let sent = output
                .write_all(head)
                .and_then(|()| output.write_all(content))
                .and_then(|()| output.flush());
            sent.map_err(|err| {
                Failure::new(
                    55,
                    format!("Send failure: {}", ristux_programs::describe(&err)),
                )
            })?;
            loop {
                let answer = Head::read(&mut input)?;
                // `100 Continue` and the like come before the answer.
                if answer.status >= 200 {
                    return Ok((answer, input));
                }
            }
        };
        // The server can have closed a connection that waited.
        if let Some(idle) = self.idle.take()
            && let Ok(done) = once(idle)
        {
            return Ok(done);
        }
        let stream = connect(url, &self.way, Instant::now(), &mut Times::default())?;
        once(BufReader::with_capacity(1 << 16, stream))
    }

    /// Sends a request for something below the repository. Asks for a password if one is needed.
    pub fn send(
        &mut self,
        path: &str,
        fields: &[(&str, &str)],
        content: Option<&[u8]>,
    ) -> Result<Answer<'_>> {
        let mut url = self.url.clone();
        url.path = format!("{}{path}", self.url.path.trim_end_matches('/'));
        let mut hops = 0;
        loop {
            let method = if content.is_some() { "POST" } else { "GET" };
            let mut head = format!(
                "{method} {} HTTP/1.1\r\nHost: {}\r\n",
                url.path,
                url.place()
            );
            let agent = std::env::var("GIT_USER_AGENT").ok();
            let agent = agent.or_else(|| self.settings.get("http.userAgent"));
            let agent = agent.unwrap_or_else(|| format!("git/{}", crate::VERSION));
            head += &format!("User-Agent: {agent}\r\nPragma: no-cache\r\n");
            if let Some(login) = &self.login {
                let both = format!("{}:{}", login.user, login.word);
                head += &format!("Authorization: Basic {}\r\n", base64(both.as_bytes()));
            }
            for (name, value) in fields {
                head += &format!("{name}: {value}\r\n");
            }
            for (name, value) in &self.fields {
                head += &format!("{name}: {value}\r\n");
            }
            if let Some(content) = content {
                head += &format!("Content-Length: {}\r\n", content.len());
            }
            head += "\r\n";
            let (answer, input) =
                match self.exchange(&url, head.as_bytes(), content.unwrap_or_default()) {
                    Ok(found) => found,
                    Err(why) => return self.failed(&why.message),
                };
            let body = Body::new(input, &answer, matches!(answer.status, 204 | 304));
            match answer.status {
                200..=299 => {
                    if let Some(login) = self.login.as_mut().filter(|login| login.is_new) {
                        login.is_new = false;
                        login.clone().tell(&self.settings, &self.url, "store");
                    }
                    let is_closed = answer
                        .get("connection")
                        .is_some_and(|text| text.eq_ignore_ascii_case("close"));
                    return Ok(Answer {
                        can_stay: !is_closed && answer.version != "1.0",
                        body: Some(BufReader::with_capacity(1 << 16, body)),
                        web: self,
                    });
                }
                301 | 302 | 303 | 307 | 308 if content.is_none() && hops < 20 => {
                    hops += 1;
                    let place = answer.get("location").unwrap_or_default();
                    let new = match url.join(place) {
                        Ok(new) => new,
                        Err(why) => return self.failed(&why),
                    };
                    if new.scheme != "https" && new.scheme != "http"
                        || url.scheme == "https" && new.scheme != "https"
                    {
                        return self.failed("the server led to an address that is not secure");
                    }
                    // Another server must not get to know the password.
                    if new.place() != url.place() {
                        self.login = None;
                    }
                    if let Some(base) = new.path.strip_suffix(path) {
                        self.url = Url {
                            path: base.to_owned(),
                            user: self.url.user.clone(),
                            ..new.clone()
                        };
                        let shown = self.shown();
                        eprintln!("warning: redirecting to {shown}");
                    }
                    url = new;
                }
                401 => {
                    if let Some(login) = self.login.take() {
                        login.tell(&self.settings, &self.url, "erase");
                        return fatal(format!("Authentication failed for '{}'", self.shown()));
                    }
                    self.login = Some(Login::find(&self.settings, &self.url)?);
                }
                404 => return fatal(format!("repository '{}' not found", self.shown())),
                status => {
                    let why = format!("The requested URL returned error: {status}");
                    return self.failed(&why);
                }
            }
        }
    }
}

/// A name and a password or token.
#[derive(Clone, Default)]
pub struct Login {
    pub user: String,
    pub word: String,
    /// Whether it has not worked yet.
    is_new: bool,
}

/// The programs that know passwords, from the settings that fit the address.
fn helpers(settings: &Settings, url: &Url) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for (place, value) in settings.below("credential", "helper") {
        let fits = place.is_empty()
            || Url::parse(&place).is_ok_and(|known| {
                known.scheme == url.scheme
                    && known.place() == url.place()
                    && url.path.starts_with(known.path.trim_end_matches('/'))
            });
        match value.as_str() {
            _ if !fits => {}
            // An empty one takes back those before it.
            "" => found.clear(),
            _ => found.push(value),
        }
    }
    found
}

/// Asks a helper, or tells it something.
fn ask_helper(helper: &str, action: &str, facts: &str) -> Option<String> {
    let command = match helper.strip_prefix('!') {
        Some(command) => format!("{command} {action}"),
        None if helper.starts_with('/') => format!("{helper} {action}"),
        None => format!("git credential-{helper} {action}"),
    };
    let mut child = Command::new("sh")
        .args(["-c", &command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    // One that does not listen is as good as none.
    let _ = child.stdin.take()?.write_all(facts.as_bytes());
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    child.wait().ok()?.success().then_some(text)
}

fn facts(url: &Url, settings: &Settings) -> String {
    let mut text = format!("protocol={}\nhost={}\n", url.scheme, url.place());
    if settings.flag("credential.useHttpPath", false) {
        text += &format!("path={}\n", url.path.trim_start_matches('/'));
    }
    text
}

impl Login {
    /// Finds out who the user is: from helpers, or by asking.
    pub fn find(settings: &Settings, url: &Url) -> Result<Self> {
        let known = url
            .user
            .as_ref()
            .map(|user| user.0.clone())
            .filter(|user| !user.is_empty());
        let mut login = Self {
            user: known
                .or_else(|| settings.get("credential.username"))
                .unwrap_or_default(),
            word: String::new(),
            is_new: true,
        };
        for helper in helpers(settings, url) {
            let mut asked = facts(url, settings);
            if !login.user.is_empty() {
                asked += &format!("username={}\n", login.user);
            }
            let text = ask_helper(&helper, "get", &(asked + "\n")).unwrap_or_default();
            for line in text.lines() {
                match line.split_once('=') {
                    Some(("username", user)) => login.user = user.to_owned(),
                    Some(("password", word)) => login.word = word.to_owned(),
                    _ => {}
                }
            }
            if !login.user.is_empty() && !login.word.is_empty() {
                return Ok(login);
            }
        }
        let place = format!("{}://{}", url.scheme, url.place());
        if login.user.is_empty() {
            login.user = ask(settings, "Username", &place, true)?;
        }
        let named = format!("{}://{}@{}", url.scheme, login.user, url.place());
        login.word = ask(settings, "Password", &named, false)?;
        Ok(login)
    }

    /// Tells the helpers that it worked or did not work.
    pub fn tell(self, settings: &Settings, url: &Url, action: &str) {
        let text = format!(
            "{}username={}\npassword={}\n\n",
            facts(url, settings),
            self.user,
            self.word
        );
        for helper in helpers(settings, url) {
            ask_helper(&helper, action, &text);
        }
    }
}

/// Asks the user for something, with a program for that or on the terminal.
fn ask(settings: &Settings, what: &str, place: &str, is_shown: bool) -> Result<String> {
    let question = format!("{what} for '{place}': ");
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let program = env("GIT_ASKPASS")
        .or_else(|| settings.get("core.askPass"))
        .or_else(|| env("SSH_ASKPASS"));
    if let Some(program) = program
        && let Ok(output) = Command::new(&program).arg(&question).output()
        && output.status.success()
    {
        return Ok(ByteSlice::lines(&output.stdout[..])
            .next()
            .unwrap_or_default()
            .to_str_lossy()
            .into_owned());
    }
    let start = format!("could not read {what} for '{place}'");
    if env("GIT_TERMINAL_PROMPT")
        .is_some_and(|value| matches!(value.as_str(), "0" | "false" | "no"))
    {
        return fatal(format!("{start}: terminal prompts disabled"));
    }
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty");
    let mut terminal = match terminal {
        Ok(terminal) => terminal,
        Err(err) => return fatal(format!("{start}: {}", ristux_programs::describe(&err))),
    };
    terminal.write_all(question.as_bytes())?;
    let hidden = if is_shown {
        None
    } else {
        Hidden::new(&terminal)
    };
    let mut answer = String::new();
    BufReader::new(&terminal).read_line(&mut answer)?;
    if hidden.is_some() {
        drop(hidden);
        terminal.write_all(b"\n")?;
    }
    Ok(answer.trim_end_matches(['\r', '\n']).to_owned())
}

/// While this is there, the terminal does not show what is typed.
struct Hidden {
    terminal: std::os::fd::RawFd,
    before: libc::termios,
}

impl Hidden {
    fn new(terminal: &std::fs::File) -> Option<Self> {
        use std::os::fd::AsRawFd;
        let terminal = terminal.as_raw_fd();
        // SAFETY: The structure is plain data, and the calls only fill it in and read it.
        unsafe {
            let mut before: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(terminal, &raw mut before) != 0 {
                return None;
            }
            let mut quiet = before;
            quiet.c_lflag &= !libc::ECHO;
            libc::tcsetattr(terminal, libc::TCSAFLUSH, &raw const quiet);
            Some(Self { terminal, before })
        }
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: The file is open as long as this is there, and the structure was filled in.
        unsafe { libc::tcsetattr(self.terminal, libc::TCSAFLUSH, &raw const self.before) };
    }
}

/// What a helper is told about a login, line by line.
struct Facts {
    scheme: String,
    host: String,
    path: String,
    user: String,
    word: String,
}

fn read_facts() -> Result<Facts> {
    let mut facts = Facts {
        scheme: String::new(),
        host: String::new(),
        path: String::new(),
        user: String::new(),
        word: String::new(),
    };
    for line in io::stdin().lines() {
        let line = line?;
        match line.split_once('=') {
            Some(("protocol", value)) => facts.scheme = value.into(),
            Some(("host", value)) => facts.host = value.into(),
            Some(("path", value)) => facts.path = value.into(),
            Some(("username", value)) => facts.user = value.into(),
            Some(("password", value)) => facts.word = value.into(),
            Some(("url", value)) => {
                if let Ok(url) = Url::parse(value) {
                    facts.host = url.place();
                    facts.path = url.path.trim_start_matches('/').to_owned();
                    facts.scheme = url.scheme;
                    if let Some((user, word)) = url.user {
                        (facts.user, facts.word) = (user, word);
                    }
                }
            }
            _ if line.is_empty() => break,
            _ => {}
        }
    }
    Ok(facts)
}

/// `git credential fill`, `approve`, and `reject`.
pub fn credential(words: &[String]) -> Result {
    let action = words.first().map_or("", String::as_str);
    if !matches!(action, "fill" | "approve" | "reject") {
        eprintln!("usage: git credential (fill|approve|reject|capability)");
        return Err(crate::stop::Stop::Status(129));
    }
    let facts = read_facts()?;
    let settings = Settings::here();
    let url = Url {
        scheme: facts.scheme,
        host: facts.host.split(':').next().unwrap_or_default().to_owned(),
        port: facts
            .host
            .split_once(':')
            .and_then(|parts| parts.1.parse().ok()),
        path: format!("/{}", facts.path),
        user: Some((facts.user.clone(), facts.word.clone())).filter(|user| !user.0.is_empty()),
        ..Url::default()
    };
    let login = Login {
        user: facts.user,
        word: facts.word,
        is_new: true,
    };
    match action {
        "fill" => {
            let is_known = !login.user.is_empty() && !login.word.is_empty();
            let login = if is_known {
                login
            } else {
                Login::find(&settings, &url)?
            };
            println!("protocol={}\nhost={}", url.scheme, url.place());
            println!("username={}\npassword={}", login.user, login.word);
        }
        "approve" if !login.word.is_empty() => login.tell(&settings, &url, "store"),
        "approve" => {}
        _ => login.tell(&settings, &url, "erase"),
    }
    Ok(())
}

/// Hides signs that mean something in an address, as Git writes them.
fn coded(text: &str) -> String {
    let plain = |byte: &u8| byte.is_ascii_alphanumeric() || b"-_.~".contains(byte);
    let show = |byte: u8| match plain(&byte) {
        true => char::from(byte).to_string(),
        false => format!("%{byte:02x}"),
    };
    text.bytes().map(show).collect()
}

/// Reads a line of the file with passwords, where the `:` before a port can be hidden.
fn read_known(line: &str) -> std::result::Result<Url, String> {
    match line.rsplit_once('@') {
        Some((start, place)) => Url::parse(&format!(
            "{start}@{}",
            place.replacen("%3a", ":", 1).replacen("%3A", ":", 1)
        )),
        None => Url::parse(line),
    }
}

/// `git credential-store`, which keeps passwords in a file that only the user can read.
pub fn credential_store(words: &[String]) -> Result {
    let mut file = None;
    let mut action = "";
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.strip_prefix("--file") {
            Some("") => file = words.next().cloned(),
            Some(name) => file = Some(name.trim_start_matches('=').to_owned()),
            None => action = word,
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let file = file.unwrap_or_else(|| format!("{home}/.git-credentials"));
    let file = match file.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => file,
    };
    let facts = read_facts()?;
    let known = std::fs::read_to_string(&file).unwrap_or_default();
    let fits = |line: &str| {
        let Ok(url) = read_known(line) else {
            return false;
        };
        let user = url.user.as_ref().map_or("", |user| &user.0);
        url.scheme == facts.scheme
            && (facts.host.is_empty() || url.place() == facts.host)
            && (facts.user.is_empty() || user == facts.user)
            && (facts.path.is_empty() || url.path.trim_start_matches('/') == facts.path)
    };
    match action {
        "get" => {
            if let Some((user, word)) = known
                .lines()
                .find(|line| fits(line))
                .and_then(|line| read_known(line).ok()?.user)
            {
                println!("username={user}\npassword={word}");
            }
            return Ok(());
        }
        "store" if facts.user.is_empty() || facts.word.is_empty() || facts.host.is_empty() => {
            return Ok(());
        }
        "store" | "erase" => {}
        _ => return Ok(()),
    }
    let mut text = String::new();
    if action == "store" {
        let secret = format!("{}:{}", coded(&facts.user), coded(&facts.word));
        text += &format!("{}://{secret}@{}", facts.scheme, coded(&facts.host));
        if !facts.path.is_empty() {
            text += &format!("/{}", facts.path);
        }
        text.push('\n');
    }
    for line in known.lines().filter(|line| !fits(line)) {
        text += &format!("{line}\n");
    }
    // Nobody else may read it, from the first moment on.
    use std::os::unix::fs::OpenOptionsExt;
    let new = format!("{file}.lock");
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    output.write_all(text.as_bytes())?;
    std::fs::rename(new, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_places_are_read() {
        assert_eq!(coded("a:b/ü"), "a%3ab%2f%c3%bc");
        for line in ["http://a:b%3ac@h%3a80", "http://a:b%3Ac@h:80"] {
            let url = read_known(line).unwrap();
            assert_eq!(
                (url.place(), url.user.unwrap().1),
                ("h:80".into(), "b:c".into())
            );
        }
    }

    #[test]
    fn logins_are_encoded() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
    }
}
