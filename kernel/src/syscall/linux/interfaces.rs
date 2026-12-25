//! What programs ask any socket about the network interfaces, with `ioctl`, and how root changes
//! them.

use super::*;
use crate::{
    fs::File,
    net::{self, Change, ChangeError, Ipv4Addr, report},
};

const SIOCADDRT: u64 = 0x890b;
const SIOCDELRT: u64 = 0x890c;
const SIOCGIFNAME: u64 = 0x8910;
const SIOCGIFCONF: u64 = 0x8912;
const SIOCGIFFLAGS: u64 = 0x8913;
const SIOCSIFFLAGS: u64 = 0x8914;
const SIOCGIFADDR: u64 = 0x8915;
const SIOCSIFADDR: u64 = 0x8916;
const SIOCGIFDSTADDR: u64 = 0x8917;
const SIOCGIFBRDADDR: u64 = 0x8919;
const SIOCGIFNETMASK: u64 = 0x891b;
const SIOCSIFNETMASK: u64 = 0x891c;
const SIOCGIFMETRIC: u64 = 0x891d;
const SIOCGIFMTU: u64 = 0x8921;
const SIOCGIFHWADDR: u64 = 0x8927;
const SIOCGIFINDEX: u64 = 0x8933;
/// Linux leaves the numbers from here to each driver. This one lets DHCP decide about a card
/// again, and the next one says who looks up names.
const AUTOMATIC: u64 = 0x89f0;
const NAMES: u64 = 0x89f1;

const IFF_UP: u16 = 1;
const IFF_BROADCAST: u16 = 2;
const IFF_LOOPBACK: u16 = 8;
const IFF_RUNNING: u16 = 0x40;
const IFF_MULTICAST: u16 = 0x1000;

const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;

const AF_INET: u16 = 2;
/// The size of a name with the zero after it.
const NAME: usize = 16;
/// The size of `struct ifreq`: a name, and room for an answer.
const REQUEST: usize = 40;
const ANSWER: usize = REQUEST - NAME;

pub(super) struct Interface {
    pub name: String,
    pub index: u32,
    pub flags: u16,
    pub hardware: u16,
    pub mac: [u8; 6],
    pub mtu: u32,
    /// The address, its mask, and the address of everybody there.
    pub addresses: Option<[Ipv4Addr; 3]>,
}

impl Interface {
    /// All of them, in the order of their numbers.
    pub fn all() -> impl Iterator<Item = Self> {
        let local = Self {
            name: String::from("lo"),
            index: 1,
            flags: IFF_UP | IFF_LOOPBACK | IFF_RUNNING,
            hardware: ARPHRD_LOOPBACK,
            mac: [0; 6],
            mtu: 65536,
            addresses: Some([
                Ipv4Addr([127, 0, 0, 1]),
                Ipv4Addr([255, 0, 0, 0]),
                Ipv4Addr([0; 4]),
            ]),
        };
        let cards = report::cards().into_iter().map(|card| Self {
            index: Self::index_of(&card),
            name: card.name,
            flags: if card.is_on { IFF_UP } else { 0 }
                | IFF_BROADCAST
                | IFF_MULTICAST
                | if card.has_link { IFF_RUNNING } else { 0 },
            hardware: ARPHRD_ETHER,
            mac: card.mac.0,
            mtu: 1500,
            addresses: card.settings.map(|settings| {
                let mut everybody = settings.ip;
                for (byte, mask) in everybody.0.iter_mut().zip(settings.mask.0) {
                    *byte |= !mask;
                }
                [settings.ip, settings.mask, everybody]
            }),
        });
        core::iter::once(local).chain(cards)
    }

    /// The first number is that of this computer itself.
    pub fn index_of(card: &report::Card) -> u32 {
        2 + card.number
    }

    pub fn is_local(&self) -> bool {
        self.flags & IFF_LOOPBACK != 0
    }

    pub fn is_running(&self) -> bool {
        self.flags & IFF_RUNNING != 0
    }

    fn named(&self) -> [u8; NAME] {
        let mut name = [0; NAME];
        name[..self.name.len()].copy_from_slice(self.name.as_bytes());
        name
    }
}

