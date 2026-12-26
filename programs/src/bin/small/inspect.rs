//! What the kernel says and counts: `dmesg`, `vmstat`, `pmap`, `pwdx`, and `sysctl`.

use std::{
    collections::HashMap,
    fs,
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};

use ristux_programs::{
    args::{self, Known},
    dates, describe,
    processes::{self, Process},
    regex::{self, Regex},
    terminal,
};

use crate::{Outcome, options, shown};

const DMESG_HELP: &str = "\
Usage: dmesg [OPTION]...
Show the messages of the kernel, or remove them from the next output.

  -C, --clear             remove them
  -c, --read-clear        show them and remove them
  -d, --show-delta        also the time between them
  -e, --reltime           times of the day, and the time between them
  -f, --facility LIST     only those of kern, user, daemon, and so on
  -H, --human             for people: colors, short times, page by page
  -J, --json              as JSON
  -k, --kernel            only those of the kernel
  -L, --color[=WHEN]      auto, always, or never
  -l, --level LIST        only emerg, alert, crit, err, warn, notice, info, or debug
  -P, --nopager           not page by page
  -r, --raw               as the kernel gives them
  -T, --ctime             times as dates
  -t, --notime            no times
  -u, --userspace         only those of programs
  -w, --follow            wait for new ones
  -W, --follow-new        only new ones
  -x, --decode            also the level and who wrote it
";

