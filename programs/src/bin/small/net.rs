//! Commands about connections: `ss`, and `nc`, which is the one of OpenBSD.

use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    net::{
        IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
        UdpSocket,
    },
    os::fd::AsRawFd,
    time::Duration,
};

use ristux_programs::{
    args::Known, describe, format::width_of, processes, terminal::wait_for_input,
};

use crate::{Outcome, options, shown};

const SS_HELP: &str = "\
Usage: ss [OPTION]... [FILTER]
Show the sockets: those that are connected, unless an option says otherwise.

  -a, --all        all sockets
  -l, --listening  only those that wait for others
  -t, --tcp        only TCP
  -u, --udp        only UDP
  -4, --ipv4       only IPv4
  -6, --ipv6       only IPv6
  -n, --numeric    numbers instead of names of services
  -p, --processes  the processes that have them open
  -H, --no-header  no names of the columns
  -s, --summary    only how many there are

A FILTER is `state NAME`, or conditions such as `sport = :22` and `dst 10.0.2.2`, with `and`,
`or`, `not`, and parentheses.
";

const SS: Known = Known {
    short: "altu46npHseimoxrwOEKbhV",
    long: &[
        ("all", 'a'),
        ("listening", 'l'),
        ("tcp", 't'),
        ("udp", 'u'),
        ("ipv4", '4'),
        ("ipv6", '6'),
        ("numeric", 'n'),
        ("resolve", 'r'),
        ("processes", 'p'),
        ("no-header", 'H'),
        ("summary", 's'),
        ("extended", 'e'),
        ("info", 'i'),
        ("memory", 'm'),
        ("options", 'o'),
        ("unix", 'x'),
        ("raw", 'w'),
        ("oneline", 'O'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

struct Socket {
    kind: &'static str,
    state: &'static str,
    received: u64,
    sent: u64,
    local: SocketAddr,
    remote: SocketAddr,
    number: u64,
}

const STATES: [&str; 12] = [
    "UNKNOWN",
    "ESTAB",
    "SYN-SENT",
    "SYN-RECV",
    "FIN-WAIT-1",
    "FIN-WAIT-2",
    "TIME-WAIT",
    "UNCONN",
    "CLOSE-WAIT",
    "LAST-ACK",
    "LISTEN",
    "CLOSING",
];

fn address(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    // Each group of four bytes is a number of this processor.
    let words: Option<Vec<[u8; 4]>> = (0..ip.len() / 8)
        .map(|index| {
            let word = ip.get(index * 8..index * 8 + 8)?;
            Some(u32::from_str_radix(word, 16).ok()?.to_ne_bytes())
        })
        .collect();
    let ip = match words?.as_slice() {
        [only] => IpAddr::V4(Ipv4Addr::from(*only)),
        all => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(all.concat()).ok()?)),
    };
    Some(SocketAddr::new(ip, port))
}

fn sockets() -> Vec<Socket> {
    let mut found = Vec::new();
    for (kind, file) in [
        ("udp", "udp"),
        ("udp", "udp6"),
        ("tcp", "tcp"),
        ("tcp", "tcp6"),
    ] {
        let text = fs::read_to_string(format!("/proc/net/{file}")).unwrap_or_default();
        found.extend(text.lines().skip(1).filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (sent, received) = fields.get(4)?.split_once(':')?;
            let state = usize::from_str_radix(fields.get(3)?, 16).ok()?;
            Some(Socket {
                kind,
                state: STATES.get(state).copied().unwrap_or(STATES[0]),
                received: u64::from_str_radix(received, 16).ok()?,
                sent: u64::from_str_radix(sent, 16).ok()?,
                local: address(fields.get(1)?)?,
                remote: address(fields.get(2)?)?,
                number: fields.get(9)?.parse().ok()?,
            })
        }));
    }
    found
}

/// The processes that have each socket open, with the number of the file.
fn owners() -> HashMap<u64, Vec<(String, i64, u64)>> {
    let mut found: HashMap<u64, Vec<(String, i64, u64)>> = HashMap::new();
    for process in processes::all() {
        let files = fs::read_dir(format!("/proc/{}/fd", process.pid));
        for file in files.into_iter().flatten().flatten() {
            let Ok(target) = fs::read_link(file.path()) else {
                continue;
            };
            let target = target.to_string_lossy().into_owned();
            let number = target.strip_prefix("socket:[");
            let number = number.and_then(|text| text.strip_suffix(']')?.parse().ok());
            let file = file.file_name().to_string_lossy().parse().ok();
            if let (Some(number), Some(file)) = (number, file) {
                let owner = (process.name.clone(), process.pid, file);
                found.entry(number).or_default().push(owner);
            }
        }
    }
    found
}

