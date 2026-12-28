//! What the kernel and the program that joins networks tell each other, through `/dev/wifi`.
//!
//! The kernel moves frames, and the program decides: it chooses the network, proves that it knows
//! the password, and hands over the keys. So what strangers send is read outside of the kernel.
//!
//! One `write` is one request. Each gets the answer `Done` or `Failed`, in the same order. One
//! `read` is one event.

use alloc::{string::String, vec::Vec};

use crate::{Band, Channel, Reader, Writer, frame::Address, intel::join::Key};

/// Longer ones are neither requests nor events.
pub const LONGEST: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    /// Turns the radio on. `Started` comes before the answer.
    Start,
    Stop,
    /// Listens on all channels, also for a network that hides its name. Ends with `SearchEnd`.
    Search { name: Option<Vec<u8>> },
    /// Stays on the channel of a network, to join it.
    Connect {
        address: Address,
        channel: Channel,
        interval: u16,
        period: u8,
    },
    /// The access point has given this number to us.
    Joined { number: u16, is_protected: bool },
    UseKey(Key),
    /// Other programs can use the network from now on.
    Open,
    /// Sends a frame that manages the connection.
    Send { frame: Vec<u8> },
    /// Sends a part of the login (EAPOL) to the access point.
    SendLogin { contents: Vec<u8> },
    Leave,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Done,
    Failed(String),
    Started {
        address: Address,
        /// Two letters, or `00` for what is allowed everywhere.
        country: [u8; 2],
        channels: Vec<Channel>,
    },
    /// The radio is off, but not because somebody has asked for it.
    Stopped(String),
    /// A frame that manages connections, also from others.
    Frame {
        channel: Channel,
        signal: i8,
        bytes: Vec<u8>,
    },
    Login { contents: Vec<u8> },
    SearchEnd,
    /// So many beacons in a row did not come.
    Silence { beacons: u32 },
}

impl Request {
    pub fn to_bytes(&self) -> Vec<u8> {
        let writer = Writer::new();
        match self {
            Self::Start => writer.u8(0),
            Self::Stop => writer.u8(1),
            Self::Search { name: None } => writer.u8(2),
            Self::Search { name: Some(name) } => writer.u8(3).bytes(name),
            Self::Connect {
                address,
                channel,
                interval,
                period,
            } => channel_to(writer.u8(4).bytes(address), *channel).u16(*interval).u8(*period),
            Self::Joined {
                number,
                is_protected,
            } => writer.u8(5).u16(*number).u8((*is_protected).into()),
            Self::UseKey(key) => {
                writer.u8(6).u8(key.index).u8(key.is_group.into()).bytes(&key.bytes)
            }
            Self::Open => writer.u8(7),
            Self::Send { frame } => writer.u8(8).bytes(frame),
            Self::SendLogin { contents } => writer.u8(9).bytes(contents),
            Self::Leave => writer.u8(10),
        }
        .finish()
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(bytes);
        let request = match reader.u8()? {
            0 => Self::Start,
            1 => Self::Stop,
            2 => Self::Search { name: None },
            3 => {
                let name = rest(&mut reader);
                if name.len() > 32 {
                    return None;
                }
                Self::Search { name: Some(name) }
            }
            4 => Self::Connect {
                address: reader.array()?,
                channel: channel_from(&mut reader)?,
                interval: reader.u16()?,
                period: reader.u8()?,
            },
            5 => Self::Joined {
                number: reader.u16()?,
                is_protected: flag(&mut reader)?,
            },
            6 => Self::UseKey(Key {
                index: reader.u8().filter(|index| *index < 4)?,
                is_group: flag(&mut reader)?,
                bytes: reader.array()?,
            }),
            7 => Self::Open,
            8 => Self::Send {
                frame: rest(&mut reader),
            },
            9 => Self::SendLogin {
                contents: rest(&mut reader),
            },
            10 => Self::Leave,
            _ => return None,
        };
        reader.is_empty().then_some(request)
    }
}

