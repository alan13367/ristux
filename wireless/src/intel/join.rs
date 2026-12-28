//! Commands for one network that the computer joins.
//!
//! The firmware wants to know four things, one after the other: the channel, the network, that both
//! belong together, and the access point. Each has the number 0, because there is only one.

use super::command::{BASIC, Command, DATA, band_number};
use crate::{Channel, Writer, frame::Address};

/// More settings for the network, such as how long nobody else may use the antennas.
const NETWORK: u8 = 3;

const ADD: u32 = 1;
const MODIFY: u32 = 2;
const REMOVE: u32 = 3;
const NOTHING: u32 = u32::MAX;

/// The entries in a queue for frames, which has to be a power of two.
pub const FRAMES: usize = 256;

/// The network, as it was found, and what the access point has said since.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Target {
    pub address: Address,
    pub channel: Channel,
    /// Between two beacons, in units of 1.024 ms.
    pub interval: u16,
    /// Frames for everybody come after this many beacons.
    pub period: u8,
    /// Our number there, once we have joined.
    pub number: Option<u16>,
}

/// Something that encrypts frames.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Key {
    /// The key for frames to everybody has a number from 1 to 3, and the own one has 0.
    pub index: u8,
    pub is_group: bool,
    pub bytes: [u8; 16],
}

impl Command {
    /// Uses the channel, with one antenna to receive. `is_new` is false to change it.
    pub fn use_channel(channel: Channel, is_new: bool) -> Self {
        let action = if is_new { ADD } else { MODIFY };
        channel_command(channel, action)
    }

    pub fn leave_channel(channel: Channel) -> Self {
        channel_command(channel, REMOVE)
    }

    /// Which antennas receive on the channel.
    pub fn choose_receivers(antennas: u32) -> Self {
        const COUNT: u32 = 1 << 10 | 1 << 12;
        let data = Writer::new().u32(0).u32(antennas << 1 | COUNT);
        // Nothing that saves power by using fewer of them.
        Self::new(DATA, 0x08, data.zeros(4 + 16 + 4))
    }

    pub fn add_network(own: Address, target: &Target) -> Self {
        network_command(own, target, ADD)
    }

    pub fn change_network(own: Address, target: &Target) -> Self {
        network_command(own, target, MODIFY)
    }

    pub fn remove_network(own: Address, target: &Target) -> Self {
        network_command(own, target, REMOVE)
    }

    /// The network is on the channel from now on.
    pub fn connect_channel() -> Self {
        channel_of_network(ADD)
    }

    pub fn disconnect_channel() -> Self {
        channel_of_network(REMOVE)
    }

    pub fn add_access_point(target: &Target) -> Self {
        access_point(target, false)
    }

    pub fn change_access_point(target: &Target) -> Self {
        access_point(target, true)
    }

    pub fn remove_access_point() -> Self {
        Self::new(BASIC, 0x19, Writer::new().u32(0))
    }

    /// Makes a queue for frames to the access point. The answer has its number, see `queue_number`.
    pub fn add_queue(entries: u64, lengths: u64) -> Self {
        /// Frames without a priority, also those that manage the connection.
        const USUAL: u8 = 15;
        let size = FRAMES.ilog2() - 3;
        let data = Writer::new().u32(0).u32(1).u8(USUAL).zeros(3).u32(0);
        Self::new(DATA, 0x17, data.u32(size).u64(lengths).u64(entries))
    }

    /// Gives up the frames that are not sent yet. No new ones may come.
    pub fn forget_frames() -> Self {
        const OF_ALL_KINDS: u16 = 0xffff;
        Self::new(BASIC, 0x1e, Writer::new().u32(0).u16(OF_ALL_KINDS).u16(0))
    }

    pub fn remove_queue() -> Self {
        const REMOVE_QUEUE: u32 = 1;
        let data = Writer::new().u32(REMOVE_QUEUE).u32(1).u32(15);
        Self::new(DATA, 0x17, data.up_to(36))
    }

    /// Stays on the channel for this many units of 1.024 ms, until the network is joined.
    pub fn stay_on_channel(duration: u32) -> Self {
        const JOINING: u32 = 0;
        let data = Writer::new().u32(0).u32(ADD).u32(JOINING).u32(duration);
        Self::new(NETWORK, 0x05, data.zeros(8))
    }

