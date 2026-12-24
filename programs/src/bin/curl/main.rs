//! Gets what is at an address, or sends something there.

mod cookies;
mod http;
mod options;
mod show;
mod tls;
mod url;

use std::{
    env,
    fs::{self, File},
    io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write},
    process::ExitCode,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ristux_programs::{describe, end_with_reader, pack, path};

use crate::{
    cookies::Jar,
    http::{Body, Connection, Head, Times},
    options::{Options, remote_name},
    show::Progress,
    url::Url,
};

/// Why something did not work, with the number that curl ends with then.
#[derive(Debug, Clone)]
pub struct Failure {
    pub status: u8,
    pub message: String,
}

impl Failure {
    pub fn new(status: u8, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

/// What is known about a transfer at its end, for `-w`.
#[derive(Default)]
pub struct Facts {
    pub url: String,
    pub last_url: Option<Url>,
    pub head: Head,
    pub method: String,
    pub times: Times,
    pub redirect_time: Duration,
    pub total: Duration,
    pub downloaded: u64,
    pub uploaded: u64,
    pub request_size: u64,
    pub head_size: u64,
    pub redirects: u64,
    pub connects: u64,
    pub retries: u32,
    pub location: Option<String>,
    pub file: Option<String>,
    pub remote: Option<std::net::SocketAddr>,
    pub local: Option<std::net::SocketAddr>,
    pub failure: Option<Failure>,
    pub index: usize,
}

/// What is sent after the head of a request.
enum Content {
    Data(Vec<u8>),
    File(File, u64),
    /// Its length is not known, so it goes in chunks.
    Input,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() as i64)
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let at = |index: usize| u32::from(chunk.get(index).copied().unwrap_or(0));
        let bits = at(0) << 16 | at(1) << 8 | at(2);
        for digit in 0..4 {
            text.push(match digit > chunk.len() {
                true => '=',
                false => char::from(DIGITS[(bits >> (18 - 6 * digit) & 63) as usize]),
            });
        }
    }
    text
}

fn main() -> ExitCode {
    end_with_reader();
    let args = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let hint = "curl: try 'curl --help' for more information";
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(failure) => {
            eprintln!("curl: {}\n{hint}", failure.message);
            return ExitCode::from(failure.status);
        }
    };
    if options.wants_help {
        print!("{}", options::HELP);
        return ExitCode::SUCCESS;
    }
    if options.wants_version {
        let version = env!("CARGO_PKG_VERSION");
        println!(
            "curl {version} (ristux) rustls\nProtocols: file http https\nFeatures: libz SSL UnixSockets zstd"
        );
        return ExitCode::SUCCESS;
    }
    if options.urls.is_empty() {
        eprintln!("curl: (2) no URL specified\n{hint}");
        return ExitCode::from(2);
    }
    let mut jar = Jar::default();
    jar.is_used = options.cookie_jar.is_some();
    for text in options.cookies.iter().filter(|text| !text.contains('=')) {
        jar.is_used = true;
        // A file that is missing only turns cookies on.
        let _ = jar.read(text.as_bytes());
    }
    let mut status = 0;
    let mut heads = Vec::new();
    for (index, text) in options.urls.iter().enumerate() {
        let output = match options.outputs.get(index) {
            Some(output) => Some(output.clone()),
            None if options.all_remote_names => Some(None),
            None => None,
        };
        let mut facts = Facts {
            url: text.clone(),
            index,
            ..Facts::default()
        };
        let failure = transfer(text, output, &options, &mut jar, &mut heads, &mut facts).err();
        if let Some(failure) = &failure {
            status = failure.status;
            if !options.is_silent || options.shows_errors {
                eprintln!("curl: ({}) {}", failure.status, failure.message);
            }
        }
        facts.failure = failure;
        if let Some(format) = &options.write_out {
            show::write_out(format, &facts);
        }
        if status != 0 && options.is_early {
            break;
        }
    }
    let write = |file: &Option<String>, data: &[u8]| match file.as_deref() {
        None => Ok(()),
        Some("-") => io::stdout().write_all(data),
        Some(file) => fs::write(path(file.as_bytes()), data),
    };
    let result = write(&options.head_file, &heads)
        .and_then(|()| write(&options.cookie_jar, jar.text().as_bytes()));
    if let Err(err) = result {
        eprintln!("curl: ({}) Failed writing: {}", 23, describe(&err));
        status = 23;
    }
    ExitCode::from(status)
}

