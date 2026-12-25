//! The clock of the kernel: moving it, and what it knows about itself.

use std::{io, time::Duration};

const SIZE: usize = 208;
const OFFSET: usize = 8;
const LARGEST_ERROR: usize = 24;
const USUAL_ERROR: usize = 32;
const STATUS: usize = 40;
const TIME: usize = 72;

const SET_ERRORS: u32 = 0x4 | 0x8;
const SET_STATUS: u32 = 0x10;
const ADD_TIME: u32 = 0x100;
const IN_NANOS: u32 = 0x2000;
const SLOWLY: u32 = 0x8001;
const NOT_COMPARED: i64 = 0x40;

/// `timex` of the C library.
struct Timex([u8; SIZE]);

impl Timex {
    fn new(modes: u32) -> Self {
        let mut data = [0; SIZE];
        data[..4].copy_from_slice(&modes.to_le_bytes());
        Self(data)
    }

    fn with(mut self, at: usize, value: i64) -> Self {
        self.0[at..at + 8].copy_from_slice(&value.to_le_bytes());
        self
    }

    fn call(mut self) -> io::Result<Self> {
        const ADJTIMEX: usize = 159;
        call(ADJTIMEX, self.0.as_mut_ptr() as usize, 0)?;
        Ok(self)
    }
}

/// Moves the clock at once, by nanoseconds.
pub fn jump(nanos: i64) -> io::Result<()> {
    const SECOND: i64 = 1_000_000_000;
    let times = Timex::new(ADD_TIME | IN_NANOS)
        .with(TIME, nanos.div_euclid(SECOND))
        .with(TIME + 8, nanos.rem_euclid(SECOND));
    times.call().map(drop)
}

/// Moves it so slowly that nobody notices.
pub fn drift(nanos: i64) -> io::Result<()> {
    Timex::new(SLOWLY)
        .with(OFFSET, nanos / 1000)
        .call()
        .map(drop)
}

/// Says whether the clock is compared with a better one, and by how many nanoseconds it can be
/// wrong. The hardware gets the time then, too.
pub fn set_compared(error: Option<i64>) -> io::Result<()> {
    let micros = error.map_or(16_000_000, |nanos| nanos / 1000);
    let status = if error.is_some() { 0 } else { NOT_COMPARED };
    Timex::new(SET_ERRORS | SET_STATUS)
        .with(LARGEST_ERROR, micros)
        .with(USUAL_ERROR, micros)
        .with(STATUS, status)
        .call()
        .map(drop)
}

pub fn is_compared() -> bool {
    Timex::new(0)
        .call()
        .is_ok_and(|data| i64::from(data.0[STATUS]) & NOT_COMPARED == 0)
}

/// Says that the clock of the hardware is ahead of UTC by some minutes. With a new time, that is
/// set, too. Otherwise the kernel corrects the one that it took from the hardware.
pub fn set_hardware_ahead(minutes: i32, time: Option<Duration>) -> io::Result<()> {
    const SETTIMEOFDAY: usize = 164;
    let zone = [-minutes, 0];
    let time = time.map(|time| [time.as_secs() as i64, i64::from(time.subsec_micros())]);
    let time = time.as_ref().map_or(0, |time| time.as_ptr() as usize);
    call(SETTIMEOFDAY, time, zone.as_ptr() as usize)
}

#[cfg(target_os = "ristux")]
fn call(number: usize, first: usize, second: usize) -> io::Result<()> {
    let result: isize;
    // SAFETY: these calls only use memory that belongs to their arguments.
    unsafe {
        std::arch::asm!(
            "syscall",
            inlateout("rax") number as isize => result,
            in("rdi") first,
            in("rsi") second,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }
    match result {
        0.. => Ok(()),
        error => Err(io::Error::from_raw_os_error(-error as i32)),
    }
}

#[cfg(not(target_os = "ristux"))]
fn call(_: usize, _: usize, _: usize) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}
