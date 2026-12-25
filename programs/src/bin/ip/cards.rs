//! The network cards, and the requests to the kernel that change them.

use std::{
    ffi::CString,
    fs, io, mem,
    net::{Ipv4Addr, UdpSocket},
    os::fd::AsRawFd,
};

const GET_FLAGS: u32 = 0x8913;
const SET_FLAGS: u32 = 0x8914;
const GET_ADDRESS: u32 = 0x8915;
const SET_ADDRESS: u32 = 0x8916;
const GET_MASK: u32 = 0x891b;
const SET_MASK: u32 = 0x891c;
const GET_MTU: u32 = 0x8921;
const GET_HARDWARE: u32 = 0x8927;
const GET_INDEX: u32 = 0x8933;
const ADD_ROUTE: u32 = 0x890b;
const REMOVE_ROUTE: u32 = 0x890c;
/// These two only exist here: DHCP decides again, and who looks up names.
const AUTOMATIC: u32 = 0x89f0;
const NAMES: u32 = 0x89f1;

pub const IS_UP: u16 = 1;
pub const IS_LOOPBACK: u16 = 8;
pub const IS_RUNNING: u16 = 0x40;

const NAME: usize = 16;
type Request = [u8; 40];

pub struct Card {
    pub index: u32,
    pub name: String,
    pub flags: u16,
    pub mtu: u32,
    pub mac: String,
    pub address: Option<(Ipv4Addr, u8)>,
    pub gateway: Option<Ipv4Addr>,
    /// Whether DHCP decides about the address.
    pub is_automatic: bool,
    /// Bytes and packets that were received, and then those that were sent.
    pub traffic: [u64; 4],
}

impl Card {
    pub fn is_loopback(&self) -> bool {
        self.flags & IS_LOOPBACK != 0
    }

    pub fn is_up(&self) -> bool {
        self.flags & IS_UP != 0
    }

    pub fn is_near(&self, ip: Ipv4Addr) -> bool {
        self.address
            .is_some_and(|(own, len)| network(own, len) == network(ip, len) && self.is_up())
    }
}

pub fn mask(len: u8) -> Ipv4Addr {
    let bits = u32::MAX.checked_shl(32 - u32::from(len)).unwrap_or(0);
    Ipv4Addr::from(bits)
}

pub fn network(ip: Ipv4Addr, len: u8) -> Ipv4Addr {
    ip & mask(len)
}

pub fn broadcast(ip: Ipv4Addr, len: u8) -> Ipv4Addr {
    ip | !mask(len)
}