/// Where an answer goes. Files are made when the first of it comes.
struct Output {
    name: Option<String>,
    file: Option<File>,
    makes_dirs: bool,
    start: u64,
}

impl Output {
    fn new(output: Option<Option<String>>, url: &Url, options: &Options) -> Result<Self, Failure> {
        let mut name = match output {
            None => None,
            Some(Some(name)) => Some(name).filter(|name| name != "-"),
            Some(None) => Some(remote_name(&url.path)),
        };
        if let (Some(directory), Some(file)) = (&options.output_dir, &name)
            && !file.starts_with('/')
        {
            name = Some(format!("{directory}/{file}"));
        }
        Ok(Self {
            name,
            file: None,
            makes_dirs: options.makes_dirs,
            start: 0,
        })
    }

    fn open(&mut self) -> io::Result<()> {
        let Some(name) = self.name.as_ref().filter(|_| self.file.is_none()) else {
            return Ok(());
        };
        let place = path(name.as_bytes());
        if let Some(directory) = place.parent().filter(|_| self.makes_dirs) {
            fs::create_dir_all(directory)?;
        }
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(self.start == 0)
            .open(place)?;
        file.seek(SeekFrom::Start(self.start))?;
        self.file = Some(file);
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), Failure> {
        let result = self.open().and_then(|()| match &mut self.file {
            Some(file) => file.write_all(data),
            None => {
                let mut out = io::stdout().lock();
                out.write_all(data).and_then(|()| out.flush())
            }
        });
        result.map_err(|err| {
            let place = self.name.as_deref().unwrap_or("the output");
            Failure::new(
                23,
                format!("Failure writing output to {place}: {}", describe(&err)),
            )
        })
    }

    /// Throws away what was written, for another attempt.
    fn restart(&mut self) {
        if let Some(file) = &mut self.file {
            let _ = file.set_len(self.start);
            let _ = file.seek(SeekFrom::Start(self.start));
        }
    }
}

fn transfer(
    text: &str,
    output: Option<Option<String>>,
    options: &Options,
    jar: &mut Jar,
    heads: &mut Vec<u8>,
    facts: &mut Facts,
) -> Result<(), Failure> {
    let mut url = Url::parse(text).map_err(|message| Failure::new(3, message))?;
    if !options.keeps_dots {
        url.shorten();
    }
    let mut output = Output::new(output, &url, options)?;
    facts.file.clone_from(&output.name);
    if url.scheme == "file" {
        return local(&url, options, &mut output, facts);
    }
    let mut query = options.query.clone();
    if options.is_get {
        query.extend(
            options
                .data
                .as_ref()
                .map(|data| String::from_utf8_lossy(data).into_owned()),
        );
    }
    if !query.is_empty() {
        let sign = if url.path.contains('?') { '&' } else { '?' };
        url.path = format!("{}{sign}{}", url.path, query.join("&"));
    }
    if let Some(name) = output
        .name
        .as_ref()
        .filter(|_| options.start.as_deref() == Some("-"))
    {
        output.start = fs::metadata(path(name.as_bytes())).map_or(0, |meta| meta.len());
    } else if let Some(start) = &options.start {
        output.start = start
            .parse()
            .map_err(|_| Failure::new(2, "option -C: expected a proper numerical parameter"))?;
    }
    let mut delay = Duration::from_secs(1);
    loop {
        let result = follow(url.clone(), options, &mut output, jar, heads, facts);
        let status = facts.head.status;
        let is_passing = match &result {
            Err(failure) => match failure.status {
                28 | 6 => true,
                7 => options.retries_refused || options.retries_all,
                22 => matches!(status, 408 | 429 | 500 | 502 | 503 | 504) || options.retries_all,
                23 => false,
                _ => options.retries_all,
            },
            Ok(()) => matches!(status, 408 | 429 | 500 | 502 | 503 | 504),
        };
        if !is_passing || facts.retries >= options.retries {
            return result;
        }
        facts.retries += 1;
        let wished = facts
            .head
            .get("retry-after")
            .and_then(|text| text.parse().ok())
            .map(Duration::from_secs);
        let wait = options
            .retry_delay
            .filter(|delay| !delay.is_zero())
            .or(wished)
            .unwrap_or(delay);
        if !options.is_silent {
            let left = options.retries - facts.retries + 1;
            let why = match &result {
                Err(failure) if failure.status == 28 => "timeout",
                Err(failure) if failure.status == 7 => "connection refused",
                Err(failure) if failure.status != 22 => "error",
                _ => "HTTP error",
            };
            eprintln!(
                "Warning: Problem: {why}. Will retry in {} seconds. {left} retries left.",
                wait.as_secs()
            );
        }
        output.restart();
        thread::sleep(wait);
        delay = (delay * 2).min(Duration::from_secs(600));
    }
}

