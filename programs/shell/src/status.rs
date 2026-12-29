//! What the panel and the settings show of the computer.

use ristux_language::{later, tr, translate};
use std::{
    fs::{self, File},
    os::fd::AsRawFd,
    time::SystemTime,
};

const MONTHS: [&str; 12] = [
    later!("January"),
    later!("February"),
    later!("March"),
    later!("April"),
    later!("May"),
    later!("June"),
    later!("July"),
    later!("August"),
    later!("September"),
    later!("October"),
    later!("November"),
    later!("December"),
];
/// The first one is that of `tm_wday`.
const DAYS: [&str; 7] = [
    later!("Sunday"),
    later!("Monday"),
    later!("Tuesday"),
    later!("Wednesday"),
    later!("Thursday"),
    later!("Friday"),
    later!("Saturday"),
];

/// The name of a month, which counts from 0, in the language of the user.
pub fn month_name(month: i32) -> &'static str {
    translate(MONTHS[month.rem_euclid(12) as usize])
}

/// The name of a day of the week, where 0 is Sunday.
pub fn day_name(day: i32) -> &'static str {
    translate(DAYS[day.rem_euclid(7) as usize])
}

/// The first three letters.
pub fn short(name: &str) -> &str {
    name.char_indices()
        .nth(3)
        .map_or(name, |(end, _)| &name[..end])
}

/// The time where the user is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Time {
    pub year: i32,
    /// From 0.
    pub month: i32,
    pub day: i32,
    pub weekday: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
}

impl Time {
    pub fn now() -> Self {
        // SAFETY: without a place for the time, it is only returned.
        Self::at(unsafe { libc::time(std::ptr::null_mut()) })
    }

    /// The time some seconds after the start of 1970.
    pub fn at(time: i64) -> Self {
        // SAFETY: the call gets a place for what it writes, and zeros are a time.
        Self::of(unsafe {
            let mut parts = std::mem::zeroed();
            libc::localtime_r(&time, &mut parts);
            parts
        })
    }

    /// The same without the time zone of the user.
    pub fn at_greenwich(time: i64) -> Self {
        // SAFETY: as above.
        Self::of(unsafe {
            let mut parts = std::mem::zeroed();
            libc::gmtime_r(&time, &mut parts);
            parts
        })
    }

    fn of(parts: libc::tm) -> Self {
        Self {
            year: parts.tm_year + 1900,
            month: parts.tm_mon,
            day: parts.tm_mday,
            weekday: parts.tm_wday,
            hour: parts.tm_hour,
            minute: parts.tm_min,
            second: parts.tm_sec,
        }
    }

    pub fn clock(&self, has_24_hours: bool, has_seconds: bool) -> String {
        let (hour, half) = match (has_24_hours, self.hour) {
            (true, hour) => (hour, ""),
            (false, hour) => ((hour + 11) % 12 + 1, if hour < 12 { " AM" } else { " PM" }),
        };
        let seconds = match has_seconds {
            true => format!(":{:02}", self.second),
            false => String::new(),
        };
        match has_24_hours {
            true => format!("{hour:02}:{:02}{seconds}{half}", self.minute),
            false => format!("{hour}:{:02}{seconds}{half}", self.minute),
        }
    }
}

/// How many days a month has, and the day of the week of its first one, from 0 for Monday.
pub fn month(year: i32, month: i32) -> (i32, i32) {
    let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 if is_leap => 29,
        1 => 28,
        3 | 5 | 8 | 10 => 30,
        _ => 31,
    };
    // The days before this month, with March as the first month of a year.
    let shifted = (month + 10) % 12;
    let year = if month < 2 { year - 1 } else { year };
    let before = 365 * year + year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    let before = before + (shifted * 153 + 2) / 5;
    (days, (before + 2).rem_euclid(7))
}

/// The volume of the usual sound card.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Volume {
    /// From 0 to 1.
    pub level: f32,
    pub is_muted: bool,
}

const READ: u32 = 0x8004_4d00;
const WRITE: u32 = 0xc004_4d00;
const LEVEL: u32 = 0;
const MUTE: u32 = 28;
/// Whether this card is the usual one, whatever the kernel finds best
const CHOSEN: u32 = 111;

fn ask(request: u32, value: u32) -> Option<u32> {
    ask_of("/dev/mixer", request, value)
}

fn ask_of(mixer: &str, request: u32, value: u32) -> Option<u32> {
    let mixer = File::open(mixer).ok()?;
    let mut value = value;
    // SAFETY: these requests read and write one number.
    let result = unsafe { libc::ioctl(mixer.as_raw_fd(), request as _, &raw mut value) };
    (result >= 0).then_some(value)
}