/// The names of services with their ports and protocols.
fn services() -> HashMap<(u16, String), String> {
    let text = fs::read_to_string("/etc/services").unwrap_or_default();
    let mut found = HashMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let (Some(name), Some(place)) = (words.next(), words.next()) else {
            continue;
        };
        if let Some((port, kind)) = place.split_once('/')
            && let Ok(port) = port.parse()
        {
            let place = (port, kind.to_owned());
            found.entry(place).or_insert_with(|| name.to_owned());
        }
    }
    found
}

/// What sockets have to meet, read from the words of a filter.
struct Filter<'a> {
    words: &'a [String],
    at: usize,
    services: &'a HashMap<(u16, String), String>,
}

impl Filter<'_> {
    fn next(&mut self) -> Option<&str> {
        self.at += 1;
        self.words.get(self.at - 1).map(String::as_str)
    }

    fn is_next(&self, words: &[&str]) -> bool {
        self.words
            .get(self.at)
            .is_some_and(|word| words.contains(&word.as_str()))
    }

    fn any(&mut self, socket: &Socket) -> Result<bool, String> {
        let mut is_met = self.all(socket)?;
        while self.is_next(&["or", "|", "||"]) {
            self.at += 1;
            is_met |= self.all(socket)?;
        }
        Ok(is_met)
    }

    fn all(&mut self, socket: &Socket) -> Result<bool, String> {
        let mut is_met = self.one(socket)?;
        while self.at < self.words.len() && !self.is_next(&["or", "|", "||", ")"]) {
            if self.is_next(&["and", "&", "&&"]) {
                self.at += 1;
            }
            is_met &= self.one(socket)?;
        }
        Ok(is_met)
    }

    fn one(&mut self, socket: &Socket) -> Result<bool, String> {
        let word = self.next().unwrap_or_default().to_owned();
        match word.as_str() {
            "not" | "!" => return self.one(socket).map(|is_met| !is_met),
            "(" => {
                let is_met = self.any(socket)?;
                return match self.next() {
                    Some(")") => Ok(is_met),
                    _ => Err(String::from("a parenthesis is missing in the filter")),
                };
            }
            "sport" | "dport" | "src" | "dst" => {}
            _ => return Err(format!("an error in the filter at \"{word}\"")),
        }
        let compare = match self.is_next(&[
            "=", "==", "eq", "!=", "ne", "neq", "<", "lt", ">", "gt", "<=", "le", "leq", ">=",
            "ge", "geq",
        ]) {
            true => self.next().unwrap_or_default().to_owned(),
            false => String::from("="),
        };
        let value = self.next().unwrap_or_default().to_owned();
        let end = match word.starts_with('s') {
            true => socket.local,
            false => socket.remote,
        };
        let wrong = || format!("an error in the filter at \"{value}\"");
        let (host, port) = match word.ends_with("port") {
            true => ("", value.rsplit(':').next().unwrap_or_default()),
            false => match value.rsplit_once(':') {
                Some((host, port)) if !host.contains(':') || host.ends_with(']') => (host, port),
                _ => (value.as_str(), ""),
            },
        };
        let mut order = std::cmp::Ordering::Equal;
        if !port.is_empty() && port != "*" {
            let named = || {
                let mut all = self.services.iter();
                all.find(|((_, kind), name)| kind == socket.kind && *name == port)
                    .map(|((port, _), _)| *port)
            };
            let port: u16 = port.parse().ok().or_else(named).ok_or_else(wrong)?;
            order = end.port().cmp(&port);
        }
        let mut is_there = true;
        if !host.is_empty() && host != "*" {
            let (host, length) = match host.split_once('/') {
                Some((host, length)) => (host, length.parse::<u32>().map_err(|_| wrong())?),
                None => (host, 128),
            };
            let host = host.trim_start_matches('[').trim_end_matches(']');
            // The end may have an address of IPv4 on a socket for both kinds.
            is_there = match (host.parse().map_err(|_| wrong())?, end.ip().to_canonical()) {
                (IpAddr::V4(wanted), IpAddr::V4(ip)) => {
                    let different = wanted.to_bits() ^ ip.to_bits();
                    different.leading_zeros() >= length.min(32)
                }
                (IpAddr::V6(wanted), IpAddr::V6(ip)) => {
                    let different = wanted.to_bits() ^ ip.to_bits();
                    different.leading_zeros() >= length.min(128)
                }
                _ => false,
            };
        }
        Ok(match compare.as_str() {
            "!=" | "ne" | "neq" => !(is_there && order.is_eq()),
            "<" | "lt" => is_there && order.is_lt(),
            ">" | "gt" => is_there && order.is_gt(),
            "<=" | "le" | "leq" => is_there && order.is_le(),
            ">=" | "ge" | "geq" => is_there && order.is_ge(),
            _ => is_there && order.is_eq(),
        })
    }
}

