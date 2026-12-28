//! Commands for the firmware.

use alloc::vec::Vec;

use super::Firmware;
use crate::{Band, Channel, Writer, frame::{Address, EVERYBODY}};

/// Groups of commands. Those that had none before there were groups are in `BASIC` now.
pub(super) const BASIC: u8 = 1;
const SYSTEM: u8 = 2;
const RADIO: u8 = 4;
pub(super) const DATA: u8 = 5;
const MEMORY: u8 = 12;

/// Most channels in one search, and the room for the names to search for.
const MOST_CHANNELS: usize = 67;
const NAMES: usize = 20;
const NAME: usize = 32;
/// The room for the frame that asks who is there.
const QUESTION: usize = 512;

/// The highest priority but one.
const PRIORITY: u32 = 6;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Command {
    pub group: u8,
    pub code: u8,
    pub data: Vec<u8>,
}

impl Command {
    pub(super) fn new(group: u8, code: u8, data: Writer) -> Self {
        Self {
            group,
            code,
            data: data.finish(),
        }
    }

    /// More commands about the memory of the chip follow.
    pub fn begin() -> Self {
        const ABOUT_MEMORY: u32 = 1 << 1;
        Self::new(SYSTEM, 0x03, Writer::new().u32(ABOUT_MEMORY))
    }

    /// Nothing else comes about its memory, so it can go on.
    pub fn go_on() -> Self {
        Self::new(MEMORY, 0x00, Writer::new().u32(0))
    }

    /// Asks for what the maker of the computer has written down.
    pub fn ask_about_chip() -> Self {
        Self::new(MEMORY, 0x02, Writer::new().u32(0))
    }

    pub fn use_antennas(sending: u32) -> Self {
        Self::new(BASIC, 0x98, Writer::new().u32(sending))
    }

    /// Bluetooth and Wi-Fi share the antennas, and the chip decides who has them.
    pub fn share_with_bluetooth() -> Self {
        const WIFI: u32 = 3;
        Self::new(BASIC, 0x9b, Writer::new().u32(WIFI).u32(0))
    }

    /// How long the clock of the computer takes to start.
    pub fn describe_clock() -> Self {
        const STARTS_FAST: u32 = 1 << 1;
        const DELAY_2500: u32 = 2 << 2;
        const START_US: u32 = 12_000;
        Self::new(SYSTEM, 0x01, Writer::new().u32(DELAY_2500 | STARTS_FAST).u32(START_US))
    }

    /// Which queue has the commands.
    pub fn use_queues() -> Self {
        Self::new(DATA, 0x00, Writer::new().u32(0))
    }

    /// The firmware looks after the temperature by itself.
    pub fn watch_temperature() -> Self {
        const LIMITS: usize = 8;
        Self::new(RADIO, 0x04, Writer::new().u32(0).zeros(2 * LIMITS))
    }

    /// Without saving power, which costs time.
    pub fn stay_awake() -> Self {
        Self::new(BASIC, 0x77, Writer::new().u32(0))
    }

    /// Asks for the country that the firmware finds by itself, and the channels there.
    pub fn find_country() -> Self {
        const ANY: u16 = u16::from_be_bytes(*b"ZZ");
        const FIND: u8 = 0x10;
        let data = Writer::new().u16(ANY).u8(FIND).u8(0).zeros(24);
        Self::new(BASIC, 0xc8, data)
    }

    pub fn prepare_search(antennas: (u32, u32)) -> Self {
        let (sending, receiving) = antennas;
        Self::new(BASIC, 0x0c, Writer::new().u32(0).u32(sending).u32(receiving))
    }

    /// Every beacon is passed on.
    pub fn pass_beacons() -> Self {
        Self::new(BASIC, 0xd2, Writer::new().zeros(15 * 4))
    }

    /// Listens on all these channels. With a name, it also asks for that network, as those need that
    /// hide theirs.
    pub fn search(own: Address, channels: &[Channel], name: Option<&[u8]>) -> Self {
        let channels = &channels[..channels.len().min(MOST_CHANNELS)];
        let name = name.filter(|name| (1..=NAME).contains(&name.len()));
        let writer = Writer::new().u32(0).u32(PRIORITY);
        let writer = add_times(writer, name.is_none());

        // Channels, in the order that the chip likes.
        const ANY_ORDER: u8 = 1 << 5;
        let writer = writer.u8(ANY_ORDER).u8(channels.len() as u8).bytes(&[10, 2]);
        let end = writer.len() + MOST_CHANNELS * 8;
        let writer = channels.iter().fold(writer, |writer, channel| {
            // Which names to ask for, the channel, and once.
            let writer = writer.u32(name.is_some().into());
            writer.bytes(&[channel.number, band_number(channel.band), 1, 0])
        });
        // One time, at once.
        let writer = writer.up_to(end).u16(0).bytes(&[1, 0]).zeros(8);

        let writer = add_question(writer, own).zeros(4);
        let end = writer.len() + NAMES * (2 + NAME);
        let writer = match name {
            Some(name) => writer.bytes(&[0, name.len() as u8]).bytes(name),
            None => writer,
        };
        // Neither short names nor addresses to ask for.
        let writer = writer.up_to(end).zeros(8 * 4 + 16 * 6);
        Self::new(BASIC, 0x0d, writer)
    }

    /// Ends a search early.
    pub fn end_search() -> Self {
        Self::new(BASIC, 0x0e, Writer::new().u32(0).u32(0))
    }

