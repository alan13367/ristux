//! The frames of 802.11.

use alloc::vec::Vec;

use crate::{Channel, Reader, Security, Writer, security};

pub type Address = [u8; 6];

pub const EVERYBODY: Address = [0xff; 6];

/// The first byte of a frame, which says what it is.
pub const PROBE_ANSWER: u8 = 0x50;
pub const BEACON: u8 = 0x80;

/// Kind, time, three addresses, and a number.
const HEADER: usize = 24;

const NAME: u8 = 0;
const USED_CHANNEL: u8 = 3;
const TRAFFIC: u8 = 5;
const PROTECTION: u8 = 48;
const USED_CHANNEL_HT: u8 = 61;
const OF_MAKER: u8 = 221;
const OLD_WPA: [u8; 4] = [0x00, 0x50, 0xf2, 1];

/// The network belongs to an access point, and wants something to be protected.
const HAS_ACCESS_POINT: u16 = 1 << 0;
const IS_PRIVATE: u16 = 1 << 4;

/// What an access point says about itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Network {
    pub address: Address,
    /// Empty if it is hidden.
    pub name: Vec<u8>,
    pub channel: Channel,
    /// In dBm: -30 is next to it, and -90 is hardly there.
    pub signal: i8,
    pub security: Security,
    /// The time between beacons, in units of 1.024 ms.
    pub interval: u16,
    /// All elements as they came, for joining it.
    pub elements: Vec<u8>,
}

/// The length of the header, which depends on what the frame is.
pub fn header_len(frame: &[u8]) -> Option<usize> {
    let &[kind, direction, ..] = frame else {
        return None;
    };
    const KIND: u8 = 0b1100;
    const CONTROL: u8 = 0b0100;
    const DATA: u8 = 0b1000;
    const HAS_PRIORITY: u8 = 1 << 7;
    Some(match kind & KIND {
        // Acknowledgements and permissions to send have only one address.
        CONTROL if matches!(kind >> 4, 0b1100 | 0b1101) => 10,
        CONTROL => 16,
        DATA => {
            let between_access_points = direction & 0b11 == 0b11;
            HEADER
                + if between_access_points { 6 } else { 0 }
                + if kind & HAS_PRIORITY != 0 { 2 } else { 0 }
        }
        _ => HEADER,
    })
}

/// Kind and contents of the elements at the end of a frame. Stops at one that is broken.
pub fn elements(bytes: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut reader = Reader::new(bytes);
    core::iter::from_fn(move || {
        let [kind, len] = reader.array()?;
        Some((kind, reader.bytes(len.into())?))
    })
}

impl Network {
    /// Reads a beacon, or the answer to somebody who searches.
    pub fn parse(frame: &[u8], heard_on: Channel, signal: i8) -> Option<Self> {
        if !matches!(frame.first()?, &BEACON | &PROBE_ANSWER) {
            return None;
        }
        let mut reader = Reader::new(frame);
        let header = reader.bytes(HEADER)?;
        let address: Address = header[16..22].try_into().ok()?;
        let _time = reader.u64()?;
        let interval = reader.u16()?;
        let capabilities = reader.u16()?;
        // Others that have no access point cannot be joined.
        if capabilities & HAS_ACCESS_POINT == 0 {
            return None;
        }

        let mut network = Self {
            address,
            name: Vec::new(),
            channel: heard_on,
            signal,
            security: if capabilities & IS_PRIVATE != 0 {
                Security::Wep
            } else {
                Security::Open
            },
            interval,
            elements: Vec::from(reader.rest()),
        };
        for (kind, contents) in elements(reader.rest()) {
            match (kind, contents) {
                // Some hide their name behind zeros.
                (NAME, name) if name.len() <= 32 && name.iter().any(|byte| *byte != 0) => {
                    network.name = Vec::from(name);
                }
                // Channels of 2.4 GHz overlap, so it can be heard on others, too.
                (USED_CHANNEL, [number]) | (USED_CHANNEL_HT, [number, ..]) => {
                    network.channel = Channel::new(*number);
                }
                (PROTECTION, element) => {
                    network.security = Security::parse(element).unwrap_or(Security::Wep);
                }
                (OF_MAKER, element)
                    if element.starts_with(&OLD_WPA) && network.security == Security::Wep =>
                {
                    network.security = Security::OldWpa;
                }
                _ => {}
            }
        }
        Some(network)
    }

    /// The element that says how it is protected, as it came.
    pub fn protection(&self) -> Option<&[u8]> {
        let mut elements = elements(&self.elements);
        elements.find_map(|(kind, contents)| (kind == PROTECTION).then_some(contents))
    }

    /// After how many beacons those for groups come, if it says so.
    pub fn group_period(&self) -> Option<u8> {
        elements(&self.elements).find_map(|(kind, contents)| match (kind, contents) {
            (TRAFFIC, [_, period, ..]) => Some(*period),
            _ => None,
        })
    }
}

