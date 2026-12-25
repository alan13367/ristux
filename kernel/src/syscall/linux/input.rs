//! `ioctl` for the files in `/dev/input`.

use crate::{
    drivers::input::{ABSOLUTE, KEY, REPEAT_DELAY_MS, REPEAT_INTERVAL_MS, Reader},
    fs::{File, special::Special},
    memory::uaccess,
};

use super::{EINVAL, ENODEV, ENOENT, files};

const KIND: u64 = b'E' as u64;
const VERSION: u32 = 0x01_00_01;
const READ: u64 = 2;

/// Answers a request about a keyboard or a mouse, or gives nothing if the file is another one.
pub(super) fn ioctl(file: &File, request: u64, argp: usize) -> Option<Result<u64, i64>> {
    const FIRST_BITS: u64 = 0x20;
    const FIRST_AXIS: u64 = 0x40;
    const GRAB: u64 = 0x4004_4590;
    const REVOKE: u64 = 0x4004_4591;
    const SET_CLOCK: u64 = 0x4004_45a0;

    let Some(Special::Input(reader)) = file.special() else {
        return None;
    };
    if request >> 8 & 0xff != KIND {
        return None;
    }
    if reader.is_gone() {
        return Some(Err(ENODEV));
    }
    match request {
        GRAB => {
            let result = if argp != 0 {
                reader.grab()
            } else {
                reader.release()
            };
            return Some(result.map(|()| 0).map_err(files::errno));
        }
        REVOKE if argp != 0 => return Some(Err(EINVAL)),
        REVOKE => {
            reader.revoke();
            return Some(Ok(0));
        }
        SET_CLOCK => return Some(set_clock(reader, argp)),
        _ => {}
    }
    if request >> 30 != READ {
        return Some(Err(EINVAL));
    }
    let size = (request >> 16 & 0x3fff) as usize;
    let identity = &reader.source.identity;
    let bits = |words: &[u64]| -> alloc::vec::Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    };
    let text = |text: &str| {
        // An empty one does not exist.
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        (bytes.len() > 1).then_some(bytes).ok_or(ENOENT)
    };
    // Programs may ask for less than there is, and get as much as there is if they ask for more.
    let (answer, is_exact) = match request & 0xff {
        0x01 => (Ok(VERSION.to_le_bytes().to_vec()), true),
        0x02 => {
            let numbers = [
                identity.bus,
                identity.vendor,
                identity.product,
                identity.version,
            ];
            (
                Ok(numbers.iter().flat_map(|it| it.to_le_bytes()).collect()),
                true,
            )
        }
        0x03 => {
            let times = [REPEAT_DELAY_MS as u32, REPEAT_INTERVAL_MS as u32];
            (
                Ok(times.iter().flat_map(|it| it.to_le_bytes()).collect()),
                true,
            )
        }
        0x06 => (text(&identity.name), false),
        0x07 => (text(&identity.place), false),
        0x08 => (text(&identity.serial), false),
        // Properties, lights, sounds, and switches: there are none.
        0x09 | 0x19 | 0x1a | 0x1b => (Ok(alloc::vec![0; 8]), false),
        0x18 => {
            let mut words = identity.kinds.bits(KEY);
            words.fill(0);
            for code in reader.source.pressed() {
                if let Some(word) = words.get_mut(usize::from(code) / 64) {
                    *word |= 1 << (code % 64);
                }
            }
            (Ok(bits(&words)), false)
        }
        code @ FIRST_BITS..FIRST_AXIS => {
            let words = identity.kinds.bits((code - FIRST_BITS) as u16);
            (Ok(bits(&words)), false)
        }
        code @ FIRST_AXIS..0x80 if identity.kinds.bits(ABSOLUTE)[0] != 0 => {
            let axis = (code - FIRST_AXIS) as u16;
            let mut axes = identity.kinds.absolute.iter();
            let (_, lowest, highest) = *axes.find(|known| known.0 == axis).unwrap_or(&(0, 0, 0));
            let values = [reader.source.position(axis), lowest, highest, 0, 0, 0];
            (
                Ok(values.iter().flat_map(|it| it.to_le_bytes()).collect()),
                false,
            )
        }
        _ => (Err(EINVAL), false),
    };
    Some(answer.and_then(|answer| {
        if is_exact && size != answer.len() {
            return Err(EINVAL);
        }
        let len = answer.len().min(size);
        uaccess::write_bytes(argp, &answer[..len])?;
        Ok(if is_exact { 0 } else { len as u64 })
    }))
}

fn set_clock(reader: &Reader, argp: usize) -> Result<u64, i64> {
    const REALTIME: i32 = 0;
    const MONOTONIC: i32 = 1;
    const BOOTTIME: i32 = 7;
    match i32::from_le_bytes(uaccess::read_array::<4>(argp)?) {
        REALTIME => reader.set_monotonic(false),
        MONOTONIC | BOOTTIME => reader.set_monotonic(true),
        _ => return Err(EINVAL),
    }
    Ok(0)
}
