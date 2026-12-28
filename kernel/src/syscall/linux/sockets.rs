//! System calls for sockets, both of the internet and between programs.

use alloc::{string::String, sync::Arc};

use super::*;
use crate::{
    fs::{NodeKind, special::Special},
    net::{
        address::{Ipv4Addr, Ipv6Addr, SocketAddress},
        datagram::{About, Manner},
        questions::Questions,
        socket::{Socket, SocketError, SocketType},
        unix,
    },
    security::Access,
};

const AF_UNIX: i32 = 1;
const AF_INET: i32 = 2;
const AF_INET6: i32 = 10;
const AF_NETLINK: i32 = 16;
const NETLINK_ADDRESS: usize = 12;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const SOCK_RAW: i32 = 3;
const SOCK_SEQPACKET: i32 = 5;
const SOCK_TYPE_MASK: i32 = 0xf;

const IPPROTO_ICMP: i32 = 1;
const IPPROTO_TCP: i32 = 6;
const IPPROTO_UDP: i32 = 17;
const IPPROTO_ICMPV6: i32 = 58;
const TCP_NODELAY: i32 = 1;
const TCP_QUICKACK: i32 = 12;
const TCP_KEEPIDLE: i32 = 4;
const TCP_KEEPINTVL: i32 = 5;
const TCP_KEEPCNT: i32 = 6;

const SOL_SOCKET: i32 = 1;
const SO_REUSEADDR: i32 = 2;
const SO_REUSEPORT: i32 = 15;
const SO_TYPE: i32 = 3;
const SO_ERROR: i32 = 4;
const SO_BROADCAST: i32 = 6;
const SO_SNDBUF: i32 = 7;
const SO_RCVBUF: i32 = 8;
const SO_KEEPALIVE: i32 = 9;
const SO_LINGER: i32 = 13;
const SO_PASSCRED: i32 = 16;
const SO_PEERCRED: i32 = 17;
const SO_RCVTIMEO: i32 = 20;
const SO_SNDTIMEO: i32 = 21;
const SO_ACCEPTCONN: i32 = 30;
const SO_PROTOCOL: i32 = 38;
const SO_DOMAIN: i32 = 39;

const MSG_PEEK: i32 = 0x2;
const MSG_CTRUNC: i32 = 0x8;
const MSG_TRUNC: i32 = 0x20;
const MSG_DONTWAIT: i32 = 0x40;
const MSG_WAITALL: i32 = 0x100;
const MSG_NOSIGNAL: i32 = 0x4000;
const MSG_WAITFORONE: i32 = 0x1_0000;
const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;
const MSG_OOB: i32 = 0x1;
const MSG_ERRQUEUE: i32 = 0x2000;
const MSG_FASTOPEN: i32 = 0x2000_0000;

/// Kind of a control message that contains descriptors.
const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
/// Most files in one message, as on Linux.
const MAX_FILES: usize = 253;
/// Length, level, and kind of a control message.
const CONTROL_HEADER: usize = 16;
/// Three numbers of 32 bits.
const PEER_SIZE: usize = 12;

/// Most data that one call moves.
const MAX_TRANSFER: usize = 256 * 1024;
/// Largest address, that of a UNIX socket.
const MAX_ADDRESS: usize = 110;
const INTERNET_ADDRESS: usize = 16;
/// The number of the card at its end can be missing.
const V6_ADDRESS: usize = 28;
const SHORT_V6_ADDRESS: usize = 24;

pub(super) enum Address {
    Internet(SocketAddress),
    /// The same as a socket for IPv6 sees it, where addresses of IPv4 are among the others.
    InternetV6(SocketAddress),
    Unix(unix::Address),
    /// The number of a program at one end of a netlink socket. The kernel has 0.
    Netlink(u32),
}

/// A buffer of a program: address and length.
type Part = (usize, usize);

#[derive(Default)]
struct Sent {
    files: Vec<File>,
    target: Option<Address>,
    flags: i32,
    /// Who it says that it is, if it does.
    sender: Option<unix::Peer>,
    /// What is different from the other messages of a socket for the internet.
    manner: Manner,
}

struct Received {
    len: usize,
    full_len: usize,
    from: Option<Address>,
    /// How a message of the internet arrived.
    about: Option<About>,
    /// Who sent it, if the program wants to know.
    sender: Option<unix::Peer>,
    files: Vec<File>,
}

pub(super) fn errno(err: SocketError) -> i64 {
    match err {
        SocketError::Invalid => EINVAL,
        SocketError::OutOfMemory => ENOMEM,
        SocketError::WouldBlock => EAGAIN,
        SocketError::AddressInUse => EADDRINUSE,
        SocketError::NotOwnAddress => EADDRNOTAVAIL,
        SocketError::AlreadyConnected => EISCONN,
        SocketError::InProgress => EALREADY,
        SocketError::ConnectionReset => ECONNRESET,
        SocketError::TimedOut => ETIMEDOUT,
        SocketError::Refused => ECONNREFUSED,
        SocketError::Unreachable => EHOSTUNREACH,
        SocketError::NoNetwork => ENETUNREACH,
        SocketError::NotConnected => ENOTCONN,
        SocketError::Broken => EPIPE,
        SocketError::NoDestination => EDESTADDRREQ,
        SocketError::TooLong => EMSGSIZE,
        SocketError::NotSupported => EOPNOTSUPP,
        SocketError::WrongType => EPROTOTYPE,
        SocketError::NotPermitted => EPERM,
        SocketError::TooManyReferences => ETOOMANYREFS,
    }
}

fn socket_file(fd: usize) -> Result<File, i64> {
    let file = files::file(fd)?;
    if file.is_socket() {
        Ok(file)
    } else {
        Err(ENOTSOCK)
    }
}

/// Runs one of two actions, for an internet or a UNIX socket.
macro_rules! on_socket {
    ($file:expr, $internet:ident => $first:expr, $unix:ident => $second:expr $(,)?) => {
        match $file.special() {
            Some(Special::Internet($internet)) => $first,
            Some(Special::Unix($unix)) => $second,
            Some(Special::Questions(_)) => return Err(EOPNOTSUPP),
            _ => return Err(ENOTSOCK),
        }
    };
}

fn is_nonblocking(file: &File) -> bool {
    file.status_flags() & O_NONBLOCK != 0
}

/// Repeats an operation until it needs no more waiting, if it may wait.
fn repeat<T>(
    file: &File,
    is_impatient: bool,
    timeout_ms: Option<u64>,
    mut operation: impl FnMut() -> Result<T, SocketError>,
) -> Result<T, i64> {
    // Most calls need no wait.
    let result = match operation() {
        Err(SocketError::WouldBlock) if !is_impatient => {
            let mut events = Vec::new();
            file.add_events(&mut events);
            waiting::wait_for_sockets(&events, timeout_ms, operation)?
        }
        result => result,
    };
    result.map_err(errno)
}

fn caller() -> unix::Peer {
    let credentials = files::user();
    unix::Peer {
        pid: process::current_pid().unwrap_or(0),
        uid: credentials.euid,
        gid: credentials.egid,
    }
}

// Addresses

