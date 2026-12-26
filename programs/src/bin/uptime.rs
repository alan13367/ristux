//! Shows how long the system has been running, like the `uptime` of procps.

use std::process::ExitCode;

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
    ristux_programs::end_with_reader();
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
    println!(" {}", processes::summary());
    ExitCode::SUCCESS
}
