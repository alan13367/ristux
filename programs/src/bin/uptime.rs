//! Shows how long the system has been running, like the `uptime` of procps.

use std::{collections::HashSet, fs, process::ExitCode};

use ristux_programs::{
    args::{self, Known},
    dates, processes,
};

const HELP: &str = "
Usage:
 uptime [options]

Options:
 -p, --pretty   show uptime in pretty format
 -h, --help     display this help and exit
 -s, --since    system up since
 -V, --version  output version information and exit

For more details see uptime(1).
";

const KNOWN: Known = Known {
    short: "phsV",
    long: &[
        ("pretty", 'p'),
        ("help", 'h'),
        ("since", 's'),
        ("version", 'V'),
    ],
    stops_early: false,
};

fn show_time(format: &str, time: i64) -> String {
    let parts = dates::parts(time, false);
    String::from_utf8_lossy(&dates::format(format.as_bytes(), time, &parts)).into_owned()
}

/// Such as `up 2 days, 1 hour, 5 minutes`.
fn pretty(seconds: u64) -> String {
    let minutes = seconds / 60;
    let parts = [
        (minutes / (60 * 24 * 7), "week"),
        (minutes / (60 * 24) % 7, "day"),
        (minutes / 60 % 24, "hour"),
        (minutes % 60, "minute"),
    ];
    let shown: Vec<String> = parts
        .iter()
        // The minutes also when there is nothing else.
        .filter(|(count, unit)| *count > 0 || minutes == 0 && *unit == "minute")
        .map(|(count, unit)| format!("{count} {unit}{}", if *count == 1 { "" } else { "s" }))
        .collect();
    format!("up {}", shown.join(", "))
}

fn main() -> ExitCode {
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprint!("uptime: {message}\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    let seconds = processes::uptime() as u64;
    match found.options.first().map(|option| option.0) {
        Some('p') => {
            println!("{}", pretty(seconds));
            return ExitCode::SUCCESS;
        }
        Some('h') => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Some('s') => {
            println!("{}", show_time("%Y-%m-%d %H:%M:%S", processes::boot_time()));
            return ExitCode::SUCCESS;
        }
        Some(_) => {
            println!("uptime from Ristux {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        None => {}
    }
    let (days, hours, minutes) = (seconds / 86400, seconds / 3600 % 24, seconds / 60 % 60);
    let mut text = format!("{} up ", show_time(" %H:%M:%S", dates::now()));
    if days > 0 {
        text += &format!("{days} day{}, ", if days == 1 { "" } else { "s" });
    }
    text += &match hours {
        0 => format!("{minutes} min, "),
        _ => format!("{hours:2}:{minutes:02}, "),
    };
    // Whoever logged in leads a session with a terminal. The others wait for somebody.
    let waits =
        |process: &processes::Process| process.name.ends_with("getty") || process.name == "login";
    let sessions = processes::all().into_iter();
    let sessions = sessions.filter(|process| {
        process.terminal != 0 && process.pid == process.session && !waits(process)
    });
    let users = sessions
        .map(|process| process.terminal)
        .collect::<HashSet<_>>()
        .len();
    text += &format!("{users:2} user{}, ", if users == 1 { "" } else { "s" });
    let loads = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let loads: Vec<&str> = loads.split_whitespace().take(3).collect();
    println!("{text} load average: {}", loads.join(", "));
    ExitCode::SUCCESS
}