impl Event {
    pub fn to_bytes(&self) -> Vec<u8> {
        let writer = Writer::new();
        match self {
            Self::Done => writer.u8(0),
            Self::Failed(reason) => writer.u8(1).bytes(reason.as_bytes()),
            Self::Started {
                address,
                country,
                channels,
            } => {
                let writer = writer.u8(2).bytes(address).bytes(country);
                channels.iter().fold(writer, |writer, it| channel_to(writer, *it))
            }
            Self::Stopped(reason) => writer.u8(3).bytes(reason.as_bytes()),
            Self::Frame {
                channel,
                signal,
                bytes,
            } => channel_to(writer.u8(4), *channel).u8(*signal as u8).bytes(bytes),
            Self::Login { contents } => writer.u8(5).bytes(contents),
            Self::SearchEnd => writer.u8(6),
            Self::Silence { beacons } => writer.u8(7).u32(*beacons),
        }
        .finish()
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let text = |reader: &mut Reader| String::from_utf8(rest(reader)).ok();
        let mut reader = Reader::new(bytes);
        let event = match reader.u8()? {
            0 => Self::Done,
            1 => Self::Failed(text(&mut reader)?),
            2 => {
                let (address, country) = (reader.array()?, reader.array()?);
                let mut channels = Vec::new();
                while !reader.is_empty() {
                    channels.push(channel_from(&mut reader)?);
                }
                Self::Started {
                    address,
                    country,
                    channels,
                }
            }
            3 => Self::Stopped(text(&mut reader)?),
            4 => Self::Frame {
                channel: channel_from(&mut reader)?,
                signal: reader.u8()? as i8,
                bytes: rest(&mut reader),
            },
            5 => Self::Login {
                contents: rest(&mut reader),
            },
            6 => Self::SearchEnd,
            7 => Self::Silence {
                beacons: reader.u32()?,
            },
            _ => return None,
        };
        reader.is_empty().then_some(event)
    }
}

fn channel_to(writer: Writer, channel: Channel) -> Writer {
    writer.u8((channel.band == Band::High).into()).u8(channel.number)
}

fn channel_from(reader: &mut Reader) -> Option<Channel> {
    let is_high = flag(reader)?;
    let channel = Channel::new(reader.u8()?);
    ((channel.band == Band::High) == is_high).then_some(channel)
}

fn flag(reader: &mut Reader) -> Option<bool> {
    match reader.u8()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Everything that is left.
fn rest(reader: &mut Reader) -> Vec<u8> {
    let bytes = reader.rest();
    *reader = Reader::new(&[]);
    Vec::from(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_arrive_as_they_were() {
        let requests = [
            Request::Start,
            Request::Stop,
            Request::Search { name: None },
            Request::Search {
                name: Some(b"cafe".to_vec()),
            },
            Request::Connect {
                address: [1, 2, 3, 4, 5, 6],
                channel: Channel::new(36),
                interval: 100,
                period: 2,
            },
            Request::Joined {
                number: 9,
                is_protected: true,
            },
            Request::UseKey(Key {
                index: 2,
                is_group: true,
                bytes: [8; 16],
            }),
            Request::Open,
            Request::Send {
                frame: std::vec![1; 40],
            },
            Request::SendLogin {
                contents: std::vec![],
            },
            Request::Leave,
        ];
        for request in requests {
            let bytes = request.to_bytes();
            assert_eq!(Request::parse(&bytes), Some(request.clone()));
            // Something behind it is a mistake, unless it has any length.
            let is_open = matches!(bytes[0], 3 | 8 | 9);
            assert_eq!(Request::parse(&[&bytes[..], &[1]].concat()).is_some(), is_open);
        }
        for broken in [&[][..], &[4, 1, 2], &[6, 4, 0], &[5, 1, 0, 2], &[11]] {
            assert_eq!(Request::parse(broken), None);
        }
    }

    #[test]
    fn events_arrive_as_they_were() {
        let events = [
            Event::Done,
            Event::Failed("no".into()),
            Event::Started {
                address: [6; 6],
                country: *b"ES",
                channels: [1, 13, 36, 165].map(Channel::new).to_vec(),
            },
            Event::Stopped("too hot".into()),
            Event::Frame {
                channel: Channel::new(6),
                signal: -70,
                bytes: std::vec![0x80; 30],
            },
            Event::Login {
                contents: std::vec![2, 3],
            },
            Event::SearchEnd,
            Event::Silence { beacons: 300 },
        ];
        for event in events {
            assert_eq!(Event::parse(&event.to_bytes()), Some(event));
        }
        assert_eq!(Event::parse(&[1, 0xff]), None);
        assert_eq!(Event::parse(&[7, 1]), None);
    }
}