impl Volume {
    /// Nothing without a card, or if the user may not use it.
    pub fn read() -> Option<Self> {
        let sides = ask(READ | LEVEL, 0)?;
        let level = (sides & 0xff).max(sides >> 8 & 0xff);
        Some(Self {
            level: level.min(100) as f32 / 100.0,
            is_muted: ask(READ | MUTE, 0)? & 1 != 0,
        })
    }

    pub fn set(self) {
        let level = (self.level.clamp(0.0, 1.0) * 100.0).round() as u32;
        ask(WRITE | LEVEL, level | level << 8);
        // The other bit is for recording.
        let others = ask(READ | MUTE, 0).unwrap_or(0) & !1;
        ask(WRITE | MUTE, others | u32::from(self.is_muted));
    }

    pub fn icon(self) -> &'static str {
        match self.level {
            _ if self.is_muted => "volume-x",
            ..0.01 => "volume",
            ..0.5 => "volume-1",
            _ => "volume-2",
        }
    }
}

/// Something that plays sound.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Output {
    number: usize,
    pub name: String,
    /// What does not choose a card is heard here.
    pub is_usual: bool,
}

impl Output {
    pub fn all() -> Vec<Self> {
        Self::parse(&fs::read_to_string("/proc/devices.txt").unwrap_or_default())
    }

    fn parse(text: &str) -> Vec<Self> {
        let parse = |line: &str| {
            let fields: Vec<&str> = line.split('\t').collect();
            let ["sound", number, _, playing, _, state, name] = fields[..] else {
                return None;
            };
            let output = Self {
                number: number.parse().ok()?,
                name: name.into(),
                is_usual: state == "usual",
            };
            (playing != "0").then_some(output)
        };
        text.lines().filter_map(parse).collect()
    }

