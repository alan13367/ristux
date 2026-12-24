//! Asks other computers for an answer, like the `ping` of iputils.

use std::{
    collections::BTreeMap,
    ffi::CStr,
    fs,
    io::{self, Write},
    mem,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::{self, ExitCode},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

use ristux_programs::{
    args::{self, Known},
    describe,
};

const HELP: &str = "
Usage
  ping [options] <destination>

Options:
  <destination>      DNS name or IP address
  -3                 RTT precision (do not round up the result time)
  -a                 use audible ping
  -A                 use adaptive ping
  -c <count>         stop after <count> replies
  -D                 print timestamps
  -f                 flood ping
  -h                 print help and exit
  -I <interface>     either interface name or address
  -i <interval>      seconds between sending each packet
  -l <preload>       send <preload> number of packages while waiting replies
  -n                 no reverse DNS name resolution, override -H
  -O                 report outstanding replies
  -p <pattern>       contents of padding byte
  -q                 quiet output
  -s <size>          use <size> as number of data bytes to be sent
  -t <ttl>           define time to live
  -v                 verbose output
  -V                 print version and exit
  -w <deadline>      reply wait <deadline> in seconds
  -W <timeout>       time to wait for response

IPv4 options:
  -4                 use IPv4
  -b                 allow pinging broadcast

For more details see ping(8).
";

const KNOWN: Known = Known {
    short: "346aAbBc:CdDfhHi:I:l:LM:nOp:qrs:S:t:UvVw:W:",
    long: &[("help", 'h'), ("version", 'V')],
    stops_early: false,
};

// These have the same values as on Linux.
const IP_TTL: libc::c_int = 2;
const IP_RECVTTL: libc::c_int = 12;

/// ICMP header: kind, code, checksum, identity, and number.
const HEADER: usize = 8;
const IP_HEADER: usize = 20;
const ECHO_REQUEST: u8 = 8;
/// Ping only tells times when a question has room for one.
const TIME_SIZE: usize = 16;
/// Shorter pauses are only for root.
const SHORTEST_PAUSE: Duration = Duration::from_millis(2);
/// How long to wait for the first answer after the last question.
const USUAL_WAIT: Duration = Duration::from_secs(10);

static IS_INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupt(_: libc::c_int) {
    IS_INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Ends the program with a message.
fn fail(status: i32, message: &str) -> ! {
    let _ = io::stdout().flush();
    eprintln!("ping: {message}");
    process::exit(status)
}

fn wrong_usage(message: &str) -> ! {
    eprintln!("ping: {message}\n{HELP}");
    process::exit(2)
}

struct Options {
    rings: bool,
    is_adaptive: bool,
    is_flood: bool,
    may_ask_all: bool,
    count: Option<u64>,
    shows_date: bool,
    pause: Duration,
    source: Option<String>,
    preload: u64,
    is_numeric: bool,
    reports_missing: bool,
    pattern: Vec<u8>,
    is_quiet: bool,
    size: usize,
    hops: Option<i32>,
    deadline: Option<Duration>,
    wait: Option<Duration>,
}

fn number(what: &str, text: &str, lowest: i64, highest: i64) -> i64 {
    let Ok(value) = text.parse::<i64>() else {
        fail(1, &format!("{what}: '{text}'"));
    };
    if !(lowest..=highest).contains(&value) {
        let range = format!("out of range: {lowest} <= value <= {highest}");
        fail(1, &format!("{what}: '{text}': {range}"));
    }
    value
}

fn seconds(what: &str, text: &str) -> Duration {
    let value = text.parse::<f64>().unwrap_or_else(|_| {
        eprintln!("ping: option argument contains garbage: {text}");
        eprintln!("ping: this will become fatal error in the future");
        0.0
    });
    Duration::try_from_secs_f64(value).unwrap_or_else(|_| fail(2, &format!("bad {what}: {text}")))
}

fn pattern(text: &str) -> Vec<u8> {
    const MOST: usize = 16;
    let digits: Option<Vec<u8>> = text
        .chars()
        .map(|digit| digit.to_digit(16).map(|digit| digit as u8))
        .collect();
    let Some(digits) = digits else {
        let message = format!("patterns must be specified as hex digits: {text}");
        fail(2, &message);
    };
    let bytes = digits.chunks(2).take(MOST).map(|pair| match *pair {
        [high, low] => high << 4 | low,
        [single] => single,
        _ => 0,
    });
    bytes.collect()
}

fn read_options() -> (Options, String) {
    let found = KNOWN
        .parse(args::all())
        .unwrap_or_else(|message| wrong_usage(&message));
    let mut options = Options {
        rings: false,
        is_adaptive: false,
        is_flood: false,
        may_ask_all: false,
        count: None,
        shows_date: false,
        pause: Duration::from_secs(1),
        source: None,
        preload: 1,
        is_numeric: false,
        reports_missing: false,
        pattern: Vec::new(),
        is_quiet: false,
        size: 56,
        hops: None,
        deadline: None,
        wait: None,
    };
    let mut has_pause = false;
    for (letter, value) in found.options {
        let value = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
        let whole = |lowest, highest| number("invalid argument", &value, lowest, highest);
        match letter {
            'a' => options.rings = true,
            'A' => options.is_adaptive = true,
            'b' => options.may_ask_all = true,
            'c' => options.count = Some(whole(1, i64::MAX) as u64),
            'D' => options.shows_date = true,
            'f' => options.is_flood = true,
            'h' => show_help(),
            'i' => {
                options.pause = seconds("timing interval", &value);
                has_pause = true;
            }
            'I' => options.source = Some(value),
            'l' => options.preload = whole(1, 65536) as u64,
            'n' => options.is_numeric = true,
            'H' => options.is_numeric = false,
            'O' => options.reports_missing = true,
            'p' => options.pattern = pattern(&value),
            'q' => options.is_quiet = true,
            's' => options.size = number("invalid -s value", &value, 0, 65507) as usize,
            't' => options.hops = Some(whole(0, 255) as i32),
            'V' => {
                println!("ping (ristux) {}", env!("CARGO_PKG_VERSION"));
                process::exit(0);
            }
            'w' => {
                let limit = whole(0, i32::MAX.into()) as u64;
                options.deadline = (limit > 0).then(|| Duration::from_secs(limit));
            }
            'W' => {
                let wait = seconds("linger time", &value);
                options.wait = (!wait.is_zero()).then_some(wait);
            }
            '6' => fail(2, "IPv6 is not supported"),
            // These change nothing here.
            _ => {}
        }
    }
    if options.is_flood && !has_pause {
        options.pause = Duration::ZERO;
    }
    let target = match found.rest.as_slice() {
        [] => fail(2, "usage error: Destination address required"),
        [target] => String::from_utf8_lossy(target).into_owned(),
        _ => fail(2, "usage error: Only one destination is possible"),
    };
    (options, target)
}

fn show_help() -> ! {
    eprintln!("{HELP}");
    process::exit(2)
}

/// Reads an address as `inet_aton` does, where the last number stands for all that is left.
fn numeric(text: &str) -> Option<Ipv4Addr> {
    let parts: Vec<u32> = text
        .split('.')
        .map(|part| {
            let is_number = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
            is_number.then(|| part.parse().ok()).flatten()
        })
        .collect::<Option<_>>()?;
    let (last, first) = parts.split_last()?;
    let is_valid = first.len() <= 3
        && first.iter().all(|part| *part < 256)
        && u64::from(*last) < 1 << (32 - 8 * first.len());
    if !is_valid {
        return None;
    }
    let high = first
        .iter()
        .enumerate()
        .fold(0, |all, (index, part)| all | part << (24 - 8 * index));
    Some(Ipv4Addr::from(high | last))
}

fn look_up(target: &str) -> Ipv4Addr {
    if let Some(ip) = numeric(target) {
        return ip;
    }
    let mut found = match (target, 0).to_socket_addrs() {
        Ok(found) => found,
        Err(err) => {
            let text = describe(&err);
            let reason = text.rsplit(": ").next().unwrap_or(&text);
            fail(2, &format!("{target}: {reason}"));
        }
    };
    let four = found.find_map(|address| match address {
        SocketAddr::V4(address) => Some(*address.ip()),
        SocketAddr::V6(_) => None,
    });
    let message = format!("{target}: Address family for hostname not supported");
    four.unwrap_or_else(|| fail(2, &message))
}

/// The name that `/etc/hosts` has for an address.
fn name_of(ip: Ipv4Addr) -> Option<String> {
    let hosts = fs::read_to_string("/etc/hosts").ok()?;
    hosts.lines().find_map(|line| {
        let mut words = line.split('#').next()?.split_whitespace();
        let is_same = words.next()?.parse() == Ok(ip);
        words.next().filter(|_| is_same).map(String::from)
    })
}

/// The address of a network card.
fn address_of(device: &str) -> Option<Ipv4Addr> {
    let mut first = ptr::null_mut();
    // SAFETY: `first` is a valid place for the list.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return None;
    }
    let mut next = first;
    let mut found = None;
    // SAFETY: The list, its names, and its addresses are valid until it is freed below, and an
    // address with the family of IPv4 is a `sockaddr_in`.
    unsafe {
        while let Some(entry) = next.as_ref() {
            let is_wanted = CStr::from_ptr(entry.ifa_name).to_bytes() == device.as_bytes();
            let address = entry.ifa_addr;
            if is_wanted && !address.is_null() && i32::from((*address).sa_family) == libc::AF_INET {
                let address = address.cast::<libc::sockaddr_in>().read_unaligned();
                found = Some(Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)));
                break;
            }
            next = entry.ifa_next;
        }
        libc::freeifaddrs(first);
    }
    found
}