fn read_address(ptr: usize, len: usize) -> Result<Address, i64> {
    if len < 2 || len > MAX_ADDRESS {
        return Err(EINVAL);
    }
    let bytes = uaccess::read_vec(ptr, len)?;
    let family = i32::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let port = match bytes[2..] {
        [high, low, ..] => u16::from_be_bytes([high, low]),
        _ => 0,
    };
    match family {
        AF_INET if len >= INTERNET_ADDRESS => Ok(Address::Internet(SocketAddress::new(
            Ipv4Addr([bytes[4], bytes[5], bytes[6], bytes[7]]),
            port,
        ))),
        AF_INET6 if len >= SHORT_V6_ADDRESS => {
            // Port, a number that means nothing, the address, and the card.
            let ip = bytes[8..].first_chunk().ok_or(EINVAL)?;
            let card = bytes.get(24..).and_then(|rest| rest.first_chunk());
            let card = card.map_or(0, |card| u32::from_le_bytes(*card));
            let card = u16::try_from(card).map_err(|_| ENODEV)?;
            let ip = internet::from_program(Ipv6Addr(*ip), card);
            Ok(Address::InternetV6(SocketAddress::new(ip, port)))
        }
        AF_INET | AF_INET6 => Err(EINVAL),
        AF_UNIX => {
            let name = &bytes[2..];
            Ok(Address::Unix(match name {
                [] => unix::Address::Unnamed,
                [0, rest @ ..] => unix::Address::Abstract(rest.to_vec()),
                _ => {
                    let end = name.iter().position(|byte| *byte == 0);
                    let name = &name[..end.unwrap_or(name.len())];
                    let name = core::str::from_utf8(name).map_err(|_| EILSEQ)?;
                    unix::Address::Path(String::from(name))
                }
            }))
        }
        AF_NETLINK if len >= NETLINK_ADDRESS => Ok(Address::Netlink(u32::from_le_bytes([
            bytes[4], bytes[5], bytes[6], bytes[7],
        ]))),
        AF_NETLINK => Err(EINVAL),
        _ => Err(EAFNOSUPPORT),
    }
}

/// An address for this socket, whose kind has to be the same.
fn read_internet_address(socket: &Socket, ptr: usize, len: usize) -> Result<SocketAddress, i64> {
    match read_address(ptr, len)? {
        Address::Internet(address) if !socket.is_v6() => Ok(address),
        Address::InternetV6(address) if socket.is_v6() => Ok(address),
        _ => Err(EAFNOSUPPORT),
    }
}

/// An address as the program of this socket expects it.
fn internet_address(socket: &Socket, address: SocketAddress) -> Address {
    match socket.is_v6() {
        true => Address::InternetV6(address),
        false => Address::Internet(address),
    }
}

fn read_unix_address(ptr: usize, len: usize) -> Result<unix::Address, i64> {
    match read_address(ptr, len)? {
        Address::Unix(address) => Ok(address),
        _ => Err(EINVAL),
    }
}

impl Address {
    fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        match self {
            Self::Internet(address) => {
                bytes.extend_from_slice(&(AF_INET as u16).to_le_bytes());
                bytes.extend_from_slice(&address.port.to_be_bytes());
                bytes.extend_from_slice(address.ip.bytes());
                bytes.resize(INTERNET_ADDRESS, 0);
            }
            Self::InternetV6(address) => {
                let card = u32::from(address.ip.card().unwrap_or(0));
                bytes.extend_from_slice(&(AF_INET6 as u16).to_le_bytes());
                bytes.extend_from_slice(&address.port.to_be_bytes());
                bytes.extend_from_slice(&[0; 4]);
                bytes.extend_from_slice(&address.ip.outside().mapped().0);
                bytes.extend_from_slice(&card.to_le_bytes());
                debug_assert_eq!(bytes.len(), V6_ADDRESS);
            }
            Self::Netlink(port) => {
                bytes.extend_from_slice(&(AF_NETLINK as u16).to_le_bytes());
                bytes.extend_from_slice(&[0; 2]);
                bytes.extend_from_slice(&port.to_le_bytes());
                bytes.resize(NETLINK_ADDRESS, 0);
            }
            Self::Unix(address) => {
                bytes.extend_from_slice(&(AF_UNIX as u16).to_le_bytes());
                match address {
                    unix::Address::Unnamed => {}
                    unix::Address::Path(path) => {
                        bytes.extend_from_slice(path.as_bytes());
                        bytes.push(0);
                    }
                    unix::Address::Abstract(name) => {
                        bytes.push(0);
                        bytes.extend_from_slice(name);
                    }
                }
            }
        }
        bytes
    }
}

/// Where a program wants an address, which it may leave out. Checking this first makes
/// sure that nothing is lost.
struct AddressOutput {
    ptr: usize,
    len_ptr: usize,
    room: usize,
}

impl AddressOutput {
    fn new(ptr: usize, len_ptr: usize) -> Result<Option<Self>, i64> {
        if ptr == 0 {
            return Ok(None);
        }
        let room = read_length(len_ptr)?;
        uaccess::check_write(ptr, room.min(MAX_ADDRESS))?;
        uaccess::check_write(len_ptr, 4)?;
        Ok(Some(Self { ptr, len_ptr, room }))
    }

    /// Stores as much as there is room for, and the full length.
    fn write(&self, address: Option<&Address>) -> Result<(), i64> {
        let bytes = address.map(Address::to_bytes).unwrap_or_default();
        uaccess::write_bytes(self.ptr, &bytes[..bytes.len().min(self.room)])?;
        uaccess::write_bytes(self.len_ptr, &(bytes.len() as u32).to_le_bytes())?;
        Ok(())
    }
}

fn read_length(ptr: usize) -> Result<usize, i64> {
    let len = i32::from_le_bytes(uaccess::read_array::<4>(ptr)?);
    usize::try_from(len).map_err(|_| EINVAL)
}

/// The socket with a certain name, if the caller may use it.
fn find_unix(address: &unix::Address) -> Result<Arc<unix::Socket>, i64> {
    match address {
        unix::Address::Unnamed => Err(EINVAL),
        unix::Address::Abstract(name) => {
            let key = unix::Key::Abstract(process::current_sandbox(), name.clone());
            unix::Socket::find(&key).ok_or(ECONNREFUSED)
        }
        unix::Address::Path(path) => {
            let target = files::Target::relative(path.clone());
            let stat = fs::stat(target.at(), true, files::user()).map_err(files::errno)?;
            if stat.info.kind != NodeKind::Socket {
                return Err(ECONNREFUSED);
            }
            fs::check_access(target.at(), &[Access::Write], true, files::user()).map_err(
                |err| match err {
                    // Out of reach in a sandbox. Programs do not expect that here.
                    VfsError::ReadOnly => EACCES,
                    err => files::errno(err),
                },
            )?;
            let key = unix::Key::Node(stat.device, stat.info.ino);
            let socket = unix::Socket::find(&key).ok_or(ECONNREFUSED)?;
            let may_connect = fs::may_connect(target.at(), socket.maker(), files::user());
            match may_connect.map_err(files::errno)? {
                true => Ok(socket),
                false => Err(EACCES),
            }
        }
    }
}

// Creating and connecting