/// Shows a file of this computer.
fn local(
    url: &Url,
    options: &Options,
    output: &mut Output,
    facts: &mut Facts,
) -> Result<(), Failure> {
    let name = url::unescape(&url.path);
    let shown = String::from_utf8_lossy(&name).into_owned();
    let mut file = File::open(path(&name))
        .map_err(|_| Failure::new(37, format!("Couldn't open file {shown}")))?;
    if options.only_head {
        let meta = file
            .metadata()
            .map_err(|err| Failure::new(37, describe(&err)))?;
        let time = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        let time = show::date(time.map_or(0, |time| time.as_secs() as i64));
        let text = format!(
            "Content-Length: {}\r\nAccept-ranges: bytes\r\nLast-Modified: {time}\r\n\r\n",
            meta.len()
        );
        return output.write(text.as_bytes());
    }
    let mut buffer = vec![0; 1 << 16];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => {
                return output
                    .open()
                    .map_err(|err| Failure::new(23, describe(&err)));
            }
            Ok(len) => output.write(&buffer[..len])?,
            Err(err) => return Err(Failure::new(26, describe(&err))),
        }
        facts.downloaded += buffer.len() as u64;
    }
}

/// Asks, and asks again elsewhere when the answer says so.
fn follow(
    mut url: Url,
    options: &Options,
    output: &mut Output,
    jar: &mut Jar,
    heads: &mut Vec<u8>,
    facts: &mut Facts,
) -> Result<(), Failure> {
    let first = url.clone();
    let start = Instant::now();
    let mut has_content = !options.is_get;
    let is_data = options.data.is_some() || !options.form.is_empty();
    let mut method = None;
    facts.redirects = 0;
    let mut progress = Progress::new(options, output.name.is_some());
    loop {
        if !matches!(url.scheme.as_str(), "http" | "https") {
            return Err(Failure::new(
                1,
                format!("Protocol \"{}\" not supported", url.scheme),
            ));
        }
        let is_known = options.trusts_location
            || (&url.scheme, &url.host, url.port()) == (&first.scheme, &first.host, first.port());
        facts.last_url = Some(url.clone());
        let begin = Instant::now();
        let mut times = Times::default();
        facts.connects += 1;
        let connection = http::connect(&url, options, begin, &mut times);
        facts.times = times;
        facts.total = start.elapsed();
        let mut connection = connection?;
        (facts.remote, facts.local) = (connection.remote, connection.local);
        let content = if has_content { content(options)? } else { None };
        let (request, body) = request(
            &url,
            options,
            jar,
            content,
            method.as_deref(),
            is_known,
            output.start,
            facts,
        )?;
        send(
            &mut connection,
            &request,
            body,
            options,
            facts,
            &mut progress,
        )?;
        times.ready = begin.elapsed();
        let mut input = BufReader::with_capacity(1 << 16, connection);
        let result = receive(&mut input, options, &mut progress, heads, facts);
        times.first = begin.elapsed();
        facts.times = times;
        facts.total = start.elapsed();
        let head = result.map_err(|failure| timed(failure, start, "0 bytes"))?;
        if jar.is_used {
            for (_, value) in head
                .fields
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
            {
                jar.set(&url, value, now());
            }
        }
        let is_moved = matches!(head.status, 301 | 302 | 303 | 307 | 308);
        let target = head
            .get("location")
            .filter(|_| is_moved)
            .map(|text| url.join(text));
        let target = match target {
            Some(Ok(target)) => Some(target),
            _ => None,
        };
        facts.location = target
            .as_ref()
            .filter(|_| !options.follows)
            .map(Url::to_string);
        if options.shows_head || options.only_head {
            output.write(&head.text)?;
        }
        if let Some(target) = target.filter(|_| options.follows) {
            facts.redirects += 1;
            let most = options.max_redirects.unwrap_or(50);
            if facts.redirects > most {
                facts.redirects = most;
                return Err(Failure::new(
                    47,
                    format!("Maximum ({most}) redirects followed"),
                ));
            }
            // What was sent once is not sent again, except where the server insists.
            let changes =
                matches!(head.status, 301..=303) && !options.keeps_method.contains(&head.status);
            if changes && facts.method != "HEAD" && (head.status == 303 || is_data) {
                has_content = false;
                method = Some(String::from("GET"));
            }
            let fragment = target.fragment.clone().or(url.fragment);
            url = Url { fragment, ..target };
            facts.redirect_time = start.elapsed();
            if options.is_verbose {
                eprintln!("* Issue another request to this URL: '{url}'");
            }
            continue;
        }
        if options.fails && head.status >= 400 {
            progress.end();
            return Err(Failure::new(
                22,
                format!("The requested URL returned error: {}", head.status),
            ));
        }
        let is_partial = head.status == 206;
        if output.start > 0 && !is_partial {
            if head.status == 416 {
                return Ok(());
            }
            if head.status < 300 {
                return Err(Failure::new(
                    33,
                    "HTTP server does not seem to support byte ranges. Cannot resume.",
                ));
            }
        }
        let has_none = facts.method == "HEAD" || matches!(head.status, 204 | 304);
        let body = Body::new(input, &head, has_none);
        let all = body.left();
        let received = |count: u64| match all {
            Some(all) => format!("{count} out of {all} bytes"),
            None => format!("{count} bytes"),
        };
        let result = download(body, &head, options, output, facts, &mut progress);
        facts.total = start.elapsed();
        progress.end();
        result.map_err(|failure| timed(failure, start, &received(facts.downloaded)))?;
        if options.keeps_time
            && let (Some(file), Some(time)) = (
                &output.file,
                head.get("last-modified").and_then(cookies::date),
            )
        {
            let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(time.max(0) as u64));
        }
        return match options.fails_with_body && head.status >= 400 {
            true => Err(Failure::new(
                22,
                format!("The requested URL returned error: {}", head.status),
            )),
            false => Ok(()),
        };
    }
}

