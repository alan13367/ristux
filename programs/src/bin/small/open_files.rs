//! Who uses which files and sockets: `lsof` and `fuser`.

use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::unix::fs::{FileTypeExt, MetadataExt},
};

use ristux_programs::{
    args::{self, Known},
    describe, port_of,
    processes::{self, Names, Process},
    signals,
};

use crate::{Outcome, shown};

/// A socket of the network, as `/proc/net` describes it.
#[derive(Clone, Debug)]
struct Socket {
    is_v6: bool,
    is_tcp: bool,
    local: (IpAddr, u16),
    remote: (IpAddr, u16),
    state: &'static str,
}

const STATES: [&str; 12] = [
    "",
    "ESTABLISHED",
    "SYN_SENT",
    "SYN_RECV",
    "FIN_WAIT1",
    "FIN_WAIT2",
    "TIME_WAIT",
    "CLOSE",
    "CLOSE_WAIT",
    "LAST_ACK",
    "LISTEN",
    "CLOSING",
];

fn address(text: &str) -> Option<(IpAddr, u16)> {
    let (address, port) = text.split_once(':')?;
    let part = |at: usize| u32::from_str_radix(address.get(at * 8..at * 8 + 8)?, 16).ok();
    let address: IpAddr = if address.len() == 8 {
        Ipv4Addr::from(part(0)?.to_ne_bytes()).into()
    } else {
        let mut bytes = [0; 16];
        for at in 0..4 {
            bytes[at * 4..][..4].copy_from_slice(&part(at)?.to_ne_bytes());
        }
        Ipv6Addr::from(bytes).into()
    };
    Some((address, u16::from_str_radix(port, 16).ok()?))
}

/// The sockets by their inodes.
fn sockets() -> HashMap<u64, Socket> {
    let mut all = HashMap::new();
    for (name, is_tcp, is_v6) in [
        ("tcp", true, false),
        ("tcp6", true, true),
        ("udp", false, false),
        ("udp6", false, true),
    ] {
        let text = fs::read_to_string(format!("/proc/net/{name}")).unwrap_or_default();
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let entry = || {
                let state = usize::from_str_radix(fields.get(3)?, 16).ok()?;
                let socket = Socket {
                    is_v6,
                    is_tcp,
                    local: address(fields.get(1)?)?,
                    remote: address(fields.get(2)?)?,
                    state: if is_tcp { STATES.get(state)? } else { "" },
                };
                Some((fields.get(9)?.parse().ok()?, socket))
            };
            all.extend(entry());
        }
    }
    all
}

/// The names of Unix sockets by their inodes.
fn unix_sockets() -> HashMap<u64, String> {
    let text = fs::read_to_string("/proc/net/unix").unwrap_or_default();
    let entry = |line: &str| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let kind = match *fields.get(4)? {
            "0001" => "STREAM",
            "0002" => "DGRAM",
            _ => "SEQPACKET",
        };
        let name = fields.get(7).copied().unwrap_or_default();
        let space = if name.is_empty() { "" } else { " " };
        Some((
            fields.get(6)?.parse().ok()?,
            format!("{name}{space}type={kind}"),
        ))
    };
    text.lines().skip(1).filter_map(entry).collect()
}

/// A file that a process has open or uses in another way.
#[derive(Clone, Debug, Default)]
struct Use {
    /// `cwd`, `rtd`, `txt`, `mem`, or a number.
    place: String,
    /// `r`, `w`, `u`, or nothing.
    access: String,
    kind: String,
    device: String,
    size: String,
    node: String,
    name: String,
    /// The device and inode as numbers.
    id: Option<(u64, u64)>,
    device_id: u64,
    socket: Option<Socket>,
    is_unix: bool,
}

fn device_text(device: u64) -> String {
    let major = (device >> 8 & 0xfff) | (device >> 32 & !0xfff);
    let minor = (device & 0xff) | (device >> 12 & !0xff);
    format!("{major},{minor}")
}

struct Finder {
    sockets: HashMap<u64, Socket>,
    unix: HashMap<u64, String>,
}

