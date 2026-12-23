use alloc::vec::Vec;

use super::{
    IcmpSocketId, Ipv4Addr, LOOPBACK_IP, SocketId, local_ip,
    tcp::{TcpError, TcpStack},
};
use crate::{fs::PollReady, sync::spinlock::SpinLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketDomain {
    Inet,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketType {
    Stream,
    Datagram,
    RawIcmp,
}

pub struct SocketTable {
    tcp: TcpStack,
    sockets: Vec<SocketEntry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketError {
    BadFd,
    Invalid,
    OutOfMemory,
    WouldBlock,
    AddressInUse,
    AlreadyConnected,
    InProgress,
    ConnectionReset,
    TimedOut,
    /// Nobody listens there.
    Refused,
    NotConnected,
    /// The other end does not read any more.
    Broken,
    NoDestination,
    TooLong,
    NotSupported,
    /// The other socket is of another type.
    WrongType,
    NotPermitted,
    TooManyReferences,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SocketBackend {
    Closed,
    Tcp(usize),
    Udp(SocketId),
    Icmp(IcmpSocketId),
}

#[derive(Clone, Copy)]
struct SocketEntry {
    domain: SocketDomain,
    kind: SocketType,
    backend: SocketBackend,
    peer: Option<SocketAddress>,
    options: SocketOptions,
    recv_shutdown: bool,
    send_shutdown: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SocketAddress {
    pub ip: Ipv4Addr,
    pub port: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SocketRecv {
    pub len: usize,
    /// The length of the datagram, of which the rest is lost.
    pub full_len: usize,
    pub peer: Option<SocketAddress>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SocketOptions {
    reuse_addr: bool,
    recv_timeout_ms: Option<u64>,
    send_timeout_ms: Option<u64>,
    tcp_nodelay: bool,
}

impl SocketOptions {
    const fn new() -> Self {
        Self {
            reuse_addr: false,
            recv_timeout_ms: None,
            send_timeout_ms: None,
            tcp_nodelay: false,
        }
    }
}

impl SocketEntry {
    fn new(domain: SocketDomain, kind: SocketType, backend: SocketBackend) -> Self {
        Self {
            domain,
            kind,
            backend,
            peer: None,
            options: SocketOptions::new(),
            recv_shutdown: false,
            send_shutdown: false,
        }
    }

    fn closed() -> Self {
        Self::new(
            SocketDomain::Inet,
            SocketType::Stream,
            SocketBackend::Closed,
        )
    }
}

impl SocketTable {
    pub fn new() -> Self {
        Self {
            tcp: TcpStack::new(),
            sockets: Vec::new(),
        }
    }

    pub fn socket(&mut self, domain: SocketDomain, kind: SocketType) -> Option<usize> {
        match (domain, kind) {
            (SocketDomain::Inet, SocketType::Stream) => {
                let tcp = self.tcp.open();
                Some(self.insert_entry(SocketEntry::new(domain, kind, SocketBackend::Tcp(tcp))))
            }
            (SocketDomain::Inet, SocketType::Datagram) => {
                let udp = super::udp_socket_open(0)?;
                Some(self.insert_entry(SocketEntry::new(domain, kind, SocketBackend::Udp(udp))))
            }
            (SocketDomain::Inet, SocketType::RawIcmp) => {
                let icmp = super::icmp_socket_open()?;
                Some(self.insert_entry(SocketEntry::new(domain, kind, SocketBackend::Icmp(icmp))))
            }
        }
    }

    fn insert_entry(&mut self, entry: SocketEntry) -> usize {
        if let Some(index) = self
            .sockets
            .iter()
            .position(|socket| socket.backend == SocketBackend::Closed)
        {
            self.sockets[index] = entry;
            return index;
        }
        self.sockets.push(entry);
        self.sockets.len() - 1
    }

    pub fn close(&mut self, handle: usize) -> Result<(), SocketError> {
        let backend = self.entry(handle)?.backend;
        self.sockets[handle] = SocketEntry::closed();
        match backend {
            SocketBackend::Closed => return Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => {
                self.tcp.close(socket).map_err(map_tcp_error)?;
                super::drive_tcp(&mut self.tcp);
            }
            SocketBackend::Udp(socket) => {
                if !super::udp_socket_close(socket) {
                    return Err(SocketError::BadFd);
                }
            }
            SocketBackend::Icmp(socket) => {
                if !super::icmp_socket_close(socket) {
                    return Err(SocketError::BadFd);
                }
            }
        }
        Ok(())
    }

    pub fn bind(&mut self, handle: usize, local_port: u16) -> Result<(), SocketError> {
        let entry = *self.entry(handle)?;
        if local_port != 0 && self.bound_port_in_use(handle, entry.kind, local_port) {
            return Err(SocketError::AddressInUse);
        }
        match entry.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => self
                .tcp
                .bind_existing(socket, local_port)
                .map_err(map_tcp_error),
            SocketBackend::Udp(socket) => {
                if super::udp_socket_bind(socket, local_port) {
                    Ok(())
                } else {
                    Err(SocketError::BadFd)
                }
            }
            SocketBackend::Icmp(_) => Err(SocketError::Invalid),
        }
    }

    pub fn listen(&mut self, handle: usize) -> Result<(), SocketError> {
        match self.entry(handle)?.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => self.tcp.listen(socket).map_err(map_tcp_error),
            SocketBackend::Udp(_) | SocketBackend::Icmp(_) => Err(SocketError::NotSupported),
        }
    }

    pub fn connect(
        &mut self,
        handle: usize,
        remote_ip: Ipv4Addr,
        remote_port: u16,
    ) -> Result<(), SocketError> {
        match self.entry(handle)?.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => {
                match self.tcp.connect(socket, remote_ip, remote_port) {
                    Ok(()) | Err(TcpError::InProgress) => {}
                    Err(TcpError::AlreadyConnected) => return Ok(()),
                    Err(error) => {
                        return Err(map_tcp_error(error));
                    }
                }
                super::drive_tcp(&mut self.tcp);
                if let Some(error) = self.tcp.take_error(socket) {
                    return Err(map_tcp_error(error));
                }
                if self.tcp.established(socket) {
                    Ok(())
                } else {
                    Err(SocketError::WouldBlock)
                }
            }
            SocketBackend::Udp(_) => {
                self.entry_mut(handle)?.peer = Some(SocketAddress {
                    ip: remote_ip,
                    port: remote_port,
                });
                Ok(())
            }
            SocketBackend::Icmp(_) => {
                self.entry_mut(handle)?.peer = Some(SocketAddress {
                    ip: remote_ip,
                    port: 0,
                });
                Ok(())
            }
        }
    }

    pub fn accept(&mut self, handle: usize) -> Result<usize, SocketError> {
        let entry = *self.entry(handle)?;
        match entry.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => {
                super::drive_tcp(&mut self.tcp);
                let accepted = self.tcp.accept(socket).map_err(map_tcp_error)?;
                let peer = self
                    .tcp
                    .peer_addr(accepted)
                    .map(|(ip, port)| SocketAddress { ip, port });
                let mut socket_entry =
                    SocketEntry::new(entry.domain, entry.kind, SocketBackend::Tcp(accepted));
                socket_entry.peer = peer;
                socket_entry.options = entry.options;
                Ok(self.insert_entry(socket_entry))
            }
            SocketBackend::Udp(_) | SocketBackend::Icmp(_) => Err(SocketError::NotSupported),
        }
    }

    pub fn send(&mut self, handle: usize, data: &[u8]) -> Result<usize, SocketError> {
        self.send_to(handle, None, data)
    }

    pub fn send_to(
        &mut self,
        handle: usize,
        target: Option<SocketAddress>,
        data: &[u8],
    ) -> Result<usize, SocketError> {
        let entry = *self.entry(handle)?;
        if entry.send_shutdown {
            return Err(SocketError::Broken);
        }
        match entry.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => {
                let sent = self.tcp.send(socket, data).map_err(map_tcp_error)?;
                super::drive_tcp(&mut self.tcp);
                Ok(sent)
            }
            SocketBackend::Udp(socket) => {
                let target = target.or(entry.peer).ok_or(SocketError::NoDestination)?;
                if super::udp_socket_send(socket, target.ip, target.port, data) {
                    Ok(data.len())
                } else {
                    Err(SocketError::Invalid)
                }
            }
            SocketBackend::Icmp(socket) => {
                let target = target.or(entry.peer).ok_or(SocketError::NoDestination)?;
                if super::icmp_socket_send(socket, target.ip, data) {
                    Ok(data.len())
                } else {
                    Err(SocketError::Invalid)
                }
            }
        }
    }

    pub fn recv(&mut self, handle: usize, output: &mut [u8]) -> Result<usize, SocketError> {
        self.recv_from(handle, output, false).map(|recv| recv.len)
    }

    pub fn recv_from(
        &mut self,
        handle: usize,
        output: &mut [u8],
        peek: bool,
    ) -> Result<SocketRecv, SocketError> {
        let entry = *self.entry(handle)?;
        if entry.recv_shutdown {
            return Ok(SocketRecv {
                len: 0,
                full_len: 0,
                peer: self.peer_addr(handle).ok().flatten(),
            });
        }
        match entry.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => {
                super::drive_tcp(&mut self.tcp);
                let len = self.tcp.recv(socket, output, peek).map_err(map_tcp_error)?;
                if self.tcp.has_outbound() {
                    super::drive_tcp(&mut self.tcp);
                }
                let peer = self
                    .tcp
                    .peer_addr(socket)
                    .map(|(ip, port)| SocketAddress { ip, port });
                Ok(SocketRecv {
                    len,
                    full_len: len,
                    peer,
                })
            }
            SocketBackend::Udp(socket) => {
                let datagram =
                    super::udp_socket_recv(socket, peek).ok_or(SocketError::WouldBlock)?;
                let len = datagram.payload.len().min(output.len());
                output[..len].copy_from_slice(&datagram.payload[..len]);
                Ok(SocketRecv {
                    len,
                    full_len: datagram.payload.len(),
                    peer: Some(SocketAddress {
                        ip: datagram.src,
                        port: datagram.src_port,
                    }),
                })
            }
            SocketBackend::Icmp(socket) => {
                let datagram =
                    super::icmp_socket_recv(socket, peek).ok_or(SocketError::WouldBlock)?;
                let len = datagram.payload.len().min(output.len());
                output[..len].copy_from_slice(&datagram.payload[..len]);
                Ok(SocketRecv {
                    len,
                    full_len: datagram.payload.len(),
                    peer: Some(SocketAddress {
                        ip: datagram.src,
                        port: 0,
                    }),
                })
            }
        }
    }

    pub fn local_port(&self, handle: usize) -> Result<u16, SocketError> {
        match self.entry(handle)?.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => self.tcp.local_port(socket).ok_or(SocketError::BadFd),
            SocketBackend::Udp(socket) => {
                super::udp_socket_local_port(socket).ok_or(SocketError::BadFd)
            }
            SocketBackend::Icmp(_) => Ok(0),
        }
    }

    pub fn local_addr(&self, handle: usize) -> Result<SocketAddress, SocketError> {
        let port = self.local_port(handle)?;
        let ip = match self.peer_addr(handle)? {
            Some(peer) if peer.ip.is_loopback() => LOOPBACK_IP,
            _ => local_ip(),
        };
        Ok(SocketAddress { ip, port })
    }

    pub fn peer_addr(&self, handle: usize) -> Result<Option<SocketAddress>, SocketError> {
        let entry = self.entry(handle)?;
        match entry.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(socket) => Ok(self
                .tcp
                .peer_addr(socket)
                .map(|(ip, port)| SocketAddress { ip, port })),
            SocketBackend::Udp(_) => Ok(entry.peer),
            SocketBackend::Icmp(_) => Ok(entry.peer),
        }
    }

    pub fn poll(&mut self, handle: usize) -> Result<PollReady, SocketError> {
        let entry = *self.entry(handle)?;
        match entry.backend {
            SocketBackend::Closed => Err(SocketError::BadFd),
            SocketBackend::Tcp(tcp_index) => {
                super::drive_tcp(&mut self.tcp);
                let socket = self.tcp.sockets.get(tcp_index).ok_or(SocketError::BadFd)?;
                let ready = match socket.state {
                    super::tcp::TcpState::Listen => PollReady {
                        read: self.tcp.has_pending_accept(tcp_index),
                        ..PollReady::default()
                    },
                    super::tcp::TcpState::Established => PollReady {
                        read: entry.recv_shutdown || !socket.rx_buffer.is_empty(),
                        write: !entry.send_shutdown,
                        ..PollReady::default()
                    },
                    super::tcp::TcpState::TimeWait | super::tcp::TcpState::Closed => PollReady {
                        read: entry.recv_shutdown || !socket.rx_buffer.is_empty(),
                        error: socket.error.is_some(),
                        hangup: true,
                        ..PollReady::default()
                    },
                    super::tcp::TcpState::CloseWait => PollReady {
                        read: true,
                        write: !entry.send_shutdown,
                        hangup: socket.rx_buffer.is_empty(),
                        ..PollReady::default()
                    },
                    _ => PollReady::default(),
                };
                Ok(ready)
            }
            SocketBackend::Udp(socket) => Ok(PollReady {
                read: entry.recv_shutdown || super::udp_socket_readable(socket),
                write: !entry.send_shutdown,
                hangup: entry.recv_shutdown,
                ..PollReady::default()
            }),
            SocketBackend::Icmp(socket) => Ok(PollReady {
                read: entry.recv_shutdown || super::icmp_socket_readable(socket),
                write: !entry.send_shutdown,
                hangup: entry.recv_shutdown,
                ..PollReady::default()
            }),
        }
    }

    pub fn shutdown(&mut self, handle: usize, how: i32) -> Result<(), SocketError> {
        let close_send = match how {
            0 => false,
            1 => true,
            2 => true,
            _ => return Err(SocketError::Invalid),
        };
        let backend = {
            let entry = self.entry_mut(handle)?;
            if how == 0 || how == 2 {
                entry.recv_shutdown = true;
            }
            if close_send {
                entry.send_shutdown = true;
            }
            entry.backend
        };
        if close_send {
            match backend {
                SocketBackend::Closed => return Err(SocketError::BadFd),
                SocketBackend::Tcp(socket) => {
                    self.tcp.close(socket).map_err(map_tcp_error)?;
                    super::drive_tcp(&mut self.tcp);
                }
                SocketBackend::Udp(_) | SocketBackend::Icmp(_) => {}
            }
        }
        Ok(())
    }

    pub fn reuse_addr(&self, handle: usize) -> Result<bool, SocketError> {
        Ok(self.entry(handle)?.options.reuse_addr)
    }

    pub fn set_reuse_addr(&mut self, handle: usize, value: bool) -> Result<(), SocketError> {
        self.entry_mut(handle)?.options.reuse_addr = value;
        Ok(())
    }

    pub fn recv_timeout_ms(&self, handle: usize) -> Result<Option<u64>, SocketError> {
        Ok(self.entry(handle)?.options.recv_timeout_ms)
    }

    pub fn set_recv_timeout_ms(
        &mut self,
        handle: usize,
        value: Option<u64>,
    ) -> Result<(), SocketError> {
        self.entry_mut(handle)?.options.recv_timeout_ms = value;
        Ok(())
    }

    pub fn send_timeout_ms(&self, handle: usize) -> Result<Option<u64>, SocketError> {
        Ok(self.entry(handle)?.options.send_timeout_ms)
    }

    pub fn set_send_timeout_ms(
        &mut self,
        handle: usize,
        value: Option<u64>,
    ) -> Result<(), SocketError> {
        self.entry_mut(handle)?.options.send_timeout_ms = value;
        Ok(())
    }

    pub fn tcp_nodelay(&self, handle: usize) -> Result<bool, SocketError> {
        Ok(self.entry(handle)?.options.tcp_nodelay)
    }

    pub fn set_tcp_nodelay(&mut self, handle: usize, value: bool) -> Result<(), SocketError> {
        let entry = self.entry_mut(handle)?;
        if entry.kind != SocketType::Stream {
            return Err(SocketError::Invalid);
        }
        entry.options.tcp_nodelay = value;
        Ok(())
    }

    /// The number of an error that nobody has heard of yet, or 0.
    pub fn take_error(&mut self, handle: usize) -> Result<i32, SocketError> {
        let error = match self.entry(handle)?.backend {
            SocketBackend::Tcp(socket) => self.tcp.take_error(socket),
            _ => None,
        };
        Ok(error.map_or(0, tcp_error_code))
    }

    fn bound_port_in_use(&self, handle: usize, kind: SocketType, local_port: u16) -> bool {
        self.sockets.iter().enumerate().any(|(index, entry)| {
            index != handle
                && entry.kind == kind
                && self.backend_local_port(entry.backend) == Some(local_port)
        })
    }

    fn backend_local_port(&self, backend: SocketBackend) -> Option<u16> {
        match backend {
            SocketBackend::Closed => None,
            SocketBackend::Tcp(socket) => self.tcp.local_port(socket),
            SocketBackend::Udp(socket) => super::udp_socket_local_port(socket),
            SocketBackend::Icmp(_) => None,
        }
    }

    pub fn kind(&self, handle: usize) -> Result<SocketType, SocketError> {
        Ok(self.entry(handle)?.kind)
    }

    pub fn is_listening(&self, handle: usize) -> bool {
        let backend = self.entry(handle).map(|entry| entry.backend);
        matches!(backend, Ok(SocketBackend::Tcp(socket)) if self.tcp.is_listening(socket))
    }

    fn entry(&self, handle: usize) -> Result<&SocketEntry, SocketError> {
        let entry = self.sockets.get(handle).ok_or(SocketError::BadFd)?;
        if entry.backend == SocketBackend::Closed {
            return Err(SocketError::BadFd);
        }
        Ok(entry)
    }

    fn entry_mut(&mut self, handle: usize) -> Result<&mut SocketEntry, SocketError> {
        let entry = self.sockets.get_mut(handle).ok_or(SocketError::BadFd)?;
        if entry.backend == SocketBackend::Closed {
            return Err(SocketError::BadFd);
        }
        Ok(entry)
    }
}

