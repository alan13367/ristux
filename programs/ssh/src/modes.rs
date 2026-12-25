//! The settings of a terminal, as one side tells them to the other.

use std::{mem, os::fd::AsRawFd};

use crate::wire::{Put, Reader};

type Flag = libc::tcflag_t;

/// Characters, with their numbers in the protocol
const CHARACTERS: [(u8, usize); 13] = [
    (1, libc::VINTR),
    (2, libc::VQUIT),
    (3, libc::VERASE),
    (4, libc::VKILL),
    (5, libc::VEOF),
    (6, libc::VEOL),
    (7, libc::VEOL2),
    (8, libc::VSTART),
    (9, libc::VSTOP),
    (10, libc::VSUSP),
    (12, libc::VREPRINT),
    (13, libc::VWERASE),
    (14, libc::VLNEXT),
];

const INPUT: [(u8, Flag); 11] = [
    (30, libc::IGNPAR),
    (31, libc::PARMRK),
    (32, libc::INPCK),
    (33, libc::ISTRIP),
    (34, libc::INLCR),
    (35, libc::IGNCR),
    (36, libc::ICRNL),
    (38, libc::IXON),
    (39, libc::IXANY),
    (40, libc::IXOFF),
    (41, libc::IMAXBEL),
];

const LOCAL: [(u8, Flag); 11] = [
    (50, libc::ISIG),
    (51, libc::ICANON),
    (53, libc::ECHO),
    (54, libc::ECHOE),
    (55, libc::ECHOK),
    (56, libc::ECHONL),
    (57, libc::NOFLSH),
    (58, libc::TOSTOP),
    (59, libc::IEXTEN),
    (60, libc::ECHOCTL),
    (61, libc::ECHOKE),
];

const OUTPUT: [(u8, Flag); 2] = [(70, libc::OPOST), (72, libc::ONLCR)];

const INPUT_SPEED: u8 = 128;
const OUTPUT_SPEED: u8 = 129;
const NO_CHARACTER: u32 = 255;

pub fn settings(terminal: &impl AsRawFd) -> Option<libc::termios> {
    // SAFETY: The structure may consist of zeros, and has room for the answer.
    unsafe {
        let mut settings = mem::zeroed();
        (libc::tcgetattr(terminal.as_raw_fd(), &mut settings) == 0).then_some(settings)
    }
}

pub fn encode(settings: &libc::termios) -> Vec<u8> {
    let mut data = Vec::new();
    let mut put = |number: u8, value: u32| {
        data.push(number);
        data.put_u32(value);
    };
    for speed in [INPUT_SPEED, OUTPUT_SPEED] {
        put(speed, 38_400);
    }
    for (number, at) in CHARACTERS {
        let value = settings.c_cc[at];
        put(
            number,
            if value == 0 {
                NO_CHARACTER
            } else {
                value.into()
            },
        );
    }
    for (list, flags) in [
        (&INPUT[..], settings.c_iflag),
        (&LOCAL[..], settings.c_lflag),
        (&OUTPUT[..], settings.c_oflag),
    ] {
        list.iter()
            .for_each(|(number, flag)| put(*number, u32::from(flags & flag != 0)));
    }
    data.push(0);
    data
}

/// Changes a terminal to what the other side has told. What is not known here stays.
pub fn apply(terminal: &impl AsRawFd, data: &[u8]) {
    let Some(mut settings) = settings(terminal) else {
        return;
    };
    let mut reader = Reader(data);
    while let Ok(number @ 1..160) = reader.u8() {
        let Ok(value) = reader.u32() else {
            break;
        };
        if let Some((_, at)) = CHARACTERS.iter().find(|(own, _)| *own == number) {
            settings.c_cc[*at] = if value == NO_CHARACTER {
                0
            } else {
                value as u8
            };
        }
        for (list, flags) in [
            (&INPUT[..], &mut settings.c_iflag),
            (&LOCAL[..], &mut settings.c_lflag),
            (&OUTPUT[..], &mut settings.c_oflag),
        ] {
            if let Some((_, flag)) = list.iter().find(|(own, _)| *own == number) {
                *flags = if value == 0 {
                    *flags & !flag
                } else {
                    *flags | flag
                };
            }
        }
    }
    // SAFETY: The structure is valid.
    unsafe { libc::tcsetattr(terminal.as_raw_fd(), libc::TCSANOW, &settings) };
}

pub fn set_size(terminal: &impl AsRawFd, columns: u32, rows: u32) {
    // SAFETY: The structure may consist of zeros, and is valid during the call.
    unsafe {
        let mut size: libc::winsize = mem::zeroed();
        size.ws_col = columns.min(u16::MAX.into()) as u16;
        size.ws_row = rows.min(u16::MAX.into()) as u16;
        libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &size);
    }
}
