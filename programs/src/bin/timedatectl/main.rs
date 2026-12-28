//! Shows and sets the time, the time zone, and where the time comes from, like the `timedatectl` of
//! systemd. `docs/services.md` has the design.

mod asker;
mod kernel;
mod service;
mod sntp;

use std::{
    collections::HashMap,
    fs, io,
    os::unix::fs::symlink,
    path::Path,
    process::{Command, ExitCode, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ristux_programs::{
    args::{self, Known},
    dates, describe,
};

const KNOWN: Known = Known {
    short: "p:Pah",
    long: &[
        ("property=", 'p'),
        ("value", 'v'),
        ("all", 'a'),
        ("no-pager", 'n'),
        ("no-ask-password", 'n'),
        ("adjust-system-clock", 'n'),
        ("service", 's'),
        ("ask", 'q'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

const HELP: &str = "\
timedatectl [OPTIONS...] COMMAND ...

Query or change system time and date settings.

Commands:
  status                   Show current time settings
  show                     Show properties of the time
  set-time TIME            Set system time
  set-timezone ZONE        Set system time zone
  list-timezones           Show known time zones
  set-local-rtc BOOL       Control whether RTC is in local time
  set-ntp BOOL             Enable or disable network time synchronization
  timesync-status          Show status of the time synchronization

Options:
  -h --help                Show this help message
     --version             Show package version
     --no-pager            Do not pipe output into a pager
  -p --property=NAME       Show only properties by this name
     --value               When showing properties, only print the value
";

const ZONES: &str = "/usr/share/zoneinfo";
const ZONE: &str = "/etc/localtime";
/// Its third line says whether the hardware has UTC or LOCAL time, as with `hwclock`.
const HARDWARE: &str = "/etc/adjtime";
const UNIT: &str = "timesync.service";

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let found = KNOWN.parse(args::all())?;
    let (mut names, mut only_value, mut is_asker) = (Vec::new(), false, false);
    for (letter, value) in found.options {
        match letter {
            'p' | 'P' => {
                only_value |= letter == 'P';
                let value = value.unwrap_or_default();
                let value = String::from_utf8_lossy(&value).into_owned();
                names.extend(value.split(',').map(str::to_owned));
            }
            'v' => only_value = true,
            's' => return Ok(service::run()),
            'q' => is_asker = true,
            'h' => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            'V' => {
                println!("timedatectl (Ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExitCode::SUCCESS);
            }
            _ => {}
        }
    }
    let words: Vec<_> = found
        .rest
        .iter()
        .map(|word| String::from_utf8_lossy(word))
        .collect();
    let words: Vec<&str> = words.iter().map(|word| &**word).collect();
    if is_asker {
        return Ok(asker::run(&words));
    }
    let done = match &words[..] {
        [] | ["status"] => status(),
        ["show"] => show(&names, only_value),
        ["set-time", time] => set_time(time),
        ["set-timezone", zone] => set_zone(zone),
        ["list-timezones"] => list_zones(),
        ["set-local-rtc", value] => set_local(truth(value)?),
        ["set-ntp", value] => set_service(truth(value)?),
        ["timesync-status"] => service_status(),
        [
            "set-time" | "set-timezone" | "set-local-rtc" | "set-ntp",
            ..,
        ] => Err(format!("Command verb '{}' needs one argument.", words[0])),
        [command, ..] => Err(format!("Unknown command verb '{command}'.")),
    };
    done.map(|()| ExitCode::SUCCESS)
}

fn truth(text: &str) -> Result<bool> {
    match text.to_ascii_lowercase().as_str() {
        "1" | "yes" | "y" | "true" | "t" | "on" => Ok(true),
        "0" | "no" | "n" | "false" | "f" | "off" => Ok(false),
        _ => Err(format!("Failed to parse boolean value '{text}'.")),
    }
}

/// How far the local time is ahead of UTC.
fn local_minutes(time: i64) -> i32 {
    (dates::parts(time, false).tm_gmtoff / 60) as i32
}

fn hardware_is_local() -> bool {
    let text = fs::read_to_string(HARDWARE).unwrap_or_default();
    text.lines()
        .nth(2)
        .is_some_and(|line| line.trim() == "LOCAL")
}

fn zone() -> String {
    let target = fs::read_link(ZONE).unwrap_or_default();
    let target = target.to_string_lossy();
    let name = target.split_once("zoneinfo/").map(|(_, name)| name);
    name.unwrap_or("UTC").to_owned()
}

fn written(format: &str, time: i64, in_utc: bool) -> String {
    let parts = dates::parts(time, in_utc);
    String::from_utf8_lossy(&dates::format(format.as_bytes(), time, &parts)).into_owned()
}

fn ask_services(words: &[&str]) -> bool {
    let mut command = Command::new("/bin/systemctl");
    command
        .args(words)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.status().is_ok_and(|status| status.success())
}

fn yes(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn status() -> Result<()> {
    let time = dates::now();
    let is_local = hardware_is_local();
    let hardware = if is_local {
        time + i64::from(local_minutes(time)) * 60
    } else {
        time
    };
    let has_service = ask_services(&["is-active", UNIT]);
    for (name, value) in [
        (
            "Local time",
            written("%a %Y-%m-%d %H:%M:%S %Z", time, false),
        ),
        (
            "Universal time",
            written("%a %Y-%m-%d %H:%M:%S UTC", time, true),
        ),
        ("RTC time", written("%a %Y-%m-%d %H:%M:%S", hardware, true)),
        (
            "Time zone",
            format!("{} ({})", zone(), written("%Z, %z", time, false)),
        ),
        (
            "System clock synchronized",
            yes(kernel::is_compared()).into(),
        ),
        (
            "NTP service",
            if has_service { "active" } else { "inactive" }.into(),
        ),
        ("RTC in local TZ", yes(is_local).into()),
    ] {
        println!("{name:>25}: {value}");
    }
    Ok(())
}

fn show(names: &[String], only_value: bool) -> Result<()> {
    let time = dates::now();
    let values = [
        ("Timezone", zone()),
        ("LocalRTC", yes(hardware_is_local()).into()),
        ("CanNTP", "yes".into()),
        ("NTP", yes(ask_services(&["is-active", UNIT])).into()),
        ("NTPSynchronized", yes(kernel::is_compared()).into()),
        ("TimeUSec", written("%a %Y-%m-%d %H:%M:%S %Z", time, false)),
    ];
    for (name, value) in values {
        if !names.is_empty() && !names.iter().any(|wanted| wanted == name) {
            continue;
        }
        match only_value {
            true => println!("{value}"),
            false => println!("{name}={value}"),
        }
    }
    Ok(())
}

fn check_root() -> Result<()> {
    // SAFETY: this has no arguments and cannot fail.
    match unsafe { libc::geteuid() } {
        0 => Ok(()),
        _ => Err("Only root can do this. Try it with 'sudo'.".into()),
    }
}

/// Reads times such as `2026-12-25 18:30:00`, `2026-12-25`, `18:30`, and `@1798225524`.
fn read_time(text: &str, now: i64) -> Option<i64> {
    if let Some(seconds) = text.strip_prefix('@') {
        return seconds.parse().ok().filter(|seconds| *seconds >= 0);
    }
    let mut parts = dates::parts(now, false);
    parts.tm_isdst = -1;
    let mut words = text.split_whitespace();
    let mut word = words.next()?;
    let mut has_time = false;
    if word.contains('-') {
        let mut numbers = word.split('-').map(|part| part.parse::<i32>().ok());
        parts.tm_year = numbers.next()??.checked_sub(1900)?;
        parts.tm_mon = numbers.next()?? - 1;
        parts.tm_mday = numbers.next()??;
        if numbers.next().is_some()
            || !(0..12).contains(&parts.tm_mon)
            || !(1..=31).contains(&parts.tm_mday)
        {
            return None;
        }
        word = words.next().unwrap_or("");
    }
    (parts.tm_hour, parts.tm_min, parts.tm_sec) = (0, 0, 0);
    if !word.is_empty() {
        has_time = true;
        let mut numbers = word.split(':').map(|part| part.parse::<i32>().ok());
        parts.tm_hour = numbers.next()??;
        parts.tm_min = numbers.next()??;
        parts.tm_sec = numbers.next().unwrap_or(Some(0))?;
        let is_right = (0..24).contains(&parts.tm_hour)
            && (0..60).contains(&parts.tm_min)
            && (0..=60).contains(&parts.tm_sec);
        if numbers.next().is_some() || !is_right {
            return None;
        }
    }
    let (day, month) = (parts.tm_mday, parts.tm_mon);
    let time = dates::time(&mut parts, false);
    // The library would make the first of March out of the 30th of February.
    let is_real = parts.tm_mday == day && parts.tm_mon == month;
    (words.next().is_none() && is_real && (has_time || text.contains('-'))).then_some(time)
}

fn set_time(text: &str) -> Result<()> {
    let time = read_time(text, dates::now())
        .ok_or_else(|| format!("Failed to parse time specification '{text}': Invalid argument"))?;
    check_root()?;
    if ask_services(&["is-active", UNIT]) {
        return Err("Failed to set time: Automatic time synchronization is enabled".into());
    }
    let minutes = if hardware_is_local() {
        local_minutes(time)
    } else {
        0
    };
    kernel::set_hardware_ahead(minutes, Some(Duration::from_secs(time as u64)))
        .map_err(|err| format!("Failed to set time: {}", describe(&err)))
}

fn set_zone(name: &str) -> Result<()> {
    let place = Path::new(ZONES).join(name);
    let is_plain = name.split('/').all(|part| !matches!(part, "" | "." | ".."));
    let is_zone = is_plain && fs::read(&place).is_ok_and(|data| data.starts_with(b"TZif"));
    if !is_zone {
        return Err(format!(
            "Failed to set time zone: Invalid or not installed time zone '{name}'"
        ));
    }
    check_root()?;
    let new = format!("{ZONE}.new");
    let _ = fs::remove_file(&new);
    let done = symlink(&place, &new).and_then(|()| fs::rename(&new, ZONE));
    done.map_err(|err| format!("Failed to set time zone: {}", describe(&err)))?;
    if hardware_is_local() {
        write_hardware(true)?;
    }
    Ok(())
}

fn list_zones() -> Result<()> {
    fn look(dir: &Path, above: &str, found: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = format!("{above}{}", entry.file_name().to_string_lossy());
            if entry.path().is_dir() {
                look(&entry.path(), &format!("{name}/"), found)?;
            } else if fs::read(entry.path())?.starts_with(b"TZif") {
                found.push(name);
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    look(Path::new(ZONES), "", &mut found).map_err(|err| format!("{ZONES}: {}", describe(&err)))?;
    found.sort();
    for name in found {
        println!("{name}");
    }
    Ok(())
}

/// Gives the hardware the time in the way that was chosen.
fn write_hardware(is_local: bool) -> Result<()> {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let minutes = if is_local {
        local_minutes(time.as_secs() as i64)
    } else {
        0
    };
    let failed = |err| {
        format!(
            "Failed to set the clock of the hardware: {}",
            describe(&err)
        )
    };
    kernel::set_hardware_ahead(minutes, Some(time)).map_err(failed)
}

fn set_local(is_local: bool) -> Result<()> {
    check_root()?;
    let text = format!("0.0 0 0.0\n0\n{}\n", if is_local { "LOCAL" } else { "UTC" });
    fs::write(HARDWARE, text).map_err(|err| format!("{HARDWARE}: {}", describe(&err)))?;
    write_hardware(is_local)
}

fn set_service(is_wanted: bool) -> Result<()> {
    check_root()?;
    let verb = if is_wanted { "enable" } else { "disable" };
    match ask_services(&[verb, "--now", UNIT]) {
        true => Ok(()),
        false => Err(format!("Failed to set ntp: '{UNIT}' cannot be changed")),
    }
}

fn service_status() -> Result<()> {
    let text =
        fs::read_to_string(service::STATE).map_err(|_| "No server has told the time yet.")?;
    let values: HashMap<_, _> = text
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let word = |name: &str| values.get(name).copied().unwrap_or("");
    let number = |name: &str| word(name).parse::<i64>().unwrap_or(0);
    for (name, value) in [
        (
            "Server",
            format!("{} ({})", word("address"), word("server")),
        ),
        ("Poll interval", format!("{}s", word("interval"))),
        ("Stratum", word("stratum").into()),
        (
            "Last answer",
            written("%a %Y-%m-%d %H:%M:%S %Z", number("time"), false),
        ),
        ("Root distance", service::readable(number("error"))),
        ("Offset", service::readable(number("offset"))),
        ("Delay", service::readable(number("delay"))),
    ] {
        println!("{name:>13}: {value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let now = dates::time(&mut dates::parts(1_798_225_524, false), false);
        let read =
            |text: &str| read_time(text, now).map(|time| written("%Y-%m-%d %H:%M:%S", time, false));
        let today = written("%Y-%m-%d", now, false);
        assert_eq!(read("2027-03-04 05:06:07").unwrap(), "2027-03-04 05:06:07");
        assert_eq!(read("2027-03-04").unwrap(), "2027-03-04 00:00:00");
        assert_eq!(read("18:30").unwrap(), format!("{today} 18:30:00"));
        assert_eq!(read_time("@12", now), Some(12));
        for wrong in [
            "",
            "x",
            "2027-02-30",
            "2027-13-01",
            "25:00",
            "1:2:3:4",
            "2027-01-01 1:00 x",
            "@-1",
            "12",
        ] {
            assert_eq!(read(wrong), None, "{wrong}");
        }
    }
}