    /// Group, code, and version of the commands whose versions matter.
    pub(super) const USED: [(u8, u8, u8); 15] = [
        (BASIC, 0x08, 4),
        (BASIC, 0x0c, 5),
        (BASIC, 0x0d, 15),
        (BASIC, 0x17, 3),
        (BASIC, 0x18, 12),
        (BASIC, 0x1e, 2),
        (BASIC, 0x28, 5),
        (BASIC, 0x2b, 2),
        (BASIC, 0x77, 6),
        (BASIC, 0x9b, 6),
        (BASIC, 0xc8, 1),
        (SYSTEM, 0x01, 2),
        (DATA, 0x08, 2),
        (DATA, 0x0f, 4),
        (DATA, 0x17, 3),
    ];

    /// The commands here whose layout has changed over time, with the version that is written here.
    /// Returns the first one that the firmware wants differently.
    pub fn differs(firmware: &Firmware) -> Option<(u8, u8)> {
        Self::USED.iter().find_map(|&(group, code, version)| {
            let known = firmware.version_of(group, code).map(|it| it.0);
            (known != Some(version)).then_some((group, code))
        })
    }
}

pub(super) fn band_number(band: Band) -> u8 {
    match band {
        Band::High => 0,
        Band::Low => 1,
    }
}

/// How long to stay on each channel.
fn add_times(writer: Writer, only_listens: bool) -> Writer {
    const PASS_EVERYTHING: u16 = 1 << 1;
    const TELL_END: u16 = 1 << 2;
    const ADAPT: u16 = 1 << 7;
    const LISTEN: u16 = 1 << 11;
    /// In units of 1.024 ms. Beacons come about every 100.
    const ASKING: u8 = 10;
    const LISTENING: u8 = 110;

    let listen = if only_listens { LISTEN } else { 0 };
    writer
        .u16(PASS_EVERYTHING | TELL_END | ADAPT | listen)
        .u16(0)
        .bytes(&[ASKING; 2])
        // How many networks are usual in each band, and on the channels that most use.
        .bytes(&[2, 8, 10, 0])
        // The most time to add where there are more.
        .u16(300)
        .zeros(16)
        .u32(PRIORITY)
        .bytes(&[LISTENING; 2])
        .u16(0)
}

/// The frame that asks who is there, with the places of its parts.
fn add_question(writer: Writer, own: Address) -> Writer {
    const ASK: u8 = 0x40;
    /// In units of 500 kbit/s: 1 to 11 Mbit/s, and 6 to 54.
    const SLOW_RATES: [u8; 8] = [2, 4, 11, 22, 12, 18, 24, 36];
    const MORE_RATES: [u8; 4] = [48, 72, 96, 108];
    const HIGH_RATES: [u8; 8] = [12, 18, 24, 36, 48, 72, 96, 108];

    let header = Writer::new().u8(ASK).zeros(3).bytes(&EVERYBODY).bytes(&own);
    // The chip puts the name into the empty element at the end.
    let header = header.bytes(&EVERYBODY).u16(0).bytes(&[0, 0]).finish();
    let low = [&[1, 8], &SLOW_RATES[..], &[50, 4], &MORE_RATES, &[3, 1, 0]].concat();
    let high = [&[1, 8], &HIGH_RATES[..]].concat();

    let (header_len, low_len, high_len) = (header.len(), low.len(), high.len());
    let end = header_len + low_len + high_len;
    let places = [(0, header_len), (header_len, low_len), (header_len + low_len, high_len), (0, 0), (end, 0)];
    let writer = places.iter().fold(writer, |writer, (start, len)| {
        writer.u16(*start as u16).u16(*len as u16)
    });
    let end = writer.len() + QUESTION;
    writer.bytes(&header).bytes(&low).bytes(&high).up_to(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Address = [1, 2, 3, 4, 5, 6];

    #[test]
    fn a_search_has_the_layout_of_the_firmware() {
        let channels = [Channel::new(1), Channel::new(36)];
        let search = Command::search(OWN, &channels, None).data;
        // Numbers, times, channels, plan, and question with names and addresses.
        assert_eq!(search.len(), 8 + 36 + 540 + 12 + 1344);
        assert_eq!(search[8..10], (1u16 << 1 | 1 << 2 | 1 << 7 | 1 << 11).to_le_bytes());
        assert_eq!(search[44..48], [1 << 5, 2, 10, 2]);
        assert_eq!(search[48..64], [0, 0, 0, 0, 1, 1, 1, 0, 0, 0, 0, 0, 36, 0, 1, 0]);
        // The plan: once.
        assert_eq!(search[584..588], [0, 0, 1, 0]);
        // The header of the frame, and its sender.
        assert_eq!(search[596..600], [0, 0, 26, 0]);
        assert_eq!(search[616 + 10..616 + 16], OWN);
        // No names.
        assert!(search[596 + 536..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn a_search_can_have_a_name() {
        let search = Command::search(OWN, &[Channel::new(6)], Some(b"hidden")).data;
        assert_eq!(search.len(), 1940);
        assert_eq!(search[8..10], (1u16 << 1 | 1 << 2 | 1 << 7).to_le_bytes());
        assert_eq!(search[48], 1);
        assert_eq!(search[1132..1140], *b"\0\x06hidden");
    }

    #[test]
    fn there_can_be_too_many_channels() {
        let channels = [Channel::new(1); 100];
        let search = Command::search(OWN, &channels, None).data;
        assert_eq!((search.len(), search[45]), (1940, 67));
    }

    #[test]
    fn sizes_are_those_of_the_firmware() {
        assert_eq!(Command::find_country().data.len(), 28);
        assert_eq!(Command::watch_temperature().data.len(), 20);
        assert_eq!(Command::pass_beacons().data.len(), 60);
    }
}