fn socket_address(ip: Ipv4Addr) -> libc::sockaddr_in {
    // SAFETY: All fields are numbers, for which zero is valid.
    let mut address: libc::sockaddr_in = unsafe { mem::zeroed() };
    address.sin_family = libc::AF_INET as libc::sa_family_t;
    address.sin_addr.s_addr = u32::from(ip).to_be();
    address
}

const ADDRESS_LEN: libc::socklen_t = mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;

struct Answer {
    from: Ipv4Addr,
    hops: u8,
    len: usize,
    number: u16,
}

/// A socket for questions and their answers.
struct Socket(OwnedFd);

impl Socket {
    fn new() -> io::Result<Self> {
        let kind = libc::SOCK_DGRAM;
        // SAFETY: This has no pointers, and nobody else has the new descriptor.
        unsafe {
            match libc::socket(libc::AF_INET, kind, 1) {
                -1 => Err(io::Error::last_os_error()),
                fd => Ok(Self(OwnedFd::from_raw_fd(fd))),
            }
        }
    }

    fn bind(&self, ip: Ipv4Addr) -> io::Result<()> {
        let address = socket_address(ip);
        // SAFETY: The address is valid and has this length.
        let result =
            unsafe { libc::bind(self.0.as_raw_fd(), (&raw const address).cast(), ADDRESS_LEN) };
        check(result as isize).map(drop)
    }

