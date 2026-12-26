//! Connections, requests, and answers, for the programs that speak HTTP.

pub mod tls;
pub mod url;

use std::{
    collections::VecDeque,
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use {tls::Trust, url::Url};

/// The message of an error without the number that the standard library adds.
pub fn describe(err: &io::Error) -> String {
    let text = err.to_string();
    match text.rfind(" (os error ") {
        Some(end) => text[..end].to_owned(),
        None => text,
    }
}

/// Why something did not work, with the number that `curl` ends with then.
#[derive(Debug, Clone)]
pub struct Failure {
    pub status: u8,
    pub message: String,
    /// What the system said, if it was the cause.
    pub reason: Option<String>,
}

impl Failure {
    pub fn new(status: u8, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            reason: None,
        }
    }
}

/// The bytes in letters, digits, `+`, and `/`.
pub fn base64(bytes: &[u8]) -> String {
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

/// How to reach a server.
#[derive(Default)]
pub struct Way {
    /// 4 or 6, when only addresses of that version are wanted.
    pub only_ip: Option<u8>,
    /// Addresses that are used without asking for them.
    pub resolve: Vec<(String, u16, Vec<IpAddr>)>,
    pub unix_socket: Option<String>,
    /// The longest that connecting can take.
    pub connect_time: Option<Duration>,
    /// The longest that everything can take.
    pub max_time: Option<Duration>,
    /// The longest that nothing can arrive.
    pub idle_time: Option<Duration>,
    pub trust: Trust,
    pub is_verbose: bool,
}

pub enum Stream {
    Plain(TcpStream),
    Encrypted(Box<tls::Stream>),
    Local(UnixStream),
}

/// A connection whose reads and writes end when the time for all of it is over.
pub struct Connection {
    stream: Stream,
    end: Option<Instant>,
    idle_time: Option<Duration>,
    pub remote: Option<SocketAddr>,
    pub local: Option<SocketAddr>,
}

impl Connection {
    /// Gives the socket the time that is left.
    fn set_time(&self) -> io::Result<()> {
        let left = self
            .end
            .map(|end| end.saturating_duration_since(Instant::now()));
        let Some(left) = left.into_iter().chain(self.idle_time).min() else {
            return Ok(());
        };
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match &self.stream {
            Stream::Plain(stream) => stream.set_read_timeout(Some(left)),
            Stream::Encrypted(stream) => stream.sock.set_read_timeout(Some(left)),
            Stream::Local(stream) => stream.set_read_timeout(Some(left)),
        }
    }
}

impl Read for Connection {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.set_time()?;
        match &mut self.stream {
            Stream::Plain(stream) => stream.read(buffer),
            Stream::Local(stream) => stream.read(buffer),
            Stream::Encrypted(stream) => match stream.read(buffer) {
                // Many servers do not say goodbye. What was cut off is noticed by its length.
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                result => result,
            },
        }
    }
}

impl Write for Connection {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match &mut self.stream {
            Stream::Plain(stream) => stream.write(data),
            Stream::Local(stream) => stream.write(data),
            Stream::Encrypted(stream) => stream.write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.stream {
            Stream::Plain(stream) => stream.flush(),
            Stream::Local(stream) => stream.flush(),
            Stream::Encrypted(stream) => stream.flush(),
        }
    }
}

/// When things happened, counted from the start.
#[derive(Default, Clone, Copy)]
pub struct Times {
    pub lookup: Duration,
    pub connect: Duration,
    pub secured: Duration,
    pub ready: Duration,
    pub first: Duration,
}

fn addresses(url: &Url, way: &Way) -> Result<Vec<SocketAddr>, Failure> {
    let (host, port) = (url.host.as_str(), url.port());
    for (name, wanted, address) in &way.resolve {
        if (name == "*" || name.eq_ignore_ascii_case(host)) && *wanted == port {
            return Ok(address
                .iter()
                .map(|address| SocketAddr::new(*address, port))
                .collect());
        }
    }
    let is_fitting = |address: &SocketAddr| match way.only_ip {
        Some(4) => address.is_ipv4(),
        Some(_) => address.is_ipv6(),
        None => true,
    };
    let found = match host.parse::<IpAddr>() {
        Ok(address) => vec![SocketAddr::new(address, port)],
        Err(_) => (host, port)
            .to_socket_addrs()
            .map(Iterator::collect)
            .unwrap_or_default(),
    };
    let found: Vec<_> = found.into_iter().filter(is_fitting).collect();
    match found.is_empty() {
        true => Err(Failure::new(6, format!("Could not resolve host: {host}"))),
        false => Ok(found),
    }
}

