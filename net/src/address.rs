//! Addresses of the internet, of both kinds, and their texts.

use core::{fmt, str::FromStr};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    pub const NONE: Self = Self([0; 4]);
    pub const LOOPBACK: Self = Self([127, 0, 0, 1]);
    pub const BROADCAST: Self = Self([255; 4]);

    pub fn is_loopback(self) -> bool {
        self.0[0] == 127
    }

    /// Whether it can belong to one computer in a network.
    pub fn is_for_one(self) -> bool {
        const FIRST_GROUP: u8 = 224;
        !self.is_loopback() && self.0[0] != 0 && self.0[0] < FIRST_GROUP
    }

    pub fn is_group(self) -> bool {
        self.0[0] & 0xf0 == 224
    }

    /// The length of the network part that an address had before there were masks.
    pub fn usual_prefix(self) -> u8 {
        match self.0[0] {
            0..128 => 8,
            128..192 => 16,
            _ => 24,
        }
    }

    pub fn is_unspecified(self) -> bool {
        self == Self::NONE
    }

    pub fn is_broadcast(self) -> bool {
        self == Self::BROADCAST
    }
}

impl fmt::Display for Ipv4Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

impl FromStr for Ipv4Addr {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let mut parts = text.split('.').map(|part| {
            let is_number = matches!(part.len(), 1..=3) && part.bytes().all(|b| b.is_ascii_digit());
            part.parse().ok().filter(|_| is_number)
        });
        let mut next = || parts.next().flatten().ok_or(());
        let address = Self([next()?, next()?, next()?, next()?]);
        parts.next().is_none().then_some(address).ok_or(())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Ipv6Addr(pub [u8; 16]);

impl Ipv6Addr {
    pub const NONE: Self = Self([0; 16]);
    pub const LOOPBACK: Self = Self([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    /// All computers of a network, and all routers.
    pub const ALL_NODES: Self = Self([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    pub const ALL_ROUTERS: Self = Self([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);

    pub fn is_unspecified(self) -> bool {
        self == Self::NONE
    }

    pub fn is_loopback(self) -> bool {
        self == Self::LOOPBACK
    }

    pub fn is_group(self) -> bool {
        self.0[0] == 0xff
    }

    /// Whether it only means something on one network, `fe80::/10`.
    pub fn is_link_local(self) -> bool {
        self.0[0] == 0xfe && self.0[1] & 0xc0 == 0x80
    }

    /// Whether the same address can be on each network that this computer is in. In the kernel,
    /// such an address also has the number of the card, in two bytes that are always zero
    /// elsewhere. So everything that compares addresses tells them apart.
    fn is_near_only(self) -> bool {
        const THIS_COMPUTER: u8 = 1;
        const THIS_NETWORK: u8 = 2;
        self.is_link_local()
            || self.is_group() && matches!(self.0[1] & 0xf, THIS_COMPUTER | THIS_NETWORK)
    }

    /// The number of the card, or 0 if the address needs none or does not say.
    pub fn card(self) -> u16 {
        match self.is_near_only() {
            true => u16::from_be_bytes([self.0[2], self.0[3]]),
            false => 0,
        }
    }

    /// The same address on the network of a card, for one that comes from outside.
    pub fn on_card(mut self, number: u16) -> Self {
        if self.is_near_only() {
            self.0[2..4].copy_from_slice(&number.to_be_bytes());
        }
        self
    }

    /// Whether it needs the number of a card, but has none.
    pub fn lacks_card(self) -> bool {
        self.is_near_only() && self.card() == 0
    }

    /// As others know it.
    pub fn outside(self) -> Self {
        self.on_card(0)
    }

    /// Whether it can belong to one computer in a network.
    pub fn is_for_one(self) -> bool {
        !self.is_unspecified() && !self.is_loopback() && !self.is_group() && self.mapped().is_none()
    }

    /// The group that asks for the hardware address of this one goes to.
    pub fn solicited_group(self) -> Self {
        let mut group = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0, 0, 0];
        group[13..].copy_from_slice(&self.0[13..]);
        Self(group)
    }

    /// The other kind of address in one like `::ffff:10.0.2.15`, with which programs that only
    /// know IPv6 also reach IPv4.
    pub fn mapped(self) -> Option<Ipv4Addr> {
        match self.0 {
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d] => Some(Ipv4Addr([a, b, c, d])),
            _ => None,
        }
    }
}

impl From<Ipv4Addr> for Ipv6Addr {
    fn from(ip: Ipv4Addr) -> Self {
        let [a, b, c, d] = ip.0;
        Self([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, a, b, c, d])
    }
}

/// As RFC 5952 wants it: the longest row of zeros becomes `::`.
impl fmt::Display for Ipv6Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ip) = self.mapped() {
            return write!(f, "::ffff:{ip}");
        }
        let outside = self.outside();
        let (words, _) = outside.0.as_chunks::<2>();
        let words: [u16; 8] = core::array::from_fn(|index| u16::from_be_bytes(words[index]));
        let (mut start, mut len) = (0, 0);
        for first in 0..8 {
            let zeros = words[first..].iter().take_while(|word| **word == 0).count();
            if zeros > len && zeros > 1 {
                (start, len) = (first, zeros);
            }
        }
        for (index, word) in words.iter().enumerate() {
            if index == start && len > 0 {
                f.write_str("::")?;
            }
            if (start..start + len).contains(&index) {
                continue;
            }
            let is_first = index == 0 || index == start + len && len > 0;
            write!(f, "{}{word:x}", if is_first { "" } else { ":" })?;
        }
        Ok(())
    }
}

impl FromStr for Ipv6Addr {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        /// Reads words into the start of an address. Returns how many bytes there were.
        fn read(text: &str, bytes: &mut [u8; 16]) -> Result<usize, ()> {
            let mut len = 0;
            if text.is_empty() {
                return Ok(0);
            }
            let mut parts = text.split(':').peekable();
            while let Some(part) = parts.next() {
                if part.contains('.') && parts.peek().is_none() {
                    let ip: Ipv4Addr = part.parse()?;
                    bytes
                        .get_mut(len..len + 4)
                        .ok_or(())?
                        .copy_from_slice(&ip.0);
                    len += 4;
                    continue;
                }
                let is_word =
                    matches!(part.len(), 1..=4) && part.bytes().all(|b| b.is_ascii_hexdigit());
                let word = u16::from_str_radix(part, 16).map_err(|_| ())?;
                let place = bytes.get_mut(len..len + 2).filter(|_| is_word).ok_or(())?;
                place.copy_from_slice(&word.to_be_bytes());
                len += 2;
            }
            Ok(len)
        }
        let mut address = [0; 16];
        let Some((before, after)) = text.split_once("::") else {
            let is_whole = read(text, &mut address)? == 16;
            return is_whole.then_some(Self(address)).ok_or(());
        };
        let mut end = [0; 16];
        let (first, last) = (read(before, &mut address)?, read(after, &mut end)?);
        if first + last > 14 {
            return Err(());
        }
        address[16 - last..].copy_from_slice(&end[..last]);
        Ok(Self(address))
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum IpAddr {
    V4(Ipv4Addr),
    V6(Ipv6Addr),
}

impl IpAddr {
    pub fn is_v6(self) -> bool {
        matches!(self, Self::V6(_))
    }