    fn set(&self, name: libc::c_int, value: libc::c_int) -> io::Result<()> {
        let len = mem::size_of_val(&value) as libc::socklen_t;
        // SAFETY: The value is valid and has this length.
        let result = unsafe {
            let value = (&raw const value).cast();
            libc::setsockopt(self.0.as_raw_fd(), 0, name, value, len)
        };
        check(result as isize).map(drop)
    }

    fn send(&self, message: &[u8], to: Ipv4Addr) -> io::Result<()> {
        let address = socket_address(to);
        // SAFETY: The message and the address are valid and have these lengths.
        let result = unsafe {
            libc::sendto(
                self.0.as_raw_fd(),
                message.as_ptr().cast(),
                message.len(),
                0,
                (&raw const address).cast(),
                ADDRESS_LEN,
            )
        };
        check(result).map(drop)
    }

    /// Takes an answer that has arrived.
    fn receive(&self, buffer: &mut [u8]) -> io::Result<Answer> {
        const CONTROL_WORDS: usize = 8;
        let mut control = [0u64; CONTROL_WORDS];
        let mut from = socket_address(Ipv4Addr::UNSPECIFIED);
        let mut part = libc::iovec {
            iov_base: buffer.as_mut_ptr().cast(),
            iov_len: buffer.len(),
        };
        // SAFETY: All fields are numbers or pointers, for which zero is valid. Then they point
        // to live values with these lengths.
        let len = unsafe {
            let mut message: libc::msghdr = mem::zeroed();
            message.msg_name = (&raw mut from).cast();
            message.msg_namelen = ADDRESS_LEN;
            message.msg_iov = &raw mut part;
            message.msg_iovlen = 1;
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = mem::size_of_val(&control) as _;
            let len = libc::recvmsg(self.0.as_raw_fd(), &raw mut message, libc::MSG_DONTWAIT);
            check(len)?
        };
        // Its length, the level and the name of the option in one word, and the value.
        let is_hops = control[0] >= 20 && control[1] == (IP_TTL as u64) << 32;
        let short = |at| u16::from_be_bytes([buffer[at], buffer[at + 1]]);
        Ok(Answer {
            from: Ipv4Addr::from(u32::from_be(from.sin_addr.s_addr)),
            hops: if is_hops { control[2] as u8 } else { 0 },
            len,
            number: if len >= HEADER { short(6) } else { 0 },
        })
    }