fn request_for(name: &str) -> io::Result<Request> {
    let mut request = [0; 40];
    // One zero has to stay.
    if name.len() >= NAME {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    request[..name.len()].copy_from_slice(name.as_bytes());
    Ok(request)
}

fn internet(ip: Ipv4Addr) -> [u8; 8] {
    let [a, b, c, d] = ip.octets();
    [libc::AF_INET as u8, 0, 0, 0, a, b, c, d]
}

/// A socket that is only there to ask.
pub struct Kernel(UdpSocket);

impl Kernel {
    pub fn new() -> io::Result<Self> {
        UdpSocket::bind("127.0.0.1:0").map(Self)
    }

    fn call(&self, request: u32, data: &mut [u8]) -> io::Result<()> {
        let place = data.as_mut_ptr();
        // SAFETY: All of these requests read and write at most the size of `struct ifreq` or
        // `struct rtentry`, which the callers pass.
        match unsafe { libc::ioctl(self.0.as_raw_fd(), request as _, place) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn get(&self, request: u32, name: &str) -> io::Result<[u8; 8]> {
        let mut data = request_for(name)?;
        self.call(request, &mut data)?;
        Ok(*data[NAME..].first_chunk().unwrap_or(&[0; 8]))
    }

    fn set(&self, request: u32, name: &str, value: &[u8]) -> io::Result<()> {
        let mut data = request_for(name)?;
        data[NAME..NAME + value.len()].copy_from_slice(value);
        self.call(request, &mut data)
    }

    fn ip(&self, request: u32, name: &str) -> Option<Ipv4Addr> {
        let [_, _, _, _, a, b, c, d] = self.get(request, name).ok()?;
        Some(Ipv4Addr::new(a, b, c, d))
    }

    pub fn cards(&self) -> io::Result<Vec<Card>> {
        let devices = fs::read_to_string("/proc/net/dev")?;
        let info = fs::read_to_string("/proc/netinfo").unwrap_or_default();
        let mut cards = Vec::new();
        for line in devices.lines().skip(2) {
            let Some((name, numbers)) = line.split_once(':') else {
                continue;
            };
            let name = name.trim();
            let numbers: Vec<u64> = numbers
                .split_whitespace()
                .map(|number| number.parse().unwrap_or(0))
                .collect();
            let traffic = [0, 1, 8, 9].map(|at| numbers.get(at).copied().unwrap_or(0));
            // It may have been unplugged since.
            let Ok([a, b, ..]) = self.get(GET_FLAGS, name) else {
                continue;
            };
            let number = |request| {
                let [a, b, c, d, ..] = self.get(request, name)?;
                io::Result::Ok(u32::from_le_bytes([a, b, c, d]))
            };
            let [_, _, mac @ ..] = self.get(GET_HARDWARE, name)?;
            let mac = mac.map(|byte| format!("{byte:02x}")).join(":");
            let address = self.ip(GET_ADDRESS, name).zip(self.ip(GET_MASK, name));
            let about = info
                .split("\n\n")
                .find(|part| part.lines().next() == Some(&format!("Interface: {name}")));
            let field = |wanted: &str| {
                let mut lines = about?.lines();
                lines.find_map(|line| line.strip_prefix(wanted)?.strip_prefix(": "))
            };
            cards.push(Card {
                index: number(GET_INDEX)?,
                name: name.to_owned(),
                flags: u16::from_le_bytes([a, b]),
                mtu: number(GET_MTU)?,
                mac,
                address: address.map(|(ip, mask)| (ip, u32::from(mask).leading_ones() as u8)),
                gateway: field("Default Gateway").and_then(|text| text.parse().ok()),
                is_automatic: field("DHCP Status").is_some_and(|status| status != "off"),
                traffic,
            });
        }
        Ok(cards)
    }

    pub fn set_address(&self, name: &str, ip: Ipv4Addr, len: u8) -> io::Result<()> {
        self.set(SET_ADDRESS, name, &internet(ip))?;
        self.set(SET_MASK, name, &internet(mask(len)))
    }

    pub fn remove_address(&self, name: &str) -> io::Result<()> {
        self.set(SET_ADDRESS, name, &internet(Ipv4Addr::UNSPECIFIED))
    }

    pub fn turn(&self, name: &str, is_on: bool) -> io::Result<()> {
        let flags = if is_on { IS_UP } else { 0 };
        self.set(SET_FLAGS, name, &flags.to_le_bytes())
    }

    pub fn set_automatic(&self, name: &str) -> io::Result<()> {
        self.set(AUTOMATIC, name, &[])
    }

    pub fn set_names(&self, name: &str, ip: Ipv4Addr) -> io::Result<()> {
        self.set(NAMES, name, &internet(ip))
    }

    /// Changes the way to all other networks.
    pub fn set_route(
        &self,
        is_new: bool,
        gateway: Option<Ipv4Addr>,
        card: Option<&str>,
    ) -> io::Result<()> {
        const SIZE: usize = 120;
        const TO: usize = 8;
        const GATEWAY: usize = 24;
        const CARD: usize = 88;
        let mut data = [0; SIZE];
        let any = Ipv4Addr::UNSPECIFIED;
        data[TO..TO + 8].copy_from_slice(&internet(any));
        data[GATEWAY..GATEWAY + 8].copy_from_slice(&internet(gateway.unwrap_or(any)));
        let card = card.map(CString::new).transpose()?;
        let place = card.as_ref().map_or(0, |card| card.as_ptr() as usize);
        data[CARD..CARD + mem::size_of::<usize>()].copy_from_slice(&place.to_le_bytes());
        self.call(if is_new { ADD_ROUTE } else { REMOVE_ROUTE }, &mut data)
    }
}