    /// As programs with sockets for IPv6 see it.
    pub fn mapped(self) -> Ipv6Addr {
        match self {
            Self::V4(ip) => ip.into(),
            Self::V6(ip) => ip,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::V4(ip) => &ip.0,
            Self::V6(ip) => &ip.0,
        }
    }

    pub fn is_unspecified(self) -> bool {
        match self {
            Self::V4(ip) => ip.is_unspecified(),
            Self::V6(ip) => ip.is_unspecified(),
        }
    }

    pub fn is_loopback(self) -> bool {
        match self {
            Self::V4(ip) => ip.is_loopback(),
            Self::V6(ip) => ip.is_loopback(),
        }
    }

    pub fn is_for_one(self) -> bool {
        match self {
            Self::V4(ip) => ip.is_for_one(),
            Self::V6(ip) => ip.is_for_one(),
        }
    }

    /// Whether everybody on a network hears it.
    pub fn is_broadcast(self) -> bool {
        matches!(self, Self::V4(Ipv4Addr::BROADCAST))
    }

    pub fn is_link_local(self) -> bool {
        matches!(self, Self::V6(ip) if ip.is_link_local())
    }

    pub fn is_group(self) -> bool {
        match self {
            Self::V4(ip) => ip.is_group(),
            Self::V6(ip) => ip.is_group(),
        }
    }

    pub fn on_card(self, number: u16) -> Self {
        match self {
            Self::V4(_) => self,
            Self::V6(ip) => Self::V6(ip.on_card(number)),
        }
    }

    /// The number of the card that it belongs to, if it says so.
    pub fn card(self) -> Option<u16> {
        match self {
            Self::V4(_) => None,
            Self::V6(ip) => Some(ip.card()).filter(|number| *number != 0),
        }
    }

    pub fn outside(self) -> Self {
        self.on_card(0)
    }

    /// How many bits are the same at the start of two addresses.
    pub fn common_bits(self, other: Self) -> u8 {
        let mut count = 0;
        for (a, b) in self.bytes().iter().zip(other.bytes()) {
            let same = (a ^ b).leading_zeros() as u8;
            count += same;
            if same < 8 {
                break;
            }
        }
        count
    }