/// What an access point answers to somebody who wants to join, or says at the end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    /// To `ask_to_join`. Everything but the status 0 is a refusal.
    Known { status: u16 },
    /// To `join`, with our number there.
    Joined { status: u16, number: u16 },
    /// We are not part of the network any more.
    End { reason: u16 },
}

impl Answer {
    /// Reads a frame to this computer.
    pub fn parse(frame: &[u8], own: Address) -> Option<Self> {
        const OPEN: u16 = 0;
        const SECOND: u16 = 2;
        const NUMBER: u16 = 0x3fff;

        let mut reader = Reader::new(frame);
        let header = reader.bytes(HEADER)?;
        let is_own = header[4..10] == own;
        // An end can be for everybody.
        let is_group = header[4] & 1 != 0;
        match header[0] {
            KNOW if is_own => {
                let (way, step, status) = (reader.u16()?, reader.u16()?, reader.u16()?);
                ((way, step) == (OPEN, SECOND)).then_some(Self::Known { status })
            }
            JOINED if is_own => {
                let _capabilities = reader.u16()?;
                Some(Self::Joined {
                    status: reader.u16()?,
                    number: reader.u16()? & NUMBER,
                })
            }
            FORGET | LEAVE if is_own || is_group => Some(Self::End {
                reason: reader.u16()?,
            }),
            _ => None,
        }
    }
}

const JOIN: u8 = 0x00;
const JOINED: u8 = 0x10;
const LEAVE: u8 = 0xa0;
const KNOW: u8 = 0xb0;
const FORGET: u8 = 0xc0;

/// The header of a frame that manages a connection. The kernel adds its number.
fn header(kind: u8, own: Address, access_point: Address) -> Writer {
    let writer = Writer::new().u8(kind).zeros(3);
    writer.bytes(&access_point).bytes(&own).bytes(&access_point).u16(0)
}

/// The first step. It proves nothing, and only the old WEP used it for that.
pub fn ask_to_join(own: Address, access_point: Address) -> Vec<u8> {
    header(KNOW, own, access_point).u16(0).u16(1).u16(0).finish()
}

/// The second step, with what this computer can do.
pub fn join(own: Address, network: &Network) -> Vec<u8> {
    const SHORT_PREAMBLES: u16 = 1 << 5;
    const SHORT_TIMES: u16 = 1 << 10;
    /// So many beacons can pass until it listens.
    const PATIENCE: u16 = 10;
    /// In steps of 500 kbit/s. Those with the highest bit are what everybody has to understand.
    const SLOW: [u8; 8] = [0x82, 0x84, 0x8b, 0x96, 12, 18, 24, 36];
    const FAST: [u8; 8] = [0x8c, 18, 0x98, 36, 0xb0, 72, 96, 108];
    const RATES: u8 = 1;
    const MORE_RATES: u8 = 50;

    let is_low = network.channel.band == crate::Band::Low;
    let is_protected = network.security != Security::Open;
    let mut capabilities = HAS_ACCESS_POINT | SHORT_TIMES;
    if is_low {
        capabilities |= SHORT_PREAMBLES;
    }
    if is_protected {
        capabilities |= IS_PRIVATE;
    }
    let writer = header(JOIN, own, network.address).u16(capabilities).u16(PATIENCE);
    let writer = writer.bytes(&element(NAME, &network.name));
    let writer = writer.bytes(&element(RATES, if is_low { &SLOW } else { &FAST }));
    let writer = match is_low {
        true => writer.bytes(&element(MORE_RATES, &[48, 72, 96, 108])),
        false => writer,
    };
    match is_protected {
        true => writer.bytes(&password_element()),
        false => writer,
    }
    .finish()
}

/// Says goodbye.
pub fn leave(own: Address, access_point: Address) -> Vec<u8> {
    const IS_LEAVING: u16 = 3;
    header(FORGET, own, access_point).u16(IS_LEAVING).finish()
}

/// An element with its kind and length.
pub fn element(kind: u8, contents: &[u8]) -> Vec<u8> {
    let len = u8::try_from(contents.len()).expect("an element is short");
    [&[kind, len], contents].concat()
}

