//! Keeps the clock right, as `timedatectl --service`. The unit is `timesync.service`.

use std::{
    fs,
    path::Path,
    process::ExitCode,
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use ristux_programs::dates;

use super::{
    asker::{self, Answer},
    kernel, local_minutes,
};

/// As those of systemd, with lines such as `NTP=192.168.0.1 time.example.org`.
const SETTINGS: &str = "/etc/systemd/timesyncd.conf";
/// Servers that everybody may ask.
const USUAL: &str = "time.cloudflare.com time.google.com";
/// What `timedatectl` shows.
pub const STATE: &str = "/run/timesync";
/// Its time is the last one that was right. A computer without a battery begins with it.
const LAST: &str = "/var/lib/timesync/clock";

/// A clock that is wrong by more than this, in nanoseconds, jumps. A smaller difference takes some
/// minutes, and nobody sees it.
const JUMP: i64 = 400_000_000;
/// Seconds between two questions, at first and when the clock is good.
const SHORTEST: u64 = 64;
const LONGEST: u64 = 2048;
/// Without an answer for so long, nobody should rely on the clock.
const TOO_LONG: Duration = Duration::from_secs(24 * 3600);

fn servers() -> Vec<String> {
    let text = fs::read_to_string(SETTINGS).unwrap_or_default();
    let of = |name: &str| {
        let lines = text.lines().filter_map(|line| line.split_once('='));
        let values = lines.filter(|(key, _)| key.trim() == name);
        let names = values.flat_map(|(_, value)| value.split_whitespace());
        names.map(str::to_owned).collect::<Vec<_>>()
    };
    let mut servers = of("NTP");
    let fallback = of("FallbackNTP");
    if fallback.is_empty() {
        servers.extend(USUAL.split(' ').map(str::to_owned));
    }
    servers.extend(fallback);
    servers
}

/// Tells the kernel that the hardware has local time, if somebody has chosen that. The difference
/// changes with summer and winter.
fn tell_zone() {
    if super::hardware_is_local() {
        let _ = kernel::set_hardware_ahead(local_minutes(dates::now()), None);
    }
}

/// Sets the clock to the last time that was right, if it is before that.
fn begin_with_last() {
    let changed = fs::metadata(LAST).and_then(|data| data.modified());
    let since = changed
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    let behind = since.map_or(0, |since| since.as_secs() as i64 - dates::now());
    if behind > 0 && kernel::jump(behind * 1_000_000_000).is_ok() {
        println!("The clock was {behind} s before the last time that was right.");
    }
}

fn save(answer: &Answer, interval: u64) {
    let Answer { name, address, sample } = answer;
    let text = format!(
        "server={name}\naddress={}\nstratum={}\noffset={}\ndelay={}\nerror={}\ntime={}\ninterval={interval}\n",
        address.ip(),
        sample.stratum,
        sample.offset,
        sample.delay,
        sample.error,
        dates::now()
    );
    let new = format!("{STATE}.new");
    if fs::write(&new, text).is_ok() {
        let _ = fs::rename(new, STATE);
    }
    if let Some(dir) = Path::new(LAST).parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(LAST, "");
}

/// As people read it.
pub fn readable(nanos: i64) -> String {
    match nanos.unsigned_abs() {
        0..1_000_000 => format!("{}us", nanos / 1000),
        1_000_000..1_000_000_000 => format!("{:.3}ms", nanos as f64 / 1e6),
        _ => format!("{:.3}s", nanos as f64 / 1e9),
    }
}

pub fn run() -> ExitCode {
    let Some(account) = asker::account() else {
        eprintln!("There is no user for the questions to servers.");
        // The unit says that this is not to be tried again.
        return ExitCode::from(78);
    };
    tell_zone();
    begin_with_last();
    let mut last: Option<Answer> = None;
    let mut answered = Instant::now();
    let (mut interval, mut failures) = (SHORTEST, 0u32);
    // The usual delay, to see when an answer was held up somewhere.
    let mut usual = i64::MAX / 8;
    loop {
        tell_zone();
        let seconds = match asker::ask(&account, &servers(), last.as_ref()) {
            Ok(answer) => {
                let Answer { name, address, sample } = &answer;
                if last.as_ref().is_none_or(|last| last.address != *address) {
                    println!("The time comes from {name} ({}).", address.ip());
                    usual = i64::MAX / 8;
                }
                let distance = sample.offset.abs();
                // It can only be wrong by half of the delay, so a late answer says less.
                let is_late = sample.delay > usual.saturating_mul(4) && distance < sample.delay / 2;
                usual = if is_late {
                    usual * 2
                } else {
                    usual.min(sample.delay.max(1_000_000))
                };
                if !is_late {
                    let moved = match distance > JUMP {
                        true => {
                            println!("The clock was wrong by {}.", readable(sample.offset));
                            kernel::jump(sample.offset)
                        }
                        false => kernel::drift(sample.offset),
                    };
                    let known = moved.and_then(|()| kernel::set_compared(Some(sample.error)));
                    if let Err(err) = known {
                        eprintln!(
                            "The clock cannot be set: {}",
                            ristux_programs::describe(&err)
                        );
                    }
                    interval = match distance {
                        0..10_000_000 => (interval * 2).min(LONGEST),
                        10_000_000..50_000_000 => interval,
                        _ => SHORTEST,
                    };
                    save(&answer, interval);
                }
                last = Some(answer);
                (answered, failures) = (Instant::now(), 0);
                interval
            }
            Err(problem) => {
                // Right after the start, the network may not be there yet.
                failures += 1;
                if failures == 5 {
                    eprintln!("No time from any server: {problem}");
                }
                if answered.elapsed() > TOO_LONG {
                    let _ = kernel::set_compared(None);
                }
                last = None;
                (1 << failures.min(9)).min(300)
            }
        };
        thread::sleep(Duration::from_secs(seconds));
    }
}
