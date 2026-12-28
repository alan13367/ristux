//! Messages from the firmware.

use alloc::vec::Vec;

use crate::{Channel, Reader};

/// The firmware runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Alive {
    pub is_ok: bool,
    /// Where the two processors describe their errors.
    pub lower_errors: u32,
    pub upper_errors: u32,
    /// Whether it waits for a file with more about this computer.
    pub waits_for_data: bool,
}

/// What the maker of the computer has written into the chip.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct About {
    pub has_high_band: bool,
    pub knows_countries: bool,
}

/// How a frame was encrypted, in its status.
const ENCRYPTION: u32 = 7 << 8;
const CCMP: u32 = 2 << 8;

/// A frame that was received, with what the radio says about it.
#[derive(Clone, Debug)]
pub struct Received {
    pub channel: Channel,
    /// In dBm.
    pub signal: i8,
    pub status: u32,
    /// The number of the message to which it belongs, if several ones came in one.
    pub part: Option<u8>,
    pub frame: Vec<u8>,
}

impl Alive {
    pub fn parse(message: &[u8]) -> Option<Self> {
        const OK: u16 = 0xcafe;
        let mut reader = Reader::new(message);
        let is_ok = reader.u16()? == OK;
        reader.u16()?;
        // For two radios, and then for the other processor.
        let mut radios = [0; 2];
        for errors in &mut radios {
            reader.bytes(16)?;
            *errors = reader.u32()?;
            reader.bytes(28)?;
        }
        reader.bytes(8)?;
        let upper_errors = reader.u32()?;
        reader.u32()?;
        let numbers: [u8; 12] = reader.array()?;
        Some(Self {
            is_ok,
            lower_errors: radios[0],
            upper_errors,
            waits_for_data: numbers != [0; 12],
        })
    }
}

impl About {
    pub fn parse(message: &[u8]) -> Option<Self> {
        const HIGH_BAND: u32 = 1 << 1;
        let mut reader = Reader::new(message);
        reader.bytes(8)?;
        let features = reader.u32()?;
        reader.bytes(8)?;
        Some(Self {
            has_high_band: features & HIGH_BAND != 0,
            knows_countries: reader.u32()? != 0,
        })
    }
}

/// The country, as its two letters, and the channels that may be used there.
pub fn country(message: &[u8]) -> Option<([u8; 2], Vec<Channel>)> {
    const CHANNELS: [u8; 51] = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 36, 40, 44, 48, 52, 56, 60, 64, 68, 72, 76,
        80, 84, 88, 92, 96, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153,
        157, 161, 165, 169, 173, 177, 181,
    ];
    const ALLOWED: u32 = 1 << 0;

    let mut reader = Reader::new(message);
    let _status = reader.u32()?;
    let name = reader.u16()?.to_be_bytes();
    reader.bytes(10)?;
    let count = reader.u32()? as usize;
    let mut channels = Vec::new();
    for number in CHANNELS.iter().take(count) {
        if reader.u32()? & ALLOWED != 0 {
            channels.push(Channel::new(*number));
        }
    }
    Some((name, channels))
}

impl Received {
    /// Whether the chip has checked and decrypted it with a key.
    pub fn was_decrypted(&self) -> bool {
        const IS_GENUINE: u32 = 1 << 6;
        const WAS_DECRYPTED: u32 = 1 << 11;
        const ALL: u32 = CCMP | IS_GENUINE | WAS_DECRYPTED;
        self.status & (ENCRYPTION | ALL) == ALL
    }

    pub fn parse(message: &[u8]) -> Option<Self> {
        const DESCRIPTION: usize = 64;
        const HAS_PADDING: u8 = 1 << 5;
        const IS_PART: u8 = 1 << 6;
        const IS_WHOLE: u32 = 0b11;

        let (description, rest) = message.split_at_checked(DESCRIPTION)?;
        let mut reader = Reader::new(description);
        let len = usize::from(reader.u16()?);
        let [_, flags, part] = reader.array()?;
        reader.bytes(7)?;
        let status = reader.u32()?;
        // The order, addresses of flows, checksums, and the rate.
        reader.bytes(24)?;
        let [first, second, channel, _] = reader.array()?;
        if status & IS_WHOLE != IS_WHOLE {
            return None;
        }

        let mut frame = Vec::from(rest.get(..len)?);
        if flags & HAS_PADDING != 0 {
            // Two bytes behind the header, so that the contents are aligned.
            let header = header_len(&frame, status)?;
            if header + 2 > frame.len() {
                return None;
            }
            frame.drain(header..header + 2);
        }
        Some(Self {
            channel: Channel::new(channel),
            signal: signal(first, second),
            status,
            part: (flags & IS_PART != 0).then_some(part & 0x7f),
            frame,
        })
    }
}