    /// Waits until there is an answer, or for some time.
    fn wait(&self, time: Duration) {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = time.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        // SAFETY: There is one valid entry. An error only means that the wait was shorter.
        unsafe { libc::poll(&mut poll, 1, millis) };
    }
}

fn check(result: isize) -> io::Result<usize> {
    usize::try_from(result).map_err(|_| io::Error::last_os_error())
}

#[derive(Default)]
struct Statistics {
    sent: u64,
    received: u64,
    repeated: u64,
    errors: u64,
    /// Of the times for an answer, in microseconds.
    shortest: Option<u64>,
    longest: u64,
    sum: u128,
    squares: u128,
    /// Eight times the average of the latest.
    recent: i64,
    /// Most questions that were on their way at once.
    most_open: u64,
    /// When something was last sent or received.
    last: Duration,
}

impl Statistics {
    fn add(&mut self, micros: u64) {
        self.shortest = Some(self.shortest.map_or(micros, |time| time.min(micros)));
        self.longest = self.longest.max(micros);
        self.sum += u128::from(micros);
        self.squares += u128::from(micros).pow(2);
        let time = micros as i64;
        self.recent = match self.recent {
            0 => time * 8,
            recent => recent + time - recent / 8,
        };
    }

    fn print(&self, target: &str, shows_pace: bool) {
        println!("\n--- {target} ping statistics ---");
        let mut line = format!(
            "{} packets transmitted, {} received",
            self.sent, self.received
        );
        if self.repeated > 0 {
            line += &format!(", +{} duplicates", self.repeated);
        }
        if self.errors > 0 {
            line += &format!(", +{} errors", self.errors);
        }
        if self.sent > 0 {
            let missing = self.sent.saturating_sub(self.received);
            let percent = missing as f64 * 100.0 / self.sent as f64;
            line += &format!(", {}% packet loss", short(percent));
            line += &format!(", time {}ms", self.last.as_millis());
        }
        println!("{line}");
        let shown = |micros: u128| format!("{}.{:03}", micros / 1000, micros % 1000);
        let mut parts = Vec::new();
        if let Some(shortest) = self.shortest {
            let count = u128::from(self.received + self.repeated).max(1);
            let average = self.sum / count;
            let variance = (self.squares - self.sum * self.sum / count) / count;
            parts.push(format!(
                "rtt min/avg/max/mdev = {}/{}/{}/{} ms",
                shown(shortest.into()),
                shown(average),
                shown(self.longest.into()),
                shown(variance.isqrt())
            ));
        }
        if self.most_open > 1 {
            parts.push(format!("pipe {}", self.most_open));
        }
        if shows_pace && self.received > 0 && self.sent > 1 {
            let pause = self.last.as_micros() / u128::from(self.sent - 1);
            let recent = self.recent as u128 / 8;
            parts.push(format!("ipg/ewma {}/{} ms", shown(pause), shown(recent)));
        }
        println!("{}", parts.join(", "));
    }
}