fn map_tcp_error(err: TcpError) -> SocketError {
    match err {
        TcpError::WouldBlock => SocketError::WouldBlock,
        TcpError::NotConnected => SocketError::NotConnected,
        TcpError::InvalidState => SocketError::Invalid,
        TcpError::Broken => SocketError::Broken,
        TcpError::Refused => SocketError::Refused,
        TcpError::AlreadyConnected => SocketError::AlreadyConnected,
        TcpError::InProgress => SocketError::InProgress,
        TcpError::ConnectionReset => SocketError::ConnectionReset,
        TcpError::TimedOut => SocketError::TimedOut,
    }
}

fn socket_error_code(err: SocketError) -> i32 {
    match err {
        SocketError::AddressInUse => 98,
        SocketError::ConnectionReset => 104,
        SocketError::TimedOut => 110,
        SocketError::Refused => 111,
        _ => 0,
    }
}

fn tcp_error_code(err: TcpError) -> i32 {
    socket_error_code(map_tcp_error(err))
}

/// An open socket, which closes when it is dropped.
pub struct Socket(usize);

impl Socket {
    pub fn new(kind: SocketType) -> Option<Self> {
        with_sockets(|table| table.socket(SocketDomain::Inet, kind)).map(Self)
    }

    /// Its number in the table.
    pub fn handle(&self) -> usize {
        self.0
    }