pub fn connect(
    url: &Url,
    way: &Way,
    start: Instant,
    times: &mut Times,
) -> Result<Connection, Failure> {
    let begin = Instant::now();
    let end = way.max_time.map(|time| start + time);
    if let Some(path) = &way.unix_socket {
        let stream = UnixStream::connect(path);
        let fail = |err| {
            Failure::new(
                7,
                format!(
                    "Failed to connect to {} port {} after {} ms: {}",
                    url.host,
                    url.port(),
                    begin.elapsed().as_millis(),
                    describe(&err)
                ),
            )
        };
        let stream = stream.map_err(fail)?;
        times.connect = start.elapsed();
        times.lookup = times.connect;
        return Ok(Connection {
            stream: Stream::Local(stream),
            end,
            idle_time: way.idle_time,
            remote: None,
            local: None,
        });
    }
    let addresses = addresses(url, way)?;
    times.lookup = start.elapsed();
    if way.is_verbose {
        eprintln!("* Host {}:{} was resolved.", url.shown_host(), url.port());
    }
    let limit = way.connect_time.unwrap_or(Duration::from_secs(300));
    let mut last = None;
    // Some networks lose everything that goes to addresses of one kind. A first round does not
    // wait long for any of them, so that one that works is found soon.
    const FIRST_ROUND: Duration = Duration::from_secs(2);
    let first_time = match addresses.len() {
        1 => limit,
        _ => FIRST_ROUND,
    };
    let first_round = addresses.iter().map(|address| (*address, first_time));
    let mut waiting: VecDeque<_> = first_round.collect();
    while let Some((address, time)) = waiting.pop_front() {
        let mut left = limit.saturating_sub(begin.elapsed());
        if let Some(end) = end {
            left = left.min(end.saturating_duration_since(Instant::now()));
        }
        if left.is_zero() {
            last = Some(io::ErrorKind::TimedOut.into());
            break;
        }
        if way.is_verbose {
            eprintln!("*   Trying {address}...");
        }
        let stream = match TcpStream::connect_timeout(&address, left.min(time)) {
            Ok(stream) => stream,
            Err(err) => {
                if way.is_verbose {
                    eprintln!("* connect to {address} failed: {}", describe(&err));
                }
                if err.kind() == io::ErrorKind::TimedOut && time < limit {
                    waiting.push_back((address, limit));
                }
                last = Some(err);
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        times.connect = start.elapsed();
        let (remote, local) = (stream.peer_addr().ok(), stream.local_addr().ok());
        if way.is_verbose {
            eprintln!(
                "* Connected to {} ({}) port {}",
                url.host,
                address.ip(),
                address.port()
            );
        }
        let stream = if url.scheme == "https" {
            let _ = stream.set_read_timeout(Some(left));
            let stream = tls::connect(stream, &url.host, &way.trust)?;
            let _ = stream.sock.set_read_timeout(None);
            times.secured = start.elapsed();
            if way.is_verbose {
                let version = stream
                    .conn
                    .protocol_version()
                    .map(|version| format!("{version:?}").replace("v1_", "v1."));
                let suite = stream
                    .conn
                    .negotiated_cipher_suite()
                    .map(|suite| format!("{:?}", suite.suite()));
                eprintln!(
                    "* SSL connection using {} / {}",
                    version.unwrap_or_default(),
                    suite.unwrap_or_default()
                );
                let check = if way.trust.accepts_all {
                    "not checked"
                } else {
                    "ok"
                };
                eprintln!("*  SSL certificate verify {check}.");
            }
            Stream::Encrypted(Box::new(stream))
        } else {
            Stream::Plain(stream)
        };
        return Ok(Connection {
            stream,
            end,
            idle_time: way.idle_time,
            remote,
            local,
        });
    }
    let after = begin.elapsed().as_millis();
    match last {
        Some(err)
            if !matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            let failure = Failure::new(
                7,
                format!(
                    "Failed to connect to {} port {} after {after} ms: Could not connect to server",
                    url.host,
                    url.port()
                ),
            );
            let reason = Some(describe(&err));
            Err(Failure { reason, ..failure })
        }
        _ => Err(Failure::new(
            28,
            format!("Connection timed out after {after} milliseconds"),
        )),
    }
}

/// The first lines of an answer.
#[derive(Default, Clone)]
pub struct Head {
    pub version: String,
    pub status: u16,
    pub fields: Vec<(String, String)>,
    /// As they came, for `-i`.
    pub text: Vec<u8>,
}

impl Head {
    pub fn get(&self, name: &str) -> Option<&str> {
        let is_it = |field: &&(String, String)| field.0.eq_ignore_ascii_case(name);
        self.fields
            .iter()
            .rev()
            .find(is_it)
            .map(|field| field.1.as_str())
    }

    pub fn read(input: &mut impl BufRead) -> Result<Self, Failure> {
        const LONGEST: usize = 1 << 20;
        let mut head = Self::default();
        loop {
            let mut line = Vec::new();
            let left = (LONGEST - head.text.len()) as u64;
            let len = input
                .by_ref()
                .take(left)
                .read_until(b'\n', &mut line)
                .map_err(|err| receiving(&err))?;
            if len == 0 || !line.ends_with(b"\n") {
                return Err(match head.text.len() + len {
                    0 => Failure::new(52, "Empty reply from server"),
                    LONGEST.. => Failure::new(56, "Too large response headers"),
                    _ => Failure::new(56, "Recv failure: the answer ended early"),
                });
            }
            let text = String::from_utf8_lossy(&line).trim_end().to_owned();
            if head.text.is_empty() {
                let mut words = text.splitn(3, ' ');
                head.version = words
                    .next()
                    .and_then(|word| word.strip_prefix("HTTP/"))
                    .unwrap_or_default()
                    .to_owned();
                head.status = words.next().and_then(|word| word.parse().ok()).unwrap_or(0);
                if head.version.is_empty() || head.status == 0 {
                    return Err(Failure::new(1, "Received HTTP/0.9 when not allowed"));
                }
            } else if let Some((name, value)) = text.split_once(':') {
                head.fields.push((name.to_owned(), value.trim().to_owned()));
            }
            head.text.extend_from_slice(&line);
            if text.is_empty() {
                return Ok(head);
            }
        }
    }
}

pub fn receiving(err: &io::Error) -> Failure {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Failure::new(28, "timeout"),
        _ => Failure::new(56, format!("Recv failure: {}", describe(err))),
    }
}

