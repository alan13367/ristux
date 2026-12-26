//! Internet sockets as programs use them. Each is one of the network's sockets for TCP,
//! UDP, or ICMP, with a few settings that only matter here.

use super::{
    ICMP_ECHO_REQUEST, Ipv4Addr, Network, SocketAddress, datagram,
    interface::{Content, Packet, USUAL_HOPS, set_icmp_checksum},
    with_network,
};
use crate::security::sandbox::{self, SandboxId};
use crate::{
    fs::PollReady,
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

const UDP_HEADER: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketType {
    Stream,
    Datagram,
    /// Only questions of `ping`, and their answers.
    Ping,
    RawIcmp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketError {
    Invalid,
    OutOfMemory,
    WouldBlock,
    AddressInUse,
    /// The address does not belong to this computer.
    NotOwnAddress,
    AlreadyConnected,
    InProgress,
    ConnectionReset,
    TimedOut,
    /// Nobody listens there.
    Refused,
    /// The other computer does not answer.
    Unreachable,
    /// This computer has no way to the address.
    NoNetwork,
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

type Result<T> = core::result::Result<T, SocketError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SocketRecv {
    pub len: usize,
    /// The length of the datagram, of which the rest is lost.
    pub full_len: usize,
    pub peer: Option<SocketAddress>,
    /// How many more routers the message could have passed, if the program wants to know.
    pub hops: Option<u8>,
}

/// How to find out whether the other end is still there: seconds, and how many tries. Nobody uses
/// this yet.
#[derive(Clone, Copy)]
pub struct Probes {
    pub idle: i32,
    pub interval: i32,
    pub count: i32,
}

impl Default for Probes {
    fn default() -> Self {
        Self {
            idle: 7200,
            interval: 75,
            count: 9,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Options {
    /// In milliseconds.
    receive_timeout: Option<u64>,
    send_timeout: Option<u64>,
    /// The program does not want to receive or send any more.
    is_input_shut: bool,
    is_output_shut: bool,
    /// A program started a connection and does not know yet how it went.
    is_connecting: bool,
    /// What a program said with `TCP_QUICKACK`.
    pub is_slow_to_confirm: bool,
    pub keeps_alive: bool,
    pub may_broadcast: bool,
    pub probes: Probes,
    /// How many seconds closing may wait for the rest of the output, which goes on in the
    /// background anyway. With 0, the rest is lost, and the other end hears of a reset.
    pub linger: Option<u32>,
}

/// An open socket, which closes when it is dropped.
pub struct Socket {
    kind: SocketType,
    id: usize,
    event: Event,
    options: SpinLock<Options>,
    /// Where the program is that opened it.
    sandbox: Option<SandboxId>,
}

impl Socket {
    pub fn new(kind: SocketType, sandbox: Option<SandboxId>) -> Result<Self> {
        let (id, event) = with_network(|network, _| {
            if kind == SocketType::Stream {
                let id = network.tcp.open(sandbox)?;
                return Ok((id, network.tcp.event(id)?));
            }
            let kind = match kind {
                SocketType::Ping => datagram::Kind::Ping,
                SocketType::RawIcmp => datagram::Kind::RawIcmp,
                _ => datagram::Kind::Udp,
            };
            let id = network.datagrams.open(kind, sandbox)?;
            Ok((id, network.datagrams.event(id)?))
        })?;
        Ok(Self {
            kind,
            id,
            event,
            options: SpinLock::new(Options::default()),
            sandbox,
        })
    }

    /// Its number among those of the same protocol.
    pub fn id(&self) -> usize {
        self.id
    }

    pub fn kind(&self) -> SocketType {
        self.kind
    }

    /// What tells about changes of `poll`.
    pub fn event(&self) -> Event {
        self.event
    }

    fn is_stream(&self) -> bool {
        self.kind == SocketType::Stream
    }

    pub fn bind(&self, address: SocketAddress) -> Result<()> {
        with_network(|network, _| {
            let ip = address.ip;
            if !ip.is_unspecified() && !ip.is_broadcast() && !network.links.is_own(ip) {
                return Err(SocketError::NotOwnAddress);
            }
            if self.is_stream() {
                network.tcp.bind(self.id, address)
            } else {
                network.datagrams.bind(self.id, address)
            }
        })
    }

    pub fn listen(&self, backlog: usize) -> Result<()> {
        if !self.is_stream() {
            return Err(SocketError::NotSupported);
        }
        with_network(|network, _| network.tcp.listen(self.id, backlog))
    }

    /// Starts a connection, or tells how it goes: `WouldBlock` for one that was just
    /// started, and `InProgress` for an older one.
    pub fn connect(&self, mut to: SocketAddress) -> Result<()> {
        if to.ip.is_unspecified() {
            to.ip = Ipv4Addr::LOOPBACK;
        }
        let is_connecting = self.options.lock().is_connecting;
        let result = with_network(|network, now| {
            network.check_reach(self.sandbox, to.ip)?;
            let source = network.links.source_for(to.ip);
            let source = source.ok_or(SocketError::NoNetwork)?;
            if !self.is_stream() {
                return network.datagrams.connect(self.id, source, to);
            }
            if to.port == 0 || to.ip.is_broadcast() {
                return Err(SocketError::Refused);
            }
            if !is_connecting {
                network.tcp.connect(self.id, source, to)?;
            }
            network.run(now);
            match network.tcp.connected(self.id) {
                Err(SocketError::WouldBlock) if is_connecting => Err(SocketError::InProgress),
                result => result,
            }
        });
        self.options.lock().is_connecting = matches!(
            result,
            Err(SocketError::WouldBlock | SocketError::InProgress)
        );
        if !is_connecting {
            self.note_connection(to, &result);
        }
        result
    }

    pub fn accept(&self) -> Result<Self> {
        if !self.is_stream() {
            return Err(SocketError::NotSupported);
        }
        let (id, event) = with_network(|network, now| {
            network.run(now);
            let id = network.tcp.accept(self.id)?;
            Ok((id, network.tcp.event(id)?))
        })?;
        let options = *self.options.lock();
        Ok(Self {
            kind: self.kind,
            id,
            event,
            options: SpinLock::new(Options {
                receive_timeout: options.receive_timeout,
                send_timeout: options.send_timeout,
                ..Options::default()
            }),
            sandbox: self.sandbox,
        })
    }

    /// Sends a message, or the first part of the data of a stream.
    pub fn send(&self, to: Option<SocketAddress>, data: &[u8]) -> Result<usize> {
        if self.options.lock().is_output_shut {
            return Err(SocketError::Broken);
        }
        let result = with_network(|network, now| match self.kind {
            SocketType::Stream => network.tcp.write(self.id, data),
            kind => network.send_datagram(self.id, kind, to, data, self.sandbox, now),
        });
        if let Some(to) = to.filter(|_| !self.is_stream()) {
            self.note_connection(to, &result);
        }
        result
    }

    /// For the record of a sandbox. What stays on this computer is not in it.
    fn note_connection<T>(&self, to: SocketAddress, result: &Result<T>) {
        if self.sandbox.is_some() && !to.ip.is_loopback() {
            let is_refused = sandbox::is_offline(self.sandbox) && result.is_err();
            crate::process::add_connection(to, self.is_stream(), is_refused);
        }
    }

    /// Receives data, or only looks at it.
    pub fn receive(&self, output: &mut [u8], peeks: bool) -> Result<SocketRecv> {
        let is_shut = self.options.lock().is_input_shut;
        let result = with_network(|network, now| {
            network.run(now);
            if self.is_stream() {
                let peer = network.tcp.remote(self.id)?;
                let len = network.tcp.read(self.id, output, peeks)?;
                return Ok(SocketRecv {
                    len,
                    full_len: len,
                    peer,
                    hops: None,
                });
            }
            let tells_hops = network.datagrams.tells_hops(self.id)?;
            network.datagrams.read(self.id, peeks, |message| {
                let len = message.payload.len().min(output.len());
                output[..len].copy_from_slice(&message.payload[..len]);
                SocketRecv {
                    len,
                    full_len: message.payload.len(),
                    peer: Some(message.from),
                    hops: tells_hops.then_some(message.hops),
                }
            })
        });
        match result {
            Err(SocketError::WouldBlock) if is_shut => Ok(SocketRecv {
                len: 0,
                full_len: 0,
                peer: None,
                hops: None,
            }),
            result => result,
        }
    }

    pub fn local(&self) -> SocketAddress {
        let local = with_network(|network, _| {
            if self.is_stream() {
                network.tcp.local(self.id)
            } else {
                network.datagrams.local(self.id)
            }
        });
        local.unwrap_or(SocketAddress::NONE)
    }

    pub fn peer(&self) -> Option<SocketAddress> {
        let remote = with_network(|network, _| {
            if self.is_stream() {
                network.tcp.remote(self.id)
            } else {
                network.datagrams.remote(self.id)
            }
        });
        remote.ok().flatten()
    }

    pub fn is_listening(&self) -> bool {
        self.is_stream() && with_network(|network, _| network.tcp.is_listening(self.id))
    }

    /// What the next message has, or for a stream all that is there. A listener has none.
    pub fn readable_bytes(&self) -> Option<usize> {
        with_network(|network, now| {
            network.run(now);
            if self.is_stream() {
                network.tcp.readable_bytes(self.id)
            } else {
                Some(network.datagrams.readable_bytes(self.id))
            }
        })
    }

    pub fn poll(&self) -> PollReady {
        let options = *self.options.lock();
        let mut ready = with_network(|network, now| {
            network.run(now);
            if self.is_stream() {
                network.tcp.poll(self.id)
            } else {
                network.datagrams.poll(self.id)
            }
        });
        ready.read |= options.is_input_shut;
        ready.hangup |= options.is_input_shut && options.is_output_shut;
        ready
    }

    pub fn shut_down(&self, input: bool, output: bool) -> Result<()> {
        if self.peer().is_none() {
            return Err(SocketError::NotConnected);
        }
        if output && self.is_stream() {
            with_network(|network, _| network.tcp.finish(self.id))?;
        }
        {
            let mut options = self.options.lock();
            options.is_input_shut |= input;
            options.is_output_shut |= output;
        }
        sched::notify(self.event);
        Ok(())
    }

    // Options

    /// Allows an address that a former connection, or another such socket, still uses.
    pub fn set_shared(&self, can_share: bool) -> Result<()> {
        with_network(|network, _| {
            if self.is_stream() {
                network.tcp.set_shared(self.id, can_share)
            } else {
                network.datagrams.set_shared(self.id, can_share)
            }
        })
    }

    pub fn is_shared(&self) -> Result<bool> {
        with_network(|network, _| {
            if self.is_stream() {
                network.tcp.is_shared(self.id)
            } else {
                network.datagrams.is_shared(self.id)
            }
        })
    }

    pub fn options(&self) -> Options {
        *self.options.lock()
    }

    pub fn change_options(&self, f: impl FnOnce(&mut Options)) {
        f(&mut self.options.lock());
    }

    /// Shares its port with other such sockets of the same user, who then get a part of what
    /// arrives each.
    pub fn set_team(&self, owner: Option<u32>) -> Result<()> {
        with_network(|network, _| {
            if self.is_stream() {
                network.tcp.set_team(self.id, owner)
            } else {
                network.datagrams.set_team(self.id, owner)
            }
        })
    }

    pub fn has_team(&self) -> Result<bool> {
        with_network(|network, _| {
            if self.is_stream() {
                network.tcp.has_team(self.id)
            } else {
                network.datagrams.has_team(self.id)
            }
        })
    }

    /// How many routers its messages may pass. Those of streams always may the usual number.
    pub fn hops(&self) -> Result<u8> {
        if self.is_stream() {
            return Ok(USUAL_HOPS);
        }
        with_network(|network, _| network.datagrams.hops(self.id))
    }

    pub fn set_hops(&self, hops: u8) -> Result<()> {
        if self.is_stream() {
            return Err(SocketError::NotSupported);
        }
        with_network(|network, _| network.datagrams.set_hops(self.id, hops))
    }

    /// Whether received messages say how many routers they could still have passed.
    pub fn tells_hops(&self) -> Result<bool> {
        if self.is_stream() {
            return Ok(false);
        }
        with_network(|network, _| network.datagrams.tells_hops(self.id))
    }

    pub fn set_tells_hops(&self, tells_hops: bool) -> Result<()> {
        if self.is_stream() {
            return Err(SocketError::NotSupported);
        }
        with_network(|network, _| network.datagrams.set_tells_hops(self.id, tells_hops))
    }

    /// Makes a stream send small pieces at once.
    pub fn set_prompt(&self, is_prompt: bool) -> Result<()> {
        if !self.is_stream() {
            return Err(SocketError::NotSupported);
        }
        with_network(|network, _| network.tcp.set_prompt(self.id, is_prompt))
    }

    pub fn is_prompt(&self) -> Result<bool> {
        if !self.is_stream() {
            return Err(SocketError::NotSupported);
        }
        with_network(|network, _| network.tcp.is_prompt(self.id))
    }

    /// Time limits for receiving and sending, in milliseconds.
    pub fn timeouts(&self) -> (Option<u64>, Option<u64>) {
        let options = self.options.lock();
        (options.receive_timeout, options.send_timeout)
    }

    pub fn set_timeout(&self, is_receiving: bool, millis: Option<u64>) {
        let mut options = self.options.lock();
        if is_receiving {
            options.receive_timeout = millis;
        } else {
            options.send_timeout = millis;
        }
    }

    /// An error that nobody has heard of yet.
    pub fn take_error(&self) -> Option<SocketError> {
        if !self.is_stream() {
            return None;
        }
        let error = with_network(|network, _| network.tcp.take_error(self.id));
        if error.is_some() {
            self.options.lock().is_connecting = false;
        }
        error
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        with_network(|network, now| {
            if self.is_stream() {
                if self.options.lock().linger == Some(0) {
                    network.tcp.reset(self.id);
                }
                network.tcp.close(self.id, now);
            } else {
                network.datagrams.close(self.id);
            }
        });
    }
}

impl Network {
    /// A sandbox without a network only has this computer. Which of its sockets can be
    /// reached is decided where the packet arrives.
    fn check_reach(&self, sandbox: Option<SandboxId>, to: Ipv4Addr) -> Result<()> {
        let is_here = to.is_loopback() || self.links.is_own(to);
        if is_here || !sandbox::is_offline(sandbox) {
            Ok(())
        } else {
            Err(SocketError::NoNetwork)
        }
    }

    fn send_datagram(
        &mut self,
        id: usize,
        kind: SocketType,
        to: Option<SocketAddress>,
        data: &[u8],
        sandbox: Option<SandboxId>,
        now: u64,
    ) -> Result<usize> {
        let to = match to {
            Some(to) => Some(to),
            None => self.datagrams.remote(id)?,
        };
        let mut to = to.ok_or(SocketError::NoDestination)?;
        if to.ip.is_unspecified() {
            to.ip = Ipv4Addr::LOOPBACK;
        }
        self.check_reach(sandbox, to.ip)?;
        let source = self.links.source_for(to.ip);
        let source = source.ok_or(SocketError::NoNetwork)?;
        self.datagrams.ensure_port(id)?;
        let local = self.datagrams.local(id)?;
        let from = if local.ip.is_unspecified() {
            source
        } else {
            local.ip
        };
        let header = if kind == SocketType::Datagram {
            UDP_HEADER
        } else {
            0
        };
        if header + data.len() > self.links.largest_content(to.ip) {
            return Err(SocketError::TooLong);
        }
        let content = match kind {
            SocketType::Ping => {
                let mut message = data.to_vec();
                let [ICMP_ECHO_REQUEST, 0, _, _, high, low, _, _, ..] = message.as_mut_slice()
                else {
                    return Err(SocketError::Invalid);
                };
                [*high, *low] = local.port.to_be_bytes();
                set_icmp_checksum(&mut message);
                Content::Icmp(message)
            }
            // Kind, code, and checksum.
            SocketType::RawIcmp if data.len() < 4 => return Err(SocketError::Invalid),
            SocketType::RawIcmp => Content::Icmp(data.to_vec()),
            _ if to.port == 0 => return Err(SocketError::Invalid),
            _ => Content::Udp {
                from: local.port,
                to: to.port,
                payload: data.to_vec(),
            },
        };
        let packet = Packet {
            from,
            to: to.ip,
            hops: self.datagrams.hops(id)?,
            content,
        };
        if matches!(packet.content, Content::Udp { .. }) && !self.links.is_own(to.ip) {
            self.firewall.note_question(local.port, to, now);
        }
        self.links.send(packet, now);
        Ok(data.len())
    }
}
