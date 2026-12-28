//! What services have said: one line of JSON for each of their lines, in `/var/log/journal`.

use std::{
    fmt::Write as _,
    fs::{self, DirBuilder, File},
    io::{self, BufRead, BufReader, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, fchown},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use ristux_programs::{accounts, dates};
use serde_json::Value;

pub const PLACE: &str = "/var/log/journal/journal.jsonl";
/// Where the older part is.
pub const BEFORE: &str = "/var/log/journal/journal.1.jsonl";
/// When a file has this size, a new one starts, so both together have at most twice as much.
const MOST: u64 = 16 << 20;
/// Longer lines are split.
pub const LONGEST: usize = 16 << 10;
/// Who may read the journal, apart from root.
const READERS: &str = "adm";

pub const PRIORITIES: [&str; 8] = [
    "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
];

pub fn boot() -> String {
    let text = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    text.trim().replace('-', "")
}

fn micros() -> u64 {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    time.as_micros() as u64
}

struct Output {
    file: File,
    size: u64,
}

/// The start of the system that somebody means: 0 is this one, -1 the one before it, 1 the first
/// one that is known, and everything else its name.
pub fn boot_of(which: &str, boots: &[(String, i64, i64)]) -> Option<String> {
    let index = match which.parse::<i64>() {
        Ok(number @ 1..) => number - 1,
        Ok(number) => boots.len() as i64 - 1 + number,
        Err(_) => {
            let names = boots.iter().map(|boot| &boot.0);
            let is_it = |name: &&String| name.replace('-', "") == which.replace('-', "");
            return names.rev().find(is_it).cloned();
        }
    };
    let boot = boots.get(usize::try_from(index).ok()?)?;
    Some(boot.0.clone())
}

/// How much can wait to be written together.
const MOST_WAITING: usize = 64 << 10;

pub struct Journal {
    boot: String,
    output: Option<Output>,
    /// Lines that are not in the file yet.
    waiting: String,
}

fn open() -> io::Result<Output> {
    let directory = Path::new(PLACE).parent().unwrap_or(Path::new("/"));
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(directory)?;
    let file = File::options()
        .append(true)
        .create(true)
        .mode(0o640)
        .open(PLACE)?;
    if let Some(group) = accounts::group(READERS) {
        fchown(&file, None, Some(group))?;
    }
    let size = file.metadata()?.len();
    Ok(Output { file, size })
}

impl Journal {
    pub fn new() -> Self {
        Self {
            boot: boot(),
            output: None,
            waiting: String::new(),
        }
    }

    /// Adds a line, which is in the file after `flush`. A priority can stand at its start, such as
    /// `<3>`.
    pub fn write(&mut self, unit: Option<&str>, name: &str, process: u32, text: &str) {
        let marked = text.strip_prefix('<').and_then(|rest| rest.split_once('>'));
        let marked = marked.and_then(|(number, rest)| {
            Some((
                number.parse::<u8>().ok().filter(|number| *number < 8)?,
                rest,
            ))
        });
        let (priority, text) = marked.unwrap_or((6, text));
        let quoted = |text: &str| Value::from(text).to_string();
        let unit = unit.map_or_else(|| "null".to_owned(), quoted);
        // The same as with `json!`, without making a map for each line
        let _ = writeln!(
            self.waiting,
            r#"{{"time":{},"boot":"{}","unit":{unit},"name":{},"pid":{process},"priority":{priority},"message":{}}}"#,
            micros(),
            self.boot,
            quoted(name),
            quoted(text),
        );
        if self.waiting.len() > MOST_WAITING {
            self.flush();
        }
    }

    /// Writes all lines to the file, with one call for many of them.
    pub fn flush(&mut self) {
        if self.waiting.is_empty() {
            return;
        }
        if self
            .output
            .as_ref()
            .is_some_and(|output| output.size > MOST)
        {
            let _ = fs::rename(PLACE, BEFORE);
            self.output = None;
        }
        if self.output.is_none() {
            self.output = open().ok();
        }
        // Without a disk that takes them, the lines are lost, but the services go on.
        if let Some(output) = &mut self.output
            && output.file.write_all(self.waiting.as_bytes()).is_ok()
        {
            output.size += self.waiting.len() as u64;
        }
        self.waiting.clear();
    }
}

/// How the lines are shown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Short,
    /// With the year and parts of seconds.
    Precise,
    Text,
    Json,
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub units: Vec<String>,
    pub name: Option<String>,
    pub boot: Option<String>,
    /// In microseconds.
    pub since: Option<u64>,
    pub until: Option<u64>,
    pub priority: Option<u64>,
    pub text: Option<String>,
}