    /// Ends the time on the channel. The firmware crashes when its network goes away before that.
    pub fn end_stay() -> Self {
        Self::new(NETWORK, 0x05, Writer::new().u32(0).u32(REMOVE).zeros(16))
    }

    /// The memory for frames that arrive works all the time.
    pub fn receive_all_the_time() -> Self {
        const ALWAYS: u32 = 1;
        const LEVEL: u32 = 4096;
        const LONG: u32 = 1_000_000;
        /// For how long frames wait there, in microseconds: for one computer, together with others,
        /// for several, answers, and the own ones.
        const TIMES: [(u32, u32); 5] = [
            (2_016, 320),
            (2_016, 320),
            (10_016, 2_016),
            (2_016, 320),
            (2_016, 320),
        ];
        let writer = Writer::new().u32(ALWAYS).u32(LEVEL).u32(LEVEL);
        let writer = (0..2 * TIMES.len()).fold(writer, |writer, _| writer.u32(LONG));
        let add = |writer: Writer, (aging, idle): &(u32, u32)| writer.u32(*aging).u32(*idle);
        Self::new(BASIC, 0xd1, TIMES.iter().fold(writer, add))
    }

    /// Frames for several computers are passed on, whichever they are for.
    pub fn receive_groups(target: &Target) -> Self {
        let data = Writer::new().bytes(&[1, 0, 0, 1]).bytes(&target.address);
        Self::new(BASIC, 0xd0, data.u16(0))
    }

    /// Does not sleep between beacons, but says now and then that it is there.
    pub fn keep_alive(target: &Target) -> Self {
        const LEAST: u32 = 25;
        let beacons = 3 * u32::from(target.period.max(1)) * u32::from(target.interval);
        let seconds = beacons.div_ceil(1000).max(LEAST) as u16;
        Self::new(BASIC, 0xa9, Writer::new().u32(0).u16(0).u16(seconds).zeros(32))
    }

    /// Lets the firmware choose the rate of each frame, from 6 to 54 Mbit/s and the slow ones.
    pub fn choose_rates(channel: Channel) -> Self {
        const WITH_ONE_ANTENNA: u8 = 1;
        const LONGEST: u16 = 2346;
        let writer = Writer::new().u32(0).bytes(&[0, 0, WITH_ONE_ANTENNA, 0]);
        let writer = writer.u16(0).u16(rates(channel)).zeros(2 * 3 * 2);
        Self::new(DATA, 0x0f, writer.u16(LONGEST).u16(0))
    }

    pub fn use_key(key: &Key) -> Self {
        const CCMP: u16 = 2;
        const IS_FOR_ACCESS_POINT: u16 = 1 << 3;
        const IS_GROUP: u16 = 1 << 14;
        let index = u16::from(key.index & 3) << 8;
        let group = if key.is_group { IS_GROUP } else { 0 };
        let flags = CCMP | IS_FOR_ACCESS_POINT | index | group;
        let writer = Writer::new().u8(0).u8(key.is_group.into()).u16(flags);
        let writer = writer.bytes(&key.bytes).zeros(16 + 16);
        Self::new(BASIC, 0x17, writer.zeros(3 * 8))
    }
}

impl core::fmt::Debug for Key {
    /// Without the key, which is a secret.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Key {} (group: {})", self.index, self.is_group)
    }
}

/// The number of a new queue, from the answer to `add_queue`.
pub fn queue_number(answer: &[u8]) -> Option<u16> {
    crate::Reader::new(answer).u16()
}

/// Whether the firmware has added an access point or a key.
pub fn is_added(answer: &[u8]) -> bool {
    const ADDED: u32 = 1;
    crate::Reader::new(answer).u32().is_some_and(|it| it & 0xff == ADDED)
}