/// An address as `struct sockaddr_in`, with zeros after it.
fn internet(ip: Ipv4Addr) -> [u8; ANSWER] {
    let mut answer = [0; ANSWER];
    answer[..2].copy_from_slice(&AF_INET.to_le_bytes());
    answer[4..8].copy_from_slice(&ip.0);
    answer
}

/// Answers a request about interfaces, or gives nothing if it is about something else.
pub(super) fn ioctl(file: &File, request: u64, argp: usize) -> Option<Result<u64, i64>> {
    if !file.is_socket() {
        return None;
    }
    match request {
        SIOCGIFCONF => Some(list(argp)),
        SIOCGIFNAME | SIOCGIFFLAGS | SIOCGIFADDR | SIOCGIFDSTADDR | SIOCGIFBRDADDR
        | SIOCGIFNETMASK | SIOCGIFMETRIC | SIOCGIFMTU | SIOCGIFHWADDR | SIOCGIFINDEX => {
            Some(describe(request, argp))
        }
        SIOCSIFFLAGS | SIOCSIFADDR | SIOCSIFNETMASK | AUTOMATIC | NAMES => Some(set(request, argp)),
        SIOCADDRT | SIOCDELRT => Some(set_route(request == SIOCADDRT, argp)),
        _ => None,
    }
}

fn change(name: &[u8], change: Change) -> Result<u64, i64> {
    let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
    let name = core::str::from_utf8(name).map_err(|_| ENODEV)?;
    if name == "lo" {
        // It is always on, and has always the same address.
        return match change {
            Change::On(true) => Ok(0),
            _ => Err(EOPNOTSUPP),
        };
    }
    net::change_card(name, change).map_err(|err| match err {
        ChangeError::NoCard => ENODEV,
        ChangeError::NoAddress => EADDRNOTAVAIL,
        ChangeError::Invalid => EINVAL,
        ChangeError::Exists => EEXIST,
        ChangeError::Missing => ESRCH,
        ChangeError::TooFar => ENETUNREACH,
    })?;
    Ok(0)
}

/// The address in a `struct sockaddr_in`.
fn address(bytes: &[u8; 16]) -> Result<Ipv4Addr, i64> {
    let [a, b, _, _, ip @ .., _, _, _, _, _, _, _, _] = *bytes;
    match u16::from_le_bytes([a, b]) {
        AF_INET => Ok(Ipv4Addr(ip)),
        _ => Err(EAFNOSUPPORT),
    }
}

fn some(ip: Ipv4Addr) -> Option<Ipv4Addr> {
    (!ip.is_unspecified()).then_some(ip)
}

fn set(request: u64, argp: usize) -> Result<u64, i64> {
    if !files::user().may_administer() {
        return Err(EPERM);
    }
    let input = uaccess::read_array::<REQUEST>(argp)?;
    let (name, value) = input.split_first_chunk::<NAME>().ok_or(EINVAL)?;
    let value = value.first_chunk::<16>().ok_or(EINVAL)?;
    let wanted = match request {
        SIOCSIFFLAGS => Change::On(u16::from_le_bytes([value[0], value[1]]) & IFF_UP != 0),
        AUTOMATIC => Change::Automatic,
        SIOCSIFADDR => Change::Address(some(address(value)?)),
        SIOCSIFNETMASK => Change::Mask(address(value)?),
        _ => Change::Names(some(address(value)?)),
    };
    change(name, wanted)
}

