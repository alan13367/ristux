//! `ioctl` for `/dev/dsp` and `/dev/mixer`, with the numbers of OSS.

use alloc::sync::Arc;

use super::{EINVAL, ENODEV, EPERM, RESTART};
use crate::{
    fs::{File, special::Special},
    memory::uaccess,
    sched,
    sound::{
        self, Card, Direction, Encoding, Format, HIGHEST_RATE, LOUDEST, LOWEST_RATE, SoundFile,
        Stream,
    },
    time::uptime_nanos,
};

const KIND_SOUND: u64 = b'P' as u64;
const KIND_MIXER: u64 = b'M' as u64;
const WRITE: u64 = 1;
const VERSION: u32 = 0x03_08_02;

/// Volumes of the mixer: of everything, of what programs play, and of what they record.
const VOLUME: u64 = 0;
const PCM: u64 = 4;
const RECORDING: u64 = 11;
/// Bits for playing and recording, which are on if there is no sound.
const MUTE: u64 = 28;
/// `SOUND_MIXER_PRIVATE1`, which is free for each system: whether this card is the usual one by choice
const CHOSEN: u64 = 111;

/// How long the last sound may take in addition to its length, if a card does not go on.
const PATIENCE_NS: u64 = 3_000_000_000;

/// Answers a request about sound, or gives nothing if the file is another one.
pub(super) fn ioctl(file: &File, request: u64, argp: usize) -> Option<Result<u64, i64>> {
    let Some(Special::Sound(sound, device)) = file.special() else {
        return None;
    };
    match request >> 8 & 0xff {
        KIND_MIXER => Some(mixer(sound, request, argp)),
        KIND_SOUND if !device.is_mixer => Some(stream(sound, request, argp)),
        _ => None,
    }
}

fn read_number(argp: usize) -> Result<u32, i64> {
    Ok(u32::from_le_bytes(uaccess::read_array(argp)?))
}

fn answer(argp: usize, numbers: &[u32]) -> Result<u64, i64> {
    for (index, number) in numbers.iter().enumerate() {
        uaccess::write_bytes(argp + index * 4, &number.to_le_bytes())?;
    }
    Ok(0)
}

fn stream(sound: &Arc<SoundFile>, request: u64, argp: usize) -> Result<u64, i64> {
    // Both directions have the same format.
    let any = sound.streams().next().ok_or(EINVAL)?;
    let format = any.format();
    let change = |format: Format| sound.streams().for_each(|it| it.set_format(format));
    let playing = || sound.playing.as_ref().ok_or(EINVAL);
    let recording = || sound.recording.as_ref().ok_or(EINVAL);
    match request {
        // Reset
        0x5000 => {
            sound.streams().for_each(|it| it.reset());
            Ok(0)
        }
        // Wait until all has been played
        0x5001 => match &sound.playing {
            Some(stream) => wait_for_end(stream),
            None => Ok(0),
        },
        // Rate
        0xc004_5002 => {
            let rate = read_number(argp)?;
            if rate != 0 {
                let rate = rate.clamp(LOWEST_RATE, HIGHEST_RATE);
                change(Format { rate, ..format });
            }
            answer(argp, &[any.format().rate])
        }
        // Whether there are two channels, and their number
        0xc004_5003 => {
            let channels = if read_number(argp)? != 0 { 2 } else { 1 };
            change(Format { channels, ..format });
            answer(argp, &[channels as u32 - 1])
        }
        0xc004_5006 => {
            let wanted = read_number(argp)?;
            if wanted != 0 {
                let channels = wanted.clamp(1, 8) as usize;
                change(Format { channels, ..format });
            }
            answer(argp, &[any.format().channels as u32])
        }
        // The size of a part of the room
        0xc004_5004 => answer(argp, &[any.room().part as u32]),
        // How numbers are written
        0xc004_5005 => {
            // An unknown one, or 0, only asks.
            if let Some(encoding) = Encoding::from_number(read_number(argp)?) {
                change(Format { encoding, ..format });
            }
            answer(argp, &[any.format().encoding as u32])
        }
        0x8004_500b => answer(argp, &[Encoding::all_numbers()]),
        // Play what there is
        0x5008 => {
            playing()?.end();
            Ok(0)
        }
        // The number of parts, and the size of each as a power of two
        0xc004_500a => {
            let wanted = read_number(argp)?;
            let part = 1usize << (wanted & 0xffff).clamp(4, 20);
            let count = (wanted >> 16) as usize;
            sound.streams().for_each(|it| it.set_room(part, count));
            Ok(0)
        }
        // Parts that can be used now, all parts, their size, and bytes that can be used now
        0x8010_500c => {
            let stream = playing()?;
            let (room, space) = (stream.room(), stream.space());
            let parts = [space / room.part, room.count, room.part, space];
            answer(argp, &parts.map(|number| number as u32))
        }
        0x8010_500d => {
            let stream = recording()?;
            let (room, waiting) = (stream.room(), stream.waiting());
            let parts = [waiting / room.part, room.count, room.part, waiting];
            answer(argp, &parts.map(|number| number as u32))
        }
        // What it can do: both directions at once, say where it is, and start and stop
        0x8004_500f => answer(argp, &[1 | 0x100 | 0x200 | 0x1000]),
        0x8004_5010 => {
            let is_on = |stream: &Option<Arc<Stream>>| {
                stream.as_ref().is_some_and(|stream| stream.is_running())
            };
            let bits = u32::from(is_on(&sound.recording)) | u32::from(is_on(&sound.playing)) << 1;
            answer(argp, &[bits])
        }
        0x4004_5010 => {
            let bits = read_number(argp)?;
            for (bit, stream) in [(1, &sound.recording), (2, &sound.playing)] {
                match stream {
                    Some(stream) if bits & bit != 0 => stream.run(),
                    Some(stream) => stream.hold(),
                    None if bits & bit != 0 => return Err(EINVAL),
                    None => {}
                }
            }
            Ok(0)
        }
        // All bytes so far, the parts of them, and the place in the room
        0x800c_5011 | 0x800c_5012 => {
            let stream = if request & 1 != 0 {
                recording()?
            } else {
                playing()?
            };
            let (moved, room) = (stream.moved(), stream.room());
            let parts = moved / room.part as u64;
            let place = moved % (room.part * room.count) as u64;
            answer(argp, &[moved as u32, parts as u32, place as u32])
        }
        // Bytes that cannot be heard yet
        0x8004_5017 => answer(argp, &[playing()?.delay() as u32]),
        _ => Err(EINVAL),
    }
}

