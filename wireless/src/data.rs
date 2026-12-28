//! Packets of the network, as they travel through the air.

use alloc::vec::Vec;

use crate::{
    Reader,
    frame::{Address, header_len},
};

/// Packets that belong to the login (EAPOL).
pub const LOGIN: u16 = 0x888e;

const DATA: u8 = 0x08;
const TO_ACCESS_POINT: u8 = 1 << 0;
const FROM_ACCESS_POINT: u8 = 1 << 1;
const HAS_MORE_PARTS: u8 = 1 << 2;
const IS_REPEATED: u8 = 1 << 3;
const IS_ENCRYPTED: u8 = 1 << 6;
/// What tells how the contents are to be read (LLC and SNAP). The type follows.
const CONTENTS: [u8; 6] = [0xaa, 0xaa, 0x03, 0, 0, 0];

/// The header of a frame to the access point.
pub const HEADER: usize = 24;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Packet {
    pub to: Address,
    pub from: Address,
    pub kind: u16,
    pub contents: Vec<u8>,
}

/// What was received before, to notice what comes again.
#[derive(Clone, Debug, Default)]
pub struct History {
    /// The highest number for each key: for this computer, and those of groups.
    numbers: [u64; 4],
    last: Option<u16>,
}

impl Packet {
    /// The frame to the access point, which passes it on. The number counts the frames.
    pub fn to_air(&self, access_point: Address, number: u16, is_encrypted: bool) -> Vec<u8> {
        let protection = if is_encrypted { IS_ENCRYPTED } else { 0 };
        let mut frame = Vec::with_capacity(HEADER + CONTENTS.len() + 2 + self.contents.len());
        frame.extend([DATA, TO_ACCESS_POINT | protection, 0, 0]);
        for address in [access_point, self.from, self.to] {
            frame.extend(address);
        }
        frame.extend((number << 4).to_le_bytes());
        frame.extend(CONTENTS);
        frame.extend(self.kind.to_be_bytes());
        frame.extend(&self.contents);
        frame
    }
}

impl History {
    /// A new key counts from the beginning.
    pub fn forget_key(&mut self, index: u8) {
        self.numbers[usize::from(index & 3)] = 0;
    }

