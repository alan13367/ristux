//! The protocols of the internet, without anything that belongs to one computer: what bytes mean, what
//! a connection of TCP does next, and what a firewall lets through.
//!
//! Cards, sockets, and the clock are the business of the kernel, which uses this. Everything here
//! reads what strangers send, so it has to be right for any bytes at all: `tests/strangers.rs` tries.

#![no_std]

extern crate alloc;

use core::fmt;

pub mod address;
pub mod connection;
pub mod counters;
pub mod dhcp;
pub mod discovery;
pub mod firewall;
pub mod packet;
pub mod parcels;
pub mod segment;

/// Why something with a socket did not work.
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    pub const BROADCAST: Self = Self([0xff; 6]);
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}