/// A number with six digits that matter, like `%g`.
fn short(value: f64) -> String {
    let whole = value.abs().log10().floor().max(0.0) as usize + 1;
    let text = format!("{value:.*}", 6usize.saturating_sub(whole));
    match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.').into(),
        false => text,
    }
}

/// Such as `0.045`, `1.23`, `12.3`, or `123`.
fn milliseconds(micros: u64) -> String {
    match micros {
        0..1000 => format!("0.{micros:03}"),
        1000..10_000 => format!("{:.2}", micros as f64 / 1000.0),
        10_000..100_000 => format!("{:.1}", micros as f64 / 1000.0),
        _ => format!("{}", (micros + 500) / 1000),
    }
}

/// The address that packets to another one come from.
fn own_address(ip: Ipv4Addr) -> io::Result<Ipv4Addr> {
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    probe.connect(SocketAddrV4::new(ip, 1025))?;
    match probe.local_addr()? {
        SocketAddr::V4(address) => Ok(*address.ip()),
        SocketAddr::V6(_) => Ok(ip),
    }
}

fn question(number: u16, options: &Options) -> Vec<u8> {
    let mut message = vec![0; HEADER + options.size];
    message[0] = ECHO_REQUEST;
    message[6..8].copy_from_slice(&number.to_be_bytes());
    for (index, byte) in message[HEADER..].iter_mut().enumerate() {
        *byte = match options.pattern.as_slice() {
            [] => index as u8,
            pattern => pattern[index % pattern.len()],
        };
    }
    message
}

struct Run<'a> {
    options: &'a Options,
    socket: Socket,
    ip: Ipv4Addr,
    name: Option<String>,
    start: Instant,
    /// When each question without an answer was sent, by its number.
    open: BTreeMap<u64, Instant>,
    statistics: Statistics,
}

