//! What computers with IPv6 say to each other to find neighbors and routers (RFC 4861), and to tell
//! switches which groups they listen to (RFC 3810). All of it are messages of ICMP.

use alloc::vec::Vec;

use super::{
    MacAddr,
    address::{Block, IpAddr, Ipv6Addr},
};

const ROUTER_SOLICITATION: u8 = 133;
const ROUTER_ADVERTISEMENT: u8 = 134;
const NEIGHBOR_SOLICITATION: u8 = 135;
const NEIGHBOR_ADVERTISEMENT: u8 = 136;
const GROUP_QUERY: u8 = 130;
pub const GROUP_REPORT: u8 = 143;

const OPTION_SOURCE: u8 = 1;
const OPTION_TARGET: u8 = 2;
const OPTION_PREFIX: u8 = 3;
const OPTION_MTU: u8 = 5;
const OPTION_ROUTE: u8 = 24;
const OPTION_NAMES: u8 = 25;

/// Such messages must not have passed any router, which this proves.
pub const HOPS: u8 = 255;
/// Most things of a kind in one message. More would be an attack.
const MOST: usize = 16;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Message {
    /// Somebody looks for the hardware address of `target`, and tells the own one.
    Solicitation {
        target: Ipv6Addr,
        mac: Option<MacAddr>,
    },
    /// Somebody has `target`.
    Advertisement {
        target: Ipv6Addr,
        mac: Option<MacAddr>,
        is_router: bool,
        is_answer: bool,
        /// Whether it counts more than what is known.
        overrides: bool,
    },
    Router(RouterMessage),
    /// A switch or router wants to know who listens to which group.
    GroupQuery,
}

/// What a router says about the network, with times in seconds.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RouterMessage {
    pub mac: Option<MacAddr>,
    /// How long it is a way to all other networks, or 0 if it is none.
    pub lifetime: u16,
    pub hops: u8,
    pub mtu: Option<u32>,
    pub prefixes: Vec<Prefix>,
    /// Other networks that it knows a way to, and for how long.
    pub routes: Vec<(Block, u32)>,
    /// Who looks up names, and for how long.
    pub names: Vec<(Ipv6Addr, u32)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Prefix {
    pub block: Block,
    /// Computers with it can be reached without a router.
    pub is_near: bool,
    /// Everybody may make an own address with it.
    pub is_free: bool,
    pub valid: u32,
    pub preferred: u32,
}

/// The kind and value of each option. None if they make no sense.
fn options(mut bytes: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut found = Vec::new();
    while let [kind, len, ..] = bytes {
        let len = usize::from(*len) * 8;
        if len == 0 {
            return None;
        }
        found.push((*kind, bytes.get(2..len)?));
        bytes = &bytes[len..];
    }
    bytes.is_empty().then_some(found)
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..)?.first_chunk()?;
    Some(u32::from_be_bytes(*bytes))
}

impl Message {
    /// Reads a message with its header. None if it is about something else, or broken.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let (header, rest) = bytes.split_first_chunk::<4>()?;
        let mac = |options: &[(u8, &[u8])], wanted| {
            let mut options = options.iter();
            let (_, value) = options.find(|(kind, _)| *kind == wanted)?;
            value.first_chunk().copied().map(MacAddr)
        };
        match (header[0], header[1]) {
            (NEIGHBOR_SOLICITATION | NEIGHBOR_ADVERTISEMENT, 0) => {
                let (start, rest) = rest.split_first_chunk::<20>()?;
                let target = Ipv6Addr(*start[4..].first_chunk()?);
                let options = options(rest)?;
                if target.is_group() || target.outside() != target {
                    return None;
                }
                if header[0] == NEIGHBOR_SOLICITATION {
                    let mac = mac(&options, OPTION_SOURCE);
                    return Some(Self::Solicitation { target, mac });
                }
                Some(Self::Advertisement {
                    target,
                    mac: mac(&options, OPTION_TARGET),
                    is_router: start[0] & 0x80 != 0,
                    is_answer: start[0] & 0x40 != 0,
                    overrides: start[0] & 0x20 != 0,
                })
            }
            (ROUTER_ADVERTISEMENT, 0) => {
                let (start, rest) = rest.split_first_chunk::<12>()?;
                let options = options(rest)?;
                let mut message = RouterMessage {
                    mac: mac(&options, OPTION_SOURCE),
                    hops: start[0],
                    lifetime: u16::from_be_bytes([start[2], start[3]]),
                    ..RouterMessage::default()
                };
                for (kind, value) in options {
                    // A broken one does not make the others wrong.
                    let _ = message.add(kind, value);
                }
                Some(Self::Router(message))
            }
            (GROUP_QUERY, _) => Some(Self::GroupQuery),
            _ => None,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::from([0; 4]);
        let add_mac = |bytes: &mut Vec<u8>, kind, mac: Option<MacAddr>| {
            if let Some(mac) = mac {
                bytes.extend_from_slice(&[kind, 1]);
                bytes.extend_from_slice(&mac.0);
            }
        };
        match self {
            Self::Solicitation { target, mac } => {
                bytes[0] = NEIGHBOR_SOLICITATION;
                bytes.extend_from_slice(&[0; 4]);
                bytes.extend_from_slice(&target.outside().0);
                add_mac(&mut bytes, OPTION_SOURCE, *mac);
            }
            Self::Advertisement {
                target,
                mac,
                is_router,
                is_answer,
                overrides,
            } => {
                bytes[0] = NEIGHBOR_ADVERTISEMENT;
                let flags = [(is_router, 0x80), (is_answer, 0x40), (overrides, 0x20)];
                let flags = flags.map(|(is_set, flag)| if *is_set { flag } else { 0 });
                bytes.extend_from_slice(&[flags[0] | flags[1] | flags[2], 0, 0, 0]);
                bytes.extend_from_slice(&target.outside().0);
                add_mac(&mut bytes, OPTION_TARGET, *mac);
            }
            // This computer is no router.
            Self::Router(_) | Self::GroupQuery => {}
        }
        bytes
    }
}