/// How far the chip has come with a queue: it has sent everything before this entry, or has given
/// up.
pub fn sent_up_to(message: &[u8]) -> Option<usize> {
    const DESCRIPTION: usize = 40;
    let mut reader = Reader::new(message);
    // Several frames at once only exist with a faster way to send, which is not used.
    if reader.u8()? != 1 {
        return None;
    }
    reader.bytes(DESCRIPTION - 1)?;
    let _status = reader.u32()?;
    Some(reader.u32()? as usize)
}

/// How many beacons did not come, one after the other.
pub fn missed_beacons(message: &[u8]) -> Option<u32> {
    let mut reader = Reader::new(message);
    reader.bytes(4)?;
    reader.u32()
}

/// The better one of the two antennas. They say how far below 0 dBm it is, and 0 for nothing.
fn signal(first: u8, second: u8) -> i8 {
    let strength = |loss: u8| if loss == 0 { 128 } else { loss.min(128) };
    (-i16::from(strength(first).min(strength(second)))) as i8
}

/// The length of the header, with the number of the packet if it was encrypted.
fn header_len(frame: &[u8], status: u32) -> Option<usize> {
    let len = crate::frame::header_len(frame)?;
    Some(if status & ENCRYPTION == CCMP { len + 8 } else { len })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Writer;

    #[test]
    fn channels_depend_on_the_country() {
        let writer = Writer::new().u32(0).u16(u16::from_be_bytes(*b"ES")).zeros(10).u32(110);
        // Channels 1, 3, and 36.
        let allowed = |index| u32::from(matches!(index, 0 | 2 | 14));
        let writer = (0..110).fold(writer, |writer, index| writer.u32(allowed(index)));
        let message = writer.finish();
        let (name, channels) = country(&message).unwrap();
        assert_eq!(name, *b"ES");
        assert_eq!(channels, [1, 3, 36].map(Channel::new));
        assert_eq!(country(&message[..100]), None);
    }

    fn received(flags: u8, status: u32, frame: &[u8]) -> Vec<u8> {
        let writer = Writer::new().u16(frame.len() as u16).bytes(&[0, flags, 0]).zeros(7);
        let writer = writer.u32(status).zeros(24).bytes(&[60, 45, 11, 0]);
        writer.up_to(64).bytes(frame).finish()
    }

    #[test]
    fn frames_lose_their_padding() {
        let header = [&[0x08, 0][..], &[7; 22]].concat();
        let message = received(1 << 5, 3, &[&header[..], &[0, 0], b"contents"].concat());
        let received = Received::parse(&message).unwrap();
        assert_eq!((received.channel.number, received.signal), (11, -45));
        assert_eq!(received.frame, [&header[..], b"contents"].concat());
        // It ends inside of the padding.
        let short = self::received(1 << 5, 3, &[&header[..], &[0]].concat());
        assert!(Received::parse(&short).is_none());
    }

    #[test]
    fn progress_is_read() {
        let writer = Writer::new().u8(1).up_to(40).u32(1).u32(77);
        assert_eq!(sent_up_to(&writer.finish()), Some(77));
        assert_eq!(sent_up_to(&[1; 44]), None);
        assert_eq!(missed_beacons(&[0, 0, 0, 0, 9, 0, 0, 0, 1]), Some(9));
    }

    #[test]
    fn only_checked_frames_count_as_decrypted() {
        let frame = [&[0x08, 0x42][..], &[7; 40]].concat();
        let was_decrypted = |status| {
            let received = Received::parse(&received(0, status, &frame)).unwrap();
            received.was_decrypted()
        };
        let all = 3 | 2 << 8 | 1 << 6 | 1 << 11;
        assert!(was_decrypted(all));
        for bit in [6, 9, 11] {
            assert!(!was_decrypted(all & !(1 << bit)), "{bit}");
        }
        assert!(!was_decrypted(all | 1 << 8));
    }

    #[test]
    fn damaged_frames_are_dropped() {
        assert!(Received::parse(&received(0, 1, &[0; 30])).is_none());
        let message = received(0, 3, &[0; 30]);
        assert!(Received::parse(&message[..80]).is_none());
        assert!(Received::parse(&message[..20]).is_none());
        assert!(Received::parse(&message).is_some());
    }

    #[test]
    fn signals_are_below_zero() {
        assert_eq!([signal(0, 0), signal(50, 0), signal(200, 90)], [-128, -50, -90]);
    }

    #[test]
    fn the_first_message_says_where_errors_are() {
        let radio = |at| Writer::new().zeros(16).u32(at).zeros(28).finish();
        let writer = Writer::new().u16(0xcafe).u16(0).bytes(&radio(0x49)).bytes(&radio(0));
        let message = writer.zeros(8).u32(0x88).u32(0).zeros(12).zeros(16).finish();
        let alive = Alive::parse(&message).unwrap();
        assert!(alive.is_ok && !alive.waits_for_data);
        assert_eq!((alive.lower_errors, alive.upper_errors), (0x49, 0x88));
        assert_eq!(Alive::parse(&message[..50]), None);
    }
}
