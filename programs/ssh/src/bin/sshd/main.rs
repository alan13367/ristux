//! `sshd` lets people in over the network.
//!
//! For each connection there are two processes. One has no rights at all, and speaks with the
//! network (`protocol.rs`). The other one is root, but only takes a few simple messages from
//! the first one: it knows the keys of the computer, checks who somebody is, and starts
//! programs (`monitor.rs`).

extern crate alloc;

/// Writes a line into the journal, at once. `eprintln!` writes each part on its own, and those of other
/// connections would come between them.
macro_rules! log {
    ($($text:tt)*) => {
        crate::log_line(format!($($text)*))
    };
}

mod authorized;
mod monitor;
mod password;
mod protocol;
mod settings;

use std::{
    collections::HashMap,
    env,
    fs::File,
    io::{self, PipeReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, ExitCode, Stdio},
};

use ristux_ssh::relay::{IN, Polls};
use settings::Settings;

fn log_line(mut line: String) {
    line.push('\n');
    // Without a journal, there is nobody to tell.
    let _ = io::stderr().write_all(line.as_bytes());
}

/// Connections from one address of those who have not said who they are yet.
const MOST_STARTS_FROM_ONE: usize = 20;

const USAGE: &str =
    "usage: sshd [-DdeqTt] [-f config_file] [-h host_key_file] [-o option] [-p port]";

/// What the options say, and what the processes for the connections get, too.
#[derive(Default)]
struct Options {
    config: Option<String>,
    settings: Vec<String>,
    only_tests: bool,
    stays: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let letters = arg.strip_prefix('-').filter(|letters| !letters.is_empty());
        let mut letters = letters
            .ok_or_else(|| format!("Extra argument {arg}."))?
            .chars();
        while let Some(letter) = letters.next() {
            if matches!(letter, 'f' | 'h' | 'o' | 'p') {
                let rest = letters.as_str().to_owned();
                let value = if rest.is_empty() {
                    args.next().cloned()
                } else {
                    Some(rest)
                };
                let missing = || format!("option requires an argument -- {letter}\n{USAGE}");
                let value = value.ok_or_else(missing)?;
                match letter {
                    'f' => options.config = Some(value),
                    'h' => options.settings.push(format!("HostKey \"{value}\"")),
                    'p' => options.settings.push(format!("Port {value}")),
                    _ => options.settings.push(value),
                }
                break;
            }
            match letter {
                'D' | 'd' => options.stays = true,
                't' | 'T' => options.only_tests = true,
                'e' | 'q' => {}
                _ => return Err(format!("unknown option -- {letter}\n{USAGE}")),
            }
        }
    }
    Ok(options)
}

/// A connection where nobody has come in yet.
struct Start {
    from: IpAddr,
    /// Has something, or its end, when that has changed.
    notice: PipeReader,
}

struct Server {
    options: Options,
    settings: Settings,
    children: HashMap<u32, Child>,
    starts: Vec<Start>,
}

impl Server {
    fn accept(&mut self, connection: TcpStream, from: SocketAddr) -> io::Result<()> {
        let same = self
            .starts
            .iter()
            .filter(|start| start.from == household(from.ip()))
            .count();
        if self.starts.len() >= self.settings.most_starts || same >= MOST_STARTS_FROM_ONE {
            log!("drop connection from {from}: too many are waiting");
            return Ok(());
        }
        let (notice, theirs) = io::pipe()?;
        let mut command = Command::new(env::current_exe()?);
        command.arg("--connection");
        if let Some(config) = &self.options.config {
            command.args(["-f", config]);
        }
        for setting in &self.options.settings {
            command.args(["-o", setting]);
        }
        let child = command
            .stdin(Stdio::from(OwnedFd::from(connection)))
            .stdout(Stdio::from(OwnedFd::from(theirs)))
            .spawn()?;
        self.children.insert(child.id(), child);
        let from = household(from.ip());
        self.starts.push(Start { from, notice });
        Ok(())
    }