impl Filter {
    pub fn fits(&self, entry: &Value) -> bool {
        let time = entry["time"].as_u64().unwrap_or(0);
        let unit = entry["unit"].as_str();
        (self.units.is_empty() || unit.is_some_and(|unit| self.units.iter().any(|own| own == unit)))
            && self
                .name
                .as_deref()
                .is_none_or(|name| entry["name"] == *name)
            && self
                .boot
                .as_deref()
                .is_none_or(|boot| entry["boot"] == *boot)
            && self.since.is_none_or(|since| time >= since)
            && self.until.is_none_or(|until| time <= until)
            && self
                .priority
                .is_none_or(|most| entry["priority"].as_u64().unwrap_or(6) <= most)
            && self.text.as_deref().is_none_or(|text| {
                entry["message"]
                    .as_str()
                    .is_some_and(|own| own.contains(text))
            })
    }
}

pub fn show(entry: &Value, format: Format) -> String {
    let text = entry["message"].as_str().unwrap_or_default();
    match format {
        Format::Json => return entry.to_string(),
        Format::Text => return text.to_owned(),
        _ => {}
    }
    let micros = entry["time"].as_u64().unwrap_or(0);
    let time = (micros / 1_000_000) as i64;
    let parts = dates::parts(time, false);
    let date = match format {
        Format::Precise => {
            let date =
                String::from_utf8_lossy(&dates::format(b"%Y-%m-%dT%H:%M:%S.@%:z", time, &parts))
                    .into_owned();
            date.replace('@', &format!("{:06}", micros % 1_000_000))
        }
        _ => String::from_utf8_lossy(&dates::format(b"%b %d %H:%M:%S", time, &parts)).into_owned(),
    };
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let head = format!(
        "{date} {} {}[{}]: ",
        host.trim(),
        entry["name"].as_str().unwrap_or("?"),
        entry["pid"]
    );
    // Control characters could change what the terminal shows of other lines.
    let clean: String = text
        .chars()
        .map(|letter| {
            if letter.is_control() && letter != '\t' {
                '\u{fffd}'
            } else {
                letter
            }
        })
        .collect();
    head + &clean
}

/// Reads the entries, and more of them as they come.
pub struct Reader {
    file: Option<BufReader<File>>,
    /// The number of the file, to notice a new one.
    inode: u64,
    /// The start of a line whose end is still missing.
    part: String,
}