const DMESG: Known = Known {
    short: "CcDdeEF:f:HJkL::l:n:Pp::rSs:TtuVwWxh",
    long: &[
        ("clear", 'C'),
        ("read-clear", 'c'),
        ("console-off", 'D'),
        ("show-delta", 'd'),
        ("reltime", 'e'),
        ("console-on", 'E'),
        ("file=", 'F'),
        ("facility=", 'f'),
        ("human", 'H'),
        ("json", 'J'),
        ("kernel", 'k'),
        ("color=?", 'L'),
        ("level=", 'l'),
        ("console-level=", 'n'),
        ("nopager", 'P'),
        ("force-prefix", 'p'),
        ("raw", 'r'),
        ("syslog", 'S'),
        ("buffer-size=", 's'),
        ("ctime", 'T'),
        ("notime", 't'),
        ("userspace", 'u'),
        ("follow", 'w'),
        ("follow-new", 'W'),
        ("decode", 'x'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const LEVELS: [&str; 8] = [
    "emerg", "alert", "crit", "err", "warn", "notice", "info", "debug",
];
const FACILITIES: [&str; 12] = [
    "kern", "user", "mail", "daemon", "auth", "syslog", "lpr", "news", "uucp", "cron", "authpriv",
    "ftp",
];

struct Message {
    priority: u32,
    /// In microseconds after the start.
    time: u64,
    text: String,
}

/// Takes apart what `/dev/kmsg` gives.
fn parse_message(data: &[u8]) -> Option<Message> {
    let text = String::from_utf8_lossy(data);
    let (head, rest) = text.split_once(';')?;
    let mut fields = head.split(',');
    let priority = fields.next()?.parse().ok()?;
    let time = fields.nth(1)?.parse().ok()?;
    // Lines behind the first one are only for programs.
    let line = rest.split('\n').next().unwrap_or_default();
    let mut bytes = Vec::new();
    let mut at = 0;
    let line = line.as_bytes();
    while at < line.len() {
        let code = line
            .get(at + 2..at + 4)
            .filter(|_| line[at..].starts_with(b"\\x"));
        let code = code.and_then(|it| u8::from_str_radix(str::from_utf8(it).ok()?, 16).ok());
        match code {
            // The others could do something to the terminal.
            Some(byte) if byte == b'\\' || byte >= 0x80 || byte == b'\t' => {
                bytes.push(byte);
                at += 4;
            }
            _ => {
                bytes.push(line[at]);
                at += 1;
            }
        }
    }
    Some(Message {
        priority,
        time,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

struct Style {
    is_raw: bool,
    is_decoded: bool,
    has_colors: bool,
    is_json: bool,
    time: Time,
    booted: i64,
}

#[derive(Clone, Copy, PartialEq)]
enum Time {
    None,
    Seconds,
    Delta,
    Date,
    Relative,
}

impl Style {
    fn show(&self, message: &Message, last: &mut Option<u64>) -> String {
        let (level, facility) = (message.priority & 7, message.priority >> 3);
        let (seconds, micros) = (message.time / 1_000_000, message.time % 1_000_000);
        let since = message.time - last.unwrap_or(message.time).min(message.time);
        let parts = || dates::parts(self.booted + seconds as i64, false);
        let date = |format: &[u8]| {
            let text = dates::format(format, self.booted + seconds as i64, &parts());
            String::from_utf8_lossy(&text).into_owned()
        };
        let time = match self.time {
            Time::None => String::new(),
            Time::Seconds => format!("[{seconds:5}.{micros:06}] "),
            Time::Delta => format!(
                "[{seconds:5}.{micros:06} <{:5}.{:06}>] ",
                since / 1_000_000,
                since % 1_000_000
            ),
            Time::Date => format!("[{}] ", date(b"%a %b %e %H:%M:%S %Y")),
            Time::Relative => {
                let minute = |time: u64| (self.booted + (time / 1_000_000) as i64) / 60;
                match *last {
                    Some(last) if minute(last) == minute(message.time) => {
                        let text = format!("+{}.{:06}", since / 1_000_000, since % 1_000_000);
                        format!("[{text:>11}] ")
                    }
                    _ => format!("[{}] ", date(b"%b%e %H:%M")),
                }
            }
        };
        *last = Some(message.time);
        if self.is_raw {
            let time = format!("[{seconds:5}.{micros:06}] ");
            return format!("<{}>{time}{}", message.priority, message.text);
        }
        let mut line = String::new();
        if self.is_decoded {
            let facility = FACILITIES.get(facility as usize).unwrap_or(&"local");
            line.push_str(&format!("{facility:<6}:{:<6}: ", LEVELS[level as usize]));
        }
        if !self.has_colors {
            return line + &time + &message.text;
        }
        let time = match time.trim_end() {
            "" => String::new(),
            time => format!("\x1b[32m{time}\x1b[0m "),
        };
        let (start, end) = match level {
            0 | 1 => ("\x1b[7m\x1b[31m", "\x1b[0m"),
            2 => ("\x1b[1m\x1b[31m", "\x1b[0m"),
            3 => ("\x1b[31m", "\x1b[0m"),
            4 => ("\x1b[1m", "\x1b[0m"),
            _ => ("", ""),
        };
        // The part that names a driver or a subsystem.
        let text = &message.text;
        let name = text.find(": ").filter(|at| *at < 40 && start.is_empty());
        let text = match name {
            Some(at) => format!("\x1b[33m{}:\x1b[0m{}", &text[..at], &text[at + 1..]),
            None => format!("{start}{text}{end}"),
        };
        line + &time + &text
    }
}

pub fn dmesg() -> Outcome {
    let Some(found) = options(&DMESG, "dmesg", DMESG_HELP)? else {
        return Ok(0);
    };
    if found.has('h') {
        print!("{DMESG_HELP}");
        return Ok(0);
    }
    if found.has('V') {
        println!("dmesg (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if let Some(name) = found.rest.first() {
        return Err((
            1,
            format!(
                "bad usage: {}\nTry 'dmesg --help' for more information.",
                shown(name)
            ),
        ));
    }
    let list = |letter: char, names: &[&str], what: &str| {
        let Some(text) = found.value(letter) else {
            return Ok(None);
        };
        let mut all = Vec::new();
        for name in shown(text).split(',') {
            // With a plus, all on that side as well.
            let (start, end) = (name.strip_prefix('+'), name.strip_suffix('+'));
            let plain = start.or(end).unwrap_or(name);
            let at = names.iter().position(|it| *it == plain);
            let at = at.or_else(|| plain.parse().ok().filter(|it| *it < names.len()));
            let at = at.ok_or_else(|| (1, format!("unknown {what} '{name}'")))?;
            match (start, end) {
                (Some(_), _) => all.extend(at..names.len()),
                (_, Some(_)) => all.extend(0..=at),
                _ => all.push(at),
            }
        }
        Ok(Some(all))
    };
    let levels = list('l', &LEVELS, "level")?;
    let mut facilities = list('f', &FACILITIES, "facility")?;
    if found.has('k') {
        facilities = Some(vec![0]);
    } else if found.has('u') {
        facilities = Some((1..32).collect());
    }
    let syslog = |action: i32| {
        // SAFETY: These actions use no memory.
        let result =
            unsafe { libc::syscall(libc::SYS_syslog, action, std::ptr::null_mut::<u8>(), 0) };
        if result < 0 {
            let err = describe(&io::Error::last_os_error());
            return Err((1, format!("clear kernel buffer failed: {err}")));
        }
        Ok(())
    };
    if found.has('C') {
        syslog(5)?;
        return Ok(0);
    }
    if found.has('D') || found.has('E') || found.has('n') {
        return Ok(0);
    }
    let is_human = found.has('H');
    let to_terminal = io::stdout().is_terminal();
    let color = found.value('L').map(shown);
    let has_colors = match color.as_deref() {
        Some("always") => true,
        Some("never") => false,
        _ => to_terminal,
    };
    let time = match () {
        () if found.has('t') => Time::None,
        () if found.has('T') => Time::Date,
        () if found.has('e') || is_human => Time::Relative,
        () if found.has('d') => Time::Delta,
        () => Time::Seconds,
    };
    // Exact enough for dates, unlike the whole seconds of `boot_time`.
    let style = Style {
        is_raw: found.has('r'),
        is_decoded: found.has('x'),
        has_colors: has_colors && !found.has('r'),
        is_json: found.has('J'),
        time,
        booted: dates::now() - processes::uptime() as i64,
    };
    let is_wanted = |message: &Message| {
        let level = (message.priority & 7) as usize;
        let facility = (message.priority >> 3) as usize;
        levels.as_ref().is_none_or(|it| it.contains(&level))
            && facilities.as_ref().is_none_or(|it| it.contains(&facility))
    };
    let mut last = None;
    if let Some(file) = found.value('F') {
        let name = shown(file);
        let data = fs::read(&name)
            .map_err(|err| (1, format!("cannot open {name}: {}", describe(&err))))?;
        for line in String::from_utf8_lossy(&data).lines() {
            let message = raw_line(line);
            if is_wanted(&message) {
                println!("{}", style.show(&message, &mut last));
            }
        }
        return Ok(0);
    }
    let failed = |err: &io::Error| (1, format!("read kernel buffer failed: {}", describe(err)));
    let follows = found.has('w') || found.has('W');
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(if follows { 0 } else { libc::O_NONBLOCK })
        .open("/dev/kmsg");
    let mut file = file.map_err(|err| {
        // The same words as for the call, which has another error for the same reason.
        if err.kind() == io::ErrorKind::PermissionDenied {
            return failed(&io::Error::from_raw_os_error(libc::EPERM));
        }
        failed(&err)
    })?;
    const SEEK_DATA: i32 = 3;
    if found.has('W') {
        file.seek(SeekFrom::End(0)).map_err(|err| failed(&err))?;
    } else {
        // SAFETY: Only moves the position in a file that is open.
        unsafe { libc::lseek(std::os::fd::AsRawFd::as_raw_fd(&file), 0, SEEK_DATA) };
    }
    let mut buffer = vec![0; 8192];
    let mut messages = Vec::new();
    loop {
        let message = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(len) => parse_message(&buffer[..len]),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            // Some were lost, and the next one is there.
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => continue,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(failed(&err)),
        };
        let Some(message) = message.filter(&is_wanted) else {
            continue;
        };
        if follows {
            println!("{}", style.show(&message, &mut last));
            let _ = io::stdout().flush();
        } else {
            messages.push(message);
        }
    }
    let mut text = String::new();
    if style.is_json && !messages.is_empty() {
        text.push_str("{\n   \"dmesg\": [\n      ");
        let entries = messages.iter().map(|it| {
            let message = serde_json::Value::from(&*it.text);
            format!(
                "{{\n         \"pri\": {},\n         \"time\": {:5}.{:06},\n         \"msg\": {message}\n      }}",
                it.priority,
                it.time / 1_000_000,
                it.time % 1_000_000
            )
        });
        text.push_str(&entries.collect::<Vec<_>>().join(","));
        text.push_str("\n   ]\n}\n");
    } else {
        for message in &messages {
            text.push_str(&style.show(message, &mut last));
            text.push('\n');
        }
    }
    if is_human && to_terminal && !found.has('P') {
        terminal::page(&text).map_err(|err| (1, describe(&err)))?;
    } else {
        let _ = io::stdout().write_all(text.as_bytes());
    }
    if found.has('c') {
        syslog(5)?;
    }
    Ok(0)
}

/// A line as `dmesg --raw` prints it.
fn raw_line(line: &str) -> Message {
    let mut message = Message {
        priority: 6,
        time: 0,
        text: line.into(),
    };
    let mut rest = line;
    if let Some((number, after)) = rest.strip_prefix('<').and_then(|it| it.split_once('>'))
        && let Ok(number) = number.parse()
    {
        message.priority = number;
        rest = after;
    }
    if let Some((time, after)) = rest.strip_prefix('[').and_then(|it| it.split_once(']'))
        && let Some((seconds, micros)) = time.trim().split_once('.')
        && let (Ok(seconds), Ok(micros)) = (seconds.parse::<u64>(), micros.parse::<u64>())
    {
        message.time = seconds * 1_000_000 + micros;
        rest = after.strip_prefix(' ').unwrap_or(after);
    }
    message.text = rest.into();
    message
}

const VMSTAT_HELP: &str = "\
Usage: vmstat [OPTION]... [DELAY [COUNT]]
Show processes, memory, disk accesses, and the work of the processors.

  -a, --active          active and inactive memory
  -f, --forks           how many processes were started
  -n, --one-header      the names of the columns only once
  -s, --stats           all numbers, one in each line
  -S, --unit CHARACTER  k, K, m, or M
  -t, --timestamp       also the time
  -w, --wide            wider columns
";

const VMSTAT: Known = Known {
    short: "afnsS:twdDmp:yhV",
    long: &[
        ("active", 'a'),
        ("forks", 'f'),
        ("one-header", 'n'),
        ("stats", 's'),
        ("unit=", 'S'),
        ("timestamp", 't'),
        ("wide", 'w'),
        ("no-first", 'y'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// What `/proc` counts, at one time.
#[derive(Default)]
struct Counts {
    memory: HashMap<String, u64>,
    pages: HashMap<String, u64>,
    /// user, nice, system, idle, iowait, irq, softirq, steal, guest, guest nice
    cpu: [u64; 10],
    stat: HashMap<String, u64>,
}

impl Counts {
    fn read() -> Self {
        let pairs = |path: &str| -> HashMap<String, u64> {
            let text = fs::read_to_string(path).unwrap_or_default();
            let entry = |line: &str| {
                let mut fields = line.split_whitespace();
                Some((fields.next()?.to_string(), fields.next()?.parse().ok()?))
            };
            text.lines().filter_map(entry).collect()
        };
        let text = fs::read_to_string("/proc/stat").unwrap_or_default();
        let line = text.lines().next().unwrap_or_default();
        let mut cpu = [0; 10];
        for (count, field) in cpu.iter_mut().zip(line.split_whitespace().skip(1)) {
            *count = field.parse().unwrap_or(0);
        }
        Self {
            memory: processes::numbers_in("/proc/meminfo").unwrap_or_default(),
            pages: pairs("/proc/vmstat"),
            cpu,
            stat: pairs("/proc/stat"),
        }
    }

    fn memory(&self, name: &str) -> u64 {
        self.memory.get(name).copied().unwrap_or(0)
    }

    fn page(&self, name: &str) -> u64 {
        self.pages.get(name).copied().unwrap_or(0)
    }

    fn stat(&self, name: &str) -> u64 {
        self.stat.get(name).copied().unwrap_or(0)
    }

    fn cache(&self) -> u64 {
        self.memory("Cached") + self.memory("SReclaimable")
    }
}

pub fn vmstat() -> Outcome {
    let Some(found) = options(&VMSTAT, "vmstat", VMSTAT_HELP)? else {
        return Ok(0);
    };
    if found.has('h') {
        print!("{VMSTAT_HELP}");
        return Ok(0);
    }
    if found.has('V') {
        println!("vmstat (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if found.has('d') || found.has('D') || found.has('m') || found.has('p') {
        return Err((
            1,
            "numbers of disks and slabs are not counted; see lsblk".into(),
        ));
    }
    let mut numbers = Vec::new();
    for text in &found.rest {
        let text = shown(text);
        let number: u64 = text
            .parse()
            .ok()
            .filter(|it| *it > 0)
            .ok_or_else(|| (1, format!("failed to parse argument: '{text}'")))?;
        numbers.push(number);
    }
    let delay = numbers.first().copied();
    let count = numbers
        .get(1)
        .copied()
        .unwrap_or(if delay.is_some() { u64::MAX } else { 1 });
    let unit = match found.value('S') {
        None | Some(b"K") => 1024,
        Some(b"k") => 1000,
        Some(b"m") => 1_000_000,
        Some(b"M") => 1024 * 1024,
        Some(_) => return Err((1, "-S requires k, K, m or M (default is KiB)".into())),
    };
    let size = |kib: u64| (u128::from(kib) * 1024 / unit) as u64;
    let mut old = Counts::default();
    let mut new = Counts::read();
    if found.has('f') {
        println!("{:13} forks", new.stat("processes"));
        return Ok(0);
    }
    if found.has('s') {
        let name = match unit {
            1024 => "K",
            1000 => "k",
            1_000_000 => "m",
            _ => "M",
        };
        let used = new
            .memory("MemTotal")
            .saturating_sub(new.memory("MemAvailable"));
        let swap_used = new.memory("SwapTotal") - new.memory("SwapFree");
        for (value, text) in [
            (new.memory("MemTotal"), "total memory"),
            (used, "used memory"),
            (new.memory("Active"), "active memory"),
            (new.memory("Inactive"), "inactive memory"),
            (new.memory("MemFree"), "free memory"),
            (new.memory("Buffers"), "buffer memory"),
            (new.cache(), "swap cache"),
            (new.memory("SwapTotal"), "total swap"),
            (swap_used, "used swap"),
            (new.memory("SwapFree"), "free swap"),
        ] {
            println!("{:13} {name} {text}", size(value));
        }
        let cpu = &new.cpu;
        for (value, text) in [
            (cpu[0], "non-nice user cpu ticks"),
            (cpu[1], "nice user cpu ticks"),
            (cpu[2], "system cpu ticks"),
            (cpu[3], "idle cpu ticks"),
            (cpu[4], "IO-wait cpu ticks"),
            (cpu[5], "IRQ cpu ticks"),
            (cpu[6], "softirq cpu ticks"),
            (cpu[7], "stolen cpu ticks"),
            (cpu[8], "non-nice guest cpu ticks"),
            (cpu[9], "nice guest cpu ticks"),
            (new.page("pgpgin"), "K paged in"),
            (new.page("pgpgout"), "K paged out"),
            (new.page("pswpin"), "pages swapped in"),
            (new.page("pswpout"), "pages swapped out"),
            (new.stat("intr"), "interrupts"),
            (new.stat("ctxt"), "CPU context switches"),
            (new.stat("btime"), "boot time"),
            (new.stat("processes"), "forks"),
        ] {
            println!("{value:13} {text}");
        }
        return Ok(0);
    }
    let (is_wide, is_active) = (found.has('w'), found.has('a'));
    let zone = dates::format(b"%Z", dates::now(), &dates::parts(dates::now(), false));
    let head = || {
        let (first, second) = if is_active {
            ("inact", "active")
        } else {
            ("buff", "cache")
        };
        let (mut top, mut names) = if is_wide {
            (
                String::from(
                    "--procs-- -----------------------memory---------------------- ---swap-- \
                     -----io---- -system-- ----------cpu----------",
                ),
                format!(
                    "   r    b         swpd         free {first:>12} {second:>12}   si   so    bi    \
                     bo   in   cs  us  sy  id  wa  st  gu"
                ),
            )
        } else {
            (
                String::from(
                    "procs -----------memory---------- ---swap-- -----io---- -system-- \
                     -------cpu-------",
                ),
                format!(
                    " r  b   swpd   free {first:>6} {second:>6}   si   so    bi    bo   in   cs us sy \
                     id wa st gu"
                ),
            )
        };
        if found.has('t') {
            top.push_str(" -----timestamp-----");
            names.push_str(&format!(" {:>19}", String::from_utf8_lossy(&zone)));
        }
        println!("{top}\n{names}");
    };
    // Again when the old one has left the screen.
    let height = terminal::size(1)
        .map_or(22, |it| it.0.saturating_sub(3))
        .max(1) as u64;
    let mut shown_ones = 0;
    let mut is_first = true;
    let mut round = 0;
    while round < count {
        let seconds = if is_first {
            processes::uptime().max(1.0)
        } else {
            delay.unwrap_or(1) as f64
        };
        let skips = is_first && found.has('y') && delay.is_some();
        if !skips {
            if shown_ones == 0 || (!found.has('n') && shown_ones % height == 0) {
                head();
            }
            shown_ones += 1;
            round += 1;
            let cpu: Vec<u64> = new
                .cpu
                .iter()
                .zip(&old.cpu)
                .map(|(a, b)| a.saturating_sub(*b))
                .collect();
            let all = cpu[..8].iter().sum::<u64>().max(1);
            let part = |ticks: u64| (ticks * 100 + all / 2) / all;
            let guest = cpu[8] + cpu[9];
            let rate = |now: u64, before: u64| (now.saturating_sub(before) as f64 / seconds) as u64;
            let page = |name: &str| rate(new.page(name), old.page(name));
            let stat = |name: &str| rate(new.stat(name), old.stat(name));
            let (first, second) = if is_active {
                (new.memory("Inactive"), new.memory("Active"))
            } else {
                (new.memory("Buffers"), new.cache())
            };
            let values = [
                new.stat("procs_running").saturating_sub(1),
                new.stat("procs_blocked"),
                size(new.memory("SwapTotal") - new.memory("SwapFree")),
                size(new.memory("MemFree")),
                size(first),
                size(second),
                page("pswpin"),
                page("pswpout"),
                page("pgpgin"),
                page("pgpgout"),
                stat("intr"),
                stat("ctxt"),
                part((cpu[0] + cpu[1]).saturating_sub(guest)),
                part(cpu[2] + cpu[5] + cpu[6]),
                part(cpu[3]),
                part(cpu[4]),
                part(cpu[7]),
                part(guest),
            ];
            let widths: [usize; 18] = if is_wide {
                [4, 4, 12, 12, 12, 12, 4, 4, 5, 5, 4, 4, 3, 3, 3, 3, 3, 3]
            } else {
                [2, 2, 6, 6, 6, 6, 4, 4, 5, 5, 4, 4, 2, 2, 2, 2, 2, 2]
            };
            let mut line = String::new();
            for (at, (value, width)) in values.iter().zip(widths).enumerate() {
                if at > 0 {
                    line.push(' ');
                }
                line.push_str(&format!("{value:>width$}"));
            }
            if found.has('t') {
                let now = dates::now();
                let time = dates::format(b"%Y-%m-%d %H:%M:%S", now, &dates::parts(now, false));
                line.push_str(&format!(" {}", String::from_utf8_lossy(&time)));
            }
            println!("{line}");
            let _ = io::stdout().flush();
        }
        is_first = false;
        if round < count {
            std::thread::sleep(Duration::from_secs(delay.unwrap_or(1)));
            old = std::mem::replace(&mut new, Counts::read());
        }
    }
    Ok(0)
}

const PMAP_HELP: &str = "\
Usage: pmap [OPTION]... PID...
Show the memory of processes.

  -d, --device     where it is in the files
  -p, --show-path  the whole names of files
  -q, --quiet      no first and last line
  -x, --extended   how much of it is there, and changed
  -A, --range LOW,HIGH  only these addresses
";

const PMAP: Known = Known {
    short: "dpqxXA:hV",
    long: &[
        ("device", 'd'),
        ("show-path", 'p'),
        ("quiet", 'q'),
        ("extended", 'x'),
        ("range=", 'A'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn pmap() -> Outcome {
    let Some(found) = options(&PMAP, "pmap", PMAP_HELP)? else {
        return Ok(0);
    };
    if found.rest.is_empty() || found.has('h') {
        eprint!("{PMAP_HELP}");
        return Ok(1);
    }
    let hex = |text: &str| u64::from_str_radix(text.trim_start_matches("0x"), 16).ok();
    let range = found.value('A').map(shown);
    let range = range
        .as_deref()
        .map(|text| text.split_once(',').unwrap_or((text, "")));
    let low = range.and_then(|it| hex(it.0)).unwrap_or(0);
    let high = range.and_then(|it| hex(it.1)).unwrap_or(u64::MAX);
    let mut status = 0;
    for text in &found.rest {
        let text = shown(text);
        let pid = text
            .trim_start_matches("/proc/")
            .trim_end_matches('/')
            .to_string();
        if pid.parse::<u32>().is_err() {
            eprint!("{PMAP_HELP}");
            return Ok(1);
        }
        let Some(process) = Process::read(&pid) else {
            status = 42;
            continue;
        };
        if !found.has('q') {
            println!("{pid}:   {}", process.command_line());
        }
        let is_long = found.has('x');
        let details = fs::read_to_string(format!("/proc/{pid}/smaps"));
        let has_details = details.is_ok();
        let maps = details.or_else(|_| fs::read_to_string(format!("/proc/{pid}/maps")));
        let Ok(maps) = maps else {
            status = 1;
            continue;
        };
        if !found.has('q') {
            if is_long {
                println!("Address           Kbytes     RSS   Dirty Mode  Mapping");
            } else if found.has('d') {
                println!("Address           Kbytes Mode  Offset           Device    Mapping");
            }
        }
        // Each part, with the resident and the changed KiB.
        let mut parts: Vec<(&str, u64, u64)> = Vec::new();
        for line in maps.lines() {
            let is_part = line.split_once('-').is_some_and(|it| hex(it.0).is_some());
            if is_part {
                parts.push((line, 0, 0));
            } else if let Some(last) = parts.last_mut()
                && let Some((name, value)) = line.split_once(':')
            {
                let value = value
                    .split_whitespace()
                    .next()
                    .and_then(|it| it.parse::<u64>().ok());
                match name {
                    "Rss" => last.1 = value.unwrap_or(0),
                    "Shared_Dirty" | "Private_Dirty" => last.2 += value.unwrap_or(0),
                    _ => {}
                }
            }
        }
        let (mut total, mut resident, mut changed) = (0, 0, 0);
        let (mut private, mut shared) = (0, 0);
        for (line, rss, dirty) in parts {
            let mut fields = line.split_whitespace();
            let (Some(addresses), Some(rights), Some(offset), Some(device), Some(_)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            let name = fields.collect::<Vec<_>>().join(" ");
            let Some((start, end)) = addresses.split_once('-') else {
                continue;
            };
            let (start, end) = (hex(start).unwrap_or(0), hex(end).unwrap_or(0));
            if end <= low || start > high {
                continue;
            }
            let size = (end - start) / 1024;
            total += size;
            resident += rss;
            changed += dirty;
            if rights.ends_with('s') {
                shared += size;
            } else if rights.contains('w') {
                private += size;
            }
            let mode = format!(
                "{}{}-",
                &rights[..3],
                if rights.ends_with('s') { "s" } else { "-" }
            );
            let name = match &*name {
                "" | "[heap]" => "  [ anon ]".into(),
                "[stack]" => "  [ stack ]".into(),
                name if found.has('p') || !name.starts_with('/') => name.to_string(),
                name => name.rsplit('/').next().unwrap_or(name).to_string(),
            };
            if is_long {
                println!("{start:016x} {size:>7} {rss:>7} {dirty:>7} {mode} {name}");
            } else if found.has('d') {
                let (major, minor) = device.split_once(':').unwrap_or(("0", "0"));
                let offset = hex(offset).unwrap_or(0);
                let device = format!("{:0>3}:{:0>5}", major, minor);
                println!("{start:016x} {size:>7} {mode} {offset:016x} {device} {name}");
            } else {
                println!("{start:016x} {:>7} {mode} {name}", format!("{size}K"));
            }
        }
        if found.has('q') {
            continue;
        }
        if is_long {
            println!("---------------- ------- ------- ------- ");
            let _ = has_details;
            println!("total kB         {total:>7} {resident:>7} {changed:>7}");
        } else if found.has('d') {
            println!("mapped: {total}K    writeable/private: {private}K    shared: {shared}K");
        } else {
            println!(" total {:>17}", format!("{total}K"));
        }
    }
    Ok(status)
}

pub fn pwdx() -> Outcome {
    let mut status = 0;
    let given = args::all();
    let help = "Usage: pwdx PID...\nShow the directories that processes are in.\n";
    match given.first().map(|it| &**it) {
        None => {
            eprint!("{help}");
            return Ok(1);
        }
        Some(b"-h" | b"--help") => {
            print!("{help}");
            return Ok(0);
        }
        Some(b"-V" | b"--version") => {
            println!("pwdx (ristux) {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        _ => {}
    }
    for text in given {
        let text = shown(&text);
        let pid = text.trim_start_matches("/proc/");
        if pid.parse::<u32>().is_err() {
            return Err((1, format!("invalid process id: {text}")));
        }
        match fs::read_link(format!("/proc/{pid}/cwd")) {
            Ok(path) => println!("{text}: {}", path.display()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                eprintln!("{text}: No such process");
                status = 1;
            }
            Err(err) => {
                eprintln!("{text}: {}", describe(&err));
                status = 1;
            }
        }
    }
    Ok(status)
}

const SYSCTL_HELP: &str = "\
Usage: sysctl [OPTION]... [NAME[=VALUE]]...
Show or change settings of the kernel, which are the files in /proc/sys.

  -a, --all            all of them
  -b, --binary         only the values, without line ends
  -e, --ignore         nothing about unknown names
  -N, --names          only the names
  -n, --values         only the values
  -p, --load[=FILE]    the settings in files (/etc/sysctl.conf)
  -q, --quiet          nothing about what was changed
  -r, --pattern EXPRESSION  only names that fit
      --system         the settings in all files of the system
  -w, --write          only changes
";

const SYSCTL: Known = Known {
    short: "aAXbeNnop::qr:wxhV",
    long: &[
        ("all", 'a'),
        ("binary", 'b'),
        ("ignore", 'e'),
        ("names", 'N'),
        ("values", 'n'),
        ("load=?", 'p'),
        ("quiet", 'q'),
        ("pattern=", 'r'),
        ("system", '\u{3}'),
        ("write", 'w'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// The path of a setting. Whichever sign comes first separates the parts.
fn setting_path(name: &str) -> String {
    let first = name.find(['.', '/']).map(|at| name.as_bytes()[at]);
    let path = match first {
        Some(b'.') => name
            .chars()
            .map(|it| match it {
                '.' => '/',
                '/' => '.',
                it => it,
            })
            .collect(),
        _ => name.to_string(),
    };
    format!("/proc/sys/{path}")
}

fn setting_name(path: &Path) -> String {
    let path = path.to_string_lossy();
    let name = path.strip_prefix("/proc/sys/").unwrap_or(&path);
    let swap = |it| match it {
        '/' => '.',
        '.' => '/',
        it => it,
    };
    name.chars().map(swap).collect()
}

struct Settings {
    has_names: bool,
    has_values: bool,
    is_binary: bool,
    ignores_unknown: bool,
    is_quiet: bool,
    status: u8,
}

impl Settings {
    fn show(&mut self, path: &Path, is_one: bool) {
        let name = setting_name(path);
        if path.is_dir() {
            let mut names: Vec<_> = fs::read_dir(path).into_iter().flatten().flatten().collect();
            names.sort_by_key(std::fs::DirEntry::file_name);
            for entry in names {
                self.show(&entry.path(), false);
            }
            return;
        }
        if !self.has_values && self.has_names {
            println!("{name}");
            return;
        }
        let text = match fs::read(path) {
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(err) => {
                match err.kind() {
                    io::ErrorKind::PermissionDenied => {
                        eprintln!("sysctl: permission denied on key '{name}'");
                    }
                    _ if is_one => eprintln!("sysctl: reading key \"{name}\": {}", describe(&err)),
                    _ => return,
                }
                self.status = 1;
                return;
            }
        };
        if self.is_binary {
            print!("{}", text.trim_end_matches('\n'));
            return;
        }
        for line in text.lines() {
            if self.has_names {
                println!("{name} = {line}");
            } else {
                println!("{line}");
            }
        }
    }

    fn set(&mut self, name: &str, value: &str, may_fail: bool) {
        let path = setting_path(name);
        // Linux says this about those that nobody can change, and calls it no error.
        let is_fixed = fs::metadata(&path).is_ok_and(|it| it.permissions().readonly());
        if is_fixed {
            let name = setting_name(Path::new(&path));
            eprintln!("sysctl: setting key \"{name}\": Operation not permitted");
            return;
        }
        let file = fs::OpenOptions::new().write(true).open(&path);
        let shown_name = setting_name(Path::new(&path));
        let result = file.and_then(|mut file| file.write_all(format!("{value}\n").as_bytes()));
        match result {
            Ok(()) if self.is_quiet => {}
            Ok(()) if self.is_binary => print!("{value}"),
            Ok(()) if !self.has_names => println!("{value}"),
            Ok(()) if !self.has_values => println!("{shown_name}"),
            Ok(()) => println!("{shown_name} = {value}"),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !self.ignores_unknown {
                    eprintln!("sysctl: cannot stat {path}: {}", describe(&err));
                    self.status = 1;
                }
            }
            Err(err) => {
                let is_denied = err.raw_os_error() == Some(libc::EACCES);
                if is_denied {
                    eprintln!("sysctl: permission denied on key \"{shown_name}\"");
                } else {
                    eprintln!("sysctl: setting key \"{shown_name}\": {}", describe(&err));
                }
                self.status |= u8::from(!may_fail);
            }
        }
    }

    fn load(&mut self, file: &str) {
        let data = if file == "-" {
            let mut data = Vec::new();
            io::stdin().read_to_end(&mut data).map(|_| data)
        } else {
            fs::read(file)
        };
        let data = match data {
            Ok(data) => data,
            Err(err) => {
                eprintln!("sysctl: cannot open \"{file}\": {}", describe(&err));
                self.status = 1;
                return;
            }
        };
        for (number, line) in String::from_utf8_lossy(&data).lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            // A minus says that it does not matter whether it works.
            let (may_fail, line) = line
                .strip_prefix('-')
                .map_or((false, line), |it| (true, it));
            match line.split_once('=') {
                Some((name, value)) => self.set(name.trim(), value.trim(), may_fail),
                None => eprintln!(
                    "sysctl: {file}({}): invalid syntax, continuing...",
                    number + 1
                ),
            }
        }
    }
}

pub fn sysctl() -> Outcome {
    let Some(found) = options(&SYSCTL, "sysctl", SYSCTL_HELP)? else {
        return Ok(0);
    };
    if found.has('h') {
        print!("{SYSCTL_HELP}");
        return Ok(0);
    }
    let mut settings = Settings {
        has_names: !found.has('n') && !found.has('b'),
        has_values: !found.has('N'),
        is_binary: found.has('b'),
        ignores_unknown: found.has('e'),
        is_quiet: found.has('q'),
        status: 0,
    };
    if found.has('\u{3}') {
        let mut files = Vec::new();
        for directory in ["/usr/lib/sysctl.d", "/run/sysctl.d", "/etc/sysctl.d"] {
            for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().ends_with(".conf") {
                    // The same name in a later directory replaces the file.
                    files.retain(|(old, _)| *old != name);
                    files.push((name, entry.path()));
                }
            }
        }
        files.sort();
        for (_, path) in files {
            println!("* Applying {} ...", path.display());
            settings.load(&path.to_string_lossy());
        }
        if Path::new("/etc/sysctl.conf").exists() {
            println!("* Applying /etc/sysctl.conf ...");
            settings.load("/etc/sysctl.conf");
        }
        return Ok(settings.status);
    }
    if found.has('p') {
        let mut files: Vec<String> = found.value('p').map(shown).into_iter().collect();
        files.extend(found.rest.iter().map(|it| shown(it)));
        if files.is_empty() {
            files.push("/etc/sysctl.conf".into());
        }
        for file in files {
            settings.load(&file);
        }
        return Ok(settings.status);
    }
    let pattern = match found.value('r') {
        Some(text) => {
            let regex = Regex::new(
                text,
                regex::Options {
                    syntax: regex::Syntax::Extended,
                    ..regex::Options::default()
                },
            );
            Some(regex.map_err(|err| (1, format!("{err}")))?)
        }
        None => None,
    };
    if found.has('a')
        || found.has('A')
        || found.has('X')
        || (pattern.is_some() && found.rest.is_empty())
    {
        let mut paths = Vec::new();
        list(Path::new("/proc/sys"), &mut paths);
        for path in paths {
            let name = setting_name(&path);
            if pattern
                .as_ref()
                .is_none_or(|it| it.is_match(name.as_bytes()))
            {
                settings.show(&path, false);
            }
        }
        return Ok(settings.status);
    }
    if found.rest.is_empty() {
        eprint!("{SYSCTL_HELP}");
        return Ok(1);
    }
    for text in &found.rest {
        let text = shown(text);
        if let Some((name, value)) = text.split_once('=') {
            settings.set(name.trim(), value.trim(), false);
            continue;
        }
        if found.has('w') {
            eprintln!("sysctl: \"{text}\" must be of the form name=value");
            settings.status = 1;
            continue;
        }
        let path = setting_path(&text);
        if let Err(err) = fs::metadata(&path) {
            if !settings.ignores_unknown {
                eprintln!("sysctl: cannot stat {path}: {}", describe(&err));
                settings.status = 1;
            }
            continue;
        }
        settings.show(Path::new(&path), true);
    }
    Ok(settings.status)
}

fn list(directory: &Path, paths: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            list(&path, paths);
        } else {
            paths.push(path);
        }
    }
}