/// Says how long it took until there was no more time.
fn timed(failure: Failure, start: Instant, received: &str) -> Failure {
    match failure.status {
        28 => {
            let after = start.elapsed().as_millis();
            Failure::new(
                28,
                format!("Operation timed out after {after} milliseconds with {received} received"),
            )
        }
        _ => failure,
    }
}

/// The type of a file for a form.
fn kind(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "gif" => "image/gif",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "txt" => "text/plain",
        "htm" | "html" => "text/html",
        "pdf" => "application/pdf",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

fn form(options: &Options) -> Result<(String, Vec<u8>), Failure> {
    // The bytes of each instance of this type begin with random numbers.
    let mut random = [0; 11];
    let read = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut random));
    read.map_err(|err| Failure::new(26, describe(&err)))?;
    let digits: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let border = format!("------------------------{digits}");
    let mut data = Vec::new();
    for (text, is_plain) in &options.form {
        let (name, value) = text.split_once('=').unwrap_or((text, ""));
        let mut parts = value.split(';');
        let mut value = if *is_plain {
            value
        } else {
            parts.next().unwrap_or_default()
        }
        .to_owned();
        let (mut kind_of, mut file_name) = (None, None);
        for part in parts.filter(|_| !is_plain) {
            match part.trim().split_once('=') {
                Some(("type", text)) => kind_of = Some(text.to_owned()),
                Some(("filename", text)) => file_name = Some(text.trim_matches('"').to_owned()),
                _ => value += &format!(";{part}"),
            }
        }
        let load = |name: &str| {
            let mut content = Vec::new();
            let result = match name {
                "-" => io::stdin().read_to_end(&mut content).map(|_| content),
                name => fs::read(path(name.as_bytes())),
            };
            result.map_err(|_| {
                Failure::new(26, "Failed to open/read local data from file/application")
            })
        };
        let content = match value.chars().next().filter(|_| !is_plain) {
            Some('@') => {
                let file = &value[1..];
                let short = file.rsplit('/').next().unwrap_or(file);
                file_name = file_name.or_else(|| Some(short.to_owned()));
                kind_of = kind_of.or_else(|| Some(kind(file).to_owned()));
                load(file)?
            }
            Some('<') => load(&value[1..])?,
            _ => value.into_bytes(),
        };
        let quote = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
        data.extend_from_slice(
            format!(
                "--{border}\r\nContent-Disposition: form-data; name=\"{}\"",
                quote(name)
            )
            .as_bytes(),
        );
        if let Some(file_name) = file_name {
            data.extend_from_slice(format!("; filename=\"{}\"", quote(&file_name)).as_bytes());
        }
        data.extend_from_slice(b"\r\n");
        if let Some(kind) = kind_of {
            data.extend_from_slice(format!("Content-Type: {kind}\r\n").as_bytes());
        }
        data.extend_from_slice(b"\r\n");
        data.extend_from_slice(&content);
        data.extend_from_slice(b"\r\n");
    }
    data.extend_from_slice(format!("--{border}--\r\n").as_bytes());
    Ok((format!("multipart/form-data; boundary={border}"), data))
}