/// What the chip reads before a frame. It adds the header of the encryption by itself.
pub fn sending(frame: &[u8], header_len: usize, is_encrypted: bool, rate: Option<u32>) -> Writer {
    const HAS_RATE: u16 = 1 << 0;
    const IS_PLAIN: u16 = 1 << 1;
    const IS_PADDED: u32 = 1 << 13;
    let flags = if rate.is_some() { HAS_RATE } else { 0 } | if is_encrypted { 0 } else { IS_PLAIN };
    let padding = header_len.next_multiple_of(4) - header_len;
    let help = (header_len as u32 / 2) << 8 | if padding > 0 { IS_PADDED } else { 0 };
    let writer = Writer::new().u16(frame.len() as u16).u16(flags).u32(help).zeros(8);
    let writer = writer.u32(rate.unwrap_or(0)).zeros(8);
    writer.bytes(&frame[..header_len]).zeros(padding)
}

/// The slowest rate of a band, for frames that manage the connection: 1 or 6 Mbit/s.
pub fn slowest_rate(channel: Channel) -> u32 {
    const FIRST_ANTENNA: u32 = 1 << 14;
    const OFDM: u32 = 1 << 8;
    match channel.band {
        crate::Band::Low => FIRST_ANTENNA,
        crate::Band::High => FIRST_ANTENNA | OFDM,
    }
}

/// One bit for each rate, first the four slow ones, which only exist at 2.4 GHz.
fn rates(channel: Channel) -> u16 {
    match channel.band {
        crate::Band::Low => 0xfff,
        crate::Band::High => 0xff0,
    }
}

fn channel_command(channel: Channel, action: u32) -> Command {
    let writer = Writer::new().u32(0).u32(action).u32(channel.number.into());
    // With 20 MHz, and nothing beside it.
    let writer = writer.bytes(&[band_number(channel.band), 0, 0, 0]);
    Command::new(BASIC, 0x08, writer.zeros(16))
}

fn channel_of_network(action: u32) -> Command {
    let writer = Writer::new().u32(0).u32(action).u32(0).u32(NOTHING).u32(NOTHING);
    Command::new(BASIC, 0x2b, writer.u32(0).u32(0))
}

fn access_point(target: &Target, is_change: bool) -> Command {
    /// How wide the channel is, and with how many antennas it sends: the least of both.
    const WIDTH_AND_ANTENNAS: u32 = 3 << 26 | 3 << 28;
    let address = if is_change { [0; 6] } else { target.address };
    let writer = Writer::new().u8(is_change.into()).zeros(3).u32(0).bytes(&address);
    let writer = writer.u16(0).u32(0).u32(0).u32(WIDTH_AND_ANTENNAS);
    Command::new(BASIC, 0x18, writer.zeros(8 + 2 + 2 + 4 + 4))
}