pub fn ss() -> Outcome {
    let Some(found) = options(&SS, "ss", SS_HELP)? else {
        return Ok(0);
    };
    let has = |wanted| found.options.iter().any(|(letter, _)| *letter == wanted);
    let mut all = sockets();
    if has('s') {
        let count = |test: &dyn Fn(&Socket) -> bool| all.iter().filter(|one| test(one)).count();
        let of = |kind: &'static str, is_v4: bool| {
            count(&|one| one.kind == kind && one.local.is_ipv4() == is_v4)
        };
        let in_state = |state: &'static str| count(&|one| one.kind == "tcp" && one.state == state);
        let (tcp, udp) = (
            count(&|one| one.kind == "tcp"),
            count(&|one| one.kind == "udp"),
        );
        println!("Total: {}", all.len());
        println!(
            "TCP:   {tcp} (estab {}, closed 0, orphaned 0, timewait {})\n",
            in_state("ESTAB"),
            in_state("TIME-WAIT")
        );
        println!("Transport Total     IP        IPv6");
        for (name, total, v4, v6) in [
            ("UDP", udp, of("udp", true), of("udp", false)),
            ("TCP", tcp, of("tcp", true), of("tcp", false)),
        ] {
            println!("{name}\t  {total:<9} {v4:<9} {v6:<9}");
        }
        println!();
        return Ok(0);
    }
    let mut words: Vec<String> = Vec::new();
    for word in &found.rest {
        // Parentheses and signs need no blanks around them.
        let text = shown(word).replace('(', " ( ").replace(')', " ) ");
        words.extend(text.split_whitespace().map(str::to_owned));
    }
    let mut states = Vec::new();
    while words.len() > 1 && words[0] == "state" {
        let name = words[1].to_uppercase();
        states.push(match name.as_str() {
            "ESTABLISHED" => String::from("ESTAB"),
            "LISTENING" => String::from("LISTEN"),
            "CLOSED" => String::from("UNCONN"),
            "ALL" | "CONNECTED" => name,
            name if STATES.contains(&name) => name.to_owned(),
            _ => return Err((1, format!("wrong state name: {}", words[1]))),
        });
        words.drain(..2);
    }
    let services = services();
    let mut kept = Vec::new();
    for socket in all.drain(..) {
        let is_open = matches!(socket.state, "LISTEN" | "UNCONN");
        let is_wanted_state = match states.is_empty() {
            false => states.iter().any(|state| match state.as_str() {
                "ALL" => true,
                "CONNECTED" => !is_open,
                state => socket.state == state,
            }),
            true => has('a') || is_open == has('l'),
        };
        let is_wanted_kind = match socket.kind {
            "tcp" => has('t') || !has('u') && !has('x') && !has('w'),
            _ => has('u') || !has('t') && !has('x') && !has('w'),
        };
        let is_wanted_family = has('4') == has('6')
            || has('4') && socket.local.is_ipv4()
            || has('6') && socket.local.is_ipv6();
        let mut filter = Filter {
            words: &words,
            at: 0,
            services: &services,
        };
        let is_met = words.is_empty() || filter.any(&socket).map_err(|err| (1, err))?;
        if !words.is_empty() && filter.at < words.len() {
            return Err((
                1,
                format!("an error in the filter at \"{}\"", words[filter.at]),
            ));
        }
        if is_wanted_state && is_wanted_kind && is_wanted_family && is_met {
            kept.push(socket);
        }
    }
    let place = |socket: &Socket, address: SocketAddr| {
        let ip = match address.ip() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        };
        let named = services.get(&(address.port(), socket.kind.to_owned()));
        let port = match (address.port(), named) {
            (0, _) => String::from("*"),
            (_, Some(name)) if !has('n') => name.clone(),
            (port, _) => port.to_string(),
        };
        (ip, port)
    };
    let owners = if has('p') { owners() } else { HashMap::new() };
    let mut rows = Vec::new();
    if !has('H') {
        let titles = [
            "Netid",
            "State",
            "Recv-Q",
            "Send-Q",
            "Local Address",
            "Port",
            "Peer Address",
            "Port",
        ];
        let mut row = titles.map(str::to_owned).to_vec();
        row.push(String::from(if has('p') { "Process" } else { "" }));
        rows.push(row);
    }
    for socket in &kept {
        let (local, local_port) = place(socket, socket.local);
        let (remote, remote_port) = place(socket, socket.remote);
        let users: Vec<String> = owners
            .get(&socket.number)
            .into_iter()
            .flatten()
            .map(|(name, pid, file)| format!("(\"{name}\",pid={pid},fd={file})"))
            .collect();
        rows.push(vec![
            socket.kind.to_owned(),
            socket.state.to_owned(),
            socket.received.to_string(),
            socket.sent.to_string(),
            local,
            local_port,
            remote,
            remote_port,
            match users.is_empty() {
                true => String::new(),
                false => format!(" users:({})", users.join(",")),
            },
        ]);
    }
    let widths: Vec<usize> = (0..9)
        .map(|column| {
            rows.iter()
                .map(|row| width_of(&row[column]))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let has_kind = has('t') == has('u');
    let has_state = states.len() != 1 || states[0] == "ALL" || states[0] == "CONNECTED";
    for row in &rows {
        let mut line = String::new();
        for column in 0..4 {
            if column == 0 && !has_kind || column == 1 && !has_state {
                continue;
            }
            line += &format!("{:<width$} ", row[column], width = widths[column]);
        }
        line += &format!("{:>width$}:", row[4], width = widths[4]);
        line += &format!("{:<width$} ", row[5], width = widths[5]);
        line += &format!("{:>width$}:", row[6], width = widths[6]);
        line += &format!("{:<width$}", row[7], width = widths[7]);
        line += &format!("{:<width$}", row[8], width = widths[8]);
        println!("{line}");
    }
    Ok(0)
}

const NC_HELP: &str = "\
Usage: nc [-46klNnuvz] [-p PORT] [-q SECONDS] [-w SECONDS] HOST PORT[-PORT]
       nc -l [-kNuv] [-p] [HOST] PORT
Connect to a port, or wait for a connection, and pass standard input and output through it.

  -4, -6      only IPv4, or only IPv6
  -k          wait for the next connection when one has ended
  -l          wait for a connection
  -N          tell the other side when standard input has ended
  -n          no names of hosts
  -p PORT     the own port
  -q SECONDS  end so long after the end of standard input
  -u          UDP
  -v          say more
  -w SECONDS  give up after so long without an answer
  -z          only find out whether somebody listens
";

const NC: Known = Known {
    short: "46klNnp:q:s:tuvw:zdhrDS",
    long: &[("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

enum Line {
    Tcp(TcpStream),
    Udp(UdpSocket),
}

impl Line {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buffer),
            Self::Udp(socket) => socket.recv(buffer),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.write_all(bytes),
            Self::Udp(socket) => socket.send(bytes).map(|_| ()),
        }
    }

    fn file(&self) -> i32 {
        match self {
            Self::Tcp(stream) => stream.as_raw_fd(),
            Self::Udp(socket) => socket.as_raw_fd(),
        }
    }
}

/// How a connection ends.
struct Ending {
    /// After the end of the input: tell the other side.
    tells: bool,
    /// After the end of the input: wait this long.
    waits: Option<u64>,
    /// Without anything to read or write: wait this long.
    idle: Option<u64>,
    has_input: bool,
}

fn talk(line: &mut Line, ending: &Ending) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    let mut has_input = ending.has_input;
    let mut limit = ending.idle;
    loop {
        let mut wanted = [
            libc::pollfd {
                fd: line.file(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if has_input { 0 } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = limit.map_or(-1, |limit| {
            limit.saturating_mul(1000).min(i32::MAX as u64) as i32
        });
        // SAFETY: The structures are valid during the call.
        let count = unsafe { libc::poll(wanted.as_mut_ptr(), 2, timeout) };
        match count {
            0 => return Ok(()),
            ..0 => {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            _ => {}
        }
        if wanted[0].revents != 0 {
            let count = match line.read(&mut buffer) {
                Ok(count) => count,
                // Nobody listens there, which is no reason to complain.
                Err(_) if matches!(line, Line::Udp(_)) => return Ok(()),
                Err(err) => return Err(err),
            };
            if count == 0 && matches!(line, Line::Tcp(_)) {
                return Ok(());
            }
            let mut out = io::stdout().lock();
            out.write_all(&buffer[..count])?;
            out.flush()?;
        }
        if wanted[1].revents != 0 {
            let count = io::stdin().lock().read(&mut buffer)?;
            if count > 0 {
                line.write(&buffer[..count])?;
                continue;
            }
            has_input = false;
            if ending.tells
                && let Line::Tcp(stream) = line
            {
                stream.shutdown(Shutdown::Write)?;
            }
            if let Some(waits) = ending.waits {
                limit = Some(waits);
            }
        }
    }
}

/// The first and last port of `80` or `20-25`, or that of a service.
fn ports(text: &str, kind: &str) -> Result<(u16, u16), String> {
    if let Ok(port) = text.parse::<u32>() {
        return match port {
            1..=65535 => Ok((port as u16, port as u16)),
            0 => Err(String::from("port number too small: 0")),
            _ => Err(format!("port number too large: {text}")),
        };
    }
    if let Some((first, last)) = text.split_once('-')
        && let (Ok(first), Ok(last)) = (first.parse::<u16>(), last.parse::<u16>())
    {
        return Ok((first.min(last), first.max(last)));
    }
    let named = services();
    let mut named = named.iter();
    named
        .find(|((_, known), name)| known == kind && *name == text)
        .map(|((port, _), _)| (*port, *port))
        .ok_or_else(|| format!("port number invalid: {text}"))
}

pub fn nc() -> Outcome {
    let usage = || {
        eprint!("{NC_HELP}");
        (1, String::new())
    };
    let Some(found) = options(&NC, "nc", NC_HELP)? else {
        return Ok(0);
    };
    let has = |wanted| found.options.iter().any(|(letter, _)| *letter == wanted);
    let value = |wanted| {
        let mut all = found.options.iter().rev();
        let found = all.find(|(letter, _)| *letter == wanted);
        found.map(|(_, value)| shown(value.as_deref().unwrap_or_default()))
    };
    if has('h') {
        print!("{NC_HELP}");
        return Ok(0);
    }
    let number = |wanted, what: &str| match value(wanted) {
        Some(text) => match text.parse::<i64>() {
            Ok(number) => Ok(Some(number)),
            Err(_) => Err((1, format!("{what} invalid: {text}"))),
        },
        None => Ok(None),
    };
    let timeout = number('w', "timeout")?.map(|seconds| seconds.max(0) as u64);
    let quit = number('q', "quit timer")?;
    let kind = if has('u') { "udp" } else { "tcp" };
    let ending = Ending {
        tells: has('N') || quit.is_some_and(|seconds| seconds >= 0),
        waits: quit.and_then(|seconds| u64::try_from(seconds).ok()),
        idle: timeout,
        has_input: !has('d'),
    };
    let words: Vec<String> = found.rest.iter().map(|word| shown(word)).collect();
    let failed = |err: io::Error| (1, describe(&err));
    if has('l') {
        let everywhere = if has('6') { "::" } else { "0.0.0.0" };
        let (host, port) = match (words.as_slice(), value('p')) {
            ([host, port], _) => (host.clone(), port.clone()),
            ([host], Some(port)) => (host.clone(), port),
            ([port], None) => (String::from(everywhere), port.clone()),
            ([], Some(port)) => (String::from(everywhere), port),
            _ => return Err(usage()),
        };
        let (port, _) = ports(&port, kind).map_err(|err| (1, err))?;
        let place = resolve(&host, port, &has)?;
        if has('u') {
            let socket = UdpSocket::bind(place.as_slice()).map_err(failed)?;
            if has('v') {
                eprintln!("Bound on {host} {port}");
            }
            // The first one who sends something is the other side.
            let (_, other) = socket.peek_from(&mut [0]).map_err(failed)?;
            socket.connect(other).map_err(failed)?;
            talk(&mut Line::Udp(socket), &ending).map_err(failed)?;
            return Ok(0);
        }
        let listener = TcpListener::bind(place.as_slice()).map_err(failed)?;
        if has('v') {
            eprintln!("Listening on {host} {port}");
        }
        loop {
            if let Some(limit) = timeout
                && !wait_for_input(listener.as_raw_fd(), limit.saturating_mul(1000))
            {
                return Ok(1);
            }
            let (stream, other) = listener.accept().map_err(failed)?;
            if has('v') {
                eprintln!("Connection received on {} {}", other.ip(), other.port());
            }
            talk(&mut Line::Tcp(stream), &ending).map_err(failed)?;
            if !has('k') {
                return Ok(0);
            }
        }
    }
    let [host, port] = words.as_slice() else {
        return Err(usage());
    };
    let (first, last) = ports(port, kind).map_err(|err| (1, err))?;
    let named = services();
    let mut status = 1;
    for port in first..=last {
        for place in resolve(host, port, &has)? {
            let connected = match has('u') {
                true => {
                    let own = value('p').and_then(|port| port.parse().ok()).unwrap_or(0);
                    let own: SocketAddr = match place.is_ipv4() {
                        true => (Ipv4Addr::UNSPECIFIED, own).into(),
                        false => (Ipv6Addr::UNSPECIFIED, own).into(),
                    };
                    UdpSocket::bind(own).and_then(|socket| {
                        socket.connect(place)?;
                        Ok(Line::Udp(socket))
                    })
                }
                false => match timeout.filter(|seconds| *seconds > 0) {
                    Some(seconds) => {
                        TcpStream::connect_timeout(&place, Duration::from_secs(seconds))
                    }
                    None => TcpStream::connect(place),
                }
                .map(Line::Tcp),
            };
            let connected = connected.and_then(|mut line| {
                // Nobody answers a connection with UDP, but somebody may refuse a message.
                if has('u') && has('z') {
                    line.write(b"X")?;
                    std::thread::sleep(Duration::from_millis(500));
                    line.write(b"X")?;
                }
                Ok(line)
            });
            let ip = place.ip();
            let shown_host = match *host == ip.to_string() {
                true => host.clone(),
                false => format!("{host} ({ip})"),
            };
            let mut line = match connected {
                Ok(line) => line,
                Err(err) => {
                    let err = match err.kind() {
                        io::ErrorKind::TimedOut => String::from("Connection timed out"),
                        _ => describe(&err),
                    };
                    if has('v') {
                        eprintln!("nc: connect to {shown_host} port {port} ({kind}) failed: {err}");
                    }
                    continue;
                }
            };
            if has('v') {
                let name = named.get(&(port, kind.to_owned()));
                let name = name.map_or("*", String::as_str);
                eprintln!("Connection to {shown_host} {port} port [{kind}/{name}] succeeded!");
            }
            status = 0;
            if !has('z') {
                talk(&mut line, &ending).map_err(failed)?;
            }
            break;
        }
    }
    Ok(status)
}

fn resolve(
    host: &str,
    port: u16,
    has: &dyn Fn(char) -> bool,
) -> Result<Vec<SocketAddr>, (u8, String)> {
    let unknown = || {
        let text = "Name or service not known";
        (
            1,
            format!("getaddrinfo for host \"{host}\" port {port}: {text}"),
        )
    };
    if has('n') && host.parse::<IpAddr>().is_err() {
        return Err(unknown());
    }
    let found = (host, port).to_socket_addrs().map_err(|_| unknown())?;
    let found: Vec<SocketAddr> = found
        .filter(|place| !has('4') || place.is_ipv4())
        .filter(|place| !has('6') || place.is_ipv6())
        .collect();
    match found.is_empty() {
        true => Err(unknown()),
        false => Ok(found),
    }
}