impl Finder {
    fn describe(&self, link: &str, place: &str, access: &str, offset: Option<u64>) -> Use {
        let mut found = Use {
            place: place.into(),
            access: access.into(),
            ..Use::default()
        };
        let target = match fs::read_link(link) {
            Ok(target) => target.to_string_lossy().into_owned(),
            Err(err) => {
                found.kind = "unknown".into();
                let is_denied = err.kind() == io::ErrorKind::PermissionDenied;
                let why = format!(" (readlink: {})", describe(&err));
                found.name = format!("{link}{}", if is_denied { why } else { String::new() });
                return found;
            }
        };
        let Ok(data) = fs::metadata(link) else {
            found.kind = "unknown".into();
            found.name = target;
            return found;
        };
        found.id = Some((data.dev(), data.ino()));
        found.device_id = data.dev();
        found.device = device_text(data.dev());
        found.node = data.ino().to_string();
        found.name.clone_from(&target);
        let place = format!("0t{}", offset.unwrap_or(0));
        let kind = data.file_type();
        if let Some(inode) = target
            .strip_prefix("socket:[")
            .and_then(|it| it.strip_suffix(']'))
        {
            let inode = inode.parse().unwrap_or(0);
            found.size = place;
            if let Some(socket) = self.sockets.get(&inode) {
                found.kind = if socket.is_v6 { "IPv6" } else { "IPv4" }.into();
                found.device = inode.to_string();
                found.node = if socket.is_tcp { "TCP" } else { "UDP" }.into();
                found.socket = Some(socket.clone());
            } else {
                let name = self.unix.get(&inode).cloned();
                found.is_unix = name.is_some();
                found.kind = if found.is_unix { "unix" } else { "sock" }.into();
                found.node = inode.to_string();
                found.name = name.unwrap_or_else(|| "protocol: UNKNOWN".into());
                if found.is_unix {
                    found.device = "0x0".into();
                }
            }
        } else if target.starts_with("anon_inode:") {
            found.kind = "a_inode".into();
            found.size = "0".into();
            found.name = target["anon_inode:".len()..].into();
        } else if kind.is_dir() {
            found.kind = "DIR".into();
            found.size = data.size().to_string();
        } else if kind.is_char_device() || kind.is_block_device() {
            found.kind = if kind.is_char_device() { "CHR" } else { "BLK" }.into();
            found.device = device_text(data.rdev());
            found.size = place;
        } else if kind.is_fifo() {
            found.kind = "FIFO".into();
            found.size = place;
            if target.starts_with("pipe:") {
                found.name = "pipe".into();
            }
        } else {
            found.kind = "REG".into();
            found.size = data.size().to_string();
            if data.nlink() == 0 && !target.ends_with(" (deleted)") {
                found.name.push_str(" (deleted)");
            }
        }
        found
    }

    /// Everything that a process uses.
    fn uses(&self, pid: i64) -> Vec<Use> {
        let base = format!("/proc/{pid}");
        let mut all = Vec::new();
        for (link, place) in [("cwd", "cwd"), ("root", "rtd"), ("exe", "txt")] {
            all.push(self.describe(&format!("{base}/{link}"), place, "", None));
        }
        let program = all.last().and_then(|it| it.id);
        // Files in memory. Their names are at the end of the lines.
        let maps = fs::read_to_string(format!("{base}/maps")).unwrap_or_default();
        let mut seen = vec![program];
        for line in maps.lines() {
            let mut fields = line.split_whitespace();
            let (Some(device), Some(inode)) = (fields.nth(3), fields.next()) else {
                continue;
            };
            let name = fields.collect::<Vec<_>>().join(" ");
            if inode == "0" || !name.starts_with('/') {
                continue;
            }
            let Ok(data) = fs::metadata(&name) else {
                continue;
            };
            let id = Some((data.dev(), data.ino()));
            let is_same = data.ino().to_string() == inode;
            if seen.contains(&id) || !is_same || device.is_empty() {
                continue;
            }
            seen.push(id);
            all.push(Use {
                place: "mem".into(),
                kind: if data.is_file() { "REG" } else { "CHR" }.into(),
                device: device_text(data.dev()),
                size: data.size().to_string(),
                node: inode.into(),
                name,
                id,
                device_id: data.dev(),
                ..Use::default()
            });
        }
        let entries = match fs::read_dir(format!("{base}/fd")) {
            Ok(entries) => entries,
            Err(err) => {
                if err.kind() == io::ErrorKind::PermissionDenied {
                    all.push(Use {
                        place: "NOFD".into(),
                        device: "0000".into(),
                        name: format!("{base}/fd (opendir: {})", describe(&err)),
                        ..Use::default()
                    });
                }
                return all;
            }
        };
        let mut numbers: Vec<u32> = entries
            .flatten()
            .filter_map(|it| it.file_name().to_str()?.parse().ok())
            .collect();
        numbers.sort_unstable();
        for number in numbers {
            let info = fs::read_to_string(format!("{base}/fdinfo/{number}")).unwrap_or_default();
            let value = |name: &str| {
                let line = info.lines().find_map(|line| line.strip_prefix(name));
                line.map(|it| it.trim().to_string())
            };
            let flags = value("flags:").and_then(|it| u32::from_str_radix(&it, 8).ok());
            const O_PATH: u32 = 0o1000_0000;
            let access = match flags.map(|it| it & 3) {
                // One that only names a place.
                Some(_) if flags.is_some_and(|it| it & O_PATH != 0) => "u",
                Some(0) => "r",
                Some(1) => "w",
                Some(_) => "u",
                None => "",
            };
            let offset = value("pos:").and_then(|it| it.parse().ok());
            let link = format!("{base}/fd/{number}");
            all.push(self.describe(&link, &number.to_string(), access, offset));
        }
        all
    }
}