    /// Leads all sound to the one with this name, or lets the kernel choose. Does nothing while it is not there.
    pub fn choose(name: Option<&str>) {
        for output in Self::all() {
            let wanted = u32::from(name == Some(&*output.name));
            let mixer = format!("/dev/mixer{}", output.number);
            if ask_of(&mixer, READ | CHOSEN, 0).is_some_and(|now| now != wanted) {
                ask_of(&mixer, WRITE | CHOSEN, wanted);
            }
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Network {
    /// The first interface with an address, and the address.
    pub address: Option<(String, String)>,
    /// There is a way to other networks.
    pub is_online: bool,
    /// That way has no cable.
    pub is_wireless: bool,
}

impl Network {
    pub fn read() -> Self {
        Self::parse(&fs::read_to_string("/proc/netinfo").unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let mut network = Self::default();
        for part in text.split("\n\n") {
            let find = |name: &str| {
                let mut lines = part.lines();
                let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(": "));
                value.filter(|value| *value != "none")
            };
            if let Some(address) = find("IP Address")
                && network.address.is_none()
            {
                let name = find("Interface").unwrap_or_default();
                network.address = Some((name.into(), address.into()));
            }
            if find("Default Gateway").is_some() {
                let is_wireless = find("Interface").is_some_and(|it| it.starts_with("wlan"));
                // A cable is used first.
                network.is_wireless = is_wireless && (network.is_wireless || !network.is_online);
                network.is_online = true;
            }
        }
        network
    }
}

/// How busy the processors are.
#[derive(Clone, Copy, Debug, Default)]
pub struct Load {
    /// The time that they worked, and all of it, when this was read last.
    last: (u64, u64),
    pub share: f32,
}

impl Load {
    pub fn read(&mut self) {
        let text = fs::read_to_string("/proc/stat").unwrap_or_default();
        let line = text.lines().next().unwrap_or_default();
        let times: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|it| it.parse().ok())
            .collect();
        let all: u64 = times.iter().sum();
        // The time without work, and that of waiting for disks.
        let idle: u64 = times.iter().skip(3).take(2).sum();
        let now = (all - idle, all);
        let passed = now.1.saturating_sub(self.last.1);
        if passed > 0 && self.last.1 > 0 {
            self.share = now.0.saturating_sub(self.last.0) as f32 / passed as f32;
        }
        self.last = now;
    }
}

/// How much of the memory is used, from 0 to 1.
pub fn used_memory() -> f32 {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let find = |name: &str| {
        let line = text.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_whitespace().next()?.parse::<f32>().ok()
    };
    match (find("MemTotal:"), find("MemAvailable:")) {
        (Some(all), Some(free)) if all > 0.0 => (1.0 - free / all).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

/// What `pkg` says about updates, and when it has said that. Nothing if there are none.
pub fn updates() -> Option<(SystemTime, String)> {
    const PLACE: &str = "/run/updates";
    let time = fs::metadata(PLACE).ok()?.modified().ok()?;
    let text = fs::read_to_string(PLACE).ok()?;
    Some((time, text.trim().to_owned()))
}

/// Some facts about the computer, with their names.
pub fn facts() -> Vec<(&'static str, String)> {
    let read = |path: &str| fs::read_to_string(path).unwrap_or_default();
    let value = |text: &str, name: &str| {
        let mut lines = text.lines();
        let value = lines.find_map(|line| line.strip_prefix(name)?.split_once(':'));
        value.map(|(_, value)| value.trim().to_string())
    };
    let processors = read("/proc/cpuinfo");
    let count = processors
        .lines()
        .filter(|line| line.starts_with("processor"))
        .count();
    let model = value(&processors, "model name").unwrap_or_default();
    let memory = read("/proc/meminfo");
    let amount = |name| {
        let amount = value(&memory, name)?;
        let kib: f64 = amount.split(' ').next()?.parse().ok()?;
        Some(kib / 1024.0 / 1024.0)
    };
    let total = amount("MemTotal").unwrap_or(0.0);
    let used = total - amount("MemAvailable").unwrap_or(total);
    let network = Network::read();
    let address = network
        .address
        .map(|(name, address)| format!("{address} ({name})"));
    let minutes = read("/proc/uptime")
        .split(' ')
        .next()
        .and_then(|it| it.parse::<f64>().ok())
        .unwrap_or(0.0) as u64
        / 60;
    vec![
        (
            tr!("Computer"),
            read("/proc/sys/kernel/hostname").trim().into(),
        ),
        (
            tr!("System"),
            tr!("Ristux {}", read("/proc/sys/kernel/osrelease").trim()),
        ),
        (tr!("Processor"), tr!("{}, {} threads", model, count)),
        (
            tr!("Memory"),
            tr!(
                "{} of {} GiB in use",
                format_args!("{used:.1}"),
                format_args!("{total:.1}")
            ),
        ),
        (
            tr!("Network"),
            address.unwrap_or_else(|| tr!("not connected").into()),
        ),
        (
            tr!("Running for"),
            tr!("{} h {} min", minutes / 60, minutes % 60),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outputs() {
        let text = "sound\t0\tusb-audio\t48000\t48000\t\tHeadset\npci\t1\n\
                    sound\t1\thda\t48000\t0\tusual\tHDMI\nsound\t2\thda\t0\t48000\t\tMicrophone\n";
        let all = Output::parse(text);
        let all: Vec<_> = all.iter().map(|it| (it.number, &*it.name, it.is_usual)).collect();
        assert_eq!(all, [(0, "Headset", false), (1, "HDMI", true)]);
    }

    #[test]
    fn months_start_on_the_right_day() {
        // A Tuesday, a Saturday, a Thursday, and a Friday.
        assert_eq!(month(2026, 11), (31, 1));
        assert_eq!(month(2000, 0), (31, 5));
        assert_eq!(month(2024, 1), (29, 3));
        assert_eq!(month(1999, 9), (31, 4));
        // Every month starts where the one before has ended.
        let mut next = month(1970, 0).1;
        assert_eq!(next, 3);
        for number in 0..12 * 200 {
            let (days, first) = month(1970 + number / 12, number % 12);
            assert_eq!(first, next, "{number}");
            next = (first + days) % 7;
        }
    }

    #[test]
    fn clocks_have_two_ways() {
        let mut time = Time {
            minute: 5,
            second: 9,
            ..Time::default()
        };
        assert_eq!(time.clock(true, false), "00:05");
        assert_eq!(time.clock(false, true), "12:05:09 AM");
        time.hour = 13;
        assert_eq!(time.clock(false, false), "1:05 PM");
        assert!(Time::now().year > 2000);
    }

    #[test]
    fn the_network_is_understood() {
        let none = "Interface: eth0\nIP Address: none\nDefault Gateway: none\n";
        let one = "Interface: eth1\nIP Address: 10.0.2.15\nDefault Gateway: 10.0.2.2\n";
        assert_eq!(Network::parse(none), Network::default());
        let network = Network::parse(&format!("{none}\n{one}"));
        assert!(network.is_online);
        assert_eq!(network.address, Some(("eth1".into(), "10.0.2.15".into())));
    }
}