fn unix_kind(kind: i32) -> Result<unix::Kind, i64> {
    match kind {
        SOCK_STREAM => Ok(unix::Kind::Stream),
        SOCK_DGRAM => Ok(unix::Kind::Datagram),
        SOCK_SEQPACKET => Ok(unix::Kind::Packets),
        _ => Err(EPROTONOSUPPORT),
    }
}

pub(super) fn socket(domain: i32, kind: i32, protocol: i32) -> Result<u64, i64> {
    let flags = kind & !SOCK_TYPE_MASK;
    let kind = kind & SOCK_TYPE_MASK;
    let special = match domain {
        AF_NETLINK => {
            if !matches!(kind, SOCK_RAW | SOCK_DGRAM) {
                return Err(ESOCKTNOSUPPORT);
            }
            // The others are about things that this system does not have.
            if protocol != netlink::ROUTES {
                return Err(EPROTONOSUPPORT);
            }
            Special::Questions(Arc::new(Questions::new()))
        }
        AF_UNIX if protocol == 0 || protocol == AF_UNIX => {
            Special::Unix(unix::Socket::new(unix_kind(kind)?))
        }
        AF_INET | AF_INET6 => {
            let is_v6 = domain == AF_INET6;
            let icmp = if is_v6 { IPPROTO_ICMPV6 } else { IPPROTO_ICMP };
            let kind = match (kind, protocol) {
                (SOCK_STREAM, 0 | IPPROTO_TCP) => SocketType::Stream,
                (SOCK_DGRAM, 0 | IPPROTO_UDP) => SocketType::Datagram,
                (SOCK_DGRAM, protocol) if protocol == icmp => SocketType::Ping,
                // These see the messages for others.
                (SOCK_RAW, _) if !files::user().may_administer() => return Err(EPERM),
                (SOCK_RAW, protocol) if protocol == icmp => SocketType::RawIcmp,
                _ => return Err(EPROTONOSUPPORT),
            };
            let socket = Socket::new(kind, is_v6, process::current_sandbox()).map_err(errno)?;
            Special::Internet(Arc::new(socket))
        }
        AF_UNIX => return Err(EPROTONOSUPPORT),
        _ => return Err(EAFNOSUPPORT),
    };
    files::add_special(special, flags)
}

pub(super) fn socketpair(domain: i32, kind: i32, protocol: i32, output: usize) -> Result<u64, i64> {
    if domain != AF_UNIX {
        return Err(if matches!(domain, AF_INET | AF_INET6) {
            EOPNOTSUPP
        } else {
            EAFNOSUPPORT
        });
    }
    if protocol != 0 && protocol != AF_UNIX {
        return Err(EPROTONOSUPPORT);
    }
    uaccess::check_write(output, 8)?;
    let flags = kind & !SOCK_TYPE_MASK;
    let (first, second) = unix::Socket::pair(unix_kind(kind & SOCK_TYPE_MASK)?, caller());
    let first = files::add_special(Special::Unix(first), flags)?;
    let second = files::add_special(Special::Unix(second), flags).inspect_err(|_| {
        let _ = process::close_file(first as usize);
    })?;
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&(first as u32).to_le_bytes());
    bytes[4..].copy_from_slice(&(second as u32).to_le_bytes());
    uaccess::write_bytes(output, &bytes)?;
    Ok(0)
}

pub(super) fn bind(fd: usize, addr: usize, len: usize) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    if let Some(Special::Questions(questions)) = file.special() {
        return netlink::bind(questions, &read_address(addr, len)?);
    }
    on_socket!(file,
        socket => {
            let address = read_internet_address(socket, addr, len)?;
            // Other computers trust these ports to belong to the system.
            if (1..1024).contains(&address.port) && process::current_euid() != 0 {
                return Err(EACCES);
            }
            socket.bind(address).map_err(errno)?;
        },
        socket => bind_unix(socket, read_unix_address(addr, len)?)?,
    );
    Ok(0)
}

fn bind_unix(socket: &Arc<unix::Socket>, address: unix::Address) -> Result<(), i64> {
    if socket.has_name() {
        return Err(EINVAL);
    }
    let mut place = None;
    let key = match &address {
        unix::Address::Unnamed => return bind_to_any_name(socket),
        unix::Address::Abstract(name) => {
            unix::Key::Abstract(process::current_sandbox(), name.clone())
        }
        unix::Address::Path(path) => {
            let target = files::Target::relative(path.clone());
            let context = process::file_context();
            let mode = 0o777 & !context.umask;
            fs::create_node(
                target.at(),
                fs::NewContent::Socket,
                mode,
                context.credentials,
            )
            .map_err(|err| match err {
                VfsError::AlreadyExists => EADDRINUSE,
                err => files::errno(err),
            })?;
            let file = fs::hold(target.at(), context.credentials).map_err(files::errno)?;
            let stat = file.stat().map_err(files::errno)?;
            place = Some(file);
            unix::Key::Node(stat.device, stat.info.ino)
        }
    };
    let maker = process::current_sandbox();
    socket.bind(key, address, maker, place).map_err(errno)
}

/// Gives a socket an abstract name that nobody uses, with five digits as on Linux.
fn bind_to_any_name(socket: &Arc<unix::Socket>) -> Result<(), i64> {
    const TRIES: usize = 64;
    let place = process::current_sandbox();
    for _ in 0..TRIES {
        let mut number = [0; 4];
        crate::entropy::fill_random(&mut number);
        let name = alloc::format!("{:05x}", u32::from_le_bytes(number) >> 12).into_bytes();
        let key = unix::Key::Abstract(place, name.clone());
        match socket.bind(key, unix::Address::Abstract(name), place, None) {
            Err(SocketError::AddressInUse) => {}
            result => return result.map_err(errno),
        }
    }
    Err(EADDRINUSE)
}

pub(super) fn listen(fd: usize, backlog: i32) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    // Negative means as many as possible.
    let backlog = usize::try_from(backlog).unwrap_or(usize::MAX);
    on_socket!(file,
        socket => socket.listen(backlog),
        socket => socket.listen(backlog, caller()),
    )
    .map(|()| 0)
    .map_err(errno)
}

pub(super) fn connect(fd: usize, addr: usize, len: usize) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    on_socket!(file,
        socket => {
            // Without a kind, the other end is forgotten again.
            if len >= 2 && uaccess::read_array::<2>(addr)? == [0; 2] {
                return socket.disconnect().map(|()| 0).map_err(errno);
            }
            let to = read_internet_address(socket, addr, len)?;
            if !is_nonblocking(&file) {
                let timeout = timeouts(&file)?.1;
                let connect = || match socket.connect(to) {
                    // Somebody else may have started it, or a signal ended the last wait.
                    Err(SocketError::InProgress) => Err(SocketError::WouldBlock),
                    result => result,
                };
                return repeat(&file, false, timeout, connect).map(|()| 0);
            }
            match socket.connect(to) {
                Err(SocketError::WouldBlock) => Err(EINPROGRESS),
                result => result.map(|()| 0).map_err(errno),
            }
        },
        socket => {
            let target = find_unix(&read_unix_address(addr, len)?)?;
            let connect = || socket.connect(&target, caller());
            let result = match connect() {
                Err(SocketError::WouldBlock) if !is_nonblocking(&file) => {
                    let timeout = timeouts(&file)?.1;
                    waiting::wait_for_sockets(&[target.event()], timeout, connect)?
                }
                result => result,
            };
            result.map(|()| 0).map_err(errno)
        },
    )
}

