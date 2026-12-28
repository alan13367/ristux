//! TCP segments as they are on the wire.

use alloc::vec::Vec;

use crate::{
    address::IpAddr,
    packet::content_checksum,
};

const HEADER: usize = 20;
const PROTOCOL: u8 = 6;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

const OPTION_END: u8 = 0;
const OPTION_NOTHING: u8 = 1;
const OPTION_SIZE: u8 = 2;
const OPTION_SCALE: u8 = 3;
const OPTION_CAN_SELECT: u8 = 4;
const OPTION_SELECTED: u8 = 5;
/// More do not fit.
pub const MAX_SELECTED: usize = 4;

/// A position in the stream of one direction. It wraps around, so that only positions
/// that are less than 2 GiB apart can be compared.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Seq(pub u32);

impl Seq {
    pub fn after(self, count: usize) -> Self {
        Self(self.0.wrapping_add(count as u32))
    }

    pub fn before(self, count: usize) -> Self {
        Self(self.0.wrapping_sub(count as u32))
    }

    /// How far this is behind `other`, or 0 if it is not.
    pub fn since(self, other: Self) -> usize {
        (self.0.wrapping_sub(other.0) as i32).max(0) as usize
    }

    pub fn is_after(self, other: Self) -> bool {
        self.since(other) > 0
    }