const LSOF_HELP: &str = "\
Usage: lsof [OPTION]... [FILE]...
Show the files that processes have open, or who uses FILE.

  -a          all conditions together instead of any of them
  -c NAME     processes whose name begins with NAME, or fits /EXPRESSION/
  -d LIST     only such descriptors: numbers, ranges, cwd, txt, mem; ^ excludes
  -i [WHAT]   sockets of the network: [4|6][tcp|udp][@HOST][:PORT]
  -n          no names of hosts
  -P          no names of services
  -p PIDS     only these processes, separated by commas; ^ excludes
  -s [P:S]    only sockets of protocol P in state S, such as TCP:LISTEN
  -t          only the numbers of the processes
  -u USERS    only processes of these users; ^ excludes
  -U          Unix sockets
  -F [FIELDS] output for other programs
  +D DIR      files anywhere below DIR
  +d DIR      files directly in DIR
  -w          no warnings
  -R          also the parents
";

const LSOF: Known = Known {
    short: "abc:d:F::i::lnNOPp:Rr::s::tu:Uwg::hv\u{4}:\u{5}:",
    long: &[("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

struct NetFilter {
    is_v6: Option<bool>,
    is_tcp: Option<bool>,
    host: Option<Vec<IpAddr>>,
    ports: Vec<(u16, u16)>,
}

impl NetFilter {
    fn parse(text: &str) -> Result<Self, String> {
        let bad = || format!("unacceptable Internet address in: -i {text}");
        let mut rest = text;
        let mut is_v6 = None;
        if let Some(after) = rest.strip_prefix('4') {
            (is_v6, rest) = (Some(false), after);
        } else if let Some(after) = rest.strip_prefix('6') {
            (is_v6, rest) = (Some(true), after);
        }
        let mut is_tcp = None;
        let lower = rest.to_lowercase();
        for (name, value) in [("tcp", true), ("udp", false)] {
            if lower.starts_with(name) {
                is_tcp = Some(value);
                rest = &rest[3..];
            }
        }
        let mut host = None;
        if let Some(after) = rest.strip_prefix('@') {
            let end = match after.strip_prefix('[') {
                Some(inner) => inner.find(']').ok_or_else(bad)? + 2,
                None => after.find(':').unwrap_or(after.len()),
            };
            let name = after[..end].trim_matches(['[', ']']);
            let found = std::net::ToSocketAddrs::to_socket_addrs(&(name, 0)).map_err(|_| bad())?;
            host = Some(found.map(|it| it.ip()).collect());
            rest = &after[end..];
        }
        let mut ports = Vec::new();
        if let Some(list) = rest.strip_prefix(':') {
            let kind = if is_tcp == Some(false) { "udp" } else { "tcp" };
            let port = |name: &str| port_of(name, kind).ok_or_else(bad);
            for part in list.split(',') {
                let (first, last) = match part.split_once('-') {
                    Some((a, b)) if a.parse::<u16>().is_ok() => (port(a)?, port(b)?),
                    _ => (port(part)?, port(part)?),
                };
                ports.push((first, last));
            }
        } else if !rest.is_empty() {
            return Err(bad());
        }
        Ok(Self {
            is_v6,
            is_tcp,
            host,
            ports,
        })
    }

    fn fits(&self, socket: &Socket) -> bool {
        let has_host = |hosts: &Vec<IpAddr>| {
            hosts.contains(&socket.local.0) || hosts.contains(&socket.remote.0)
        };
        let has_port = |(first, last): &(u16, u16)| {
            let ports = [socket.local.1, socket.remote.1];
            ports.iter().any(|port| (first..=last).contains(&port))
        };
        self.is_v6.is_none_or(|it| it == socket.is_v6)
            && self.is_tcp.is_none_or(|it| it == socket.is_tcp)
            && self.host.as_ref().is_none_or(has_host)
            && (self.ports.is_empty() || self.ports.iter().any(has_port))
    }
}

/// The names of the ports in `/etc/services`.
fn services() -> HashMap<(u16, bool), String> {
    let text = fs::read_to_string("/etc/services").unwrap_or_default();
    let entry = |line: &str| {
        let mut fields = line.split('#').next()?.split_whitespace();
        let name = fields.next()?;
        let (port, kind) = fields.next()?.split_once('/')?;
        Some(((port.parse().ok()?, kind == "tcp"), name.to_string()))
    };
    let mut all = HashMap::new();
    for (key, name) in text.lines().filter_map(entry) {
        all.entry(key).or_insert(name);
    }
    all
}

struct Shower {
    services: Option<HashMap<(u16, bool), String>>,
    names_hosts: bool,
}

impl Shower {
    fn end(&self, (host, port): (IpAddr, u16), is_tcp: bool) -> String {
        let host = match host {
            it if it.is_unspecified() => "*".into(),
            it if self.names_hosts && it.is_loopback() => "localhost".into(),
            IpAddr::V6(it) => format!("[{it}]"),
            it => it.to_string(),
        };
        let services = self.services.as_ref();
        let name = services.and_then(|it| it.get(&(port, is_tcp)).cloned());
        let port = match port {
            0 => "*".into(),
            port => name.unwrap_or_else(|| port.to_string()),
        };
        format!("{host}:{port}")
    }

    fn socket(&self, socket: &Socket) -> String {
        let mut text = self.end(socket.local, socket.is_tcp);
        if socket.remote.1 != 0 {
            text.push_str("->");
            text.push_str(&self.end(socket.remote, socket.is_tcp));
        }
        if socket.is_tcp {
            text.push_str(&format!(" ({})", socket.state));
        } else {
            text.push(' ');
        }
        text
    }
}

fn is_in_list(text: &str, place: &str) -> (bool, bool) {
    let (mut has_positive, mut found) = (false, false);
    for part in text.split(',') {
        let (is_out, part) = part
            .strip_prefix('^')
            .map_or((false, part), |it| (true, it));
        let number = place.parse::<u32>().ok();
        let is_here = match part.split_once('-') {
            Some((first, last)) => match (first.parse(), last.parse(), number) {
                (Ok(first), Ok(last), Some(number)) => (first..=last).contains(&number),
                _ => false,
            },
            None => part == place || (part == "fd" && number.is_some()),
        };
        if is_out && is_here {
            return (false, true);
        }
        has_positive |= !is_out;
        found |= is_here && !is_out;
    }
    (found || !has_positive, false)
}

pub fn lsof() -> Outcome {
    // `+D` and `+d` look like files to everybody else.
    let mut given = Vec::new();
    let mut all = args::all().into_iter();
    while let Some(arg) = all.next() {
        match &*arg {
            b"+D" | b"+d" => {
                let letter = if arg == b"+D" { '\u{4}' } else { '\u{5}' };
                given.push(format!("-{letter}").into_bytes());
                given.extend(all.next());
            }
            // A value for these is only taken from the same word, except when it fits.
            b"-i" => {
                let next = all.clone().next().unwrap_or_default();
                let text = shown(&next);
                let is_net = |it: &str| it.starts_with(['4', '6', '@', ':', 't', 'T', 'u', 'U']);
                let is_value = is_net(&text) && NetFilter::parse(&text).is_ok();
                if is_value && !text.is_empty() && !std::path::Path::new(&text).exists() {
                    given.push([b"-i".as_slice(), &next].concat());
                    all.next();
                } else {
                    given.push(arg);
                }
            }
            // The fields can be in the next word, too.
            b"-F" => {
                let next = all.clone().next().unwrap_or_default();
                let is_value = !next.is_empty() && next.iter().all(u8::is_ascii_alphanumeric);
                if is_value && !std::path::Path::new(&shown(&next)).exists() {
                    given.push([b"-F".as_slice(), &next].concat());
                    all.next();
                } else {
                    given.push(arg);
                }
            }
            _ => given.push(arg),
        }
    }
    let found = LSOF.parse(given).map_err(|err| (1, err))?;
    if found.has('h') || found.has('\u{1}') {
        print!("{LSOF_HELP}");
        return Ok(0);
    }
    if found.has('v') || found.has('\u{2}') {
        println!("lsof (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let users = Names::users();
    let values = |letter: char| {
        let all = found.options.iter().filter(move |it| it.0 == letter);
        all.map(|it| shown(it.1.as_deref().unwrap_or_default()))
    };
    let mut nets = Vec::new();
    for text in values('i') {
        nets.push(NetFilter::parse(&text).map_err(|err| (1, err))?);
    }
    let states: Vec<(bool, String)> = values('s')
        .filter_map(|text| {
            let (kind, state) = text.split_once(':')?;
            Some((kind.eq_ignore_ascii_case("tcp"), state.to_uppercase()))
        })
        .collect();
    let mut wanted = Vec::new();
    let mut status = 0;
    let mut directories = Vec::new();
    for text in &found.rest {
        let name = shown(text);
        match fs::metadata(&name) {
            Ok(data) => {
                // The whole volume, for the place where one is mounted.
                let above = fs::metadata(format!("{name}/..")).map(|it| (it.dev(), it.ino()));
                let is_top =
                    data.is_dir() && above.is_ok_and(|it| it.0 != data.dev() || it.1 == data.ino());
                wanted.push((is_top, data.dev(), data.ino(), data.rdev(), name));
            }
            Err(err) => {
                eprintln!("lsof: status error on {name}: {}", describe(&err));
                status = 1;
            }
        }
    }
    for letter in ['\u{4}', '\u{5}'] {
        for name in values(letter) {
            let path = fs::canonicalize(&name)
                .map_err(|err| (1, format!("status error on {name}: {}", describe(&err))))?;
            directories.push((letter == '\u{4}', path));
        }
    }
    let has_files = !found.rest.is_empty() || !directories.is_empty();
    if has_files && wanted.is_empty() && directories.is_empty() {
        return Ok(1);
    }
    // What was left open for this program is of no interest.
    // SAFETY: Nothing here has opened any file so far.
    unsafe { libc::syscall(libc::SYS_close_range, 3, u32::MAX, 0) };
    let finder = Finder {
        sockets: sockets(),
        unix: unix_sockets(),
    };
    let shower = Shower {
        services: (!found.has('P')).then(services),
        names_hosts: !found.has('n'),
    };
    let needs_all = found.has('a');
    let is_brief = found.has('t');
    let fields = found
        .has('F')
        .then(|| values('F').next().unwrap_or_default());
    let has_parents = found.has('R');
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut out = io::stdout().lock();
    let mut has_any = false;
    let mut all = processes::all();
    all.sort_by_key(|it| it.pid);
    for process in &all {
        // Conditions for the process: whether there are any, and whether one or all are met.
        let mut met = Vec::new();
        let mut is_out = false;
        if found.has('p') {
            let text = values('p').collect::<Vec<_>>().join(",");
            let (is_in, excluded) = is_in_list(&text, &process.pid.to_string());
            is_out |= excluded;
            met.push(is_in);
        }
        if found.has('u') {
            let text = values('u').collect::<Vec<_>>().join(",");
            let list = text.split(',').map(|name| {
                let (sign, name) = name.strip_prefix('^').map_or(("", name), |it| ("^", it));
                let id = users
                    .id(name)
                    .map_or_else(|| name.to_string(), |id| id.to_string());
                format!("{sign}{id}")
            });
            let list = list.collect::<Vec<_>>().join(",");
            let (is_in, excluded) = is_in_list(&list, &process.users[1].to_string());
            is_out |= excluded;
            met.push(is_in);
        }
        if found.has('c') {
            let is_in = values('c').any(|name| match name.strip_prefix('/') {
                Some(rest) => {
                    let pattern = rest.rsplit_once('/').map_or(rest, |it| it.0);
                    let regex = ristux_programs::regex::Regex::new(
                        pattern.as_bytes(),
                        ristux_programs::regex::Options::default(),
                    );
                    regex.is_ok_and(|it| it.is_match(process.name.as_bytes()))
                }
                None => process.name.starts_with(&*name),
            });
            met.push(is_in);
        }
        if is_out {
            continue;
        }
        let has_process = !met.is_empty();
        let is_process = has_process
            && if needs_all {
                met.iter().all(|it| *it)
            } else {
                met.contains(&true)
            };
        if needs_all && has_process && !is_process {
            continue;
        }
        let places = values('d').collect::<Vec<_>>().join(",");
        let has_places = !places.is_empty() && places.split(',').any(|it| !it.starts_with('^'));
        let has_conditions = has_files || has_places || !nets.is_empty() || found.has('U');
        let mut is_first = true;
        for used in finder.uses(process.pid) {
            let mut met = Vec::new();
            if found.has('d') {
                let text = values('d').collect::<Vec<_>>().join(",");
                let (is_in, excluded) = is_in_list(&text, &used.place);
                if excluded {
                    continue;
                }
                if text.split(',').any(|it| !it.starts_with('^')) {
                    met.push(is_in);
                }
            }
            if has_files {
                let is_same =
                    |(is_top, device, inode, special, _): &(bool, u64, u64, u64, String)| {
                        used.id == Some((*device, *inode))
                            || (*is_top && used.device_id == *device && used.id.is_some())
                            || (*special != 0
                                && used.device == device_text(*special)
                                && used.kind != "REG")
                    };
                let is_below = |(is_deep, path): &(bool, std::path::PathBuf)| {
                    let name = std::path::Path::new(&used.name);
                    name == path
                        || name.parent() == Some(path)
                        || (*is_deep && name.starts_with(path))
                };
                met.push(wanted.iter().any(is_same) || directories.iter().any(is_below));
            }
            if !nets.is_empty() {
                let fits = |socket: &Socket| {
                    let is_state = |(is_tcp, state): &(bool, String)| {
                        socket.is_tcp != *is_tcp || state.split(',').any(|it| it == socket.state)
                    };
                    nets.iter().any(|net| net.fits(socket)) && states.iter().all(is_state)
                };
                met.push(used.socket.as_ref().is_some_and(fits));
            }
            if found.has('U') {
                met.push(used.is_unix);
            }
            let is_wanted = match (has_conditions, has_process) {
                (false, false) => true,
                (false, true) => is_process,
                (true, _) if needs_all => met.iter().all(|it| *it),
                (true, _) => is_process || met.contains(&true),
            };
            if !is_wanted {
                continue;
            }
            has_any = true;
            if is_brief {
                writeln!(out, "{}", process.pid).map_err(|_| (1, String::new()))?;
                break;
            }
            let name = match &used.socket {
                Some(socket) => shower.socket(socket),
                None => used.name.clone(),
            };
            if let Some(fields) = &fields {
                let has = |letter: char| fields.is_empty() || fields.contains(letter);
                let mut text = String::new();
                let mut add = |letter: char, value: &str| {
                    if !value.is_empty() && (letter == 'p' || letter == 'f' || has(letter)) {
                        text.push_str(&format!("{letter}{value}\n"));
                    }
                };
                if is_first {
                    add('p', &process.pid.to_string());
                    add('c', &process.name);
                    add('u', &process.users[1].to_string());
                    add('L', &users.name(process.users[1]));
                }
                add('f', &used.place);
                add('a', &used.access);
                add('t', &used.kind);
                add('i', &used.node);
                add('n', &name);
                let _ = out.write_all(text.as_bytes());
                is_first = false;
                continue;
            }
            let mut row = vec![
                process.name.chars().take(9).collect(),
                process.pid.to_string(),
            ];
            if has_parents {
                row.push(process.parent.to_string());
            }
            row.extend([
                users.name(process.users[1]),
                format!("{}{:1} ", used.place, used.access),
                used.kind.clone(),
                used.device.clone(),
                used.size.clone(),
                used.node.clone(),
                name,
            ]);
            rows.push(row);
        }
    }
    if !has_any {
        return Ok(1);
    }
    if !rows.is_empty() {
        let mut head = vec![
            "COMMAND", "PID", "USER", "FD  ", "TYPE", "DEVICE", "SIZE/OFF", "NODE", "NAME",
        ];
        if has_parents {
            head.insert(2, "PPID");
        }
        rows.insert(0, head.into_iter().map(String::from).collect());
        // The name of this column does not make it wider.
        let place = rows[0].len() - 6;
        let width = rows[1..]
            .iter()
            .map(|row| row[place].len())
            .max()
            .unwrap_or(0);
        rows[0][place] = format!("{:>1$}  ", "FD", width.saturating_sub(2));
        let table = align(&rows, place);
        out.write_all(table.as_bytes())
            .map_err(|_| (1, String::new()))?;
    }
    Ok(status)
}

/// Everything but the first and the last column stands at the right. `loose` is a column whose
/// name can be longer than it is wide.
fn align(rows: &[Vec<String>], loose: usize) -> String {
    let count = rows.first().map_or(0, Vec::len);
    let width = |at: usize| {
        let rows = rows.iter().skip(usize::from(at == loose));
        rows.map(|row| row[at].chars().count()).max()
    };
    let widths: Vec<usize> = (0..count).map(|at| width(at).unwrap_or(0)).collect();
    let mut text = String::new();
    for row in rows {
        let line: Vec<String> = (row.iter().enumerate())
            .map(|(at, value)| match widths[at] {
                _ if at + 1 == count => value.clone(),
                width if at == 0 => format!("{value:<width$}"),
                width => format!("{value:>width$}"),
            })
            .collect();
        text.push_str(&line.join(" "));
        text.push('\n');
    }
    text
}

const FUSER_HELP: &str = "\
Usage: fuser [-fIMuvw] [-a|-s] [-4|-6] [-c|-m|-n SPACE]
             [-k [-i] [-SIGNAL]] NAME...
       fuser -l
       fuser -V
Show which processes use the named files, sockets, or filesystems.

  -a,--all              display unused files too
  -i,--interactive      ask before killing (ignored without -k)
  -I,--inode            use always inodes to compare files
  -k,--kill             kill processes accessing the named file
  -l,--list-signals     list available signal names
  -m,--mount            show all processes using the named filesystems or
                        block device
  -M,--ismountpoint     fulfill request only if NAME is a mount point
  -n,--namespace SPACE  search in this name space (file, udp, or tcp)
  -s,--silent           silent operation
  -SIGNAL               send this signal instead of SIGKILL
  -u,--user             display user IDs
  -v,--verbose          verbose output
  -w,--writeonly        kill only processes with write access
  -V,--version          display version information
  -4,--ipv4             search IPv4 sockets only
  -6,--ipv6             search IPv6 sockets only
  udp/tcp names: [local_port][,[rmt_host][,[rmt_port]]]

";

const FUSER: Known = Known {
    short: "aiIklmMn:suvwcfV46",
    long: &[
        ("all", 'a'),
        ("interactive", 'i'),
        ("inode", 'I'),
        ("kill", 'k'),
        ("list-signals", 'l'),
        ("mount", 'm'),
        ("ismountpoint", 'M'),
        ("namespace=", 'n'),
        ("silent", 's'),
        ("user", 'u'),
        ("verbose", 'v'),
        ("writeonly", 'w'),
        ("ipv4", '4'),
        ("ipv6", '6'),
        ("version", 'V'),
        ("help", '\u{1}'),
    ],
    stops_early: false,
};

/// How a process uses a file, as letters in the order of their columns.
fn letters(uses: &[&Use]) -> String {
    let has = |place: &str| uses.iter().any(|it| it.place == place);
    let is_open = uses.iter().any(|it| it.place.parse::<u32>().is_ok());
    let writes = uses.iter().any(|it| matches!(&*it.access, "w" | "u"));
    let mut text = String::new();
    text.push(match (is_open, writes) {
        (true, true) => 'F',
        (true, false) => 'f',
        _ => '.',
    });
    text.push(if has("rtd") { 'r' } else { '.' });
    text.push(if has("cwd") { 'c' } else { '.' });
    text.push(if has("txt") { 'e' } else { '.' });
    text.push(if has("mem") { 'm' } else { '.' });
    text
}

pub fn fuser() -> Outcome {
    let mut signal = libc::SIGKILL;
    let mut given = Vec::new();
    for arg in args::all() {
        let text = shown(&arg);
        let name = text
            .strip_prefix('-')
            .filter(|it| it.len() > 1 && !it.starts_with('-'));
        let number = name.and_then(signals::number);
        match number.filter(|_| !name.is_some_and(|it| it == "4" || it == "6")) {
            Some(number) => signal = number,
            None => given.push(arg),
        }
    }
    let usage = |text: &str| {
        eprint!("{text}\n{FUSER_HELP}");
        (1, String::new())
    };
    let found = FUSER
        .parse(given)
        .map_err(|err| usage(&format!("fuser: {err}")))?;
    if found.has('\u{1}') {
        eprint!("{FUSER_HELP}");
        return Ok(1);
    }
    if found.has('V') {
        eprintln!("fuser (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if found.has('l') {
        println!(
            "HUP INT QUIT ILL TRAP ABRT BUS FPE KILL USR1 SEGV USR2 PIPE ALRM TERM STKFLT\n\
             CHLD CONT STOP TSTP TTIN TTOU URG XCPU XFSZ VTALRM PROF WINCH POLL PWR SYS"
        );
        return Ok(0);
    }
    if found.rest.is_empty() {
        return Err(usage("No process specification given"));
    }
    let is_silent = found.has('s');
    let is_long = found.has('v');
    let space = found.value('n').map(shown);
    let finder = Finder {
        sockets: sockets(),
        unix: HashMap::new(),
    };
    let own = i64::from(std::process::id());
    let all: Vec<(Process, Vec<Use>)> = processes::all()
        .into_iter()
        .filter(|it| it.pid != own)
        .map(|it| {
            let uses = finder.uses(it.pid);
            (it, uses)
        })
        .collect();
    let users = Names::users();
    let mut has_any = false;
    let mut has_head = false;
    for name in &found.rest {
        let mut name = shown(name);
        let mut space = space.clone().unwrap_or_else(|| "file".into());
        let mut wanted = name.clone();
        if let Some((start, kind)) = name.rsplit_once('/')
            && ["tcp", "udp"].contains(&kind)
            && !start.contains('/')
        {
            (space, wanted) = (kind.into(), start.into());
        }
        let fits: Box<dyn Fn(&Use) -> bool> = if space == "file" {
            let data = match fs::metadata(&wanted) {
                Ok(data) => data,
                Err(_) => {
                    if !is_silent {
                        eprintln!("Specified filename {wanted} does not exist.");
                    }
                    continue;
                }
            };
            // As the kernel names it, without links.
            if let Ok(path) = fs::canonicalize(&wanted) {
                name = path.display().to_string();
            }
            let is_mount = found.has('m') || found.has('c');
            let volume = if data.rdev() != 0 {
                data.rdev()
            } else {
                data.dev()
            };
            let special = data.rdev();
            Box::new(move |used| {
                if is_mount {
                    return used.id.is_some() && used.device_id == volume;
                }
                used.id == Some((data.dev(), data.ino()))
                    || (special != 0 && used.kind != "REG" && used.device == device_text(special))
            })
        } else {
            let is_tcp = space == "tcp";
            let mut parts = wanted.split(',');
            let port = |text: Option<&str>| match text {
                None | Some("") => Ok(None),
                Some(text) => match port_of(text, &space) {
                    Some(port) => Ok(Some(port)),
                    None => {
                        eprintln!("{text}: unknown service");
                        Err((1, String::new()))
                    }
                },
            };
            let local = port(parts.next())?;
            let host: Option<IpAddr> = parts.next().and_then(|it| it.parse().ok());
            let remote = port(parts.next())?;
            let family = match (found.has('4'), found.has('6')) {
                (true, false) => Some(false),
                (false, true) => Some(true),
                _ => None,
            };
            Box::new(move |used| {
                used.socket.as_ref().is_some_and(|socket| {
                    socket.is_tcp == is_tcp
                        && local.is_none_or(|it| it == socket.local.1)
                        && remote.is_none_or(|it| it == socket.remote.1)
                        && host.is_none_or(|it| it == socket.remote.0)
                        && family.is_none_or(|it| it == socket.is_v6)
                })
            })
        };
        let mut found_ones = Vec::new();
        for (process, uses) in &all {
            let fitting: Vec<&Use> = uses.iter().filter(|it| fits(it)).collect();
            if !fitting.is_empty() {
                found_ones.push((process, letters(&fitting)));
            }
        }
        has_any |= !found_ones.is_empty();
        if !is_silent && (!found_ones.is_empty() || found.has('a') || is_long) {
            show_users(
                &name,
                &found_ones,
                &users,
                is_long,
                found.has('u'),
                &mut has_head,
            );
        }
        if found.has('k') {
            for (process, how) in &found_ones {
                if found.has('w') && !how.starts_with('F') {
                    continue;
                }
                if found.has('i') {
                    eprint!("Kill process {} ? (y/N) ", process.pid);
                    let mut answer = String::new();
                    let _ = io::stdin().read_line(&mut answer);
                    if !answer.trim().eq_ignore_ascii_case("y") {
                        continue;
                    }
                }
                // SAFETY: Only passes numbers.
                if unsafe { libc::kill(process.pid as i32, signal) } != 0 {
                    let err = io::Error::last_os_error();
                    eprintln!("Could not kill process {}: {}", process.pid, describe(&err));
                }
            }
        }
    }
    Ok(u8::from(!has_any))
}

fn show_users(
    name: &str,
    found: &[(&Process, String)],
    users: &Names,
    is_long: bool,
    has_users: bool,
    has_head: &mut bool,
) {
    // The numbers are the output, and everything else is for people.
    let mut out = io::stdout().lock();
    if is_long && !*has_head {
        eprintln!("{:21}USER        PID ACCESS COMMAND", "");
        *has_head = true;
    }
    if found.is_empty() {
        eprintln!("{name}:");
        return;
    }
    if is_long && name.len() > 19 {
        eprint!("{name}:\n{:21}", "");
    } else {
        eprint!("{:<1$}", format!("{name}:"), if is_long { 21 } else { 20 });
    }
    for (index, (process, how)) in found.iter().enumerate() {
        let user = users.name(process.users[1]);
        if is_long {
            if index > 0 {
                eprint!("{:21}", "");
            }
            eprint!("{user:<8} ");
            let _ = write!(out, "{:>6}", process.pid).and_then(|()| out.flush());
            eprintln!(" {how} {}", process.name);
            continue;
        }
        let _ = write!(out, "{:>6}", process.pid).and_then(|()| out.flush());
        // A letter for the way, as far as there is one that is worth it.
        for letter in how.chars().filter(|it| "rcem".contains(*it)) {
            eprint!("{letter}");
        }
        if has_users {
            eprint!("({user})");
        }
    }
    if !is_long {
        eprintln!();
    }
}