pub(super) fn accept(fd: usize, addr: usize, len_ptr: usize, flags: i32) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    if flags & !((O_NONBLOCK | O_CLOEXEC) as i32) != 0 {
        return Err(EINVAL);
    }
    let output = AddressOutput::new(addr, len_ptr)?;
    let (is_impatient, timeout) = (is_nonblocking(&file), timeouts(&file)?.0);
    let (accepted, peer) = on_socket!(file,
        socket => {
            let accepted = repeat(&file, is_impatient, timeout, || socket.accept())?;
            let peer = accepted.peer().map(|peer| internet_address(socket, peer));
            (Special::Internet(Arc::new(accepted)), peer)
        },
        socket => {
            let accepted = repeat(&file, is_impatient, timeout, || socket.accept())?;
            let peer = accepted.peer().map(|(address, _)| Address::Unix(address));
            (Special::Unix(accepted), peer)
        },
    );
    let fd = files::add_special(accepted, flags)?;
    if let Some(output) = output {
        output.write(peer.as_ref())?;
    }
    Ok(fd)
}

pub(super) fn shutdown(fd: usize, how: i32) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    if !(0..=2).contains(&how) {
        return Err(EINVAL);
    }
    on_socket!(file,
        socket => socket.shut_down(how != 1, how != 0),
        socket => socket.shut_down(how != 1, how != 0),
    )
    .map(|()| 0)
    .map_err(errno)
}

pub(super) fn getsockname(fd: usize, addr: usize, len_ptr: usize) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    if let Some(Special::Questions(questions)) = file.special() {
        let output = AddressOutput::new(addr, len_ptr)?.ok_or(EFAULT)?;
        output.write(Some(&Address::Netlink(questions.port().unwrap_or(0))))?;
        return Ok(0);
    }
    let address = on_socket!(file,
        socket => internet_address(socket, socket.local()),
        socket => Address::Unix(socket.address()),
    );
    let output = AddressOutput::new(addr, len_ptr)?.ok_or(EFAULT)?;
    output.write(Some(&address))?;
    Ok(0)
}

pub(super) fn getpeername(fd: usize, addr: usize, len_ptr: usize) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    let address = on_socket!(file,
        socket => socket.peer().map(|peer| internet_address(socket, peer)),
        socket => socket.peer().map(|(address, _)| Address::Unix(address)),
    );
    let output = AddressOutput::new(addr, len_ptr)?.ok_or(EFAULT)?;
    output.write(Some(&address.ok_or(ENOTCONN)?))?;
    Ok(0)
}

// Sending

/// Data to send.
#[derive(Clone, Copy)]
enum Data<'a> {
    /// In the memory of the program.
    Parts(&'a [Part]),
    Bytes(&'a [u8]),
}

impl Data<'_> {
    fn len(self) -> Result<usize, i64> {
        match self {
            Self::Parts(parts) => total_len(parts),
            Self::Bytes(bytes) => Ok(bytes.len()),
        }
    }

    /// Up to `MAX_TRANSFER` bytes after the first `start`.
    fn read(self, start: usize) -> Result<Vec<u8>, i64> {
        match self {
            Self::Parts(parts) => gather(&skip(parts, start)),
            Self::Bytes(bytes) => {
                let bytes = &bytes[start..];
                let mut data = Vec::new();
                let len = bytes.len().min(MAX_TRANSFER);
                data.try_reserve_exact(len).map_err(|_| ENOMEM)?;
                data.extend_from_slice(&bytes[..len]);
                Ok(data)
            }
        }
    }
}

fn gather(parts: &[Part]) -> Result<Vec<u8>, i64> {
    let mut data = Vec::new();
    for (start, len) in parts {
        let part = uaccess::read_vec(*start, (*len).min(MAX_TRANSFER - data.len()))?;
        if data.is_empty() {
            data = part;
        } else {
            data.try_reserve(part.len()).map_err(|_| ENOMEM)?;
            data.extend_from_slice(&part);
        }
    }
    Ok(data)
}

fn total_len(parts: &[Part]) -> Result<usize, i64> {
    let total = parts
        .iter()
        .try_fold(0usize, |total, (_, len)| total.checked_add(*len));
    total.ok_or(EINVAL)
}

fn send(file: &File, data: Data, sent: Sent) -> Result<u64, i64> {
    // Linux ignores the flags that it does not know, and others are only hints.
    if sent.flags & (MSG_OOB | MSG_FASTOPEN) != 0 {
        return Err(EOPNOTSUPP);
    }
    let result = send_all(file, data, &sent);
    if result == Err(EPIPE) && sent.flags & MSG_NOSIGNAL == 0 {
        process::raise(crate::signal::Signal::Pipe);
    }
    result
}

fn send_all(file: &File, source: Data, sent: &Sent) -> Result<u64, i64> {
    let is_impatient = is_nonblocking(file) || sent.flags & MSG_DONTWAIT != 0;
    let timeout = timeouts(file)?.1;
    let len = source.len()?;
    if let Some(Special::Questions(questions)) = file.special() {
        if len > netlink::LONGEST {
            return Err(EMSGSIZE);
        }
        return netlink::ask(questions, &source.read(0)?);
    }
    on_socket!(file,
        socket => {
            let target = match &sent.target {
                Some(Address::Internet(address)) => Some(*address),
                Some(Address::InternetV6(address)) if socket.is_v6() => Some(*address),
                Some(_) => return Err(EAFNOSUPPORT),
                None => None,
            };
            if !sent.files.is_empty() || sent.sender.is_some() {
                return Err(EINVAL);
            }
            if socket.kind() == SocketType::Stream {
                return send_stream(source, |data| {
                    repeat(file, is_impatient, timeout, || socket.send(target, data, sent.manner))
                });
            }
            if len > MAX_TRANSFER {
                return Err(EMSGSIZE);
            }
            let data = source.read(0)?;
            let send = || socket.send(target, &data, sent.manner);
            repeat(file, is_impatient, timeout, send).map(|count| count as u64)
        },
        socket => {
            let target = match &sent.target {
                Some(Address::Unix(address)) => Some(find_unix(address)?),
                Some(_) => return Err(EINVAL),
                None => None,
            };
            let mut files = sent.files.clone();
            let sender = sent.sender.unwrap_or_else(caller);
            let mut send = |data: &[u8]| {
                let mut operation = || socket.send(data, &mut files, target.as_ref(), sender);
                match (operation(), &target) {
                    (Err(SocketError::WouldBlock), Some(target)) if !is_impatient => {
                        let events = [target.event()];
                        waiting::wait_for_sockets(&events, timeout, operation)
                            .and_then(|result| result.map_err(errno))
                    }
                    (Err(SocketError::WouldBlock), None) => {
                        repeat(file, is_impatient, timeout, operation)
                    }
                    (result, _) => result.map_err(errno),
                }
            };
            if socket.kind() == unix::Kind::Stream {
                return send_stream(source, send);
            }
            if len > MAX_TRANSFER {
                return Err(EMSGSIZE);
            }
            send(&source.read(0)?).map(|count| count as u64)
        },
    )
}