    /// This computer, in the same kind of address.
    pub fn loopback(self) -> Self {
        match self {
            Self::V4(_) => Self::V4(Ipv4Addr::LOOPBACK),
            Self::V6(_) => Self::V6(Ipv6Addr::LOOPBACK),
        }
    }

    /// All addresses of the same kind.
    pub fn none(self) -> Self {
        match self {
            Self::V4(_) => Self::V4(Ipv4Addr::NONE),
            Self::V6(_) => Self::V6(Ipv6Addr::NONE),
        }
    }

    /// The bits of an address, from the first one on.
    pub const fn bits(self) -> u8 {
        match self {
            Self::V4(_) => 32,
            Self::V6(_) => 128,
        }
    }
}

impl From<Ipv4Addr> for IpAddr {
    fn from(ip: Ipv4Addr) -> Self {
        Self::V4(ip)
    }
}

impl From<Ipv6Addr> for IpAddr {
    fn from(ip: Ipv6Addr) -> Self {
        Self::V6(ip)
    }
}

impl fmt::Display for IpAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4(ip) => ip.fmt(f),
            Self::V6(ip) => ip.fmt(f),
        }
    }
}

impl FromStr for IpAddr {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        match text.contains(':') {
            true => text.parse().map(Self::V6),
            false => text.parse().map(Self::V4),
        }
    }
}

/// All addresses that begin with the same bits, such as `10.0.2.0/24`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Block {
    pub address: IpAddr,
    pub prefix: u8,
}

impl Block {
    /// The block that an address is in. None if it does not have as many bits.
    pub fn around(address: IpAddr, prefix: u8) -> Option<Self> {
        if prefix > address.bits() {
            return None;
        }
        let cut = |bytes: &mut [u8]| {
            for (index, byte) in bytes.iter_mut().enumerate() {
                let kept = usize::from(prefix).saturating_sub(index * 8).min(8);
                *byte &= !(0xff_u16 >> kept) as u8;
            }
        };
        let mut address = address;
        match &mut address {
            IpAddr::V4(ip) => cut(&mut ip.0),
            IpAddr::V6(ip) => cut(&mut ip.0),
        }
        Some(Self { address, prefix })
    }

    pub fn has(self, address: IpAddr) -> bool {
        let same_kind = self.address.is_v6() == address.is_v6();
        same_kind && Self::around(address, self.prefix) == Some(self)
    }
}

impl fmt::Display for Block {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

impl FromStr for Block {
    type Err = ();

    /// One address is a block, too.
    fn from_str(text: &str) -> Result<Self, ()> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address.parse()?;
        let prefix = match prefix {
            Some(prefix) if prefix.bytes().all(|byte| byte.is_ascii_digit()) => {
                prefix.parse().map_err(|_| ())?
            }
            Some(_) => return Err(()),
            None => address.bits(),
        };
        Self::around(address, prefix).ok_or(())
    }
}

/// The mask of IPv4 with as many ones.
pub fn mask(prefix: u8) -> Ipv4Addr {
    let bits = u32::MAX.checked_shl(32 - u32::from(prefix.min(32)));
    Ipv4Addr(bits.unwrap_or(0).to_be_bytes())
}

/// How many ones a mask has, if they are all at the start.
pub fn prefix_of(mask: Ipv4Addr) -> Option<u8> {
    let bits = u32::from_be_bytes(mask.0);
    (bits.leading_ones() == bits.count_ones()).then_some(bits.count_ones() as u8)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SocketAddress {
    pub ip: IpAddr,
    pub port: u16,
}

impl SocketAddress {
    /// All addresses of this computer, and no port yet.
    pub const NONE: Self = Self {
        ip: IpAddr::V4(Ipv4Addr::NONE),
        port: 0,
    };
    pub const NONE_V6: Self = Self {
        ip: IpAddr::V6(Ipv6Addr::NONE),
        port: 0,
    };

    pub fn new(ip: impl Into<IpAddr>, port: u16) -> Self {
        let ip = ip.into();
        Self { ip, port }
    }
}

/// What a socket is for. `::` is also for IPv4, unless a program does not want that.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Place {
    pub address: SocketAddress,
    pub is_v6_only: bool,
}

impl Place {
    fn has_kind(self, is_v6: bool) -> bool {
        match self.address.ip {
            IpAddr::V4(_) => !is_v6,
            IpAddr::V6(ip) => is_v6 || ip.is_unspecified() && !self.is_v6_only,
        }
    }

    /// Whether packets to an address are for it.
    pub fn has(self, to: SocketAddress) -> bool {
        self.address.port == to.port
            && match self.address.ip.is_unspecified() {
                true => self.has_kind(to.ip.is_v6()),
                false => self.address.ip == to.ip,
            }
    }