/// What is sent, and its type.
fn content(options: &Options) -> Result<Option<(Content, Option<String>)>, Failure> {
    if !options.form.is_empty() {
        let (kind, data) = form(options)?;
        return Ok(Some((Content::Data(data), Some(kind))));
    }
    if let Some(data) = &options.data {
        let kind = if options.is_json {
            "application/json"
        } else {
            "application/x-www-form-urlencoded"
        };
        return Ok(Some((Content::Data(data.clone()), Some(kind.to_owned()))));
    }
    let Some(name) = &options.upload else {
        return Ok(None);
    };
    if name == "-" || name == "." {
        return Ok(Some((Content::Input, None)));
    }
    let file =
        File::open(path(name.as_bytes())).and_then(|file| Ok((file.metadata()?.len(), file)));
    let (len, file) =
        file.map_err(|_| Failure::new(26, "Failed to open/read local data from file/application"))?;
    Ok(Some((Content::File(file, len), None)))
}

/// Writes the head of a request.
#[expect(clippy::too_many_arguments, reason = "each decides about a line")]
fn request(
    url: &Url,
    options: &Options,
    jar: &Jar,
    content: Option<(Content, Option<String>)>,
    method: Option<&str>,
    is_known: bool,
    start: u64,
    facts: &mut Facts,
) -> Result<(String, Option<Content>), Failure> {
    let usual = match &content {
        _ if options.only_head => "HEAD",
        Some((Content::File(..) | Content::Input, _)) => "PUT",
        Some(_) => "POST",
        None => "GET",
    };
    facts.method = match (&options.method, method) {
        (Some(method), _) => method.clone(),
        (None, method) => method.unwrap_or(usual).to_owned(),
    };
    let mut path = url.path.clone();
    if let (Some(name), Some((Content::File(..), _))) = (&options.upload, &content)
        && path.ends_with('/')
    {
        path += name.rsplit('/').next().unwrap_or_default();
    }
    let version = if options.is_http10 { "1.0" } else { "1.1" };
    let mut text = format!("{} {path} HTTP/{version}\r\n", facts.method);
    let own = |name: &str| {
        options.fields.iter().find(|field| {
            let end = field.find([':', ';']).unwrap_or(field.len());
            field[..end].eq_ignore_ascii_case(name)
        })
    };
    let mut add = |name: &str, value: Option<String>| {
        if let Some(value) = value.filter(|_| own(name).is_none()) {
            text += &format!("{name}: {value}\r\n");
        }
    };
    add("Host", Some(url.place()));
    let user = options
        .user
        .clone()
        .filter(|_| is_known)
        .or_else(|| url.user.clone());
    let user = user.map(|(name, password)| {
        format!("Basic {}", base64(format!("{name}:{password}").as_bytes()))
    });
    let bearer = options
        .bearer
        .as_ref()
        .filter(|_| is_known)
        .map(|token| format!("Bearer {token}"));
    add("Authorization", bearer.or(user));
    let range = options
        .range
        .clone()
        .or_else(|| (start > 0).then(|| format!("{start}-")));
    add("Range", range.map(|range| format!("bytes={range}")));
    let agent = options
        .agent
        .clone()
        .unwrap_or_else(|| format!("curl/{}", env!("CARGO_PKG_VERSION")));
    add("User-Agent", Some(agent).filter(|agent| !agent.is_empty()));
    let accept = if options.is_json {
        "application/json"
    } else {
        "*/*"
    };
    add("Accept", Some(accept.into()));
    add(
        "Accept-Encoding",
        options.is_packed.then(|| "gzip, zstd".into()),
    );
    add("Referer", options.referer.clone());
    let mut cookies: Vec<String> = jar.get(url, now()).into_iter().collect();
    cookies.extend(
        options
            .cookies
            .iter()
            .filter(|text| text.contains('=') && is_known)
            .cloned(),
    );
    add(
        "Cookie",
        Some(cookies.join("; ")).filter(|text| !text.is_empty()),
    );
    if let Some(since) = &options.since {
        let (since, sign) = match since.strip_prefix('-') {
            Some(since) => (since, "If-Unmodified-Since"),
            None => (since.as_str(), "If-Modified-Since"),
        };
        let file = fs::metadata(ristux_programs::path(since.as_bytes()))
            .and_then(|meta| meta.modified())
            .ok();
        let file = file
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| time.as_secs() as i64);
        add(sign, file.or_else(|| cookies::date(since)).map(show::date));
    }
    for field in &options.fields {
        // Secrets are only for the host that they were given for.
        let end = field.find([':', ';']).unwrap_or(field.len());
        let is_secret = field[..end].eq_ignore_ascii_case("authorization")
            || field[..end].eq_ignore_ascii_case("cookie");
        if is_secret && !is_known {
            continue;
        }
        match field.split_once(':') {
            Some((_, value)) if value.trim().is_empty() => {}
            Some((name, value)) => text += &format!("{name}: {}\r\n", value.trim()),
            None if field.ends_with(';') => {
                text += &format!("{}:\r\n", field.trim_end_matches(';'))
            }
            None => {}
        }
    }
    let mut add = |name: &str, value: String| {
        if own(name).is_none() {
            text += &format!("{name}: {value}\r\n");
        }
    };
    let body = content.map(|(body, kind)| {
        match &body {
            Content::Data(data) => add("Content-Length", data.len().to_string()),
            Content::File(_, len) => add("Content-Length", len.to_string()),
            Content::Input => add("Transfer-Encoding", "chunked".into()),
        }
        if let Some(kind) = kind {
            add("Content-Type", kind);
        }
        body
    });
    text += "\r\n";
    if text.lines().any(|line| line.contains(['\r', '\0'])) {
        return Err(Failure::new(
            43,
            "A line of the request contains control characters",
        ));
    }
    Ok((text, body))
}