/// Sends everything through a stream, in as many parts as it takes. If that fails after
/// some of them, the result is how much was sent.
fn send_stream(
    source: Data,
    mut send: impl FnMut(&[u8]) -> Result<usize, i64>,
) -> Result<u64, i64> {
    let len = source.len()?;
    let mut total = 0;
    while total < len {
        let result = source.read(total).and_then(|data| {
            let mut written = 0;
            while written < data.len() {
                match send(&data[written..]) {
                    Ok(count) => written += count,
                    Err(_) if written > 0 => return Ok((written, true)),
                    Err(err) => return Err(err),
                }
            }
            Ok((written, false))
        });
        match result {
            Ok((written, is_over)) => {
                total += written;
                if is_over {
                    break;
                }
            }
            Err(_) if total > 0 => break,
            Err(err) => return Err(err),
        }
    }
    Ok(total as u64)
}

/// The buffers without the first bytes.
fn skip(parts: &[Part], mut count: usize) -> Vec<Part> {
    let mut rest = Vec::new();
    for (start, len) in parts {
        let skipped = count.min(*len);
        count -= skipped;
        if skipped < *len {
            rest.push((start + skipped, len - skipped));
        }
    }
    rest
}

pub(super) fn write(file: &File, parts: &[Part]) -> Result<u64, i64> {
    send(file, Data::Parts(parts), Sent::default())
}

/// Reads into the memory of the kernel, and waits if it may.
pub(super) fn read_bytes(file: &File, output: &mut [u8]) -> Result<usize, i64> {
    let timeout = timeouts(file)?.0;
    receive_once(file, output, false, is_nonblocking(file), timeout).map(|part| part.len)
}

/// Sends something that the kernel has.
pub(super) fn write_bytes(file: &File, bytes: &[u8]) -> Result<usize, i64> {
    send(file, Data::Bytes(bytes), Sent::default()).map(|count| count as usize)
}

pub(super) fn sendto(
    fd: usize,
    buf: usize,
    len: usize,
    flags: i32,
    (addr, addr_len): (usize, usize),
) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    let target = match addr {
        0 => None,
        _ => Some(read_address(addr, addr_len)?),
    };
    let sent = Sent {
        target,
        flags,
        ..Sent::default()
    };
    send(&file, Data::Parts(&[(buf, len)]), sent)
}

/// `msghdr` of a program.
struct Header {
    name: usize,
    name_len: usize,
    parts: Vec<Part>,
    control: usize,
    control_len: usize,
}

impl Header {
    const SIZE: usize = 56;
    const NAME_LEN: usize = 8;
    const CONTROL_LEN: usize = 40;
    const FLAGS: usize = 48;

    fn read(ptr: usize) -> Result<Self, i64> {
        let word = |offset: usize| files::read_word_at(ptr, offset).map(|word| word as usize);
        Ok(Self {
            name: word(0)?,
            name_len: read_length(ptr + Self::NAME_LEN)?,
            parts: files::read_iovecs(word(16)?, word(24)?)?,
            control: word(32)?,
            control_len: word(Self::CONTROL_LEN)?,
        })
    }
}

pub(super) fn sendmsg(fd: usize, message: usize, flags: i32) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    let header = Header::read(message)?;
    let target = match header.name {
        0 => None,
        name => Some(read_address(name, header.name_len)?),
    };
    let is_internet = matches!(file.special(), Some(Special::Internet(_)));
    let sent = Sent {
        target,
        flags,
        ..read_control(header.control, header.control_len, is_internet)?
    };
    send(&file, Data::Parts(&header.parts), sent)
}

/// Most messages that one call sends or receives. More are not an error.
const MOST_MESSAGES: u32 = 1024;

/// Calls `pass` for each message of a list, and writes the length of each behind it. An error
/// only counts for the first one, because the program has to hear about the others.
fn each_message(
    list: usize,
    count: u32,
    mut pass: impl FnMut(usize) -> Result<u64, i64>,
) -> Result<u64, i64> {
    /// The length has 32 bits, and as many are unused.
    const ENTRY: usize = Header::SIZE + 8;
    let mut done = 0;
    while done < u64::from(count.min(MOST_MESSAGES)) {
        let place = list
            .checked_add(done as usize * ENTRY)
            .filter(|place| place.checked_add(ENTRY).is_some())
            .ok_or(EFAULT)?;
        let result = pass(place).and_then(|len| {
            uaccess::write_bytes(place + Header::SIZE, &(len as u32).to_le_bytes())?;
            Ok(())
        });
        match result {
            Ok(()) => done += 1,
            Err(err) if done == 0 => return Err(err),
            Err(_) => break,
        }
    }
    Ok(done)
}

pub(super) fn sendmmsg(fd: usize, list: usize, count: u32, flags: i32) -> Result<u64, i64> {
    socket_file(fd)?;
    each_message(list, count, |message| sendmsg(fd, message, flags))
}

/// As on Linux, the time only counts between two messages, and not while waiting for one.
pub(super) fn recvmmsg(
    fd: usize,
    list: usize,
    count: u32,
    flags: i32,
    timeout: usize,
) -> Result<u64, i64> {
    const NANOS: u64 = 1_000_000_000;
    socket_file(fd)?;
    let end = match timeout {
        0 => None,
        place => {
            uaccess::check_write(place, 16)?;
            let nanos = waiting::read_duration(place, NANOS)?;
            Some(crate::time::uptime_nanos().saturating_add(nanos))
        }
    };
    let is_over = || end.is_some_and(|end| crate::time::uptime_nanos() >= end);
    let mut own_flags = flags & !MSG_WAITFORONE;
    let mut is_first = true;
    let received = each_message(list, count, |message| {
        if !is_first && is_over() {
            return Err(EAGAIN);
        }
        let len = recvmsg(fd, message, own_flags)?;
        is_first = false;
        if flags & MSG_WAITFORONE != 0 {
            own_flags |= MSG_DONTWAIT;
        }
        Ok(len)
    })?;
    if let Some(end) = end {
        waiting::write_duration(
            timeout,
            end.saturating_sub(crate::time::uptime_nanos()),
            NANOS,
        )?;
    }
    Ok(received)
}

