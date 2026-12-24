//! Shows how much memory is used, like the `free` of procps.

use std::{process::ExitCode, thread, time::Duration};

use ristux_programs::{
    args::{self, Known},
    end_with_reader, processes,
};

const HELP: &str = "
Usage:
 free [options]

Options:
 -b, --bytes         show output in bytes
     --kilo          show output in kilobytes
     --mega          show output in megabytes
     --giga          show output in gigabytes
     --tera          show output in terabytes
     --peta          show output in petabytes
 -k, --kibi          show output in kibibytes
 -m, --mebi          show output in mebibytes
 -g, --gibi          show output in gibibytes
     --tebi          show output in tebibytes
     --pebi          show output in pebibytes
 -h, --human         show human-readable output
     --si            use powers of 1000 not 1024
 -l, --lohi          show detailed low and high memory statistics
 -L, --line          show output on a single line
 -t, --total         show total for RAM + swap
 -v, --committed     show committed memory and commit limit
 -s N, --seconds N   repeat printing every N seconds
 -c N, --count N     repeat printing N times, then exit
 -w, --wide          wide output

     --help     display this help and exit
 -V, --version  output version information and exit

For more details see free(1).
";

// Options without a letter have a digit or a capital here.
const KNOWN: Known = Known {
    short: "bkmghlLtvs:c:wV",
    long: &[
        ("bytes", 'b'),
        ("kilo", '1'),
        ("mega", '2'),
        ("giga", '3'),
        ("tera", '4'),
        ("peta", '5'),
        ("kibi", 'k'),
        ("mebi", 'm'),
        ("gibi", 'g'),
        ("tebi", '6'),
        ("pebi", '7'),
        ("human", 'h'),
        ("si", 'S'),
        ("lohi", 'l'),
        ("line", 'L'),
        ("total", 't'),
        ("committed", 'v'),
        ("seconds", 's'),
        ("count", 'c'),
        ("wide", 'w'),
        ("help", 'H'),
        ("version", 'V'),
    ],
    stops_early: false,
};

#[derive(Default)]
struct Style {
    /// How often to multiply the base, or nothing for as many as fit.
    power: Option<u32>,
    is_decimal: bool,
    has_low: bool,
    is_line: bool,
    has_total: bool,
    has_committed: bool,
    is_wide: bool,
}

impl Style {
    fn show(&self, kibibytes: u64) -> String {
        let bytes = kibibytes * 1024;
        let base: u64 = if self.is_decimal { 1000 } else { 1024 };
        if let Some(power) = self.power {
            return (bytes / base.pow(power)).to_string();
        }
        let (mark, room) = if self.is_decimal { ("", 4) } else { ("i", 5) };
        let plain = format!("{bytes}B");
        if plain.len() <= 4 {
            return plain;
        }
        let mut size = bytes as f64;
        for unit in ["K", "M", "G", "T"] {
            size /= base as f64;
            let exact = format!("{size:.1}{unit}{mark}");
            let short = format!("{}{unit}{mark}", size as u64);
            if let Some(text) = [exact, short].into_iter().find(|text| text.len() <= room) {
                return text;
            }
        }
        format!("{}P{mark}", (size / base as f64) as u64)
    }

    fn print(&self) -> std::io::Result<()> {
        let info = processes::numbers_in("/proc/meminfo")?;
        let get = |name: &str| info.get(name).copied().unwrap_or(0);
        let (total, free) = (get("MemTotal"), get("MemFree"));
        let available = get("MemAvailable").min(total);
        let used = total - available;
        let (buffers, cached) = (get("Buffers"), get("Cached") + get("SReclaimable"));
        let (swap, swap_free) = (get("SwapTotal"), get("SwapFree"));
        let swap_used = swap.saturating_sub(swap_free);
        if self.is_line {
            println!(
                "SwapUse {:>11} CachUse {:>11}  MemUse {:>11} MemFree {:>11} ",
                self.show(swap_used),
                self.show(buffers + cached),
                self.show(used),
                self.show(free)
            );
            return Ok(());
        }
        let row = |label: &str, values: &[u64]| {
            let values = values
                .iter()
                .map(|value| format!("{:>12}", self.show(*value)));
            println!("{label:<8}{}", values.collect::<String>());
        };
        let titles: &[&str] = match self.is_wide {
            true => &[
                "total",
                "used",
                "free",
                "shared",
                "buffers",
                "cache",
                "available",
            ],
            false => &["total", "used", "free", "shared", "buff/cache", "available"],
        };
        let titles = titles.iter().map(|title| format!("{title:>12}"));
        println!("{:8}{}", "", titles.collect::<String>());
        let shared = get("Shmem");
        match self.is_wide {
            true => row(
                "Mem:",
                &[total, used, free, shared, buffers, cached, available],
            ),
            false => row(
                "Mem:",
                &[total, used, free, shared, buffers + cached, available],
            ),
        }
        if self.has_low {
            row("Low:", &[total, total - free, free]);
            row("High:", &[0, 0, 0]);
        }
        row("Swap:", &[swap, swap_used, swap_free]);
        if self.has_total {
            row(
                "Total:",
                &[total + swap, used + swap_used, free + swap_free],
            );
        }
        if self.has_committed {
            let (limit, promised) = (get("CommitLimit"), get("Committed_AS"));
            row("Comm:", &[limit, promised, limit.saturating_sub(promised)]);
        }
        Ok(())
    }
}

fn main() -> ExitCode {
    end_with_reader();
    let fail = |message: &str| {
        eprintln!("free: {message}");
        ExitCode::FAILURE
    };
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprint!("free: {message}\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    let mut style = Style {
        power: Some(1),
        ..Style::default()
    };
    let (mut pause, mut count) = (None, None);
    for (letter, value) in found.options {
        let value = value.map(|value| String::from_utf8_lossy(&value).into_owned());
        let value = value.unwrap_or_default();
        match letter {
            'b' => style.power = Some(0),
            'k' => style.power = Some(1),
            'm' => style.power = Some(2),
            'g' => style.power = Some(3),
            '6' => style.power = Some(4),
            '7' => style.power = Some(5),
            '1'..='5' => {
                style.power = letter.to_digit(10);
                style.is_decimal = true;
            }
            'h' => style.power = None,
            'S' => style.is_decimal = true,
            'l' => style.has_low = true,
            'L' => style.is_line = true,
            't' => style.has_total = true,
            'v' => style.has_committed = true,
            'w' => style.is_wide = true,
            's' => match value.parse::<f64>() {
                Ok(seconds) if seconds > 0.0 && seconds < 1e9 => {
                    pause = Some(Duration::from_secs_f64(seconds));
                }
                _ => return fail(&format!("seconds argument `{value}' failed")),
            },
            'c' => match value.parse::<u64>() {
                Ok(number) if number > 0 => count = Some(number),
                _ => return fail(&format!("failed to parse count argument: '{value}'")),
            },
            'H' => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            _ => {
                println!("free from Ristux {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
        }
    }
    let count = count.unwrap_or(if pause.is_some() { u64::MAX } else { 1 });
    for round in 1..=count {
        if let Err(err) = style.print() {
            return fail(&format!(
                "/proc/meminfo: {}",
                ristux_programs::describe(&err)
            ));
        }
        if round < count {
            if !style.is_line {
                println!();
            }
            thread::sleep(pause.unwrap_or(Duration::from_secs(1)));
        }
    }
    ExitCode::SUCCESS
}