    /// Reads a frame from the access point. `was_decrypted` says that the chip has checked it with
    /// a key. None if it is something else, or came before, or is not protected although it should.
    pub fn packet(
        &mut self,
        frame: &[u8],
        own: Address,
        access_point: Address,
        was_decrypted: bool,
        must_be_protected: bool,
    ) -> Option<Packet> {
        /// All but the priority.
        const KIND: u8 = 0x7f;
        const GROUP: u8 = 1 << 0;

        let mut reader = Reader::new(frame);
        let [kind, flags, _, _] = reader.array()?;
        let [to, sender, from]: [Address; 3] = [reader.array()?, reader.array()?, reader.array()?];
        let order = reader.u16()?;
        let direction = flags & (TO_ACCESS_POINT | FROM_ACCESS_POINT);
        if kind & KIND != DATA || direction != FROM_ACCESS_POINT || sender != access_point {
            return None;
        }
        // The access point repeats what we send to everybody.
        if from == own || (to != own && to[0] & GROUP == 0) {
            return None;
        }
        // Parts of a packet would need care, because strangers can mix them. Nobody uses them.
        if flags & HAS_MORE_PARTS != 0 || order & 0xf != 0 {
            return None;
        }

        reader = Reader::new(frame.get(header_len(frame)?..)?);
        let is_encrypted = flags & IS_ENCRYPTED != 0;
        let mut seen = None;
        if is_encrypted {
            if !was_decrypted {
                return None;
            }
            let [a, b, _, key, c, d, e, f] = reader.array()?;
            let number = u64::from_le_bytes([a, b, c, d, e, f, 0, 0]);
            let index = usize::from(key >> 6);
            if number <= self.numbers[index] {
                return None;
            }
            seen = Some((index, number));
        }
        if reader.array()? != CONTENTS {
            return None;
        }
        let kind = u16::from_be_bytes(reader.array()?);
        // The login protects itself, and is there before the keys.
        if must_be_protected && !is_encrypted && kind != LOGIN {
            return None;
        }
        if flags & IS_REPEATED != 0 && self.last == Some(order) {
            return None;
        }
        self.last = Some(order);
        if let Some((index, number)) = seen {
            self.numbers[index] = number;
        }
        Some(Packet {
            to,
            from,
            kind,
            contents: Vec::from(reader.rest()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Address = [2, 0, 0, 0, 0, 1];
    const POINT: Address = [2, 0, 0, 0, 0, 2];
    const OTHER: Address = [2, 0, 0, 0, 0, 3];

    fn from_point(
        flags: u8,
        to: Address,
        from: Address,
        order: u16,
        number: Option<u64>,
    ) -> Vec<u8> {
        let mut frame = std::vec![DATA, FROM_ACCESS_POINT | flags, 0, 0];
        for address in [to, POINT, from] {
            frame.extend(address);
        }
        frame.extend((order << 4).to_le_bytes());
        if let Some(number) = number {
            let [a, b, c, d, e, f, ..] = number.to_le_bytes();
            frame.extend([a, b, 0, 0x20, c, d, e, f]);
        }
        frame.extend(CONTENTS);
        frame.extend([0x08, 0x00, 1, 2, 3]);
        frame
    }

    #[test]
    fn packets_are_sent_through_the_access_point() {
        let packet = Packet {
            to: OTHER,
            from: OWN,
            kind: 0x0800,
            contents: std::vec![7; 5],
        };
        let frame = packet.to_air(POINT, 3, true);
        assert_eq!(frame[..4], [0x08, 0x41, 0, 0]);
        assert_eq!(frame[4..22], [POINT, OWN, OTHER].concat());
        assert_eq!(frame[22..], [0x30, 0, 0xaa, 0xaa, 3, 0, 0, 0, 8, 0, 7, 7, 7, 7, 7]);
    }

    #[test]
    fn packets_are_read_once() {
        let mut history = History::default();
        let frame = from_point(IS_ENCRYPTED, OWN, OTHER, 5, Some(0x1_0000));
        let packet = history.packet(&frame, OWN, POINT, true, true).unwrap();
        assert_eq!((packet.to, packet.from, packet.kind), (OWN, OTHER, 0x0800));
        assert_eq!(packet.contents, [1, 2, 3]);
        // Somebody sends it again, or an older one.
        assert_eq!(history.packet(&frame, OWN, POINT, true, true), None);
        let older = from_point(IS_ENCRYPTED, OWN, OTHER, 6, Some(0xffff));
        assert_eq!(history.packet(&older, OWN, POINT, true, true), None);
        let newer = from_point(IS_ENCRYPTED, OWN, OTHER, 6, Some(0x1_0001));
        assert!(history.packet(&newer, OWN, POINT, true, true).is_some());
        history.forget_key(0);
        assert!(history.packet(&older, OWN, POINT, true, true).is_some());
    }

    #[test]
    fn repeated_frames_without_a_key_are_dropped() {
        let mut history = History::default();
        let first = from_point(0, OWN, OTHER, 5, None);
        let again = from_point(IS_REPEATED, OWN, OTHER, 5, None);
        assert!(history.packet(&first, OWN, POINT, false, false).is_some());
        assert!(history.packet(&again, OWN, POINT, false, false).is_none());
        // The first one did not arrive.
        let next = from_point(IS_REPEATED, OWN, OTHER, 6, None);
        assert!(history.packet(&next, OWN, POINT, false, false).is_some());
    }

    #[test]
    fn what_is_not_for_us_or_not_safe_is_dropped() {
        let read = |frame: &[u8], was_decrypted, must_be_protected| {
            History::default().packet(frame, OWN, POINT, was_decrypted, must_be_protected)
        };
        let plain = from_point(0, OWN, OTHER, 1, None);
        assert!(read(&plain, false, false).is_some());
        assert!(read(&plain, false, true).is_none());
        // The chip could not decrypt it.
        assert!(read(&from_point(IS_ENCRYPTED, OWN, OTHER, 1, Some(1)), false, true).is_none());
        assert!(read(&from_point(0, OTHER, OTHER, 1, None), false, false).is_none());
        assert!(read(&from_point(0, [0xff; 6], OWN, 1, None), false, false).is_none());
        assert!(read(&from_point(0, [0xff; 6], OTHER, 1, None), false, false).is_some());
        assert!(read(&from_point(HAS_MORE_PARTS, OWN, OTHER, 1, None), false, false).is_none());
        for end in 0..32 {
            assert!(read(&plain[..end], false, false).is_none());
        }
        // The login comes before there are keys.
        let mut login = plain.clone();
        login[30..32].copy_from_slice(&LOGIN.to_be_bytes());
        assert_eq!(read(&login, false, true).unwrap().kind, LOGIN);
    }
}