fn send(
    connection: &mut Connection,
    head: &str,
    body: Option<Content>,
    options: &Options,
    facts: &mut Facts,
    progress: &mut Progress,
) -> Result<(), Failure> {
    if options.is_verbose {
        head.lines().for_each(|line| eprintln!("> {line}"));
    }
    facts.request_size += head.len() as u64;
    let fail = |err: io::Error| Failure::new(55, format!("Send failure: {}", describe(&err)));
    connection.write_all(head.as_bytes()).map_err(fail)?;
    let (mut input, len): (Box<dyn Read>, _) = match body {
        None => return connection.flush().map_err(fail),
        Some(Content::Data(data)) => {
            let len = data.len() as u64;
            (Box::new(Cursor::new(data)), Some(len))
        }
        // Never more than was announced, also when the file grows.
        Some(Content::File(file, len)) => (Box::new(file.take(len)), Some(len)),
        Some(Content::Input) => (Box::new(io::stdin()), None),
    };
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = input
            .read(&mut buffer)
            .map_err(|err| Failure::new(26, describe(&err)))?;
        if len.is_none() {
            connection
                .write_all(format!("{read:x}\r\n").as_bytes())
                .map_err(fail)?;
        }
        // The server can have seen enough, and its answer is what counts then.
        if let Err(err) = connection.write_all(&buffer[..read]) {
            return if err.kind() == io::ErrorKind::BrokenPipe {
                Ok(())
            } else {
                Err(fail(err))
            };
        }
        if len.is_none() {
            connection.write_all(b"\r\n").map_err(fail)?;
        }
        if read == 0 {
            return connection.flush().map_err(fail);
        }
        facts.uploaded += read as u64;
        progress.sent(facts.uploaded, len);
    }
}