fn network_command(own: Address, target: &Target, action: u32) -> Command {
    const LEN: usize = 148;
    const IS_COMPUTER: u32 = 5;
    /// The rates for answers that everybody understands: 6, 12, and 24 Mbit/s, and 1 to 11.
    const FAST: u32 = 0x15;
    const SLOW: u32 = 0xf;
    const SHORT_TIMES: u32 = 1 << 4;
    const GROUPS: u32 = 1 << 2;
    const BEACONS: u32 = 1 << 6;
    /// How long to wait for a free channel, by the priority: background, usual, video, voice. The
    /// first place there belongs to the queue for commands, and must stay empty.
    const WAITS: [(u16, u16, u8, u16); 4] =
        [(15, 1023, 7, 0), (15, 1023, 3, 0), (7, 15, 2, 3008), (3, 7, 2, 1504)];

    let writer = Writer::new().u32(0).u32(action);
    if action == REMOVE {
        return Command::new(BASIC, 0x28, writer.up_to(LEN));
    }
    let is_low = target.channel.band == crate::Band::Low;
    let writer = writer.u32(IS_COMPUTER).u32(0).bytes(&own).u16(0);
    let writer = writer.bytes(&target.address).u16(0);
    let writer = writer.u32(if is_low { SLOW } else { 0 }).u32(FAST).u32(0).u32(0);
    let writer = writer.u32(if is_low { 0 } else { SHORT_TIMES });
    // Beacons tell what is still missing until the network is joined.
    let filter = GROUPS | if target.number.is_none() { BEACONS } else { 0 };
    let writer = writer.u32(filter).u32(0);
    let add = |writer: Writer, (index, wait): (usize, &(u16, u16, u8, u16))| {
        let (least, most, spaces, time) = *wait;
        writer.u16(least).u16(most).u8(spaces).u8(2 << index).u16(time)
    };
    let writer = WAITS.iter().enumerate().fold(writer.zeros(8), add);

    let interval = u32::from(target.interval);
    let writer = writer.u32(target.number.is_some().into()).u32(0).u64(0);
    let writer = writer.u32(interval).u32(0).u32(interval * u32::from(target.period));
    let writer = writer.u32(0).u32(10).u32(target.number.unwrap_or(0).into()).u32(0);
    Command::new(BASIC, 0x28, writer.up_to(LEN))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Address = [1, 2, 3, 4, 5, 6];

    fn target(channel: u8, number: Option<u16>) -> Target {
        Target {
            address: [10, 11, 12, 13, 14, 15],
            channel: Channel::new(channel),
            interval: 100,
            period: 3,
            number,
        }
    }

    #[test]
    fn sizes_are_those_of_the_firmware() {
        let low = target(6, None);
        let key = Key {
            index: 1,
            is_group: true,
            bytes: [7; 16],
        };
        let commands = [
            (Command::use_channel(low.channel, true), 32),
            (Command::choose_receivers(3), 32),
            (Command::add_network(OWN, &low), 148),
            (Command::remove_network(OWN, &low), 148),
            (Command::connect_channel(), 28),
            (Command::add_access_point(&low), 48),
            (Command::add_queue(1, 2), 36),
            (Command::remove_queue(), 36),
            (Command::stay_on_channel(900), 24),
            (Command::receive_all_the_time(), 92),
            (Command::receive_groups(&low), 12),
            (Command::keep_alive(&low), 40),
            (Command::choose_rates(low.channel), 28),
            (Command::use_key(&key), 76),
        ];
        for (command, len) in commands {
            assert_eq!(command.data.len(), len, "{:x}.{:x}", command.group, command.code);
        }
    }

    #[test]
    fn a_network_changes_when_it_is_joined() {
        let before = Command::add_network(OWN, &target(36, None)).data;
        let after = Command::change_network(OWN, &target(36, Some(5))).data;
        assert_eq!((before[4], after[4]), (1, 2));
        assert_eq!((&before[16..22], &before[24..30]), (&OWN[..], &[10, 11, 12, 13, 14, 15][..]));
        // No slow rates at 5 GHz, and beacons only before.
        assert_eq!((before[32], before[36]), (0, 0x15));
        assert_eq!((before[52], after[52]), (1 << 2 | 1 << 6, 1 << 2));
        assert_eq!(before[60..76], [0, 0, 0, 0, 0, 0, 0, 0, 15, 0, 255, 3, 7, 2, 0, 0]);
        assert_eq!((before[100], after[100]), (0, 1));
        assert_eq!((before[116], after[124..126].to_vec()), (100, 300u16.to_le_bytes().to_vec()));
        assert_eq!((after[132], after[136]), (10, 5));
    }

    #[test]
    fn keys_stay_secret() {
        let key = Key {
            index: 2,
            is_group: true,
            bytes: [0x55; 16],
        };
        assert_eq!(std::format!("{key:?}"), "Key 2 (group: true)");
        let data = Command::use_key(&key).data;
        assert_eq!(data[..4], [0, 1, 2 | 1 << 3, 2 | 1 << 6]);
        assert_eq!((data[4..20].to_vec(), data[20]), (std::vec![0x55; 16], 0));
    }

    #[test]
    fn headers_are_padded() {
        let frame = [9; 60];
        let data = sending(&frame, 26, true, None).finish();
        assert_eq!(data.len(), 28 + 28);
        assert_eq!(data[..8], [60, 0, 0, 0, 0, 13 | 1 << 5, 0, 0]);
        let plain = sending(&frame, 24, false, Some(slowest_rate(Channel::new(1)))).finish();
        assert_eq!((plain.len(), plain[2], plain[5]), (52, 3, 12));
        assert_eq!(plain[16..20], [0, 0x40, 0, 0]);
    }

    #[test]
    fn answers_are_read() {
        assert_eq!(queue_number(&[1, 0, 0, 0]), Some(1));
        assert!(is_added(&[1, 5, 0, 0]) && !is_added(&[2, 0, 0, 0]) && !is_added(&[]));
    }
}