/// What to ask for when joining with a password.
pub fn password_element() -> Vec<u8> {
    element(PROTECTION, &security::password_element())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Band, Writer};

    const HOME: Address = [2, 0, 0, 0, 0, 1];

    fn beacon(capabilities: u16, elements: &[&[u8]]) -> Vec<u8> {
        let writer = Writer::new().u8(BEACON).zeros(3).bytes(&EVERYBODY);
        let writer = writer.bytes(&HOME).bytes(&HOME).u16(0);
        let writer = writer.u64(1234).u16(100).u16(capabilities);
        writer.bytes(&elements.concat()).finish()
    }

    #[test]
    fn a_beacon_tells_about_its_network() {
        let elements = [
            element(NAME, b"Caf\xc3\xa9"),
            element(USED_CHANNEL, &[6]),
            element(TRAFFIC, &[0, 3, 0, 0]),
            password_element(),
        ];
        let elements: Vec<&[u8]> = elements.iter().map(Vec::as_slice).collect();
        // Heard on the channel next to it.
        let frame = beacon(HAS_ACCESS_POINT | IS_PRIVATE, &elements);
        let network = Network::parse(&frame, Channel::new(5), -40).unwrap();
        assert_eq!(network.address, HOME);
        assert_eq!(network.name, "Café".as_bytes());
        assert_eq!((network.channel.band, network.channel.number), (Band::Low, 6));
        assert_eq!((network.interval, network.group_period()), (100, Some(3)));
        assert!(network.security.takes_password());
    }

    #[test]
    fn protection_is_never_taken_for_none() {
        let security = |capabilities, elements: &[&[u8]]| {
            let frame = beacon(capabilities, elements);
            Network::parse(&frame, Channel::new(1), -50).unwrap().security
        };
        assert_eq!(security(HAS_ACCESS_POINT, &[]), Security::Open);
        assert_eq!(security(HAS_ACCESS_POINT | IS_PRIVATE, &[]), Security::Wep);
        let old = element(OF_MAKER, &[0x00, 0x50, 0xf2, 1, 1, 0]);
        let private = HAS_ACCESS_POINT | IS_PRIVATE;
        assert_eq!(security(private, &[&old]), Security::OldWpa);
        // Something that is broken or newer.
        let unknown = element(PROTECTION, &[9, 9]);
        assert_eq!(security(HAS_ACCESS_POINT, &[&unknown]), Security::Wep);
    }

    #[test]
    fn hidden_names_are_empty() {
        for name in [&[][..], &[0; 8], &[b'x'; 33]] {
            let frame = beacon(HAS_ACCESS_POINT, &[&element(NAME, name)]);
            let network = Network::parse(&frame, Channel::new(1), -50).unwrap();
            assert!(network.name.is_empty());
        }
    }

    #[test]
    fn frames_can_end_anywhere() {
        let name = element(NAME, b"home");
        let frame = beacon(HAS_ACCESS_POINT, &[&name, &password_element()]);
        for len in 0..frame.len() {
            let _ = Network::parse(&frame[..len], Channel::new(1), -50);
        }
        assert_eq!(Network::parse(&frame[..35], Channel::new(1), -50), None);
    }

    #[test]
    fn joining_has_two_steps() {
        let (own, point) = ([2; 6], [4; 6]);
        let first = ask_to_join(own, point);
        assert_eq!(first[..4], [0xb0, 0, 0, 0]);
        assert_eq!(first[4..22], [point, own, point].concat());
        assert_eq!(first[22..], [0, 0, 0, 0, 1, 0, 0, 0]);

        let mut network = Network {
            address: point,
            name: b"home".to_vec(),
            channel: Channel::new(6),
            signal: -50,
            security: Security::Open,
            interval: 100,
            elements: Vec::new(),
        };
        let kinds = |frame: &[u8]| elements(&frame[28..]).map(|(kind, _)| kind).collect::<Vec<_>>();
        let open = join(own, &network);
        assert_eq!((open[0], kinds(&open)), (0, std::vec![0, 1, 50]));
        assert_eq!(open[24..26], [0x21, 0x04]);
        network.security = Security::Wep;
        network.channel = Channel::new(36);
        let closed = join(own, &network);
        assert_eq!(kinds(&closed), [0, 1, 48]);
        assert_eq!(closed[24..26], [0x11, 0x04]);
    }

    #[test]
    fn answers_are_only_for_this_computer() {
        let own = [2; 6];
        let from_point = |kind: u8, to: Address, contents: &[u8]| {
            let mut frame = header(kind, [4; 6], to).finish();
            frame.extend(contents);
            frame
        };
        let known = from_point(0xb0, own, &[0, 0, 2, 0, 17, 0]);
        assert_eq!(Answer::parse(&known, own), Some(Answer::Known { status: 17 }));
        assert_eq!(Answer::parse(&known, [3; 6]), None);
        // The first step comes from others who want to join.
        assert_eq!(Answer::parse(&from_point(0xb0, own, &[0, 0, 1, 0, 0, 0]), own), None);
        let joined = from_point(0x10, own, &[1, 0, 0, 0, 5, 0xc0]);
        let expected = Answer::Joined {
            status: 0,
            number: 5,
        };
        assert_eq!(Answer::parse(&joined, own), Some(expected));
        let end = from_point(0xc0, EVERYBODY, &[7, 0]);
        assert_eq!(Answer::parse(&end, own), Some(Answer::End { reason: 7 }));
        assert_eq!(Answer::parse(&end[..25], own), None);
    }
}