/// Sets the way to all other networks. There are no other routes to set.
fn set_route(is_new: bool, argp: usize) -> Result<u64, i64> {
    /// The size of `struct rtentry`, and where its parts are.
    const ROUTE: usize = 120;
    const TO: usize = 8;
    const GATEWAY: usize = 24;
    const CARD: usize = 88;

    if !files::user().may_administer() {
        return Err(EPERM);
    }
    let input = uaccess::read_array::<ROUTE>(argp)?;
    let part = |at: usize| input[at..].first_chunk::<16>().ok_or(EINVAL);
    let gateway = some(address(part(GATEWAY)?)?);
    if some(address(part(TO)?)?).is_some() || is_new && gateway.is_none() {
        return Err(EOPNOTSUPP);
    }
    let place = input[CARD..].first_chunk().ok_or(EINVAL)?;
    let name = match usize::from_le_bytes(*place) {
        0 => {
            let mut cards = report::cards().into_iter();
            let fits = |card: &report::Card| {
                card.settings
                    .is_some_and(|settings| match (is_new, gateway) {
                        (true, Some(gateway)) => settings.is_near(gateway),
                        (_, None) => settings.gateway.is_some(),
                        _ => settings.gateway == gateway,
                    })
            };
            let missing = if is_new { ENETUNREACH } else { ESRCH };
            cards.find(fits).ok_or(missing)?.name
        }
        place => read_user_cstr_errno(place)?,
    };
    if is_new {
        return change(name.as_bytes(), Change::Gateway(gateway));
    }
    let mut cards = report::cards().into_iter();
    let card = cards.find(|card| card.name == name).ok_or(ENODEV)?;
    let old = card.settings.and_then(|settings| settings.gateway);
    if gateway.is_some() && gateway != old {
        return Err(ESRCH);
    }
    change(name.as_bytes(), Change::Gateway(None))
}

/// Lists the interfaces that have an address, as many as there is room for.
fn list(argp: usize) -> Result<u64, i64> {
    let head = uaccess::read_array::<16>(argp)?;
    let [a, b, c, d, _, _, _, _, place @ ..] = head;
    let room = i32::from_le_bytes([a, b, c, d]);
    let place = usize::from_le_bytes(place);
    let mut used = 0;
    for interface in Interface::all() {
        let Some([address, ..]) = interface.addresses else {
            continue;
        };
        // Without a place for them, only the size is asked for.
        if place != 0 {
            if usize::try_from(room).map_err(|_| EINVAL)? < used + REQUEST {
                break;
            }
            let mut entry = [0; REQUEST];
            entry[..NAME].copy_from_slice(&interface.named());
            entry[NAME..].copy_from_slice(&internet(address));
            let to = place.checked_add(used).ok_or(EFAULT)?;
            uaccess::write_bytes(to, &entry)?;
        }
        used += REQUEST;
    }
    uaccess::write_bytes(argp, &(used as i32).to_le_bytes())?;
    Ok(0)
}

fn describe(request: u64, argp: usize) -> Result<u64, i64> {
    let input = uaccess::read_array::<REQUEST>(argp)?;
    if request == SIOCGIFNAME {
        let [.., a, b, c, d] = *input.first_chunk::<{ NAME + 4 }>().ok_or(EINVAL)?;
        let index = u32::from_le_bytes([a, b, c, d]);
        let interface = Interface::all().find(|interface| interface.index == index);
        uaccess::write_bytes(argp, &interface.ok_or(ENODEV)?.named())?;
        return Ok(0);
    }
    let name = input[..NAME].split(|byte| *byte == 0).next();
    let interface = Interface::all()
        .find(|interface| Some(interface.name.as_bytes()) == name)
        .ok_or(ENODEV)?;
    let mut answer = [0; ANSWER];
    let mut number = |number: u32| answer[..4].copy_from_slice(&number.to_le_bytes());
    match request {
        // This is a short number, and what follows stays as it was.
        SIOCGIFFLAGS => {
            uaccess::write_bytes(argp + NAME, &interface.flags.to_le_bytes())?;
            return Ok(0);
        }
        SIOCGIFINDEX => number(interface.index),
        SIOCGIFMTU => number(interface.mtu),
        SIOCGIFMETRIC => number(0),
        SIOCGIFHWADDR => {
            answer[..2].copy_from_slice(&interface.hardware.to_le_bytes());
            answer[2..8].copy_from_slice(&interface.mac);
        }
        _ => {
            let [address, mask, everybody] = interface.addresses.ok_or(EADDRNOTAVAIL)?;
            answer = internet(match request {
                SIOCGIFNETMASK => mask,
                SIOCGIFBRDADDR => everybody,
                _ => address,
            });
        }
    }
    uaccess::write_bytes(argp + NAME, &answer)?;
    Ok(0)
}