    fn run(mut self, listeners: &[TcpListener]) -> io::Result<()> {
        loop {
            let mut polls = Polls::default();
            listeners
                .iter()
                .for_each(|listener| polls.add(listener, IN));
            self.starts
                .iter()
                .for_each(|start| polls.add(&start.notice, IN));
            // Those that have ended are looked for once in a while.
            polls.wait((!self.children.is_empty()).then_some(10_000))?;
            self.starts
                .retain(|start| !polls.is_ready(&start.notice, IN));
            self.children
                .retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
            for listener in listeners
                .iter()
                .filter(|listener| polls.is_ready(*listener, IN))
            {
                match listener.accept() {
                    Ok((connection, from)) => {
                        if let Err(err) = self.accept(connection, from) {
                            log!(
                                "error: cannot serve {from}: {}",
                                ristux_programs::describe(&err)
                            );
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) => {
                        log!("error: accept: {}", ristux_programs::describe(&err));
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
            }
        }
    }
}

/// A socket for one address. One for all addresses of IPv6 leaves those of IPv4 to another one,
/// so that everybody has the address that they really have.
fn listen_at(place: SocketAddr) -> io::Result<TcpListener> {
    let SocketAddr::V6(place) = place else {
        return TcpListener::bind(place);
    };
    const BACKLOG: i32 = 128;
    let check = |result: i32| match result {
        -1 => Err(io::Error::last_os_error()),
        result => Ok(result),
    };
    // SAFETY: nobody else has the new descriptor, and the pointers and sizes belong to values
    // that live until the calls end.
    unsafe {
        let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
        let fd = OwnedFd::from_raw_fd(check(libc::socket(libc::AF_INET6, kind, 0))?);
        for (level, name) in [
            (libc::SOL_SOCKET, libc::SO_REUSEADDR),
            (libc::IPPROTO_IPV6, libc::IPV6_V6ONLY),
        ] {
            let on = 1_i32;
            let size = size_of_val(&on) as libc::socklen_t;
            let value = (&raw const on).cast();
            check(libc::setsockopt(fd.as_raw_fd(), level, name, value, size))?;
        }
        let mut address: libc::sockaddr_in6 = std::mem::zeroed();
        address.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        address.sin6_port = place.port().to_be();
        address.sin6_addr.s6_addr = place.ip().octets();
        address.sin6_scope_id = place.scope_id();
        let size = size_of_val(&address) as libc::socklen_t;
        check(libc::bind(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            size,
        ))?;
        check(libc::listen(fd.as_raw_fd(), BACKLOG))?;
        Ok(fd.into())
    }
}

/// Whoever has one address of IPv6 usually has all with the same first half.
fn household(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64).into(),
        ip => ip,
    }
}

fn listen(settings: &Settings) -> Result<Vec<TcpListener>, String> {
    let mut places = Vec::new();
    let everywhere = [
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), None),
        (IpAddr::V6(Ipv6Addr::UNSPECIFIED), None),
    ];
    let addresses = if settings.addresses.is_empty() {
        &everywhere[..]
    } else {
        &settings.addresses
    };
    for (address, port) in addresses {
        match port {
            Some(port) => places.push(SocketAddr::new(*address, *port)),
            None => places.extend(
                settings
                    .ports
                    .iter()
                    .map(|port| SocketAddr::new(*address, *port)),
            ),
        }
    }
    let mut listeners = Vec::new();
    for place in places {
        let listener = listen_at(place).and_then(|listener| {
            listener.set_nonblocking(true)?;
            Ok(listener)
        });
        match listener {
            Ok(listener) => {
                log!("Server listening on {} port {}.", place.ip(), place.port());
                listeners.push(listener);
            }
            Err(err) => {
                let why = ristux_programs::describe(&err);
                log!(
                    "error: Bind to port {} on {} failed: {why}.",
                    place.port(),
                    place.ip()
                );
            }
        }
    }
    if listeners.is_empty() {
        return Err("Cannot bind any address.".into());
    }
    Ok(listeners)
}

fn run(args: &[String]) -> Result<(), String> {
    let describe = |err: io::Error| ristux_programs::describe(&err);
    if !ristux_programs::http::tls::is_supported() {
        return Err("the processor of this computer is too old for the encryption".into());
    }
    if args == ["--protocol"] {
        return protocol::run();
    }
    let is_connection = args.first().is_some_and(|arg| arg == "--connection");
    let options = parse(&args[usize::from(is_connection)..])?;
    let (settings, warnings) = Settings::load(options.config.as_deref(), &options.settings)?;
    if is_connection {
        return monitor::run(settings);
    }
    warnings
        .iter()
        .for_each(|warning| log!("warning: {warning}"));
    let keys = monitor::load_host_keys(&settings)?;
    if options.only_tests {
        return Ok(());
    }
    if monitor::account().is_none() {
        return Err(format!(
            "Privilege separation user {} does not exist",
            monitor::USER
        ));
    }
    if !options.stays {
        // As with OpenSSH, it goes on in the background.
        let mut command = Command::new(env::current_exe().map_err(describe)?);
        command.arg("-D").args(args);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        // SAFETY: This is a system call, which may be made between `fork` and `exec`.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            })
        };
        return command.spawn().map(drop).map_err(describe);
    }
    drop(keys);
    let listeners = listen(&settings)?;
    let server = Server {
        options,
        settings,
        children: HashMap::new(),
        starts: Vec::new(),
    };
    server.run(&listeners).map_err(describe)
}

/// Reads a whole file of the system, if it is there.
fn read(path: &str) -> Option<String> {
    let mut text = String::new();
    File::open(path).ok()?.read_to_string(&mut text).ok()?;
    Some(text)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log!("sshd: {err}");
            ExitCode::from(if err.starts_with("Privilege separation") {
                78
            } else {
                1
            })
        }
    }
}