fn wait_for_end(stream: &Stream) -> Result<u64, i64> {
    stream.end();
    let format = stream.format();
    let per_second = (format.rate as usize * format.frame_size()) as u64;
    let length = stream.waiting() as u64 * 1_000_000_000 / per_second;
    let deadline = uptime_nanos() + length + PATIENCE_NS;
    let result = sched::wait_for(&[stream.event()], Some(deadline), || {
        stream.has_ended().then_some(())
    });
    match result {
        Err(sched::WaitError::Interrupted) => Err(RESTART),
        // The card does not go on, or there is no memory to wait.
        _ => Ok(0),
    }
}

fn mixer(sound: &Arc<SoundFile>, request: u64, argp: usize) -> Result<u64, i64> {
    const VERSION_REQUEST: u64 = 0x8004_4d76;
    const INFO: u64 = 0x805c_4d65;

    let card = sound.card().map_err(|_| ENODEV)?;
    let has = |direction: Direction| card.rates[direction as usize].is_some();
    match request {
        VERSION_REQUEST => return answer(argp, &[VERSION]),
        INFO => {
            let mut info = [0; 0x5c];
            let mut put = |at: usize, room: usize, text: &str| {
                let len = text.floor_char_boundary(room - 1);
                info[at..at + len].copy_from_slice(&text.as_bytes()[..len]);
            };
            put(0, 16, card.driver);
            put(16, 32, &card.name);
            uaccess::write_bytes(argp, &info)?;
            return Ok(0);
        }
        _ => {}
    }
    if request >> 16 & 0x3fff != 4 {
        return Err(EINVAL);
    }
    let volumes = u32::from(has(Direction::Playing)) * (1 << VOLUME | 1 << PCM)
        | u32::from(has(Direction::Recording)) << RECORDING;
    let what = request & 0xff;
    let is_change = request >> 30 & WRITE != 0;
    let value = match what {
        // What there is, what can be recorded from, what has two sides, and more
        0xfe | 0xfb if !is_change => volumes,
        0xfd | 0xff if !is_change => volumes & 1 << RECORDING,
        0xfc if !is_change => 0,
        MUTE => {
            let directions = [Direction::Playing, Direction::Recording];
            if is_change {
                let wanted = read_number(argp)?;
                for (bit, direction) in directions.into_iter().enumerate() {
                    let (sides, _) = card.volume(direction);
                    card.set_volume(direction, sides, wanted >> bit & 1 != 0);
                }
            }
            let bit = |direction| u32::from(card.volume(direction).1);
            bit(Direction::Playing) | bit(Direction::Recording) << 1
        }
        CHOSEN if has(Direction::Playing) => {
            if is_change {
                let is_wanted = read_number(argp)? != 0;
                if is_wanted || card.is_chosen() {
                    sound::choose(is_wanted.then_some(card.number));
                }
            }
            card.is_chosen().into()
        }
        VOLUME | PCM | RECORDING if volumes >> what & 1 != 0 => {
            let direction = match what {
                RECORDING => Direction::Recording,
                _ => Direction::Playing,
            };
            volume(&card, direction, is_change, argp)?
        }
        _ if is_change => return Err(EPERM),
        _ => return Err(EINVAL),
    };
    answer(argp, &[value])
}

/// Reads or sets a volume, with the right side in the second byte.
fn volume(card: &Card, direction: Direction, is_change: bool, argp: usize) -> Result<u32, i64> {
    if is_change {
        let [left, right, ..] = read_number(argp)?.to_le_bytes();
        let (_, is_off) = card.volume(direction);
        let sides = [left, right].map(|side| side.min(LOUDEST));
        card.set_volume(direction, sides, is_off);
    }
    let ([left, right], _) = card.volume(direction);
    Ok(u32::from(left) | u32::from(right) << 8)
}