fn receive(
    input: &mut BufReader<Connection>,
    options: &Options,
    progress: &mut Progress,
    heads: &mut Vec<u8>,
    facts: &mut Facts,
) -> Result<Head, Failure> {
    loop {
        let head = Head::read(input)?;
        progress.start();
        heads.extend_from_slice(&head.text);
        facts.head_size += head.text.len() as u64;
        if options.is_verbose {
            String::from_utf8_lossy(&head.text)
                .lines()
                .for_each(|line| eprintln!("< {line}"));
        }
        facts.head.clone_from(&head);
        // The real answer comes after these.
        if head.status >= 200 || head.status == 101 {
            return Ok(head);
        }
    }
}

/// Counts what arrives, and tells how far it is.
struct Watched<'a> {
    body: Body,
    count: &'a mut u64,
    progress: &'a mut Progress,
    all: Option<u64>,
    failure: Option<io::Error>,
}

impl Read for Watched<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.body.read(buffer) {
            Ok(len) => {
                *self.count += len as u64;
                self.progress.received(*self.count, self.all);
                Ok(len)
            }
            Err(err) => {
                // Unpacking would change what went wrong.
                self.failure = Some(io::Error::new(err.kind(), err.to_string()));
                Err(err)
            }
        }
    }
}

fn download(
    body: Body,
    head: &Head,
    options: &Options,
    output: &mut Output,
    facts: &mut Facts,
    progress: &mut Progress,
) -> Result<(), Failure> {
    let all = body.left();
    if let (Some(max), Some(all)) = (options.max_size, all)
        && all > max
    {
        return Err(Failure::new(63, "Maximum file size exceeded"));
    }
    facts.downloaded = 0;
    let mut watched = Watched {
        body,
        count: &mut facts.downloaded,
        progress,
        all,
        failure: None,
    };
    let encoding = head
        .get("content-encoding")
        .filter(|_| options.is_packed)
        .unwrap_or("identity");
    let mut buffer = vec![0; 1 << 16];
    let result = if matches!(encoding, "identity" | "") || all == Some(0) {
        copy(&mut watched, &mut buffer, output)
    } else {
        let mut input = BufReader::new(&mut watched);
        let bad = || Failure::new(61, "Unrecognized or bad HTTP Content or Transfer-Encoding");
        match pack::unpack_any(&mut input) {
            Ok(mut unpacked) => copy(&mut unpacked, &mut buffer, output),
            Err(_) => Err(bad()),
        }
    };
    if let Some(err) = watched.failure.take() {
        return Err(match err.kind() {
            io::ErrorKind::UnexpectedEof => Failure::new(18, err.to_string()),
            _ => http::receiving(&err),
        });
    }
    result?;
    // An empty answer makes an empty file.
    if !options.only_head {
        output
            .open()
            .map_err(|err| Failure::new(23, describe(&err)))?;
    }
    Ok(())
}

fn copy(input: &mut dyn Read, buffer: &mut [u8], output: &mut Output) -> Result<(), Failure> {
    loop {
        match input.read(buffer) {
            Ok(0) => return Ok(()),
            Ok(len) => output.write(&buffer[..len])?,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(http::receiving(&err)),
        }
    }
}