impl Run<'_> {
    fn ask(&mut self) {
        let number = self.statistics.sent + 1;
        if self.options.reports_missing
            && !self.options.is_quiet
            && self.open.contains_key(&(number - 1))
        {
            println!("{}no answer yet for icmp_seq={}", self.date(), number - 1);
        }
        let message = question(number as u16, self.options);
        let now = Instant::now();
        let result = self.socket.send(&message, self.ip);
        self.statistics.sent = number;
        self.statistics.last = now - self.start;
        match result {
            Ok(()) => {
                self.open.insert(number, now);
                // The oldest of a long flood never get an answer.
                if self.open.len() > usize::from(u16::MAX) {
                    self.open.pop_first();
                }
                if self.options.is_flood && !self.options.is_quiet {
                    print!(".");
                    let _ = io::stdout().flush();
                }
            }
            Err(err) => {
                let _ = io::stdout().flush();
                eprintln!("ping: sendmsg: {}", describe(&err));
                self.statistics.errors += 1;
            }
        }
    }

    fn date(&self) -> String {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        match now {
            Ok(now) if self.options.shows_date => {
                format!("[{}.{:06}] ", now.as_secs(), now.subsec_micros())
            }
            _ => String::new(),
        }
    }

    /// Takes all answers that are there. Returns whether there was one.
    fn take_answers(&mut self) -> bool {
        let mut buffer = vec![0; 1 << 16];
        let mut has_some = false;
        while let Ok(answer) = self.socket.receive(&mut buffer) {
            let now = Instant::now();
            has_some = true;
            let sent = self.statistics.sent;
            // The number only has 16 bits. It is one of the latest.
            let behind = (sent as u16).wrapping_sub(answer.number);
            let number = sent.saturating_sub(behind.into());
            let asked = self.open.remove(&number);
            self.statistics.last = now - self.start;
            match asked {
                Some(_) => self.statistics.received += 1,
                None => self.statistics.repeated += 1,
            }
            let open = u64::from(behind) + 1;
            self.statistics.most_open = self.statistics.most_open.max(open);
            let has_time = self.options.size >= TIME_SIZE;
            let micros = asked
                .filter(|_| has_time)
                .map(|asked| (now - asked).as_micros() as u64);
            if let Some(micros) = micros {
                self.statistics.add(micros);
            }
            if self.options.is_quiet {
                continue;
            }
            if self.options.is_flood {
                print!("\x08 \x08");
                let _ = io::stdout().flush();
                continue;
            }
            let from = match &self.name {
                Some(name) if answer.from == self.ip => format!("{name} ({})", answer.from),
                _ => answer.from.to_string(),
            };
            let mut line = format!(
                "{}{} bytes from {from}: icmp_seq={} ttl={}",
                self.date(),
                answer.len,
                answer.number,
                answer.hops
            );
            if let Some(micros) = micros {
                line += &format!(" time={} ms", milliseconds(micros));
            }
            if asked.is_none() {
                line += " (DUP!)";
            }
            if self.options.rings {
                line.push('\x07');
            }
            println!("{line}");
        }
        has_some
    }

    fn run(&mut self) {
        let options = self.options;
        let hurries = options.is_flood || options.is_adaptive;
        let mut next = self.start;
        let mut last_sent = self.start;
        loop {
            let statistics = &self.statistics;
            let done = statistics.received + statistics.errors;
            let now = Instant::now();
            let ends = options.deadline.map(|limit| self.start + limit);
            if IS_INTERRUPTED.load(Ordering::Relaxed)
                || options.count.is_some_and(|count| done >= count)
                || ends.is_some_and(|end| now >= end)
            {
                return;
            }
            // With a deadline, more questions replace those that got lost.
            let is_last = options.deadline.is_none()
                && options.count.is_some_and(|count| statistics.sent >= count);
            let mut until = if is_last {
                let wait = if statistics.received > 0 {
                    options
                        .pause
                        .max(Duration::from_micros(2 * statistics.longest))
                } else {
                    options.wait.unwrap_or(USUAL_WAIT)
                };
                let end = last_sent + wait;
                if now >= end {
                    return;
                }
                end
            } else if now >= next {
                self.ask();
                while self.statistics.sent < options.preload {
                    self.ask();
                }
                last_sent = now;
                // A flood waits this long for an answer.
                let pause = match options.pause {
                    Duration::ZERO => Duration::from_millis(10),
                    pause => pause,
                };
                next = (next + pause).max(now);
                now
            } else {
                next
            };
            if let Some(end) = ends {
                until = until.min(end);
            }
            self.socket
                .wait(until.saturating_duration_since(Instant::now()));
            if self.take_answers() && (hurries || options.pause.is_zero()) {
                next = Instant::now();
                // SAFETY: This has no arguments.
                if unsafe { libc::getuid() } != 0 {
                    next = next.max(last_sent + SHORTEST_PAUSE);
                }
            }
        }
    }
}