/// Process, user, and group as programs exchange them.
fn peer_bytes(peer: &unix::Peer) -> [u8; PEER_SIZE] {
    let mut bytes = [0; PEER_SIZE];
    bytes[..4].copy_from_slice(&(peer.pid as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&peer.uid.to_le_bytes());
    bytes[8..].copy_from_slice(&peer.gid.to_le_bytes());
    bytes
}

/// Whether a program may say that it is this one. Only root may use the names of others.
fn may_be(peer: &unix::Peer) -> bool {
    let user = files::user();
    let is_own = Some(peer.pid) == process::current_pid()
        && [user.uid, user.euid, user.suid].contains(&peer.uid)
        && [user.gid, user.egid, user.sgid].contains(&peer.gid);
    is_own || user.may_administer()
}

/// The files that a program sends along, who it says that it is, and how to send the message.
fn read_control(ptr: usize, len: usize, is_internet: bool) -> Result<Sent, i64> {
    let mut sent = Sent::default();
    if ptr == 0 || len == 0 {
        return Ok(sent);
    }
    if len > 2 * (CONTROL_HEADER + MAX_FILES * 4) {
        return Err(EINVAL);
    }
    let bytes = uaccess::read_vec(ptr, len)?;
    let number = |at: usize| {
        let bytes = bytes[at..].first_chunk::<4>();
        bytes.map_or(-1, |bytes| i32::from_le_bytes(*bytes))
    };
    let mut start = 0;
    while start + CONTROL_HEADER <= len {
        let size = bytes[start..].first_chunk::<8>().ok_or(EINVAL)?;
        let size = usize::from_le_bytes(*size);
        if size < CONTROL_HEADER || size > len - start {
            return Err(EINVAL);
        }
        let next = start + size.next_multiple_of(8);
        match (number(start + 8), number(start + 12)) {
            (SOL_SOCKET, SCM_RIGHTS) => {}
            (level, kind) if is_internet && level != SOL_SOCKET => {
                let value = &bytes[start + CONTROL_HEADER..start + size];
                internet::read_control(&mut sent.manner, level, kind, value)?;
                start = next;
                continue;
            }
            (SOL_SOCKET, SCM_CREDENTIALS) if size == CONTROL_HEADER + PEER_SIZE => {
                let [pid, uid, gid] = [0, 4, 8].map(|at| number(start + CONTROL_HEADER + at));
                let peer = unix::Peer {
                    pid: u64::from(pid as u32),
                    uid: uid as u32,
                    gid: gid as u32,
                };
                if !may_be(&peer) {
                    return Err(EPERM);
                }
                sent.sender = Some(peer);
                start = next;
                continue;
            }
            _ => return Err(EINVAL),
        }
        for at in (start + CONTROL_HEADER..start + size - 3).step_by(4) {
            if sent.files.len() == MAX_FILES {
                return Err(EINVAL);
            }
            sent.files.push(files::file(
                usize::try_from(number(at)).map_err(|_| EBADF)?,
            )?);
        }
        start = next;
    }
    Ok(sent)
}

// Receiving

/// Stores data in the buffers of a program.
fn scatter(parts: &[Part], mut data: &[u8]) -> Result<(), i64> {
    for (start, len) in parts {
        let (part, rest) = data.split_at(data.len().min(*len));
        uaccess::write_bytes(*start, part)?;
        data = rest;
    }
    Ok(())
}

fn receive(file: &File, parts: &[Part], flags: i32) -> Result<Received, i64> {
    let mut received = receive_part(file, parts, flags)?;
    let len = total_len(parts)?;
    // The rest of what is too much for one step, if somebody wants to wait for it.
    let waits_for_all = flags & (MSG_WAITALL | MSG_PEEK) == MSG_WAITALL && is_stream(file);
    let mut last = received.len;
    while waits_for_all && last == MAX_TRANSFER && received.len < len {
        let Ok(next) = receive_part(file, &skip(parts, received.len), flags) else {
            break;
        };
        last = next.len;
        received.len += next.len;
        received.full_len += next.full_len;
        received.files.extend(next.files);
    }
    Ok(received)
}

fn is_stream(file: &File) -> bool {
    match file.special() {
        Some(Special::Internet(socket)) => socket.kind() == SocketType::Stream,
        Some(Special::Unix(socket)) => socket.kind() == unix::Kind::Stream,
        _ => false,
    }
}

/// Receives as much as one step can.
fn receive_part(file: &File, parts: &[Part], flags: i32) -> Result<Received, i64> {
    if flags & MSG_OOB != 0 {
        return Err(EOPNOTSUPP);
    }
    if flags & MSG_ERRQUEUE != 0 {
        // Programs with a connection get errors as results, and nobody keeps the others.
        return Err(EAGAIN);
    }
    let len = total_len(parts)?.min(MAX_TRANSFER);
    for (start, len) in parts {
        uaccess::check_write(*start, *len)?;
    }
    let is_impatient = is_nonblocking(file) || flags & MSG_DONTWAIT != 0;
    let timeout = timeouts(file)?.0;
    let peek = flags & MSG_PEEK != 0;
    let mut output = uaccess::zeroed(len)?;
    let mut total = Received {
        len: 0,
        full_len: 0,
        from: None,
        about: None,
        sender: None,
        files: Vec::new(),
    };
    let is_stream = is_stream(file);
    if is_stream && len == 0 {
        return Ok(total);
    }
    loop {
        let result = receive_once(file, &mut output[total.len..], peek, is_impatient, timeout);
        let part = match result {
            Ok(part) => part,
            Err(_) if total.len > 0 => break,
            Err(err) => return Err(err),
        };
        let is_over = part.len == 0 || !part.files.is_empty() || part.sender.is_some();
        total.len += part.len;
        total.full_len += part.full_len;
        total.from = part.from;
        total.about = part.about;
        total.sender = part.sender;
        total.files.extend(part.files);
        let waits_for_all = flags & MSG_WAITALL != 0 && is_stream && !peek;
        if !waits_for_all || is_over || total.len == len {
            break;
        }
    }
    scatter(parts, &output[..total.len])?;
    Ok(total)
}

fn receive_once(
    file: &File,
    output: &mut [u8],
    peek: bool,
    is_impatient: bool,
    timeout: Option<u64>,
) -> Result<Received, i64> {
    if let Some(Special::Questions(questions)) = file.special() {
        let receive = || questions.receive(output, peek);
        let (len, full_len) = repeat(file, is_impatient, timeout, receive)?;
        return Ok(Received {
            len,
            full_len,
            from: Some(Address::Netlink(0)),
            about: None,
            sender: None,
            files: Vec::new(),
        });
    }
    on_socket!(file,
        socket => repeat(file, is_impatient, timeout, || {
            socket.receive(output, peek)
        })
        .map(|received| Received {
            len: received.len,
            full_len: received.full_len,
            from: received.peer.map(|peer| internet_address(socket, peer)),
            about: received.about,
            sender: None,
            files: Vec::new(),
        }),
        socket => repeat(file, is_impatient, timeout, || socket.receive(output, peek))
            .map(|received| Received {
                len: received.len,
                full_len: received.full_len,
                from: Some(Address::Unix(received.from)),
                about: None,
                sender: received.sender,
                files: received.files,
            }),
    )
}

pub(super) fn read(file: &File, buf: usize, len: usize) -> Result<u64, i64> {
    read_parts(file, &[(buf, len)])
}

pub(super) fn read_parts(file: &File, parts: &[Part]) -> Result<u64, i64> {
    receive(file, parts, 0).map(|received| received.len as u64)
}

pub(super) fn recvfrom(
    fd: usize,
    buf: usize,
    len: usize,
    flags: i32,
    (addr, len_ptr): (usize, usize),
) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    let output = AddressOutput::new(addr, len_ptr)?;
    let received = receive(&file, &[(buf, len)], flags)?;
    if let Some(output) = output {
        output.write(received.from.as_ref())?;
    }
    Ok(result_len(&received, flags))
}

/// With `MSG_TRUNC`, a program wants the length of the message instead of what it got.
fn result_len(received: &Received, flags: i32) -> u64 {
    if flags & MSG_TRUNC != 0 {
        received.full_len as u64
    } else {
        received.len as u64
    }
}