impl Reader {
    /// Calls the function with everything that is there.
    pub fn open(mut take: impl FnMut(Value)) -> io::Result<Self> {
        for path in [BEFORE, PLACE] {
            let mut reader = Self {
                file: None,
                inode: 0,
                part: String::new(),
            };
            match File::open(path) {
                Ok(file) => {
                    reader.inode = file.metadata()?.ino();
                    reader.file = Some(BufReader::new(file));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
            reader.read(&mut take)?;
            if path == PLACE {
                return Ok(reader);
            }
        }
        Err(io::ErrorKind::NotFound.into())
    }

    fn read(&mut self, take: &mut impl FnMut(Value)) -> io::Result<()> {
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        loop {
            // What was read before the end stays in `part`.
            let mut bytes = Vec::new();
            if file.read_until(b'\n', &mut bytes)? == 0 {
                return Ok(());
            }
            self.part += &String::from_utf8_lossy(&bytes);
            if self.part.ends_with('\n') {
                if let Ok(entry) = serde_json::from_str(&self.part) {
                    take(entry);
                }
                self.part.clear();
            }
        }
    }

    /// Takes what is new.
    pub fn more(&mut self, mut take: impl FnMut(Value)) -> io::Result<()> {
        self.read(&mut take)?;
        let inode = fs::metadata(PLACE)
            .map(|found| found.ino())
            .unwrap_or(self.inode);
        if inode != self.inode {
            let mut file = File::open(PLACE)?;
            file.seek(SeekFrom::Start(0))?;
            self.file = Some(BufReader::new(file));
            self.inode = inode;
            self.part.clear();
            self.read(&mut take)?;
        }
        Ok(())
    }
}

/// A time such as `2026-12-24 18:00`, `yesterday`, `10 min ago`, `-1h`, or `@SECONDS`.
pub fn time(text: &str, now: i64) -> Option<u64> {
    let text = text.trim();
    let micros = |seconds: i64| u64::try_from(seconds).ok()?.checked_mul(1_000_000);
    let day = |back: i64| {
        let mut parts = dates::parts(now, false);
        (parts.tm_hour, parts.tm_min, parts.tm_sec) = (0, 0, 0);
        parts.tm_mday -= back as i32;
        micros(dates::time(&mut parts, false))
    };
    match text {
        "now" => return micros(now),
        "today" => return day(0),
        "yesterday" => return day(1),
        _ => {}
    }
    if let Some(seconds) = text.strip_prefix('@') {
        return micros(seconds.parse().ok()?);
    }
    let ago = text.strip_suffix(" ago").or_else(|| text.strip_prefix('-'));
    if let Some(span) = ago {
        return micros(now - super::unit::time(span)?.as_secs() as i64);
    }
    let (date, clock) = match text.split_once([' ', 'T']) {
        Some((date, clock)) => (Some(date), Some(clock)),
        None if text.contains(':') => (None, Some(text)),
        None => (Some(text), None),
    };
    let mut parts = dates::parts(now, false);
    if let Some(date) = date {
        let mut numbers = date.split('-').map(str::parse::<i32>);
        let mut next = || numbers.next()?.ok();
        (parts.tm_year, parts.tm_mon, parts.tm_mday) = (next()? - 1900, next()? - 1, next()?);
    }
    let mut numbers = clock
        .unwrap_or("0:0")
        .split(':')
        .map(|part| part.parse::<i32>());
    (parts.tm_hour, parts.tm_min) = (numbers.next()?.ok()?, numbers.next()?.ok()?);
    parts.tm_sec = numbers.next().map_or(Some(0), Result::ok)?;
    parts.tm_isdst = -1;
    micros(dates::time(&mut parts, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_of_the_system() {
        let boots = ["a-1", "b-2", "c-3"].map(|name| (name.to_owned(), 0, 0));
        for (which, expected) in [
            ("0", Some("c-3")),
            ("-1", Some("b-2")),
            ("-3", None),
            ("1", Some("a-1")),
            ("4", None),
            ("b2", Some("b-2")),
            ("d", None),
        ] {
            assert_eq!(boot_of(which, &boots).as_deref(), expected, "{which}");
        }
    }
    use serde_json::json;

    #[test]
    fn times_are_read() {
        let now = 1_800_000_000;
        assert_eq!(time("@5", now), Some(5_000_000));
        assert_eq!(
            time("10 min ago", now),
            Some((now as u64 - 600) * 1_000_000)
        );
        assert_eq!(time("-1h", now), Some((now as u64 - 3600) * 1_000_000));
        assert!(time("yesterday", now) < time("today", now));
        assert!(time("today", now) <= time("now", now));
        let day = time("2026-12-24", now).unwrap();
        assert_eq!(time("2026-12-24 01:30:05", now), Some(day + 5_405_000_000));
        assert_eq!((time("nonsense", now), time("2026-x-1", now)), (None, None));
    }

    #[test]
    fn entries_are_chosen_and_shown() {
        let entry = json!({"time": 1_000_000, "boot": "a", "unit": "x.service", "name": "x", "pid": 7, "priority": 3, "message": "bad\x1b[2J"});
        let filter = Filter {
            units: vec!["x.service".into()],
            priority: Some(4),
            ..Filter::default()
        };
        assert!(filter.fits(&entry));
        let other = Filter {
            boot: Some("b".into()),
            ..Filter::default()
        };
        assert!(!other.fits(&entry));
        assert!(show(&entry, Format::Short).ends_with(" x[7]: bad\u{fffd}[2J"));
        assert_eq!(show(&entry, Format::Text), "bad\x1b[2J");
    }
}