    /// Whether packets could be for both.
    pub fn overlaps(self, other: Self) -> bool {
        let both = |is_v6| self.has_kind(is_v6) && other.has_kind(is_v6);
        match (
            self.address.ip.is_unspecified(),
            other.address.ip.is_unspecified(),
        ) {
            (true, true) => self.address.port == other.address.port && (both(false) || both(true)),
            (_, false) => self.has(other.address),
            (false, true) => other.has(self.address),
        }
    }
}

impl fmt::Display for SocketAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ip {
            IpAddr::V4(ip) => write!(f, "{ip}:{}", self.port),
            IpAddr::V6(ip) => write!(f, "[{ip}]:{}", self.port),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Texts of addresses, there and back.
    fn self_test() -> bool {
        let same = [
            "::",
            "::1",
            "1::",
            "fe80::5054:ff:fe12:3456",
            "2001:db8::1:0:0:1",
            "2001:db8:0:1:1:1:1:1",
            "::ffff:10.0.2.15",
            "10.0.2.15",
        ];
        let others = [
            ("2001:DB8:0:0:0:0:0:1", "2001:db8::1"),
            ("64:ff9b::1.2.3.4", "64:ff9b::102:304"),
            ("1:2:3:4:5:6:7::", "1:2:3:4:5:6:7:0"),
        ];
        let wrong = [
            "",
            ":",
            ":::",
            "1::2::3",
            "1:2:3",
            "1:2:3:4:5:6:7:8:9",
            "12345::",
            "g::",
            "1.2.3",
            "1.2.3.4.5",
            "256.1.1.1",
            "+1.2.3.4",
            "::1.2.3",
            "1:2:3:4:5:6:7:1.2.3.4",
            "::1%1",
        ];
        let shown = |text: &str| text.parse::<IpAddr>().map(|ip| alloc::format!("{ip}"));
        let blocks = [
            ("10.1.2.3/8", "10.0.0.0/8"),
            ("10.1.2.3", "10.1.2.3/32"),
            ("2001:db8:ffff::/33", "2001:db8:8000::/33"),
            ("::1/0", "::/0"),
        ];
        let block = |text: &str| text.parse::<Block>();
        same.into_iter()
            .map(|text| (text, text))
            .chain(others)
            .all(|(text, expected)| shown(text).as_deref() == Ok(expected))
            && wrong.into_iter().all(|text| shown(text).is_err())
            && blocks.into_iter().all(|(text, expected)| {
                block(text)
                    .map(|block| alloc::format!("{block}"))
                    .as_deref()
                    == Ok(expected)
            })
            && ["10.0.0.0/33", "::/129", "10.0.0.0/", "::/+1"]
                .into_iter()
                .all(|text| block(text).is_err())
            && block("10.0.0.0/8").is_ok_and(|block| {
                let has = |text: &str| text.parse().is_ok_and(|ip| block.has(ip));
                has("10.255.0.1") && !has("11.0.0.1") && !has("::ffff:10.0.0.1")
            })
            && [0, 8, 24, 31, 32]
                .into_iter()
                .all(|bits| prefix_of(mask(bits)) == Some(bits))
            && prefix_of(Ipv4Addr([255, 0, 255, 0])).is_none()
            && cards_in_addresses()
            && places()
    }

    fn cards_in_addresses() -> bool {
        let parse = |text: &str| text.parse().unwrap_or(Ipv6Addr::NONE);
        let near = parse("fe80::5").on_card(3);
        near.card() == 3
            && near != parse("fe80::5")
            && near.outside() == parse("fe80::5")
            && alloc::format!("{near}") == "fe80::5"
            && Ipv6Addr::ALL_NODES.on_card(2).card() == 2
            && parse("fe80::5").lacks_card()
            && parse("2001:db8::5").on_card(3) == parse("2001:db8::5")
            && IpAddr::V6(parse("2001:db8::")).common_bits(IpAddr::V6(parse("2001:db8:8000::"))) == 32
    }

    fn places() -> bool {
        let place = |text: &str, port, is_v6_only| Place {
            address: SocketAddress::new(text.parse().unwrap_or(IpAddr::V4(Ipv4Addr::NONE)), port),
            is_v6_only,
        };
        let all = place("::", 80, false);
        let v6 = place("::", 80, true);
        let v4 = place("0.0.0.0", 80, false);
        let one = place("10.0.0.1", 80, false);
        all.overlaps(v4)
            && v4.overlaps(all)
            && all.overlaps(v6)
            && !v6.overlaps(v4)
            && !v4.overlaps(v6)
            && all.overlaps(one)
            && one.overlaps(all)
            && !one.overlaps(v6)
            && v6.has(place("::1", 80, false).address)
            && !v4.has(place("::1", 80, false).address)
            && !all.has(place("::1", 81, false).address)
    }

    #[test]
    fn all_is_right() {
        assert!(self_test());
    }
}