    pub fn later(self, other: Self) -> Self {
        if other.is_after(self) { other } else { self }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Segment {
    pub source: u16,
    pub destination: u16,
    pub seq: Seq,
    pub ack: Option<Seq>,
    pub is_syn: bool,
    pub is_fin: bool,
    pub is_reset: bool,
    pub is_push: bool,
    pub window: u16,
    /// The largest payload that the sender wants to get. Only with `is_syn`.
    pub max_size: Option<u16>,
    /// By how many bits the sender's windows are shifted. Only with `is_syn`.
    pub scale: Option<u8>,
    /// Whether the sender understands `selected`. Only with `is_syn`.
    pub can_select: bool,
    /// What has arrived after a gap: where each part starts and ends (RFC 2018). This is only for
    /// the other end. Nobody reads it here, because losses are found without it.
    pub selected: Vec<(Seq, Seq)>,
    pub payload: Vec<u8>,
}

impl Segment {
    pub fn new(source: u16, destination: u16, seq: Seq) -> Self {
        Self {
            source,
            destination,
            seq,
            ack: None,
            is_syn: false,
            is_fin: false,
            is_reset: false,
            is_push: false,
            window: 0,
            max_size: None,
            scale: None,
            can_select: false,
            selected: Vec::new(),
            payload: Vec::new(),
        }
    }

    /// How many positions it takes in the stream.
    pub fn len(&self) -> usize {
        self.payload.len() + usize::from(self.is_syn) + usize::from(self.is_fin)
    }

    /// The answer to a segment that belongs to no connection.
    pub fn refusal(&self) -> Option<Self> {
        if self.is_reset {
            return None;
        }
        let mut reset = Self::new(self.destination, self.source, self.ack.unwrap_or(Seq(0)));
        reset.is_reset = true;
        if self.ack.is_none() {
            reset.ack = Some(self.seq.after(self.len()));
        }
        Some(reset)
    }

    /// Reads a segment. One with a wrong checksum counts as lost.
    pub fn parse(from: IpAddr, to: IpAddr, bytes: &[u8]) -> Option<Self> {
        let (header, _) = bytes.split_first_chunk::<HEADER>()?;
        let start = usize::from(header[12] >> 4) * 4;
        if start < HEADER || bytes.len() < start {
            return None;
        }
        if content_checksum(from, to, PROTOCOL, bytes) != 0 {
            return None;
        }
        let short = |at: usize| u16::from_be_bytes([header[at], header[at + 1]]);
        let long = |at: usize| {
            u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
        };
        let flags = header[13];
        let mut segment = Self {
            ack: (flags & ACK != 0).then(|| Seq(long(8))),
            is_syn: flags & SYN != 0,
            is_fin: flags & FIN != 0,
            is_reset: flags & RST != 0,
            is_push: flags & PSH != 0,
            window: short(14),
            payload: Vec::from(&bytes[start..]),
            ..Self::new(short(0), short(2), Seq(long(4)))
        };
        if segment.is_syn {
            segment.read_options(&bytes[HEADER..start]);
        }
        Some(segment)
    }

    fn read_options(&mut self, mut options: &[u8]) {
        while let [kind, rest @ ..] = options {
            match *kind {
                OPTION_END => return,
                OPTION_NOTHING => {
                    options = rest;
                    continue;
                }
                _ => {}
            }
            let len = rest.first().map_or(0, |len| usize::from(*len));
            // The length includes the kind and itself.
            if len < 2 || len > options.len() {
                return;
            }
            match (*kind, &options[2..len]) {
                (OPTION_SIZE, [high, low]) => {
                    self.max_size = Some(u16::from_be_bytes([*high, *low]));
                }
                (OPTION_SCALE, [scale]) => self.scale = Some((*scale).min(14)),
                (OPTION_CAN_SELECT, []) => self.can_select = true,
                _ => {}
            }
            options = &options[len..];
        }
    }

    pub fn to_bytes(&self, from: IpAddr, to: IpAddr) -> Vec<u8> {
        let mut options = Vec::new();
        if let Some(size) = self.max_size {
            let [high, low] = size.to_be_bytes();
            options.extend_from_slice(&[OPTION_SIZE, 4, high, low]);
        }
        if let Some(scale) = self.scale {
            options.extend_from_slice(&[OPTION_NOTHING, OPTION_SCALE, 3, scale]);
        }
        if self.can_select {
            options.extend_from_slice(&[OPTION_NOTHING, OPTION_NOTHING, OPTION_CAN_SELECT, 2]);
        }
        if !self.selected.is_empty() {
            let len = 2 + 8 * self.selected.len() as u8;
            options.extend_from_slice(&[OPTION_NOTHING, OPTION_NOTHING, OPTION_SELECTED, len]);
            for (start, end) in &self.selected {
                options.extend_from_slice(&start.0.to_be_bytes());
                options.extend_from_slice(&end.0.to_be_bytes());
            }
        }
        let start = HEADER + options.len();
        let flags = [
            (self.is_fin, FIN),
            (self.is_syn, SYN),
            (self.is_reset, RST),
            (self.is_push, PSH),
            (self.ack.is_some(), ACK),
        ];
        let mut bytes = Vec::with_capacity(start + self.payload.len());
        bytes.extend_from_slice(&self.source.to_be_bytes());
        bytes.extend_from_slice(&self.destination.to_be_bytes());
        bytes.extend_from_slice(&self.seq.0.to_be_bytes());
        bytes.extend_from_slice(&self.ack.map_or(0, |ack| ack.0).to_be_bytes());
        bytes.push((start / 4) as u8 * 16);
        bytes.push(
            flags
                .iter()
                .fold(0, |all, (is_set, flag)| all | u8::from(*is_set) * flag),
        );
        bytes.extend_from_slice(&self.window.to_be_bytes());
        // The checksum, and the urgent data that nobody uses.
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&options);
        bytes.extend_from_slice(&self.payload);
        let checksum = content_checksum(from, to, PROTOCOL, &bytes).to_be_bytes();
        bytes[16..18].copy_from_slice(&checksum);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address::Ipv4Addr;

    fn self_test() -> bool {
        let [from, to] = [15, 2].map(|number| IpAddr::V4(Ipv4Addr([10, 0, 2, number])));
        let segment = Segment {
            ack: Some(Seq(7)),
            is_syn: true,
            window: 0x1234,
            max_size: Some(1460),
            scale: Some(3),
            can_select: true,
            payload: Vec::from(*b"odd"),
            ..Segment::new(49152, 80, Seq(u32::MAX))
        };
        let mut bytes = segment.to_bytes(from, to);
        let is_same = Segment::parse(from, to, &bytes).as_ref() == Some(&segment);
        bytes[30] ^= 1;
        let notices = Segment::parse(from, to, &bytes).is_none();
        // Options that are cut off or have no length must not confuse it.
        let survives = [[2, 0, 5, 180], [3, 9, 1, 1], [1, 1, 1, 2]]
            .iter()
            .all(|options| {
                let mut segment = Segment::new(1, 2, Seq(0));
                segment.read_options(options);
                segment.max_size.is_none() && segment.scale.is_none()
            });
        let wraps = Seq(5).since(Seq(u32::MAX)) == 6
            && Seq(u32::MAX).since(Seq(5)) == 0
            && Seq(1).later(Seq(u32::MAX)) == Seq(1);
        let mut answer = Segment::new(1, 2, Seq(0));
        answer.selected = [(Seq(5), Seq(7)); MAX_SELECTED].to_vec();
        let bytes = answer.to_bytes(from, to);
        let tells = bytes.len() == HEADER + 4 + 8 * MAX_SELECTED
            && bytes[HEADER..HEADER + 12] == [1, 1, 5, 34, 0, 0, 0, 5, 0, 0, 0, 7]
            && Segment::parse(from, to, &bytes).is_some_and(|segment| segment.payload.is_empty());
        is_same && notices && survives && wraps && tells
    }

    #[test]
    fn all_is_right() {
        assert!(self_test());
    }
}
