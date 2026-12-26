//! Lines about files, and the numbers at the end.

use std::{
    fs::File,
    io::{self, Write},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use ristux_programs::dates;

use crate::{
    files::{Entry, join},
    options::Options,
    report,
    wire::{SharedOut, locked, tag},
};

/// What happens with a file, as both sides tell each other.
pub mod item {
    pub const SUM: u16 = 1 << 1;
    pub const SIZE: u16 = 1 << 2;
    pub const TIME: u16 = 1 << 3;
    pub const PERMS: u16 = 1 << 4;
    pub const OWNER: u16 = 1 << 5;
    pub const GROUP: u16 = 1 << 6;
    /// What the new file is made from comes next.
    pub const HAS_BASIS: u16 = 1 << 11;
    pub const HAS_NAME: u16 = 1 << 12;
    pub const NEW: u16 = 1 << 13;
    pub const LOCAL: u16 = 1 << 14;
    pub const TRANSFER: u16 = 1 << 15;
    pub const DETAILS: u16 = HAS_BASIS | HAS_NAME | LOCAL;
}

/// Counts what happened, for `--stats`.
#[derive(Default)]
pub struct Stats {
    /// Files, directories, links, devices, and special files.
    pub all: [AtomicU64; 5],
    pub new: [AtomicU64; 5],
    pub deleted: [AtomicU64; 5],
    pub transferred: AtomicU64,
    pub size: AtomicU64,
    pub transferred_size: AtomicU64,
    pub literal: AtomicU64,
    pub matched: AtomicU64,
    pub list_size: AtomicU64,
    pub list_time: AtomicU64,
    pub done: AtomicU64,
    pub received: AtomicU64,
}

pub fn add(counter: &AtomicU64, count: u64) {
    counter.fetch_add(count, Ordering::Relaxed);
}

pub fn get(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

fn kind_of(entry: &Entry) -> usize {
    match () {
        () if entry.is_file() => 0,
        () if entry.is_dir() => 1,
        () if entry.is_link() => 2,
        () if entry.is_device() => 3,
        () => 4,
    }
}

pub struct Log {
    /// Whether this side has the terminal.
    is_client: bool,
    /// Whether this side sends to another computer.
    is_sending: bool,
    format: Option<String>,
    itemize: u8,
    verbose: u8,
    shows_deletions: bool,
    is_dry: bool,
    is_human: u8,
    keeps_times: bool,
    shows_progress: bool,
    shows_total: bool,
    file: Option<Mutex<File>>,
    file_format: String,
    remote: Option<SharedOut>,
    host: String,
    pub stats: Stats,
    start: Instant,
}

static LOG: OnceLock<Log> = OnceLock::new();

pub fn log() -> &'static Log {
    LOG.get_or_init(|| Log::new(&Options::default(), false, false, None, ""))
}

impl Log {
    fn new(
        options: &Options,
        is_sending: bool,
        is_client: bool,
        remote: Option<SharedOut>,
        host: &str,
    ) -> Self {
        let shows_names = options
            .shows_names
            .unwrap_or(options.verbose > 0 || options.progress && !options.total_progress);
        let format = match &options.format {
            Some(format) => Some(format.clone()),
            None if options.itemize > 0 => Some("%i %n%L".into()),
            None if shows_names => Some("%n%L".into()),
            None => None,
        };
        let has_marks = format.as_ref().is_some_and(|format| format.contains("%i"));
        let file = options.log_file.as_ref().and_then(|path| {
            let file = File::options()
                .append(true)
                .create(true)
                .open(crate::files::path(path));
            file.inspect_err(|err| report::failed("open log-file", path, err))
                .ok()
        });
        Self {
            is_client,
            is_sending,
            itemize: if has_marks { options.itemize.max(1) } else { 0 },
            verbose: options.verbose,
            shows_deletions: options
                .shows_deletions
                .unwrap_or(options.verbose > 0 || format.is_some()),
            format,
            is_dry: options.is_dry,
            is_human: options.human,
            keeps_times: options.times,
            shows_progress: options.progress,
            shows_total: options.total_progress,
            file: file.map(Mutex::new),
            file_format: options
                .log_format
                .clone()
                .unwrap_or_else(|| "%i %n%L".into()),
            remote,
            host: host.to_owned(),
            stats: Stats::default(),
            start: Instant::now(),
        }
    }

    /// Whether files that stay as they are belong into the list, too.
    pub fn shows_all(&self) -> bool {
        self.itemize > 1 || self.verbose > 1
    }

    pub fn has_marks(&self) -> bool {
        self.itemize > 0
    }

    fn marks(&self, entry: &Entry, flags: u16) -> String {
        let has = |flag: u16| flags & flag != 0;
        let first = match () {
            () if has(item::LOCAL) && has(item::HAS_NAME) => 'h',
            () if has(item::LOCAL) => 'c',
            () if !has(item::TRANSFER) => '.',
            () if self.is_sending => '<',
            () => '>',
        };
        let kind = ['f', 'd', 'L', 'D', 'S'][kind_of(entry)];
        if has(item::NEW) {
            return format!("{first}{kind}+++++++++");
        }
        let time = if self.keeps_times { 't' } else { 'T' };
        let mut text = format!("{first}{kind}");
        for (flag, letter) in [
            (item::SUM, 'c'),
            (if entry.is_link() { 0 } else { item::SIZE }, 's'),
            (item::TIME, time),
            (item::PERMS, 'p'),
            (item::OWNER, 'o'),
            (item::GROUP, 'g'),
        ] {
            text.push(if has(flag) { letter } else { '.' });
        }
        text.push_str("...");
        if ".hc".contains(first) && text[2..].bytes().all(|byte| byte == b'.') {
            return format!("{first}{kind}         ");
        }
        text
    }

    fn line(
        &self,
        format: &str,
        entry: &Entry,
        dir: &[u8],
        marks: &str,
        name: Option<&[u8]>,
        verb: &str,
    ) -> Vec<u8> {
        let mut line = Vec::new();
        let mut letters = format.chars();
        while let Some(letter) = letters.next() {
            if letter != '%' {
                line.extend(letter.encode_utf8(&mut [0; 4]).bytes());
                continue;
            }
            // `%'10l` has a width, and a sign that asks for commas.
            let (mut width, mut has_commas, mut is_left) = (String::new(), false, false);
            let letter = loop {
                match letters.next() {
                    Some('\'') => has_commas = true,
                    Some('-') if width.is_empty() => is_left = true,
                    Some(digit) if digit.is_ascii_digit() => width.push(digit),
                    other => break other,
                }
            };
            let count = |number: u64| {
                if has_commas {
                    with_commas(number)
                } else {
                    number.to_string()
                }
            };
            let mut text = match letter {
                Some('n') => {
                    let mut name = report::shown(&entry.name);
                    if entry.is_dir() {
                        name.push(b'/');
                    }
                    name
                }
                Some('f') => {
                    let path = join(dir, &entry.name);
                    report::shown(path.strip_prefix(b"/").unwrap_or(&path))
                }
                Some('i') => marks.as_bytes().to_vec(),
                Some('L') => match name {
                    Some(name) if !name.is_empty() => [b" => ", &report::shown(name)[..]].concat(),
                    _ if entry.is_link() && !entry.link.is_empty() => {
                        [b" -> ", &report::shown(&entry.link)[..]].concat()
                    }
                    _ => Vec::new(),
                },
                Some('l') => count(entry.size).into_bytes(),
                Some('o') => verb.as_bytes().to_vec(),
                Some('t') => clock(dates::now(), b"%Y/%m/%d %H:%M:%S").into_bytes(),
                Some('M') => clock(entry.time, b"%Y/%m/%d-%H:%M:%S").into_bytes(),
                Some('B') => mode_text(entry.mode)[1..].as_bytes().to_vec(),
                Some('U') => entry.user.to_string().into_bytes(),
                Some('G') => entry.group.to_string().into_bytes(),
                Some('p') => std::process::id().to_string().into_bytes(),
                Some('h') => self.host.clone().into_bytes(),
                Some('b' | 'c') => count(entry.size).into_bytes(),
                Some('C') => entry
                    .sum
                    .iter()
                    .flatten()
                    .flat_map(|byte| format!("{byte:02x}").into_bytes())
                    .collect(),
                Some('%') => b"%".to_vec(),
                Some(other) => format!("%{other}").into_bytes(),
                None => b"%".to_vec(),
            };
            let space = width
                .parse()
                .unwrap_or(0usize)
                .min(1000)
                .saturating_sub(text.len());
            if is_left {
                text.extend(vec![b' '; space]);
            } else {
                line.extend(vec![b' '; space]);
            }
            line.extend(text);
        }
        line.push(b'\n');
        line
    }

    fn write(&self, line: &[u8]) {
        if let Some(file) = &self.file {
            let head = format!(
                "{} [{}] ",
                clock(dates::now(), b"%Y/%m/%d %H:%M:%S"),
                std::process::id()
            );
            let _ = locked(file).write_all(&[head.as_bytes(), line].concat());
        }
    }

    /// Says what happened with a file, if somebody wants to know it.
    pub fn item(&self, entry: &Entry, dir: &[u8], flags: u16, name: Option<&[u8]>) {
        if flags & item::NEW != 0 {
            add(&self.stats.new[kind_of(entry)], 1);
        }
        let is_change = flags & !item::DETAILS != 0;
        let marks = self.marks(entry, flags);
        let verb = if self.is_sending || self.host.is_empty() {
            "send"
        } else {
            "recv"
        };
        if is_change && self.file.is_some() {
            self.write(&self.line(&self.file_format, entry, dir, &marks, name, verb));
        }
        if !self.is_client {
            return;
        }
        let has_name = name.is_some_and(|name| !name.is_empty());
        let is_shown = flags & item::TRANSFER != 0
            || self.itemize > 1
            || self.itemize > 0 && is_change
            || flags & item::LOCAL != 0 && is_change
            || has_name
            || entry.is_dir() && is_change;
        if let Some(format) = self.format.as_ref().filter(|_| is_shown) {
            report::info(self.line(format, entry, dir, &marks, name, verb));
        }
    }

    pub fn count(&self, entries: &[Entry]) {
        for entry in entries.iter().filter(|entry| entry.is_active) {
            add(&self.stats.all[kind_of(entry)], 1);
            if entry.is_file() || entry.is_link() {
                add(&self.stats.size, entry.size);
            }
        }
    }

    fn total(&self) -> u64 {
        self.stats.all.iter().map(get).sum()
    }

    pub fn number(&self, number: u64) -> String {
        human(number, self.is_human)
    }

    /// Shows how far a file is, at the end or now and then.
    pub fn progress(&self, done: u64, size: u64, state: &mut Progress) {
        if !self.is_client || !(self.shows_progress || self.shows_total) {
            return;
        }
        let is_end = done == size;
        if !is_end && state.last.elapsed().as_millis() < 1000 {
            return;
        }
        // Those of all files together, or those of this one.
        let (done, size, start, is_line) = match self.shows_total {
            true => {
                add(&self.stats.done, done - state.done);
                (
                    get(&self.stats.done),
                    get(&self.stats.size),
                    self.start,
                    false,
                )
            }
            false => (done, size, state.start, is_end),
        };
        let time = start.elapsed().as_secs_f64().max(0.001);
        let since = state.last.elapsed().as_secs_f64().max(0.001);
        let rate = if is_end || self.shows_total {
            done as f64 / time
        } else {
            (done - state.done) as f64 / since
        };
        let left = if is_end {
            time
        } else {
            (size.saturating_sub(done)) as f64 / rate.max(1.0)
        } as u64;
        (state.last, state.done) = (Instant::now(), done.max(state.done));
        let mut rate = rate / 1024.0;
        let mut unit = "kB/s";
        for larger in ["MB/s", "GB/s"] {
            if rate > 1024.0 {
                (rate, unit) = (rate / 1024.0, larger);
            }
        }
        let share = (done * 100).checked_div(size).unwrap_or(100).min(100);
        let time = format!("{:4}:{:02}:{:02}", left / 3600, left / 60 % 60, left % 60);
        let end = match is_end {
            true => {
                let count = get(&self.stats.transferred);
                let left = self.total().saturating_sub(state.index + 1);
                format!(" (xfr#{count}, to-chk={left}/{})", self.total())
            }
            false => "  ".into(),
        };
        let line = format!(
            "\r{:>15} {share:3}% {rate:7.2}{unit} {time}{end}",
            self.number(done)
        );
        let _ = io::stdout().write_all(line.as_bytes());
        if is_line {
            let _ = io::stdout().write_all(b"\n");
        }
        let _ = io::stdout().flush();
        report::HAS_OPEN_LINE.store(!is_line, Ordering::Relaxed);
    }

    /// The numbers at the end.
    pub fn end(&self, sent: u64, received: u64, wants_stats: bool) {
        let stats = &self.stats;
        let kinds = |counters: &[AtomicU64; 5]| {
            let names = ["reg", "dir", "link", "dev", "special"];
            let parts: Vec<_> = counters
                .iter()
                .zip(names)
                .filter(|(counter, _)| get(counter) > 0)
                .map(|(counter, name)| format!("{name}: {}", self.number(get(counter))))
                .collect();
            let all = self.number(counters.iter().map(get).sum());
            if parts.is_empty() {
                all
            } else {
                format!("{all} ({})", parts.join(", "))
            }
        };
        let mut text = String::new();
        if wants_stats {
            let time = get(&stats.list_time) as f64 / 1e6;
            text += &format!(
                "\nNumber of files: {}\nNumber of created files: {}\nNumber of deleted files: {}\n\
                Number of regular files transferred: {}\nTotal file size: {} bytes\n\
                Total transferred file size: {} bytes\nLiteral data: {} bytes\nMatched data: {} bytes\n\
                File list size: {}\nFile list generation time: {time:.3} seconds\n\
                File list transfer time: 0.000 seconds\nTotal bytes sent: {}\nTotal bytes received: {}\n",
                kinds(&stats.all),
                kinds(&stats.new),
                kinds(&stats.deleted),
                self.number(get(&stats.transferred)),
                self.number(get(&stats.size)),
                self.number(get(&stats.transferred_size)),
                self.number(get(&stats.literal)),
                self.number(get(&stats.matched)),
                self.number(get(&stats.list_size)),
                self.number(sent),
                self.number(received),
            );
        }
        if wants_stats || self.verbose > 0 {
            let both = sent + received;
            let rate = both as f64 / (0.5 + self.start.elapsed().as_secs() as f64);
            let gain = get(&stats.size) as f64 / both.max(1) as f64;
            let dry = if self.is_dry { " (DRY RUN)" } else { "" };
            text += &format!(
                "\nsent {} bytes  received {} bytes  {} bytes/sec\ntotal size is {}  speedup is {}{dry}\n",
                self.number(sent),
                self.number(received),
                human_fraction(rate, self.is_human),
                self.number(get(&stats.size)),
                human_fraction(gain, 0),
            );
        }
        if !text.is_empty() {
            report::info(&text);
        }
        self.write(
            format!(
                "sent {sent} bytes  received {received} bytes  total size {}\n",
                get(&stats.size)
            )
            .as_bytes(),
        );
    }
}

/// How far a file is.
pub struct Progress {
    start: Instant,
    last: Instant,
    done: u64,
    index: u64,
}

impl Progress {
    pub fn new(index: usize) -> Self {
        Self {
            start: Instant::now(),
            last: Instant::now(),
            done: 0,
            index: index as u64,
        }
    }
}

pub fn begin(options: &Options, is_sending: bool, remote: Option<SharedOut>, host: &str) {
    let is_client = !options.is_server;
    let _ = LOG.set(Log::new(options, is_sending, is_client, remote, host));
}

/// Something was removed at the side of the receiver. The path is shown as it is.
pub fn deleted(path: &[u8]) {
    let log = log();
    let is_dir = path.ends_with(b"/");
    add(&log.stats.deleted[usize::from(is_dir)], 1);
    if let Some(out) = &log.remote {
        let mut data = path.strip_suffix(b"/").unwrap_or(path).to_vec();
        if is_dir {
            data.push(0);
        }
        let _ = locked(out).message(tag::DELETED, &data);
        return;
    }
    log.write(&[b"*deleting   ", path, b"\n"].concat());
    if log.shows_deletions || log.itemize > 0 {
        let start: &[u8] = if log.itemize > 0 {
            b"*deleting   "
        } else {
            b"deleting "
        };
        report::info([start, path, b"\n"].concat());
    }
}

pub fn clock(time: i64, format: &[u8]) -> String {
    let text = dates::format(format, time, &dates::parts(time, false));
    String::from_utf8_lossy(&text).into_owned()
}

fn with_commas(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// A number with commas, or for `-h` with a letter: in steps of 1000, or of 1024 for `-hh`.
fn human(number: u64, level: u8) -> String {
    let step = if level > 1 { 1024.0 } else { 1000.0 };
    if level == 0 || (number as f64) < step {
        return with_commas(number);
    }
    let mut value = number as f64;
    let mut letter = ' ';
    for next in "KMGTP".chars() {
        if value < step {
            break;
        }
        (value, letter) = (value / step, next);
    }
    format!("{value:.2}{letter}")
}

fn human_fraction(number: f64, level: u8) -> String {
    if level > 0 && number >= 1000.0 {
        return human(number as u64, level);
    }
    let cents = (number * 100.0).round() as u64;
    format!("{}.{:02}", with_commas(cents / 100), cents % 100)
}

pub fn mode_text(mode: u32) -> String {
    let kind = match mode & crate::files::FORMAT {
        crate::files::DIR => 'd',
        crate::files::LINK => 'l',
        crate::files::FILE => '-',
        kind if kind == libc::S_IFBLK as u32 => 'b',
        kind if kind == libc::S_IFCHR as u32 => 'c',
        kind if kind == libc::S_IFIFO as u32 => 'p',
        _ => 's',
    };
    let mut text = String::from(kind);
    for (shift, special, letter) in [(6, 0o4000, 's'), (3, 0o2000, 's'), (0, 0o1000, 't')] {
        let bits = mode >> shift;
        text.push(if bits & 4 != 0 { 'r' } else { '-' });
        text.push(if bits & 2 != 0 { 'w' } else { '-' });
        text.push(match (bits & 1 != 0, mode & special != 0) {
            (true, true) => letter,
            (false, true) => letter.to_ascii_uppercase(),
            (true, false) => 'x',
            _ => '-',
        });
    }
    text
}

/// A line of `--list-only`.
pub fn listed(entry: &Entry, level: u8) -> Vec<u8> {
    let head = format!(
        "{} {:>14} {} ",
        mode_text(entry.mode),
        human(entry.size, level),
        clock(entry.time, b"%Y/%m/%d %H:%M:%S")
    );
    let mut line = head.into_bytes();
    line.extend(report::shown(&entry.name));
    if entry.is_link() && !entry.link.is_empty() {
        line.extend(b" -> ");
        line.extend(report::shown(&entry.link));
    }
    line.push(b'\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        for (number, level, wanted) in [
            (0, 0, "0"),
            (999, 0, "999"),
            (1234567, 0, "1,234,567"),
            (1234567, 1, "1.23M"),
            (999, 1, "999"),
            (1048576, 2, "1.00M"),
        ] {
            assert_eq!(human(number, level), wanted);
        }
        assert_eq!(human_fraction(1234.567, 0), "1,234.57");
        assert_eq!(human_fraction(0.049, 0), "0.05");
    }

    #[test]
    fn marks() {
        let log = Log::new(
            &Options {
                times: true,
                ..Options::default()
            },
            false,
            true,
            None,
            "",
        );
        let file = Entry {
            mode: crate::files::FILE,
            ..Entry::default()
        };
        let dir = Entry {
            mode: crate::files::DIR,
            ..Entry::default()
        };
        for (entry, flags, wanted) in [
            (&file, item::TRANSFER | item::NEW, ">f+++++++++"),
            (
                &file,
                item::TRANSFER | item::SIZE | item::TIME,
                ">f.st......",
            ),
            (&file, item::PERMS, ".f...p....."),
            (&file, 0, ".f         "),
            (&dir, item::LOCAL | item::NEW, "cd+++++++++"),
            (
                &file,
                item::LOCAL | item::HAS_NAME | item::NEW,
                "hf+++++++++",
            ),
        ] {
            assert_eq!(log.marks(entry, flags), wanted);
        }
        assert_eq!(mode_text(0o104755), "-rwsr-xr-x");
        assert_eq!(mode_text(0o41777), "drwxrwxrwt");
    }
}