pub(super) fn recvmsg(fd: usize, message: usize, flags: i32) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    let header = Header::read(message)?;
    uaccess::check_write(message, Header::SIZE)?;
    if header.control != 0 {
        uaccess::check_write(header.control, header.control_len)?;
    }
    let output = AddressOutput::new(header.name, message + Header::NAME_LEN)?;
    let mut received = receive(&file, &header.parts, flags)?;
    if let Some(output) = output {
        output.write(received.from.as_ref())?;
    }
    let mut result_flags = 0;
    if received.full_len > received.len {
        result_flags |= MSG_TRUNC;
    }
    let files = core::mem::take(&mut received.files);
    let count = files.len();
    let room = if header.control == 0 {
        0
    } else {
        header.control_len
    };
    let mut control_len = 0;
    if let Some(sender) = &received.sender {
        const LEN: usize = CONTROL_HEADER + PEER_SIZE;
        if room >= LEN {
            let mut message = [0; LEN];
            message[..8].copy_from_slice(&(LEN as u64).to_le_bytes());
            message[8..12].copy_from_slice(&SOL_SOCKET.to_le_bytes());
            message[12..16].copy_from_slice(&SCM_CREDENTIALS.to_le_bytes());
            message[CONTROL_HEADER..].copy_from_slice(&peer_bytes(sender));
            uaccess::write_bytes(header.control, &message)?;
            control_len = LEN.next_multiple_of(8).min(room);
        } else {
            result_flags |= MSG_CTRUNC;
        }
    }
    let place = header.control.wrapping_add(control_len);
    let (files_len, stored) = write_control(place, room - control_len, files, flags)?;
    control_len += files_len;
    if stored < count {
        result_flags |= MSG_CTRUNC;
    }
    // Only sockets of the internet have these, and only the others receive files.
    if let (Some(about), Some(Special::Internet(socket))) = (&received.about, file.special()) {
        for (level, kind, value) in internet::controls(socket, about) {
            let len = CONTROL_HEADER + value.len();
            if len > room - control_len {
                result_flags |= MSG_CTRUNC;
                break;
            }
            let mut message = Vec::from((len as u64).to_le_bytes());
            message.extend_from_slice(&level.to_le_bytes());
            message.extend_from_slice(&kind.to_le_bytes());
            message.extend_from_slice(&value);
            message.resize(len.next_multiple_of(8).min(room - control_len), 0);
            uaccess::write_bytes(header.control + control_len, &message)?;
            control_len += message.len();
        }
    }
    write_user_u64(message + Header::CONTROL_LEN, control_len as u64)?;
    uaccess::write_bytes(message + Header::FLAGS, &result_flags.to_le_bytes())?;
    Ok(result_len(&received, flags))
}

/// Gives received files to the program, as many as there is room for. Returns the
/// length of the control message and their count.
fn write_control(
    ptr: usize,
    room: usize,
    files: Vec<File>,
    flags: i32,
) -> Result<(usize, usize), i64> {
    let limit = room.saturating_sub(CONTROL_HEADER) / 4;
    let mut numbers = Vec::new();
    for file in files.into_iter().take(limit) {
        match process::add_file(file, flags & MSG_CMSG_CLOEXEC != 0) {
            Ok(number) => numbers.extend_from_slice(&(number as u32).to_le_bytes()),
            Err(_) => break,
        }
    }
    if numbers.is_empty() {
        return Ok((0, 0));
    }
    let len = CONTROL_HEADER + numbers.len();
    let mut bytes = Vec::from((len as u64).to_le_bytes());
    bytes.extend_from_slice(&SOL_SOCKET.to_le_bytes());
    bytes.extend_from_slice(&SCM_RIGHTS.to_le_bytes());
    bytes.extend_from_slice(&numbers);
    uaccess::write_bytes(ptr, &bytes)?;
    Ok((len.next_multiple_of(8).min(room), numbers.len() / 4))
}

// Options

/// Time limits for receiving and sending, in milliseconds.
fn timeouts(file: &File) -> Result<(Option<u64>, Option<u64>), i64> {
    if matches!(file.special(), Some(Special::Questions(_))) {
        return Ok((None, None));
    }
    Ok(on_socket!(file,
        socket => socket.timeouts(),
        socket => socket.timeouts(),
    ))
}

pub(super) fn setsockopt(
    fd: usize,
    level: i32,
    name: i32,
    value: usize,
    len: usize,
) -> Result<u64, i64> {
    let file = socket_file(fd)?;
    if level == SOL_SOCKET && matches!(name, SO_RCVTIMEO | SO_SNDTIMEO) {
        let timeout = read_timeout(value, len)?;
        let is_receiving = name == SO_RCVTIMEO;
        on_socket!(file,
            socket => socket.set_timeout(is_receiving, timeout),
            socket => socket.set_timeout(is_receiving, timeout),
        );
        return Ok(0);
    }
    if level == SOL_SOCKET && name == SO_LINGER {
        if len < 8 {
            return Err(EINVAL);
        }
        let [a, b, c, d, seconds @ ..] = uaccess::read_array::<8>(value)?;
        let seconds = u32::from_le_bytes(seconds);
        if let Some(Special::Internet(socket)) = file.special() {
            socket.change_options(|it| it.linger = ([a, b, c, d] != [0; 4]).then_some(seconds));
        }
        return Ok(0);
    }
    if len < 4 {
        return Err(EINVAL);
    }
    let is_on = uaccess::read_array::<4>(value)? != [0; 4];
    match (level, name) {
        (SOL_SOCKET, SO_REUSEADDR) => {
            if let Some(Special::Internet(socket)) = file.special() {
                socket.set_shared(is_on).map_err(errno)?;
            }
        }
        (SOL_SOCKET, SO_REUSEPORT) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            let owner = is_on.then(process::current_euid);
            socket.set_team(owner).map_err(errno)?;
        }
        (internet::IPPROTO_IP | internet::IPPROTO_IPV6, _) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            let number = i32::from_le_bytes(uaccess::read_array::<4>(value)?);
            internet::set_option(socket, level, name, number)?;
        }
        (SOL_SOCKET, SO_PASSCRED) => {
            let Some(Special::Unix(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            socket.set_wants_senders(is_on);
        }
        // The size of buffers is fixed.
        (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => {}
        // These change nothing yet, but programs can ask for them.
        (SOL_SOCKET, SO_KEEPALIVE | SO_BROADCAST) => {
            if let Some(Special::Internet(socket)) = file.special() {
                socket.change_options(|options| match name {
                    SO_KEEPALIVE => options.keeps_alive = is_on,
                    _ => options.may_broadcast = is_on,
                });
            }
        }
        // The system decides when to confirm what it got, but remembers the wish.
        (IPPROTO_TCP, TCP_QUICKACK) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            socket.change_options(|options| options.is_slow_to_confirm = !is_on);
        }
        // Nobody asks yet whether the other side is still there, as with `SO_KEEPALIVE`.
        (IPPROTO_TCP, TCP_KEEPIDLE | TCP_KEEPINTVL | TCP_KEEPCNT) => {
            let most = if name == TCP_KEEPCNT { 127 } else { 32_767 };
            let number = i32::from_le_bytes(uaccess::read_array::<4>(value)?);
            if !(1..=most).contains(&number) {
                return Err(EINVAL);
            }
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            socket.change_options(|options| match name {
                TCP_KEEPIDLE => options.probes.idle = number,
                TCP_KEEPINTVL => options.probes.interval = number,
                _ => options.probes.count = number,
            });
        }
        (IPPROTO_TCP, TCP_NODELAY) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            socket.set_prompt(is_on).map_err(errno)?;
        }
        _ => return Err(ENOPROTOOPT),
    }
    Ok(0)
}