fn main() -> ExitCode {
    let (options, target) = read_options();
    let known = numeric(&target);
    let mut ip = look_up(&target);
    if ip.is_broadcast() {
        if !options.may_ask_all {
            fail(
                2,
                "Do you want to ping broadcast? Then -b. If not, check your local firewall rules",
            );
        }
        eprintln!("WARNING: pinging broadcast address");
    }
    let own = match own_address(ip) {
        Ok(own) => own,
        Err(err) => fail(2, &format!("connect: {}", describe(&err))),
    };
    if ip.is_unspecified() {
        ip = own;
    }
    let socket =
        Socket::new().unwrap_or_else(|err| fail(2, &format!("socket: {}", describe(&err))));
    let mut shown_source = String::new();
    if let Some(source) = &options.source {
        let (own, device) = match numeric(source) {
            Some(own) => (own, ""),
            None => match address_of(source) {
                Some(own) => (own, source.as_str()),
                None => fail(2, &format!("SO_BINDTODEVICE {source}: No such device")),
            },
        };
        if let Err(err) = socket.bind(own) {
            fail(2, &format!("bind: {}", describe(&err)));
        }
        shown_source = format!(" from {own} {device}:");
    }
    if let Some(hops) = options.hops
        && let Err(err) = socket.set(IP_TTL, hops)
    {
        fail(
            2,
            &format!("cannot set unicast time-to-live: {}", describe(&err)),
        );
    }
    // Without it, only the TTL is missing.
    let _ = socket.set(IP_RECVTTL, 1);
    if !options.pattern.is_empty() {
        let digits: String = options
            .pattern
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        println!("PATTERN: 0x{digits}");
    }
    println!(
        "PING {target} ({ip}){shown_source} {}({}) bytes of data.",
        options.size,
        options.size + HEADER + IP_HEADER
    );
    // SAFETY: This has no arguments.
    if options.pause < SHORTEST_PAUSE && unsafe { libc::getuid() } != 0 {
        fail(
            2,
            "cannot flood, minimal interval for user must be >= 2 ms, use -i 0.002 (or higher)",
        );
    }
    // SAFETY: The handler only sets a flag. Without `SA_RESTART`, waiting ends with a signal.
    unsafe {
        let mut action: libc::sigaction = mem::zeroed();
        action.sa_sigaction = interrupt as extern "C" fn(libc::c_int) as usize;
        libc::sigaction(libc::SIGINT, &action, ptr::null_mut());
    }
    let mut run = Run {
        name: if options.is_numeric || known.is_some() {
            None
        } else {
            name_of(ip)
        },
        options: &options,
        socket,
        ip,
        start: Instant::now(),
        open: BTreeMap::new(),
        statistics: Statistics::default(),
    };
    run.run();
    let statistics = &run.statistics;
    statistics.print(
        &target,
        options.is_flood || options.is_adaptive || options.pause.is_zero(),
    );
    let is_short = options.deadline.is_some()
        && options
            .count
            .is_some_and(|count| statistics.received < count);
    ExitCode::from(u8::from(statistics.received == 0 || is_short))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        for (text, expected) in [
            ("10.0.2.2", Some([10, 0, 2, 2])),
            ("127.1", Some([127, 0, 0, 1])),
            ("10.1.258", Some([10, 1, 1, 2])),
            ("0", Some([0; 4])),
            ("256.0.0.1", None),
            ("1.2.3.256", None),
            ("1.2.3.4.5", None),
            ("1..2", None),
            ("localhost", None),
            ("", None),
        ] {
            assert_eq!(numeric(text), expected.map(Ipv4Addr::from), "{text}");
        }
    }

    #[test]
    fn numbers() {
        let percents = [
            (0.0, "0"),
            (100.0, "100"),
            (100.0 / 3.0, "33.3333"),
            (50.0, "50"),
        ];
        for (value, expected) in percents {
            assert_eq!(short(value), expected);
        }
        let times = [
            (7, "0.007"),
            (1234, "1.23"),
            (12_345, "12.3"),
            (123_456, "123"),
        ];
        for (value, expected) in times {
            assert_eq!(milliseconds(value), expected);
        }
    }
}