/// How long the content of an answer is.
enum Length {
    Known(u64),
    Chunks {
        left: u64,
        is_first: bool,
        is_over: bool,
    },
    UntilTheEnd,
}

/// The content of an answer.
pub struct Body {
    input: BufReader<Connection>,
    length: Length,
}

impl Body {
    pub fn new(input: BufReader<Connection>, head: &Head, has_none: bool) -> Self {
        let number = head
            .get("content-length")
            .and_then(|text| text.trim().parse().ok());
        let is_chunked = head
            .get("transfer-encoding")
            .is_some_and(|text| text.to_ascii_lowercase().contains("chunked"));
        let length = match (has_none, is_chunked, number) {
            (true, ..) => Length::Known(0),
            (_, true, _) => Length::Chunks {
                left: 0,
                is_first: true,
                is_over: false,
            },
            (_, _, Some(number)) => Length::Known(number),
            _ => Length::UntilTheEnd,
        };
        Self { input, length }
    }

    /// How much is still to come, if that is known.
    pub fn left(&self) -> Option<u64> {
        match self.length {
            Length::Known(left) => Some(left),
            _ => None,
        }
    }
}

impl Body {
    /// Gives the connection back for another request, if all of the content was read.
    pub fn into_connection(self) -> Option<BufReader<Connection>> {
        let is_over = match self.length {
            Length::Known(left) => left == 0,
            Length::Chunks { is_over, .. } => is_over,
            Length::UntilTheEnd => false,
        };
        is_over.then_some(self.input)
    }
}

impl Read for Body {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let early = |message: String| Err(io::Error::new(io::ErrorKind::UnexpectedEof, message));
        match &mut self.length {
            Length::UntilTheEnd => self.input.read(buffer),
            Length::Known(0) => Ok(0),
            Length::Known(left) => {
                let max = buffer
                    .len()
                    .min(usize::try_from(*left).unwrap_or(usize::MAX));
                let len = self.input.read(&mut buffer[..max])?;
                if len == 0 && max > 0 {
                    return early(format!("end of response with {left} bytes missing"));
                }
                *left -= len as u64;
                Ok(len)
            }
            Length::Chunks { is_over: true, .. } => Ok(0),
            Length::Chunks {
                left,
                is_first,
                is_over,
            } => {
                let ended = || {
                    early(String::from(
                        "transfer closed with outstanding read data remaining",
                    ))
                };
                if *left == 0 {
                    let mut line = String::new();
                    if !*is_first {
                        self.input.read_line(&mut line)?;
                        line.clear();
                    }
                    *is_first = false;
                    self.input.by_ref().take(1 << 16).read_line(&mut line)?;
                    let digits = line.split(';').next().unwrap_or_default().trim();
                    if line.is_empty() {
                        return ended();
                    }
                    let Ok(len) = u64::from_str_radix(digits, 16) else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid chunk size",
                        ));
                    };
                    if len == 0 {
                        // More fields can follow.
                        while line.trim() != "" {
                            line.clear();
                            self.input.by_ref().take(1 << 16).read_line(&mut line)?;
                        }
                        *is_over = true;
                        return Ok(0);
                    }
                    *left = len;
                }
                let max = buffer
                    .len()
                    .min(usize::try_from(*left).unwrap_or(usize::MAX));
                let len = self.input.read(&mut buffer[..max])?;
                if len == 0 && max > 0 {
                    return ended();
                }
                *left -= len as u64;
                Ok(len)
            }
        }
    }
}
