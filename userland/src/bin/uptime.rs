//! Shows how long the computer is on, and how busy it is.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String};
use ristux_userland::sys;

fn describe(seconds: i64) -> String {
    let (days, hours, minutes) = (seconds / 86400, seconds / 3600 % 24, seconds / 60 % 60);
    let days = match days {
        0 => String::new(),
        1 => String::from("1 day, "),
        days => format!("{days} days, "),
    };
    match hours {
        0 => format!("{days}{minutes} min"),
        hours => format!("{days}{hours}:{minutes:02}"),
    }
}

fn main(args: &[&[u8]]) -> i32 {
    if args.len() != 1 {
        let _ = sys::write(2, b"usage: uptime\n");
        return 2;
    }
    let mut info = sys::SysInfo::default();
    if sys::sysinfo(&mut info) < 0 {
        let _ = sys::write(2, b"uptime: cannot ask the system\n");
        return 1;
    }
    let [short, medium, long] = info.loads.map(|load| {
        let hundredths = (load * 100 + 32768) / 65536;
        format!("{}.{:02}", hundredths / 100, hundredths % 100)
    });
    let time = describe(info.uptime);
    let text = format!("up {time}, load average: {short}, {medium}, {long}\n");
    i32::from(sys::write(1, text.as_bytes()) < 0)
}

ristux_userland::program_main!(main);