pub(super) fn getsockopt(
    fd: usize,
    level: i32,
    name: i32,
    value: usize,
    len_ptr: usize,
) -> Result<u64, i64> {
    const BUFFER_SIZE: i32 = 208 * 1024;
    let file = socket_file(fd)?;
    let write = |bytes: &[u8]| {
        let len = read_length(len_ptr)?.min(bytes.len());
        uaccess::write_bytes(value, &bytes[..len])?;
        uaccess::write_bytes(len_ptr, &(len as u32).to_le_bytes())?;
        Ok(0)
    };
    if matches!(file.special(), Some(Special::Questions(_))) {
        let number = match (level, name) {
            (SOL_SOCKET, SO_TYPE) => SOCK_RAW,
            (SOL_SOCKET, SO_DOMAIN) => AF_NETLINK,
            (SOL_SOCKET, SO_PROTOCOL) => netlink::ROUTES,
            (SOL_SOCKET, SO_ERROR | SO_ACCEPTCONN) => 0,
            (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => BUFFER_SIZE,
            _ => return Err(ENOPROTOOPT),
        };
        return write(&number.to_le_bytes());
    }
    let number = match (level, name) {
        (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
            let (receiving, sending) = timeouts(&file)?;
            let millis = if name == SO_RCVTIMEO {
                receiving
            } else {
                sending
            };
            let millis = millis.unwrap_or(0);
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&(millis / 1000).to_le_bytes());
            bytes[8..].copy_from_slice(&(millis % 1000 * 1000).to_le_bytes());
            return write(&bytes);
        }
        (SOL_SOCKET, SO_LINGER) => {
            let linger = match file.special() {
                Some(Special::Internet(socket)) => socket.options().linger,
                _ => None,
            };
            let mut bytes = [0; 8];
            bytes[0] = linger.is_some().into();
            bytes[4..].copy_from_slice(&linger.unwrap_or(0).to_le_bytes());
            return write(&bytes);
        }
        (SOL_SOCKET, SO_PEERCRED) => {
            let Some(Special::Unix(socket)) = file.special() else {
                return Err(ENOPROTOOPT);
            };
            let (_, peer) = socket.peer().ok_or(ENOTCONN)?;
            return write(&peer_bytes(&peer));
        }
        (SOL_SOCKET, SO_PASSCRED) => match file.special() {
            Some(Special::Unix(socket)) => socket.wants_senders().into(),
            _ => return Err(EOPNOTSUPP),
        },
        (SOL_SOCKET, SO_REUSEADDR) => on_socket!(file,
            socket => socket.is_shared().map(i32::from).map_err(errno)?,
            _socket => 0,
        ),
        (SOL_SOCKET, SO_REUSEPORT) => on_socket!(file,
            socket => socket.has_team().map(i32::from).map_err(errno)?,
            _socket => 0,
        ),
        (SOL_SOCKET, SO_ERROR) => on_socket!(file,
            socket => socket.take_error().map_or(0, |err| -errno(err) as i32),
            _socket => 0,
        ),
        (SOL_SOCKET, SO_TYPE) => on_socket!(file,
            socket => match socket.kind() {
                SocketType::Stream => SOCK_STREAM,
                SocketType::Datagram | SocketType::Ping => SOCK_DGRAM,
                SocketType::RawIcmp => SOCK_RAW,
            },
            socket => match socket.kind() {
                unix::Kind::Stream => SOCK_STREAM,
                unix::Kind::Datagram => SOCK_DGRAM,
                unix::Kind::Packets => SOCK_SEQPACKET,
            },
        ),
        (SOL_SOCKET, SO_DOMAIN) => {
            on_socket!(file,
                socket => if socket.is_v6() { AF_INET6 } else { AF_INET },
                _socket => AF_UNIX,
            )
        }
        (SOL_SOCKET, SO_PROTOCOL) => on_socket!(file,
            socket => match socket.kind() {
                SocketType::Stream => IPPROTO_TCP,
                SocketType::Datagram => IPPROTO_UDP,
                SocketType::Ping | SocketType::RawIcmp if socket.is_v6() => IPPROTO_ICMPV6,
                SocketType::Ping | SocketType::RawIcmp => IPPROTO_ICMP,
            },
            _socket => 0,
        ),
        (SOL_SOCKET, SO_ACCEPTCONN) => on_socket!(file,
            socket => socket.is_listening(),
            socket => socket.is_listening(),
        )
        .into(),
        (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => BUFFER_SIZE,
        (SOL_SOCKET, SO_KEEPALIVE | SO_BROADCAST) => match file.special() {
            Some(Special::Internet(socket)) if name == SO_KEEPALIVE => {
                socket.options().keeps_alive.into()
            }
            Some(Special::Internet(socket)) => socket.options().may_broadcast.into(),
            _ => 0,
        },
        (internet::IPPROTO_IP | internet::IPPROTO_IPV6, _) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            internet::option(socket, level, name)?
        }
        (IPPROTO_TCP, TCP_QUICKACK) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            i32::from(!socket.options().is_slow_to_confirm)
        }
        (IPPROTO_TCP, TCP_KEEPIDLE | TCP_KEEPINTVL | TCP_KEEPCNT) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            let probes = socket.options().probes;
            match name {
                TCP_KEEPIDLE => probes.idle,
                TCP_KEEPINTVL => probes.interval,
                _ => probes.count,
            }
        }
        (IPPROTO_TCP, TCP_NODELAY) => {
            let Some(Special::Internet(socket)) = file.special() else {
                return Err(EOPNOTSUPP);
            };
            socket.is_prompt().map(i32::from).map_err(errno)?
        }
        _ => return Err(ENOPROTOOPT),
    };
    write(&number.to_le_bytes())
}

/// Milliseconds from seconds and microseconds. Nothing means no limit.
fn read_timeout(ptr: usize, len: usize) -> Result<Option<u64>, i64> {
    if len < 16 {
        return Err(EINVAL);
    }
    let seconds = u64::try_from(files::read_word(ptr)? as i64).map_err(|_| EINVAL)?;
    let micros = files::read_word_at(ptr, 8)?;
    if micros >= 1_000_000 {
        return Err(EINVAL);
    }
    let millis = seconds
        .checked_mul(1000)
        .and_then(|millis| millis.checked_add(micros.div_ceil(1000)))
        .ok_or(EINVAL)?;
    Ok((millis > 0).then_some(millis))
}

/// Gives the firewall all of its rules, as text; see `net/firewall.rs`.
pub(super) fn firewall(text: usize, len: usize) -> Result<u64, i64> {
    if !files::user().may_administer() {
        return Err(EPERM);
    }
    if len > crate::net::LONGEST_FIREWALL {
        return Err(E2BIG);
    }
    let text = uaccess::read_vec(text, len)?;
    let text = core::str::from_utf8(&text).map_err(|_| EINVAL)?;
    match crate::net::set_firewall(text) {
        true => Ok(0),
        false => Err(EINVAL),
    }
}