    pub fn accept(&self) -> Result<Self, SocketError> {
        with_sockets(|table| table.accept(self.0)).map(Self)
    }

    pub fn poll(&self) -> PollReady {
        with_sockets(|table| table.poll(self.0)).unwrap_or(PollReady {
            error: true,
            ..PollReady::default()
        })
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = with_sockets(|table| table.close(self.0));
        crate::sched::notify(crate::sched::Event::Network);
    }
}

static SOCKETS: SpinLock<Option<SocketTable>> = SpinLock::new(None);

pub fn init() {
    *SOCKETS.lock() = Some(SocketTable::new());
}

pub fn with_sockets<T>(f: impl FnOnce(&mut SocketTable) -> T) -> T {
    f(SOCKETS
        .lock()
        .as_mut()
        .expect("socket table used before initialization"))
}

pub fn drive_tcp() {
    if let Some(table) = SOCKETS.lock().as_mut() {
        super::drive_tcp(&mut table.tcp);
    }
}

pub fn self_test() {
    with_sockets(|table| {
        let fd = table
            .socket(SocketDomain::Inet, SocketType::Stream)
            .expect("tcp socket");
        table
            .connect(fd, Ipv4Addr([10, 0, 2, 2]), 80)
            .expect("tcp connect");
        table.send(fd, b"GET / HTTP/1.0\r\n\r\n").expect("tcp send");
        let mut response = [0u8; 64];
        let read = table.recv(fd, &mut response).expect("tcp recv");
        if !response[..read].starts_with(b"HTTP/1.0 200 OK") {
            panic!("tcp socket response missing");
        }

        let listener = table
            .socket(SocketDomain::Inet, SocketType::Stream)
            .expect("loopback listener socket");
        table.bind(listener, 18080).expect("loopback bind");
        table.listen(listener).expect("loopback listen");
        let client = table
            .socket(SocketDomain::Inet, SocketType::Stream)
            .expect("loopback client socket");
        table
            .connect(client, Ipv4Addr([127, 0, 0, 1]), 18080)
            .expect("loopback connect");
        let server = table.accept(listener).expect("loopback accept");
        table.send(client, b"ping").expect("loopback client send");
        let mut request = [0u8; 8];
        let read = table
            .recv(server, &mut request)
            .expect("loopback server recv");
        if &request[..read] != b"ping" {
            panic!("loopback server payload mismatch");
        }
        table.send(server, b"pong").expect("loopback server send");
        let mut response = [0u8; 8];
        let read = table
            .recv(client, &mut response)
            .expect("loopback client recv");
        if &response[..read] != b"pong" {
            panic!("loopback client payload mismatch");
        }
        let udp_server = table
            .socket(SocketDomain::Inet, SocketType::Datagram)
            .expect("udp server socket");
        table.bind(udp_server, 19053).expect("udp bind server");
        table
            .set_reuse_addr(udp_server, true)
            .expect("udp reuseaddr");
        if !table
            .reuse_addr(udp_server)
            .expect("udp reuseaddr readback")
        {
            panic!("udp reuseaddr readback failed");
        }
        table
            .set_recv_timeout_ms(udp_server, Some(25))
            .expect("udp recv timeout");
        if table
            .recv_timeout_ms(udp_server)
            .expect("udp timeout readback")
            != Some(25)
        {
            panic!("udp timeout readback failed");
        }

        let udp_client = table
            .socket(SocketDomain::Inet, SocketType::Datagram)
            .expect("udp client socket");
        table.bind(udp_client, 19054).expect("udp bind client");
        table
            .send_to(
                udp_client,
                Some(SocketAddress {
                    ip: Ipv4Addr([127, 0, 0, 1]),
                    port: 19053,
                }),
                b"dns?",
            )
            .expect("udp client send");
        let mut request = [0u8; 8];
        let recv = table
            .recv_from(udp_server, &mut request, false)
            .expect("udp server recv");
        if recv.len != 4
            || &request[..recv.len] != b"dns?"
            || recv.peer.map(|peer| peer.port) != Some(19054)
        {
            panic!("udp datagram recv mismatch");
        }
        table
            .send_to(udp_server, recv.peer, b"ok")
            .expect("udp server send");
        let mut response = [0u8; 8];
        let recv = table
            .recv_from(udp_client, &mut response, false)
            .expect("udp client recv");
        if recv.len != 2 || &response[..recv.len] != b"ok" {
            panic!("udp datagram response mismatch");
        }
        table.close(udp_client).expect("udp client close");
        if table.recv(udp_client, &mut response) != Err(SocketError::BadFd) {
            panic!("closed udp socket stayed readable");
        }
        table.close(udp_server).expect("udp server close");
        table.close(server).expect("loopback server close");
        table.close(client).expect("loopback client close");
        table.close(listener).expect("loopback listener close");
        table.close(fd).expect("tcp socket close");
    });
    crate::println!("Socket layer self-test passed.");
}