impl RouterMessage {
    fn add(&mut self, kind: u8, value: &[u8]) -> Option<()> {
        match kind {
            OPTION_MTU => self.mtu = Some(number(value, 2)?),
            OPTION_PREFIX if self.prefixes.len() < MOST => {
                let address = Ipv6Addr(*value.get(14..)?.first_chunk()?);
                self.prefixes.push(Prefix {
                    block: Block::around(IpAddr::V6(address), value[0])?,
                    is_near: value[1] & 0x80 != 0,
                    is_free: value[1] & 0x40 != 0,
                    valid: number(value, 2)?,
                    preferred: number(value, 6)?,
                });
            }
            OPTION_ROUTE if self.routes.len() < MOST => {
                let mut address = [0; 16];
                let prefix = value.get(6..)?;
                address[..prefix.len().min(16)].copy_from_slice(prefix.get(..16).unwrap_or(prefix));
                let block = Block::around(IpAddr::V6(Ipv6Addr(address)), value[0])?;
                self.routes.push((block, number(value, 2)?));
            }
            OPTION_NAMES => {
                let time = number(value, 2)?;
                for address in value.get(6..)?.as_chunks::<16>().0.iter().take(MOST) {
                    self.names.push((Ipv6Addr(*address), time));
                }
            }
            _ => {}
        }
        Some(())
    }
}

/// Asks all routers to say something at once.
pub fn router_solicitation(mac: Option<MacAddr>) -> Vec<u8> {
    let mut bytes = Vec::from([ROUTER_SOLICITATION, 0, 0, 0, 0, 0, 0, 0]);
    if let Some(mac) = mac {
        bytes.extend_from_slice(&[OPTION_SOURCE, 1]);
        bytes.extend_from_slice(&mac.0);
    }
    bytes
}

/// Says which groups this computer listens to, so that switches pass on what is for them.
pub fn group_report(groups: &[Ipv6Addr]) -> Vec<u8> {
    /// Everybody may send to it.
    const EXCLUDES_NOBODY: u8 = 4;
    let [high, low] = (groups.len() as u16).to_be_bytes();
    let mut bytes = Vec::from([GROUP_REPORT, 0, 0, 0, 0, 0, high, low]);
    for group in groups {
        bytes.extend_from_slice(&[EXCLUDES_NOBODY, 0, 0, 0]);
        bytes.extend_from_slice(&group.outside().0);
    }
    bytes
}

/// Where such reports go to: all routers that care about groups.
pub const REPORT_GROUP: Ipv6Addr = Ipv6Addr([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x16]);

#[cfg(test)]
mod tests {
    use super::*;

    fn self_test() -> bool {
        let target = Ipv6Addr([0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3]);
        let mac = Some(MacAddr([2, 0, 0, 0, 0, 9]));
        let messages = [
            Message::Solicitation { target, mac },
            Message::Solicitation { target, mac: None },
            Message::Advertisement {
                target,
                mac,
                is_router: false,
                is_answer: true,
                overrides: true,
            },
        ];
        let is_same = messages
            .iter()
            .all(|message| Message::parse(&message.to_bytes()).as_ref() == Some(message));
        // What a router at home says: a prefix, its own address, and who looks up names.
        let mut bytes = Vec::from([134, 0, 0, 0, 64, 0, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0]);
        bytes.extend_from_slice(&[1, 1, 2, 0, 0, 0, 0, 9, 5, 1, 0, 0, 0, 0, 5, 0xd4]);
        bytes.extend_from_slice(&[3, 4, 64, 0xc0, 0, 0, 14, 16, 0, 0, 7, 8, 0, 0, 0, 0]);
        bytes.extend_from_slice(&target.0);
        bytes.extend_from_slice(&[25, 3, 0, 0, 0, 0, 0, 60]);
        bytes.extend_from_slice(&target.0);
        bytes.extend_from_slice(&[24, 2, 48, 0, 0, 0, 0, 30, 0xfd, 0, 0, 1, 0, 2, 0xff, 0xff]);
        let is_read = matches!(
            Message::parse(&bytes),
            Some(Message::Router(message))
                if message.mac == mac
                    && message.lifetime == 1800
                    && message.mtu == Some(1492)
                    && message.prefixes.len() == 1
                    && message.prefixes[0].is_near
                    && message.prefixes[0].is_free
                    && message.prefixes[0].valid == 3600
                    && message.prefixes[0].preferred == 1800
                    && message.prefixes[0].block.has(IpAddr::V6(target))
                    && message.names == [(target, 60)]
                    && "fd00:1:2::/48".parse() == Ok(message.routes[0].0)
        );
        // Options that are cut off, or have no length, must not confuse it.
        let is_careful = (16..bytes.len()).all(|len| {
            let mut broken = Vec::from(&bytes[..len]);
            let has_all = Message::parse(&broken).is_some();
            // The beginning of one that ends at once.
            broken.extend_from_slice(&[3, 0]);
            let is_refused = len % 8 != 0 || Message::parse(&broken).is_none();
            is_refused && (!has_all || len % 8 == 0)
        });
        is_same && is_read && is_careful
    }

    #[test]
    fn all_is_right() {
        assert!(self_test());
    }
}
