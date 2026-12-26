//! `wget`, with the words of GNU wget, because scripts look for them.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    net::{IpAddr, ToSocketAddrs},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime},
};

use ristux_programs::{
    args::{self, Found, Known},
    cookies::{self, Jar},
    dates, describe, glob,
    http::{
        self, Body, Connection, Head, Times, Way,
        tls::Trust,
        url::{Url, unescape},
    },
    terminal,
};

use crate::{
    Outcome,
    links::{self, Link},
};

const HELP: &str = "\
Usage: wget [OPTION]... [URL]...
Get files from the web.

  -O, --output-document=FILE   write everything to FILE; - is the output
  -P, --directory-prefix=DIR   put the files into DIR
  -c, --continue               go on with a file that is only partly there
  -N, --timestamping           only if it is newer than the file here
  -nc, --no-clobber            not if there is a file already
  -i, --input-file=FILE        the addresses that are in FILE
  -q, --quiet                  no messages
  -nv, --no-verbose            one line for each file
  -o, -a FILE                  write the messages to FILE, or at its end
  -b, --background             go on without the terminal
  -S, --server-response        show the heads of the answers
      --spider                 only look whether it is there
      --show-progress          show how far it is, also with -q

  -t, --tries=N                how often to try (20)
  -T, --timeout=SECONDS        how long to wait for a server
  -w, --wait=SECONDS           wait between two files
      --limit-rate=N[k|m]      not faster than N bytes in a second
  -4, -6                       only addresses of this kind
      --max-redirect=N         follow at most N moves
      --retry-connrefused      try again also when nobody listens
      --no-proxy, --no-cache, --no-cookies

      --header=TEXT            one more line in the request
  -U, --user-agent=NAME        the name of the program
      --referer=URL
      --user=NAME, --password=TEXT, --ask-password, --auth-no-challenge
      --post-data=TEXT, --post-file=FILE
      --method=NAME, --body-data=TEXT, --body-file=FILE
      --load-cookies=FILE, --save-cookies=FILE, --keep-session-cookies
      --content-disposition    use the name that the server gives
      --content-on-error       keep the text of errors
      --no-check-certificate, --ca-certificate=FILE
      --certificate=FILE, --private-key=FILE

  -r, --recursive              also what the pages lead to
  -l, --level=N                as deep as this (5); inf has no end
  -p, --page-requisites        everything that a page needs to look right
  -k, --convert-links          make the links lead to the files here
  -E, --adjust-extension       pages end in .html
  -m, --mirror                 the same as -N -r -l inf
  -np, --no-parent             nothing above the first directory
  -A, -R LIST                  only, or not, files with these ends or patterns
  -D LIST, -H                  other computers: these, or all
  -I, -X LIST                  only, or not, these directories
  -nd, -nH, -x, --cut-dirs=N   which directories are made
";

const OPTIONS: Known = Known {
    short: "O:P:cNi:qvo:a:bSt:T:w:46U:rl:pkEmA:R:D:HI:X:xFn:e:dB:K",
    long: &[
        ("output-document=", 'O'),
        ("directory-prefix=", 'P'),
        ("continue", 'c'),
        ("timestamping", 'N'),
        ("input-file=", 'i'),
        ("quiet", 'q'),
        ("verbose", 'v'),
        ("output-file=", 'o'),
        ("append-output=", 'a'),
        ("background", 'b'),
        ("server-response", 'S'),
        ("tries=", 't'),
        ("timeout=", 'T'),
        ("wait=", 'w'),
        ("inet4-only", '4'),
        ("inet6-only", '6'),
        ("user-agent=", 'U'),
        ("recursive", 'r'),
        ("level=", 'l'),
        ("page-requisites", 'p'),
        ("convert-links", 'k'),
        ("adjust-extension", 'E'),
        ("html-extension", 'E'),
        ("backup-converted", 'K'),
        ("mirror", 'm'),
        ("accept=", 'A'),
        ("reject=", 'R'),
        ("domains=", 'D'),
        ("span-hosts", 'H'),
        ("include-directories=", 'I'),
        ("exclude-directories=", 'X'),
        ("force-directories", 'x'),
        ("force-html", 'F'),
        ("base=", 'B'),
        ("execute=", 'e'),
        ("debug", 'd'),
        ("no-clobber", '\u{100}'),
        ("no-verbose", '\u{101}'),
        ("no-parent", '\u{102}'),
        ("no-directories", '\u{103}'),
        ("no-host-directories", '\u{104}'),
        ("cut-dirs=", '\u{105}'),
        ("spider", '\u{106}'),
        ("show-progress", '\u{107}'),
        ("progress=", '\u{108}'),
        ("limit-rate=", '\u{109}'),
        ("max-redirect=", '\u{10a}'),
        ("retry-connrefused", '\u{10b}'),
        ("waitretry=", '\u{10c}'),
        ("random-wait", '\u{10d}'),
        ("connect-timeout=", '\u{10e}'),
        ("read-timeout=", '\u{10f}'),
        ("dns-timeout=", '\u{110}'),
        ("no-proxy", '\u{111}'),
        ("no-cache", '\u{112}'),
        ("no-cookies", '\u{113}'),
        ("no-dns-cache", '\u{111}'),
        ("no-config", '\u{111}'),
        ("no-hsts", '\u{111}'),
        ("no-netrc", '\u{111}'),
        ("no-http-keep-alive", '\u{114}'),
        ("header=", '\u{115}'),
        ("referer=", '\u{116}'),
        ("user=", '\u{117}'),
        ("password=", '\u{118}'),
        ("http-user=", '\u{117}'),
        ("http-password=", '\u{118}'),
        ("ask-password", '\u{119}'),
        ("auth-no-challenge", '\u{11a}'),
        ("post-data=", '\u{11b}'),
        ("post-file=", '\u{11c}'),
        ("method=", '\u{11d}'),
        ("body-data=", '\u{11e}'),
        ("body-file=", '\u{11f}'),
        ("load-cookies=", '\u{120}'),
        ("save-cookies=", '\u{121}'),
        ("keep-session-cookies", '\u{111}'),
        ("content-disposition", '\u{122}'),
        ("trust-server-names", '\u{123}'),
        ("content-on-error", '\u{124}'),
        ("no-check-certificate", '\u{125}'),
        ("ca-certificate=", '\u{126}'),
        ("certificate=", '\u{127}'),
        ("private-key=", '\u{128}'),
        ("no-use-server-timestamps", '\u{129}'),
        ("protocol-directories", '\u{12a}'),
        ("default-page=", '\u{12b}'),
        ("quota=", '\u{111}'),
        ("https-only", '\u{12c}'),
        ("secure-protocol=", '\u{12d}'),
        ("restrict-file-names=", '\u{12d}'),
        ("compression=", '\u{12d}'),
        ("retry-on-http-error=", '\u{12e}'),
        ("start-pos=", '\u{12f}'),
        ("no-iri", '\u{111}'),
        ("retry-on-host-error", '\u{130}'),
        ("help", '\u{1}'),
        ("version", 'V'),
    ],
    stops_early: false,
};

/// The version of GNU wget that this one behaves like. Some servers look at it.
const SAME_AS: &str = "1.25.0";

/// How somebody hears about what happens.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Level {
    Quiet,
    Terse,
    Verbose,
}

struct Log {
    level: Level,
    out: Box<dyn Write>,
    has_progress: bool,
    /// How wide the terminal is, if a line can be written again there.
    width: Option<usize>,
}

impl Log {
    fn say(&mut self, level: Level, text: &str) {
        if self.level >= level {
            let _ = self
                .out
                .write_all(text.as_bytes())
                .and_then(|()| self.out.flush());
        }
    }

    fn all(&mut self, text: &str) {
        self.say(Level::Verbose, text);
    }

    fn short(&mut self, text: &str) {
        self.say(Level::Terse, text);
    }
}

/// Why something was not fetched: the status at the end, and whether another try could help.
struct Failed {
    status: u8,
    may_try_again: bool,
}

fn failed(status: u8) -> Failed {
    Failed {
        status,
        may_try_again: false,
    }
}

fn broken() -> Failed {
    Failed {
        status: 4,
        may_try_again: true,
    }
}

/// Where an answer goes.
enum Target {
    /// Everything into one file, or to the output.
    Together(File, String),
    Files,
}

struct Page {
    url: Url,
    path: Option<PathBuf>,
    kind: String,
}

struct Wget {
    found: Found,
    log: Log,
    way: Way,
    jar: Jar,
    target: Target,
    /// A connection that can be used again, and to whom.
    spare: Option<((String, String, u16), BufReader<Connection>)>,
    tries: u32,
    password: Option<String>,
    is_recursive: bool,
    /// Whether this server wants to know who asks.
    has_asked: HashSet<String>,
    files: u64,
    bytes: u64,
    time: Duration,
    status: u8,
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn clock(format: &[u8]) -> String {
    let now = dates::now();
    text(&dates::format(format, now, &dates::parts(now, false)))
}

fn time_now() -> String {
    clock(b"%Y-%m-%d %H:%M:%S")
}

/// A name between quotes, as the language of the terminal has them.
fn quoted(name: &str) -> String {
    let find = |name| env::var(name).ok().filter(|it| !it.is_empty());
    let language = find("LC_ALL")
        .or_else(|| find("LC_CTYPE"))
        .or_else(|| find("LANG"));
    let language = language.unwrap_or_default().to_lowercase();
    // As everywhere here, text is in UTF-8 if nobody asks for something else.
    let is_plain = |name: &str| language == name || language.starts_with(&format!("{name}."));
    let is_plain = ["c", "posix"].into_iter().any(is_plain) && !language.contains("utf");
    match !is_plain {
        true => format!("‘{name}’"),
        false => format!("'{name}'"),
    }
}

/// A size such as `1.5K`.
fn spoken(bytes: u64) -> String {
    if bytes < 1024 {
        return bytes.to_string();
    }
    let mut size = bytes as f64 / 1024.0;
    let mut letters = "KMGTPE".chars();
    let mut letter = letters.next().unwrap_or('K');
    while size >= 1024.0 {
        let Some(next) = letters.next() else {
            break;
        };
        size /= 1024.0;
        letter = next;
    }
    let digits = usize::from(size < 10.0);
    format!("{size:.digits$}{letter}")
}

/// A number with as many digits as are of use.
fn decimal(number: f64) -> String {
    if number >= 9.95 {
        return format!("{number:.0}");
    }
    if number >= 0.95 {
        return format!("{number:.1}");
    }
    if number < 0.0005 {
        return "0".into();
    }
    let digits = (-number.log10()).ceil().clamp(1.0, 3.0) as usize;
    let shown = format!("{number:.digits$}");
    shown.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn spoken_time(time: Duration) -> String {
    let seconds = time.as_secs();
    match seconds {
        0..60 => format!("{}s", decimal(time.as_secs_f64())),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        3600..86_400 => format!(
            "{}h {}m {}s",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        ),
        _ => format!(
            "{}d {}h {}m",
            seconds / 86_400,
            seconds / 3600 % 24,
            seconds / 60 % 60
        ),
    }
}

/// How many bytes came in a second, and the unit of the number.
fn rate(bytes: u64, time: Duration) -> (f64, usize) {
    // Nothing takes no time at all.
    let mut rate = bytes as f64 / time.as_secs_f64().max(1e-6);
    let mut unit = 0;
    while rate >= 1024.0 && unit < 4 {
        rate /= 1024.0;
        unit += 1;
    }
    (rate, unit)
}

fn digits(rate: f64) -> usize {
    match rate {
        99.95.. => 0,
        9.995.. => 1,
        _ => 2,
    }
}

fn spoken_rate(bytes: u64, time: Duration) -> String {
    let (rate, unit) = rate(bytes, time);
    format!(
        "{rate:.*} {}",
        digits(rate),
        ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"][unit]
    )
}

/// Shows how far a file is: as dots, or as a bar on a terminal.
struct Progress {
    name: String,
    width: Option<usize>,
    /// How much was there before.
    first: u64,
    size: u64,
    total: Option<u64>,
    start: Instant,
    /// For dots: how many there are, what came since the last, and when the line began.
    dots: u64,
    waiting: u64,
    line_time: Instant,
    line_size: u64,
    drawn: Option<Instant>,
}

const DOT: u64 = 1024;
const DOTS: u64 = 50;

impl Progress {
    fn new(log: &mut Log, name: &str, first: u64, total: Option<u64>) -> Self {
        let now = Instant::now();
        let mut new = Self {
            name: name.to_owned(),
            width: log.width,
            first,
            size: first,
            total,
            start: now,
            dots: 0,
            waiting: 0,
            line_time: now,
            line_size: 0,
            drawn: None,
        };
        if new.width.is_none() && first > 0 {
            let skipped = first - first % (DOT * DOTS);
            new.dots = skipped / DOT;
            if skipped > 0 {
                let number = (skipped / 1024).to_string();
                let pad = number.len().max(6) + 2;
                new.write(log, &format!("\n{:pad$}[ skipping {number}K ]", ""));
            }
            for _ in 0..(first - skipped) / DOT {
                new.dot(log, ',');
            }
            new.waiting = first % DOT;
        }
        new
    }

    fn write(&self, log: &mut Log, text: &str) {
        let _ = log
            .out
            .write_all(text.as_bytes())
            .and_then(|()| log.out.flush());
    }

    fn row_start(&self) -> String {
        format!("\n{:>6}K", self.dots * DOT / 1024)
    }

    fn row_end(&mut self, is_last: bool) -> String {
        let mut line = String::new();
        if let Some(total) = self.total.filter(|it| *it > 0) {
            let size = if is_last { self.size } else { self.dots * DOT };
            line += &format!("{:3}%", (size.saturating_mul(100) / total).min(100));
        }
        let new = self.size - self.first;
        let (rate, unit) = rate(new - self.line_size, self.line_time.elapsed());
        line += &format!(
            " {rate:4.*}{}",
            digits(rate),
            [' ', 'K', 'M', 'G', 'T'][unit]
        );
        if is_last {
            line += &format!("={}s", decimal(self.start.elapsed().as_secs_f64()));
        } else if let Some(left) = self.left() {
            line += &format!(" {left}");
        }
        self.line_time = Instant::now();
        self.line_size = new;
        line
    }

    /// The time that the rest will take.
    fn left(&self) -> Option<String> {
        let new = self.size - self.first;
        let left = self.total?.saturating_sub(self.size);
        let seconds = self.start.elapsed().as_secs_f64() * left as f64 / new.max(1) as f64;
        let seconds = (seconds + 0.5) as u64;
        Some(match seconds {
            0..100 => format!("{seconds}s"),
            100..6000 => format!("{}m{}s", seconds / 60, seconds % 60),
            6000..172_800 => format!("{}h{}m", seconds / 3600, seconds / 60 % 60),
            _ => format!("{}d{}h", seconds / 86_400, seconds / 3600 % 24),
        })
    }

    fn dot(&mut self, log: &mut Log, letter: char) {
        let mut line = String::new();
        if self.dots.is_multiple_of(DOTS) {
            line += &self.row_start();
        }
        if self.dots.is_multiple_of(10) {
            line.push(' ');
        }
        line.push(letter);
        self.dots += 1;
        if self.dots.is_multiple_of(DOTS) {
            line += &self.row_end(false);
        }
        self.write(log, &line);
    }

    fn add(&mut self, log: &mut Log, len: u64) {
        self.size += len;
        if self.width.is_some() {
            if self
                .drawn
                .is_none_or(|it| it.elapsed() > Duration::from_millis(200))
            {
                self.draw(log, false);
            }
            return;
        }
        self.waiting += len;
        while self.waiting >= DOT {
            self.waiting -= DOT;
            self.dot(log, '.');
        }
    }

    fn end(&mut self, log: &mut Log) {
        if self.width.is_some() {
            self.draw(log, true);
            return self.write(log, "\n");
        }
        let mut line = String::new();
        if self.dots.is_multiple_of(DOTS) {
            line += &self.row_start();
        }
        for dot in self.dots % DOTS..DOTS {
            line += if dot % 10 == 0 { "  " } else { " " };
        }
        line += &self.row_end(true);
        self.write(log, &(line + "\n\n"));
    }

    fn draw(&mut self, log: &mut Log, is_last: bool) {
        self.drawn = Some(Instant::now());
        let width = self.width.unwrap_or(80).max(45) - 1;
        let most = width / 4;
        let mut name: String = self.name.chars().take(most).collect();
        while name.chars().count() < most {
            name.push(' ');
        }
        let room = width.saturating_sub(most + 1 + 4 + 2 + 8 + 10 + 15);
        let mut bar = vec![b' '; room];
        let percent = match self.total.filter(|it| *it > 0) {
            Some(total) => {
                let is_at =
                    |size: u64| (size.min(total) as f64 / total as f64 * room as f64) as usize;
                let (from, to) = (is_at(self.first), is_at(self.size));
                bar[..from].fill(b'+');
                bar[from..to].fill(b'=');
                if to > from {
                    bar[to - 1] = b'>';
                }
                format!("{:3}%", (self.size.saturating_mul(100) / total).min(100))
            }
            None => {
                // Nobody knows how far it is, so something moves.
                let steps = room.saturating_sub(3).max(1);
                let step = (self.start.elapsed().as_millis() / 200) as usize % (2 * steps);
                let at = if step < steps { step } else { 2 * steps - step };
                if room >= 3 {
                    bar[at..at + 3].copy_from_slice(b"<=>");
                }
                "    ".into()
            }
        };
        let (rate, unit) = rate(self.size - self.first, self.start.elapsed());
        let unit = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"][unit];
        let speed = format!("{rate:4.*}{unit}", digits(rate));
        let time = match self.left() {
            _ if is_last => format!("  in {}s", decimal(self.start.elapsed().as_secs_f64())),
            Some(left) if self.size > self.first => format!("  eta {left}"),
            _ => String::new(),
        };
        let line = format!(
            "\r{name} {percent}[{}] {:>7}  {speed:>8}  {time:<15}",
            text(&bar),
            spoken(self.size)
        );
        self.write(log, &line);
    }
}

/// A name for a file from a part of an address, which cannot lead elsewhere.
fn file_name(part: &str) -> String {
    let name = text(&unescape(part));
    let is_bad = |it: char| it.is_control() || it == '/';
    let name: String = name
        .chars()
        .map(|it| {
            if is_bad(it) {
                format!("%{:02X}", u32::from(it))
            } else {
                it.into()
            }
        })
        .collect();
    match name.as_str() {
        "." => "%2E".into(),
        ".." => "%2E%2E".into(),
        // A name can only have 255 bytes.
        _ if name.len() > 240 => {
            let end = (0..=240)
                .rev()
                .find(|it| name.is_char_boundary(*it))
                .unwrap_or(0);
            name[..end].to_owned()
        }
        _ => name,
    }
}

/// The directories and the last part of an address, and its question.
fn parts(url: &Url) -> (Vec<&str>, &str, Option<&str>) {
    let (path, question) = match url.path.split_once('?') {
        Some((path, question)) => (path, Some(question)),
        None => (url.path.as_str(), None),
    };
    let mut all: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let last = all.pop().unwrap_or_default();
    all.retain(|it| !it.is_empty());
    (all, last, question)
}

fn shown_url(url: &Url) -> String {
    let user = match &url.user {
        Some((name, password)) if !password.is_empty() => format!("{name}:*password*@"),
        Some((name, _)) => format!("{name}@"),
        None => String::new(),
    };
    format!("{}://{user}{}{}", url.scheme, url.place(), url.path)
}

/// The name in `Content-Disposition: attachment; filename="named.bin"`.
fn given_name(head: &Head) -> Option<String> {
    let value = head.get("content-disposition")?;
    let mut found = None;
    let mut rest = value;
    while let Some((_, after)) = rest.split_once(';') {
        let (name, value) = after.split_once('=')?;
        let value = value.trim_start();
        let (value, next) = match value.strip_prefix('"') {
            Some(value) => value.split_once('"')?,
            None => value.split_at(value.find(';').unwrap_or(value.len())),
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "filename" if found.is_none() => found = Some(value.to_owned()),
            // `filename*=UTF-8''na%C3%AFve.txt`
            "filename*" => found = value.splitn(3, '\'').nth(2).map(|it| text(&unescape(it))),
            _ => {}
        }
        rest = next;
    }
    let found = found?;
    let name = found.rsplit(['/', '\\']).next()?;
    (!name.is_empty()).then(|| file_name(name))
}

fn is_page_name(name: &str) -> bool {
    let end = name.rsplit_once('.').map(|it| it.1.to_ascii_lowercase());
    matches!(end.as_deref(), Some("html" | "htm" | "xhtml" | "shtml"))
}

impl Wget {
    fn has(&self, letter: char) -> bool {
        self.found.has(letter)
    }

    fn value(&self, letter: char) -> Option<String> {
        self.found.value(letter).map(text)
    }

    fn all_values(&self, letter: char) -> impl Iterator<Item = String> {
        let values = self.found.options.iter().filter(move |it| it.0 == letter);
        values.filter_map(|it| it.1.as_deref().map(text))
    }

    fn list(&self, letter: char) -> Option<Vec<String>> {
        let mut values = self.all_values(letter).peekable();
        values.peek()?;
        Some(
            values
                .flat_map(|it| it.split(',').map(str::to_owned).collect::<Vec<_>>())
                .collect(),
        )
    }

    fn number(&self, letter: char) -> Option<u64> {
        self.value(letter)?.parse().ok()
    }

    /// The flags after `-n`, such as in `-nc`.
    fn is_no(&self, letter: char, long: char) -> bool {
        self.has(long) || self.all_values('n').any(|it| it.contains(letter))
    }

    /// Where the file of an address goes, without an ending for a second one.
    fn place(&self, url: &Url, name: Option<String>, is_page: bool) -> PathBuf {
        let mut place = PathBuf::from(self.value('P').unwrap_or_default());
        let (directories, last, question) = parts(url);
        let has_directories = (self.is_recursive || self.has('x')) && !self.is_no('d', '\u{103}');
        if has_directories {
            if self.has('\u{12a}') {
                place.push(&url.scheme);
            }
            if !self.is_no('H', '\u{104}') {
                let usual = if url.scheme == "https" { 443 } else { 80 };
                let port = url.port();
                let host = file_name(&url.host.to_ascii_lowercase());
                place.push(if port == usual {
                    host
                } else {
                    format!("{host}:{port}")
                });
            }
            let cut = self.number('\u{105}').unwrap_or(0) as usize;
            place.extend(directories.iter().skip(cut).map(|it| file_name(it)));
        }
        let mut name = name.unwrap_or_else(|| {
            let mut name = match last {
                "" => self.value('\u{12b}').unwrap_or_else(|| "index.html".into()),
                _ => file_name(last),
            };
            if let Some(question) = question {
                name += &format!("?{}", file_name(question));
            }
            file_name(&name)
        });
        if is_page && self.has('E') && !is_page_name(&name) {
            name += ".html";
        }
        // Something can have been a file until it turned out to be a directory.
        place.push(name);
        place
    }

    /// Another name, if there is a file that must not be written over.
    fn free(&self, path: PathBuf) -> PathBuf {
        let may_replace = self.has('c')
            || self.has('N')
            || self.has('m')
            || self.is_no('c', '\u{100}')
            || self.is_recursive && !self.is_no('d', '\u{103}');
        if may_replace || fs::symlink_metadata(&path).is_err() {
            return path;
        }
        let with = |number: u32| PathBuf::from(format!("{}.{number}", path.display()));
        (1..)
            .map(with)
            .find(|it| fs::symlink_metadata(it).is_err())
            .unwrap_or(path)
    }

    /// Reaches the server, or goes on with the last connection.
    fn connect(&mut self, url: &Url) -> Result<(BufReader<Connection>, bool), Failed> {
        let key = (url.scheme.clone(), url.host.clone(), url.port());
        if let Some((spare, connection)) = self.spare.take()
            && spare == key
        {
            let place = format!("{}:{}", url.shown_host(), url.port());
            self.log
                .all(&format!("Reusing existing connection to {place}.\n"));
            return Ok((connection, true));
        }
        let mut found: Vec<IpAddr> = Vec::new();
        if let Ok(ip) = url.host.parse() {
            found.push(ip);
        } else {
            self.log.all(&format!("Resolving {0} ({0})... ", url.host));
            match (url.host.as_str(), url.port()).to_socket_addrs() {
                Ok(all) => {
                    for ip in all.map(|it| it.ip()) {
                        let is_wanted = self.way.only_ip.is_none_or(|it| ip.is_ipv4() == (it == 4));
                        if is_wanted && !found.contains(&ip) {
                            found.push(ip);
                        }
                    }
                }
                Err(_) => self.log.all("failed: Name or service not known.\n"),
            }
            if found.is_empty() {
                let host = quoted(&url.host);
                self.log
                    .short(&format!("wget: unable to resolve host address {host}\n"));
                return Err(Failed {
                    status: 4,
                    may_try_again: self.has('\u{130}'),
                });
            }
            let shown: Vec<_> = found.iter().take(3).map(ToString::to_string).collect();
            let more = if found.len() > 3 { ", ..." } else { "" };
            self.log.all(&format!("{}{more}\n", shown.join(", ")));
        }
        let mut is_refused = true;
        for ip in found {
            let place = match url.host.parse::<IpAddr>() {
                Ok(_) => format!("{}:{}", url.shown_host(), url.port()),
                Err(_) => format!("{0} ({0})|{ip}|:{1}", url.host, url.port()),
            };
            self.log.all(&format!("Connecting to {place}... "));
            self.way.resolve = vec![(url.host.clone(), url.port(), vec![ip])];
            match http::connect(url, &self.way, Instant::now(), &mut Times::default()) {
                Ok(connection) => {
                    self.log.all("connected.\n");
                    return Ok((BufReader::with_capacity(1 << 16, connection), false));
                }
                Err(err) if matches!(err.status, 35 | 58 | 59 | 60 | 77) => {
                    self.log.all("connected.\n");
                    let host = &url.host;
                    self.log.short(&match err.status {
                        60 => format!(
                            "ERROR: cannot verify {host}'s certificate: {}\nTo connect to {host} insecurely, use `--no-check-certificate'.\n",
                            err.message.trim_start_matches("SSL certificate problem: ")
                        ),
                        _ => format!("{}\nUnable to establish SSL connection.\n", err.message),
                    });
                    return Err(failed(5));
                }
                Err(err) => {
                    let reason = match err.status {
                        28 => "Connection timed out",
                        _ => err.reason.as_deref().unwrap_or(&err.message),
                    };
                    is_refused &= reason == "Connection refused";
                    self.log.short(&format!("failed: {reason}.\n"));
                }
            }
        }
        Err(Failed {
            status: 4,
            may_try_again: !is_refused || self.has('\u{10b}'),
        })
    }

    /// The bytes of a request.
    fn request(
        &self,
        url: &Url,
        method: &str,
        body: Option<&[u8]>,
        more: &[(&str, String)],
    ) -> Vec<u8> {
        let agent = self.value('U').unwrap_or_else(|| format!("Wget/{SAME_AS}"));
        let mut fields = vec![
            (String::from("User-Agent"), agent),
            ("Accept".into(), "*/*".into()),
            ("Accept-Encoding".into(), "identity".into()),
            ("Host".into(), url.place()),
        ];
        let keeps = if self.has('\u{114}') {
            "Close"
        } else {
            "Keep-Alive"
        };
        fields.push(("Connection".into(), keeps.into()));
        if self.has('\u{112}') {
            fields.push(("Cache-Control".into(), "no-cache".into()));
            fields.push(("Pragma".into(), "no-cache".into()));
        }
        if let Some(body) = body {
            fields.push((
                "Content-Type".into(),
                "application/x-www-form-urlencoded".into(),
            ));
            fields.push(("Content-Length".into(), body.len().to_string()));
        }
        fields.extend(
            more.iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone())),
        );
        if let Some(cookie) = self
            .jar
            .get(url, dates::now())
            .filter(|_| !self.has('\u{113}'))
        {
            fields.push(("Cookie".into(), cookie));
        }
        let mut own = Vec::new();
        for text in self.all_values('\u{115}') {
            let Some((name, value)) = text.split_once(':') else {
                // An empty one takes away all that were given before.
                own.clear();
                continue;
            };
            let field = (name.trim().to_owned(), value.trim().to_owned());
            match fields
                .iter_mut()
                .find(|it| it.0.eq_ignore_ascii_case(&field.0))
            {
                Some(old) => *old = field,
                None => own.push(field),
            }
        }
        fields.extend(own);
        fields.retain(|it| it.0 != "User-Agent" || !it.1.is_empty());
        let mut bytes = format!("{method} {} HTTP/1.1\r\n", url.path).into_bytes();
        for (name, value) in fields {
            let clean = |it: &str| it.replace(['\r', '\n'], " ");
            bytes.extend(format!("{}: {}\r\n", clean(&name), clean(&value)).bytes());
        }
        bytes.extend(b"\r\n");
        bytes.extend(body.unwrap_or_default());
        bytes
    }

    /// Sends a request and reads the head of the answer.
    fn ask(&mut self, url: &Url, request: &[u8]) -> Result<(Head, BufReader<Connection>), Failed> {
        loop {
            let (mut connection, is_used) = self.connect(url)?;
            self.log.all("HTTP request sent, awaiting response... ");
            let sent = connection
                .get_mut()
                .write_all(request)
                .and_then(|()| connection.get_mut().flush());
            let head = match sent {
                Ok(()) => loop {
                    // Answers from 100 on only say that another one follows.
                    match Head::read(&mut connection) {
                        Ok(head) if (100..200).contains(&head.status) => {}
                        other => break other,
                    }
                },
                Err(err) => Err(http::receiving(&err)),
            };
            match head {
                Ok(head) => return Ok((head, connection)),
                // The server can have ended a connection that was not used for a while.
                Err(err) if is_used && matches!(err.status, 52 | 56) => self.log.all("\n"),
                Err(err) => {
                    let reason = match err.status {
                        52 => "No data received.\n".into(),
                        28 => "Read error (Connection timed out) in headers.\n".into(),
                        1 => "200 No headers, assuming HTTP/0.9\n".into(),
                        _ => format!("Read error ({}) in headers.\n", err.message),
                    };
                    self.log.short(&reason);
                    return Err(broken());
                }
            }
        }
    }

    /// Keeps the connection for the next request, if the rest of the answer is short.
    fn keep(&mut self, url: &Url, head: &Head, mut body: Body) {
        let says_no = head
            .get("connection")
            .is_some_and(|it| it.eq_ignore_ascii_case("close"));
        if says_no || head.version != "1.1" || self.has('\u{114}') {
            return;
        }
        if io::copy(&mut body.by_ref().take(4096), &mut io::sink()).is_err() {
            return;
        }
        if let Some(connection) = body.into_connection() {
            self.spare = Some((
                (url.scheme.clone(), url.host.clone(), url.port()),
                connection,
            ));
        }
    }

    fn body(&self) -> Result<Option<Vec<u8>>, String> {
        if let Some(data) = self
            .found
            .value('\u{11b}')
            .or_else(|| self.found.value('\u{11e}'))
        {
            return Ok(Some(data.to_vec()));
        }
        let Some(name) = self.value('\u{11c}').or_else(|| self.value('\u{11f}')) else {
            return Ok(None);
        };
        let data = fs::read(&name)
            .map_err(|err| format!("BODY data file {}: {}", quoted(&name), describe(&err)))?;
        Ok(Some(data))
    }

    /// Fetches one address, also when the server says that it is elsewhere.
    fn fetch(&mut self, first: &Url, referer: Option<&Url>) -> Result<Page, u8> {
        let mut try_number = 1;
        loop {
            match self.fetch_once(first, referer, try_number) {
                Ok(page) => return Ok(page),
                Err(err) if !err.may_try_again => return Err(err.status),
                Err(err) => {
                    if self.tries != 0 && try_number >= self.tries {
                        self.log.short("Giving up.\n\n");
                        return Err(err.status);
                    }
                    self.log.all("Retrying.\n\n");
                    let most = self.number('\u{10c}').unwrap_or(10);
                    thread::sleep(Duration::from_secs(u64::from(try_number).min(most)));
                    try_number += 1;
                }
            }
        }
    }

    fn fetch_once(
        &mut self,
        first: &Url,
        referer: Option<&Url>,
        try_number: u32,
    ) -> Result<Page, Failed> {
        let is_spider = self.has('\u{106}');
        let mut url = first.clone();
        let mut content = self.body().map_err(|err| {
            self.log.short(&format!("{err}\n"));
            failed(3)
        })?;
        let usual = if content.is_some() { "POST" } else { "GET" };
        let usual = if is_spider && content.is_none() {
            "HEAD"
        } else {
            usual
        };
        let mut method = self
            .value('\u{11d}')
            .map_or(usual.into(), |it| it.to_uppercase());
        let usual_path = self.place(first, None, false);
        let mut path = self.free(usual_path);
        let is_together = matches!(self.target, Target::Together(..));
        let is_there = !is_together && path.is_file();
        if is_there && self.is_no('c', '\u{100}') && !is_spider {
            let shown = quoted(&path.display().to_string());
            self.log
                .all(&format!("File {shown} already there; not retrieving.\n\n"));
            let kind = if is_page_name(&path.to_string_lossy()) {
                "text/html"
            } else {
                ""
            };
            return Ok(Page {
                url,
                path: Some(path),
                kind: kind.into(),
            });
        }
        let old = match &self.target {
            Target::Together(file, _) => file.metadata().ok(),
            Target::Files => fs::metadata(&path).ok(),
        };
        let old = old.filter(|it| it.is_file());
        let only_newer = (self.has('N') || self.has('m')) && is_there;
        let has_part = (self.has('c') || try_number > 1) && !is_spider;
        let mut start = old
            .as_ref()
            .filter(|_| has_part)
            .map_or(0, fs::Metadata::len);
        if try_number == 1 && !self.has('c') {
            start = 0;
        }
        start = self.number('\u{12f}').unwrap_or(start);
        let mut redirects = 0;
        let mut proof = self.proof(&url);
        let mut has_proof =
            proof.is_some() && (self.has('\u{11a}') || self.has_asked.contains(&url.place()));
        if is_spider {
            self.log
                .all("Spider mode enabled. Check if remote file exists.\n");
        }
        let is_retry = if try_number > 1 {
            format!("(try:{try_number:2})  ")
        } else {
            String::new()
        };
        let mut has_title = false;
        let (head, connection) = loop {
            if !std::mem::replace(&mut has_title, true) {
                let time = time_now();
                self.log
                    .all(&format!("--{time}--  {is_retry}{}\n", shown_url(&url)));
            }
            let mut more = Vec::new();
            let referer = self.value('\u{116}').or_else(|| referer.map(shown_url));
            more.extend(referer.map(|it| ("Referer", it)));
            if start > 0 {
                more.push(("Range", format!("bytes={start}-")));
            }
            if only_newer && let Some(time) = old.as_ref().and_then(|it| it.modified().ok()) {
                let time = time
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |it| it.as_secs() as i64);
                let shown = dates::format(
                    b"%a, %d %b %Y %H:%M:%S GMT",
                    time,
                    &dates::parts(time, true),
                );
                more.push(("If-Modified-Since", text(&shown)));
            }
            if has_proof && let Some(proof) = &proof {
                more.push(("Authorization", proof.clone()));
            }
            let request = self.request(&url, &method, content.as_deref(), &more);
            let (head, connection) = self.ask(&url, &request)?;
            if !self.has('\u{113}') {
                for (name, value) in &head.fields {
                    if name.eq_ignore_ascii_case("set-cookie") {
                        self.jar.set(&url, value, dates::now());
                    }
                }
            }
            let lines = text(&head.text);
            let mut lines = lines.lines();
            if self.has('S') {
                let shown: String = lines
                    .filter(|it| !it.is_empty())
                    .map(|it| format!("  {it}\n"))
                    .collect();
                self.log.short(&format!("\n{shown}"));
            } else {
                let title = lines.next().unwrap_or_default();
                self.log.all(&format!(
                    "{}\n",
                    title.split_once(' ').map_or("", |it| it.1)
                ));
            }
            if head.status == 401 && proof.is_some() && !has_proof {
                let asked = head.get("www-authenticate").unwrap_or_default().to_owned();
                if !asked.to_ascii_lowercase().starts_with("basic") {
                    self.log.short("Unknown authentication scheme.\n\nUsername/Password Authentication Failed.\n");
                    return Err(failed(6));
                }
                self.log
                    .short(&format!("Authentication selected: {asked}\n"));
                self.has_asked.insert(url.place());
                has_proof = true;
                self.keep(&url, &head, Body::new(connection, &head, method == "HEAD"));
                continue;
            }
            let target = head
                .get("location")
                .filter(|_| matches!(head.status, 301..=303 | 307 | 308));
            let Some(target) = target.map(str::to_owned) else {
                break (head, connection);
            };
            self.log.all(&format!("Location: {target} [following]\n"));
            redirects += 1;
            let most = self.number('\u{10a}').unwrap_or(20);
            if redirects > most {
                self.log.short(&format!("{most} redirections exceeded.\n"));
                return Err(failed(8));
            }
            let next = url
                .join(&target)
                .ok()
                .filter(|it| matches!(it.scheme.as_str(), "http" | "https"));
            let Some(next) = next else {
                self.log.short(&format!("{target}: Unsupported scheme.\n"));
                return Err(failed(1));
            };
            self.keep(&url, &head, Body::new(connection, &head, method == "HEAD"));
            // Nobody else gets the password.
            if next.host != url.host || next.port() != url.port() || next.scheme != url.scheme {
                proof = self
                    .proof(&Url {
                        user: next.user.clone(),
                        ..next.clone()
                    })
                    .filter(|_| next.user.is_some());
                has_proof = false;
            }
            if head.status == 303 || matches!(head.status, 301 | 302) && method == "POST" {
                method = if is_spider {
                    "HEAD".into()
                } else {
                    "GET".into()
                };
                content = None;
            }
            url = next;
            has_title = false;
        };
        let kind = head.get("content-type").unwrap_or_default();
        let kind = kind
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let has_none = method == "HEAD" || matches!(head.status, 204 | 304);
        let mut body = Body::new(connection, &head, has_none);
        let mut names = first;
        if self.has('\u{123}') {
            names = &url;
        }
        let given = given_name(&head).filter(|_| self.has('\u{122}'));
        let is_page = kind == "text/html" || kind == "application/xhtml+xml";
        if given.is_some() || self.has('\u{123}') || is_page && self.has('E') {
            path = self.free(self.place(names, given, is_page));
        }
        let shown_path = path.display().to_string();
        if head.status == 304 && only_newer {
            self.log.all(&format!(
                "File {} not modified on server. Omitting download.\n\n",
                quoted(&shown_path)
            ));
            self.keep(&url, &head, body);
            let kind = if is_page_name(&shown_path) {
                "text/html".into()
            } else {
                kind
            };
            return Ok(Page {
                url,
                path: Some(path),
                kind,
            });
        }
        if head.status == 416 && start > 0 {
            self.log
                .all("\n    The file is already fully retrieved; nothing to do.\n\n");
            self.keep(&url, &head, body);
            return Ok(Page {
                url,
                path: Some(path),
                kind,
            });
        }
        let is_good = (200..300).contains(&head.status);
        if !is_good && head.status == 401 {
            self.log
                .short("\nUsername/Password Authentication Failed.\n");
            return Err(failed(6));
        }
        if !is_good && !self.has('\u{124}') {
            if is_spider {
                let text = "Remote file does not exist -- broken link!!!\n\n";
                self.log.short(text);
            } else {
                if self.log.level == Level::Terse {
                    self.log.short(&format!("{}:\n", shown_url(&url)));
                }
                let title = text(&head.text);
                let title = title
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .splitn(3, ' ')
                    .nth(2)
                    .unwrap_or("(no description)");
                self.log
                    .short(&format!("{} ERROR {}: {title}.\n", time_now(), head.status));
                self.log.all("\n");
            }
            let again = self
                .list('\u{12e}')
                .is_some_and(|it| it.contains(&head.status.to_string()));
            self.keep(&url, &head, body);
            return Err(Failed {
                status: 8,
                may_try_again: again,
            });
        }
        // A server that does not know how to go on sends everything again.
        if start > 0 && head.status != 206 {
            start = 0;
        }
        let left = if method == "HEAD" {
            head.get("content-length").and_then(|it| it.parse().ok())
        } else {
            body.left()
        };
        let total = left.map(|it| it + start);
        let mut line = String::from("Length: ");
        match total {
            Some(total) => {
                line += &total.to_string();
                if total >= 1024 {
                    line += &format!(" ({})", spoken(total));
                }
                if start > 0 {
                    let left = total - start;
                    line += &format!(", {left}");
                    if left >= 1024 {
                        line += &format!(" ({})", spoken(left));
                    }
                    line += " remaining";
                }
            }
            None => {
                line += if head.status == 204 {
                    "ignored"
                } else {
                    "unspecified"
                }
            }
        }
        if !kind.is_empty() {
            line += &format!(" [{kind}]");
        }
        if head.status != 204 {
            self.log.all(&format!("{line}\n"));
        }
        let changed = head.get("last-modified").and_then(cookies::date);
        if only_newer && let Some(old) = &old {
            let time = old
                .modified()
                .ok()
                .and_then(|it| it.duration_since(SystemTime::UNIX_EPOCH).ok());
            let is_older = changed.is_some_and(|it| it <= time.map_or(0, |it| it.as_secs() as i64));
            if changed.is_none() {
                self.log
                    .short("Last-modified header missing -- time-stamps turned off.\n");
            } else if is_older && total.is_none_or(|it| it == old.len()) {
                let shown = quoted(&shown_path);
                self.log.all(&format!(
                    "Server file no newer than local file {shown} -- not retrieving.\n\n"
                ));
                return Ok(Page {
                    url,
                    path: Some(path),
                    kind,
                });
            }
        }
        if is_spider {
            let text = if is_page {
                "Remote file exists and could contain further links,\nbut recursion is disabled -- not retrieving.\n\n"
            } else {
                "Remote file exists.\n\n"
            };
            match self.log.level {
                Level::Terse => {
                    let line = format!("{} URL: {} {}\n", time_now(), shown_url(&url), head.status);
                    self.log.short(&line);
                }
                _ => self.log.all(text),
            }
            self.keep(&url, &head, body);
            return Ok(Page {
                url,
                path: None,
                kind,
            });
        }
        let refused = |log: &mut Log, name: &str, err: &io::Error| {
            log.short(&format!(
                "{name}: {}\n\nCannot write to {} ({}).\n",
                describe(err),
                quoted(name),
                describe(err)
            ));
            failed(3)
        };
        let (mut file, name) = match &self.target {
            Target::Together(file, name) => {
                (file.try_clone().map_err(|_| failed(3))?, name.clone())
            }
            Target::Files => {
                if let Some(parent) = path.parent().filter(|it| !it.as_os_str().is_empty())
                    && let Err(err) = fs::create_dir_all(parent)
                {
                    return Err(refused(&mut self.log, &shown_path, &err));
                }
                let mut options = OpenOptions::new();
                match start > 0 {
                    true => options.append(true),
                    false => options.write(true).create(true).truncate(true),
                };
                match options.open(&path) {
                    Ok(file) => (file, shown_path.clone()),
                    Err(err) => return Err(refused(&mut self.log, &shown_path, &err)),
                }
            }
        };
        let is_output = is_together && name == "-";
        self.log.all(&format!(
            "Saving to: {}\n",
            quoted(if is_output { "STDOUT" } else { &name })
        ));
        let begin = Instant::now();
        let mut progress = self.log.has_progress.then(|| {
            let short = Path::new(&name)
                .file_name()
                .map_or(name.clone(), |it| it.to_string_lossy().into_owned());
            if self.log.level == Level::Verbose && self.log.width.is_some() {
                self.log.all("\n");
            }
            Progress::new(&mut self.log, &short, start, total)
        });
        let limit = self
            .value('\u{109}')
            .and_then(|it| size(&it))
            .filter(|it| *it > 0);
        let mut buffer = vec![0; limit.map_or(1 << 16, |it| it.clamp(512, 1 << 16) as usize)];
        let mut len = 0u64;
        let result = loop {
            match body.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(count) => {
                    if let Err(err) = file.write_all(&buffer[..count]) {
                        return Err(refused(&mut self.log, &name, &err));
                    }
                    len += count as u64;
                    if let Some(progress) = &mut progress {
                        progress.add(&mut self.log, count as u64);
                    }
                    if let Some(limit) = limit {
                        let time = Duration::from_secs_f64(len as f64 / limit as f64);
                        thread::sleep(time.saturating_sub(begin.elapsed()));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => break Err(err),
            }
        };
        let time = begin.elapsed();
        if let Some(progress) = &mut progress {
            progress.end(&mut self.log);
            if self.log.width.is_some() {
                self.log.all("\n");
            }
        }
        let speed = spoken_rate(len, time);
        let size = start + len;
        if let Err(err) = result {
            let of = total.map_or(String::new(), |it| format!("/{it}"));
            self.log.short(&match err.kind() {
                io::ErrorKind::UnexpectedEof => format!(
                    "{} ({speed}) - Connection closed at byte {size}. ",
                    time_now()
                ),
                _ => format!(
                    "{} ({speed}) - Read error at byte {size}{of} ({}). ",
                    time_now(),
                    describe(&err)
                ),
            });
            self.log.short("\n");
            return Err(broken());
        }
        if !self.has('\u{129}')
            && !is_output
            && let Some(changed) = changed.and_then(|it| u64::try_from(it).ok())
        {
            let _ = file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(changed));
        }
        let of = total.map_or(String::new(), |it| format!("/{it}"));
        match self.log.level {
            Level::Terse => {
                let line = format!(
                    "{} URL:{} [{size}{of}] -> \"{name}\" [{try_number}]\n",
                    time_now(),
                    shown_url(&url)
                );
                self.log.short(&line);
            }
            _ => {
                let what = if is_output {
                    "written to stdout".into()
                } else {
                    format!("{} saved", quoted(&name))
                };
                self.log.all(&format!(
                    "{} ({speed}) - {what} [{size}{of}]\n\n",
                    time_now()
                ));
            }
        }
        self.files += 1;
        self.bytes += len;
        self.time += time;
        self.keep(&url, &head, body);
        if !is_good {
            return Err(failed(8));
        }
        let path = if is_together { None } else { Some(path) };
        Ok(Page { url, path, kind })
    }

    /// What proves to a server who asks.
    fn proof(&self, url: &Url) -> Option<String> {
        let (name, password) = match (&url.user, self.value('\u{117}')) {
            (Some(user), _) => user.clone(),
            (None, Some(name)) => (name, self.password.clone().unwrap_or_default()),
            _ => return None,
        };
        Some(format!(
            "Basic {}",
            http::base64(format!("{name}:{password}").as_bytes())
        ))
    }

    fn note(&mut self, status: u8) {
        // The smaller number is the worse one, as wget has it.
        if self.status == 0 || status != 0 && status < self.status {
            self.status = status;
        }
    }

    fn wait(&self) {
        if let Some(time) = self.value('w').and_then(|it| time(&it)) {
            thread::sleep(time);
        }
    }

    fn fits(&self, name: &str) -> bool {
        let is_like = |pattern: &String| match glob::is_pattern(pattern.as_bytes(), false) {
            true => glob::matches(
                pattern.as_bytes(),
                name.as_bytes(),
                glob::Options::default(),
            ),
            false => name.ends_with(pattern.as_str()),
        };
        self.list('A').is_none_or(|it| it.iter().any(is_like))
            && !self.list('R').is_some_and(|it| it.iter().any(is_like))
    }

    /// Whether a link is one that was asked for.
    fn is_wanted(&self, first: &Url, link: &Link, is_deepest: bool) -> bool {
        let url = &link.url;
        let own = url.host.eq_ignore_ascii_case(&first.host);
        let is_below = |host: &str, end: &str| {
            host.eq_ignore_ascii_case(end)
                || host
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", end.to_ascii_lowercase()))
        };
        if !own && !self.has('H') {
            return false;
        }
        if let Some(names) = self.list('D')
            && !names
                .iter()
                .any(|it| is_below(&url.host, it.trim_start_matches('.')))
        {
            return false;
        }
        let path = url.path.split('?').next().unwrap_or("/");
        let above = &first.path[..first
            .path
            .split('?')
            .next()
            .unwrap_or("/")
            .rfind('/')
            .map_or(0, |at| at + 1)];
        let is_free = self.has('p') && link.is_part;
        if self.is_no('p', '\u{102}') && own && !path.starts_with(above) && !is_free {
            return false;
        }
        let directory = path.rsplit_once('/').map_or("/", |it| it.0);
        let is_in = |list: Vec<String>| {
            list.iter().any(|it| {
                let it = format!("/{}", it.trim_matches('/'));
                directory == it || directory.starts_with(&format!("{it}/")) || it == "/"
            })
        };
        if self.list('I').is_some_and(|it| !is_in(it)) || self.list('X').is_some_and(is_in) {
            return false;
        }
        let name = path.rsplit('/').next().unwrap_or_default();
        name.is_empty() || is_page_name(name) && !is_deepest || self.fits(name)
    }

    /// The directories where a server does not want programs.
    fn robots(&mut self, url: &Url) -> Vec<(String, bool)> {
        let place = Url {
            path: "/robots.txt".into(),
            user: None,
            fragment: None,
            ..url.clone()
        };
        self.log
            .all(&format!("--{}--  {}\n", time_now(), shown_url(&place)));
        let request = self.request(&place, "GET", None, &[]);
        let Ok((head, connection)) = self.ask(&place, &request) else {
            return Vec::new();
        };
        let line = text(&head.text);
        let line = line
            .lines()
            .next()
            .and_then(|it| it.split_once(' '))
            .map_or("", |it| it.1);
        self.log.all(&format!("{line}\n"));
        let mut body = Body::new(connection, &head, false);
        let mut bytes = Vec::new();
        let _ = body.by_ref().take(500 << 10).read_to_end(&mut bytes);
        if head.status != 200 {
            if self.log.level == Level::Terse {
                self.log.short(&format!("{}:\n", shown_url(&place)));
            }
            let title = line.split_once(' ').map_or("(no description)", |it| it.1);
            self.log
                .short(&format!("{} ERROR {}: {title}.\n", time_now(), head.status));
            self.log.all("\n");
            bytes.clear();
        }
        self.keep(&place, &head, body);
        rules(&text(&bytes))
    }

    fn recurse(&mut self, first: Url) {
        let depth = match self.value('l').as_deref() {
            Some("inf" | "0") => u64::MAX,
            Some(number) => number.parse().unwrap_or(5),
            None if self.has('m') => u64::MAX,
            // With only `-p`, no links to other pages are followed.
            None if !self.has('r') => 0,
            None => 5,
        };
        let plain = |url: &Url| Url {
            fragment: None,
            ..url.clone()
        };
        let mut known = HashSet::from([plain(&first).to_string()]);
        let mut waiting = VecDeque::from([(first.clone(), None::<Url>, 0u64)]);
        let mut files: HashMap<String, PathBuf> = HashMap::new();
        let mut pages: Vec<(Url, PathBuf, bool)> = Vec::new();
        let mut hosts: HashMap<String, Vec<(String, bool)>> = HashMap::new();
        let mut is_first = true;
        while let Some((url, referer, level)) = waiting.pop_front() {
            if !std::mem::replace(&mut is_first, false) {
                self.wait();
            }
            let page = match self.fetch(&url, referer.as_ref()) {
                Ok(page) => page,
                Err(status) => {
                    self.note(status);
                    // Without anything to write to, there is no use in going on.
                    if status == 3 {
                        return;
                    }
                    continue;
                }
            };
            let Some(path) = page.path else {
                continue;
            };
            files.insert(plain(&url).to_string(), path.clone());
            files.insert(plain(&page.url).to_string(), path.clone());
            known.insert(plain(&page.url).to_string());
            let is_style = page.kind == "text/css";
            let is_page = page.kind == "text/html" || page.kind == "application/xhtml+xml";
            if is_page || is_style {
                let bytes = fs::read(&path).unwrap_or_default();
                for link in links::find(&bytes, &page.url, is_style) {
                    let name = plain(&link.url).to_string();
                    let is_too_deep = level >= depth && !(self.has('p') && link.is_part);
                    if link.is_base || is_too_deep || known.contains(&name) {
                        continue;
                    }
                    let is_deepest = level + 1 >= depth;
                    if !self.is_wanted(&first, &link, is_deepest) {
                        continue;
                    }
                    let host = link.url.place();
                    if !hosts.contains_key(&host) {
                        let has_none = self.all_values('e').any(|it| is_off(&it, "robots"));
                        let rules = match has_none {
                            true => Vec::new(),
                            false => self.robots(&link.url),
                        };
                        hosts.insert(host.clone(), rules);
                    }
                    if !hosts
                        .get(&host)
                        .is_none_or(|it| may_visit(it, &link.url.path))
                    {
                        continue;
                    }
                    known.insert(name);
                    waiting.push_back((plain(&link.url), Some(plain(&page.url)), level + 1));
                }
                pages.push((page.url.clone(), path.clone(), is_style));
            }
            let last = parts(&url).1;
            if !last.is_empty() && !self.fits(last) {
                let shown = path.display();
                self.log.all(&format!(
                    "Removing {shown} since it should be rejected.\n\n"
                ));
                let _ = fs::remove_file(&path);
                files.retain(|_, it| *it != path);
                pages.retain(|it| it.1 != path);
            }
        }
        if self.has('k') {
            self.convert(&pages, &files);
        }
    }

    /// Makes the links lead to the files here, or else to the server.
    fn convert(&mut self, pages: &[(Url, PathBuf, bool)], files: &HashMap<String, PathBuf>) {
        let start = Instant::now();
        let mut done = HashSet::new();
        for (url, path, is_style) in pages {
            if !done.insert(path) {
                continue;
            }
            let Ok(bytes) = fs::read(path) else {
                continue;
            };
            let mut new = Vec::new();
            let mut at = 0;
            let (mut here, mut elsewhere) = (0, 0);
            for link in links::find(&bytes, url, *is_style) {
                if link.place.start < at {
                    continue;
                }
                new.extend(&bytes[at..link.place.start]);
                at = link.place.end;
                if link.is_base {
                    continue;
                }
                let end = link
                    .url
                    .fragment
                    .as_ref()
                    .map_or(String::new(), |it| format!("#{it}"));
                let name = Url {
                    fragment: None,
                    ..link.url.clone()
                }
                .to_string();
                let target = match files.get(&name) {
                    Some(file) => {
                        here += 1;
                        relative(path, file) + &end
                    }
                    None => {
                        elsewhere += 1;
                        format!("{name}{end}").replace('&', "&amp;")
                    }
                };
                new.extend(
                    if link.has_quotes {
                        target
                    } else {
                        format!("\"{target}\"")
                    }
                    .bytes(),
                );
            }
            new.extend(&bytes[at..]);
            self.log.all(&format!(
                "Converting links in {}... {here}-{elsewhere}\n",
                path.display()
            ));
            if self.has('K') {
                let _ = fs::copy(path, format!("{}.orig", path.display()));
            }
            // The time stays that of the server, for the next `-N`.
            let time = fs::metadata(path).and_then(|it| it.modified());
            let written = File::create(path).and_then(|mut file| {
                file.write_all(&new)?;
                time.and_then(|time| file.set_modified(time))
            });
            if let Err(err) = written {
                self.log
                    .short(&format!("{}: {}\n", path.display(), describe(&err)));
                self.note(3);
            }
        }
        let time = spoken_time(start.elapsed());
        self.log.all(&format!(
            "Converted links in {} files in {time}.\n",
            done.len()
        ));
    }
}

fn is_off(text: &str, name: &str) -> bool {
    let parts = text
        .split_once('=')
        .map(|(name, value)| (name.trim(), value.trim()));
    parts.is_some_and(|it| it.0 == name && matches!(it.1, "off" | "no" | "0"))
}

/// What `robots.txt` says to this program: beginnings of paths, and whether they are allowed.
fn rules(text: &str) -> Vec<(String, bool)> {
    let (mut own, mut everybody) = (Vec::new(), Vec::new());
    let (mut is_own, mut is_everybody, mut was_name, mut has_own) = (false, false, false, false);
    for line in text.lines() {
        let Some((name, value)) = line.split('#').next().and_then(|it| it.split_once(':')) else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "user-agent" => {
                if !std::mem::replace(&mut was_name, true) {
                    (is_own, is_everybody) = (false, false);
                }
                is_everybody |= value == "*";
                is_own |= value.to_ascii_lowercase().starts_with("wget");
                has_own |= is_own;
            }
            kind @ ("disallow" | "allow") => {
                was_name = false;
                if value.is_empty() {
                    continue;
                }
                let rule = (value.to_owned(), kind == "allow");
                if is_own {
                    own.push(rule.clone());
                }
                if is_everybody {
                    everybody.push(rule);
                }
            }
            _ => {}
        }
    }
    if has_own { own } else { everybody }
}

fn may_visit(rules: &[(String, bool)], path: &str) -> bool {
    rules
        .iter()
        .find(|it| path.starts_with(&it.0))
        .is_none_or(|it| it.1)
}

/// The way from one file to another, as a link.
fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<_> = from
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .collect();
    let to: Vec<_> = to.components().collect();
    let same = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut link = "../".repeat(from.len() - same);
    let names: Vec<String> = to[same..]
        .iter()
        .map(|it| {
            it.as_os_str()
                .to_string_lossy()
                .replace('%', "%25")
                .replace('?', "%3F")
                .replace('#', "%23")
        })
        .collect();
    link += &names.join("/");
    link
}

/// A size such as `20k` or `1.5m`.
fn size(text: &str) -> Option<u64> {
    let (number, factor) = match text.chars().last()?.to_ascii_lowercase() {
        'k' => (&text[..text.len() - 1], 1024.0),
        'm' => (&text[..text.len() - 1], 1024.0 * 1024.0),
        'g' => (&text[..text.len() - 1], 1024.0 * 1024.0 * 1024.0),
        _ => (text, 1.0),
    };
    let number: f64 = number.parse().ok()?;
    (number >= 0.0).then_some((number * factor) as u64)
}

fn time(text: &str) -> Option<Duration> {
    let (number, factor) = match text.chars().last()? {
        's' => (&text[..text.len() - 1], 1.0),
        'm' => (&text[..text.len() - 1], 60.0),
        'h' => (&text[..text.len() - 1], 3600.0),
        'd' => (&text[..text.len() - 1], 86_400.0),
        _ => (text, 1.0),
    };
    Duration::try_from_secs_f64(number.parse::<f64>().ok()? * factor).ok()
}

/// An address as people type it, also with spaces and without `http://`.
fn parse(text: &str) -> Result<Url, String> {
    let text = text.trim();
    if let Some((scheme, _)) = text.split_once("://")
        && !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
    {
        return Err(format!("{text}: Unsupported scheme {}.", quoted(scheme)));
    }
    let mut clean = String::new();
    for byte in text.bytes() {
        match byte {
            0x21..=0x7e => clean.push(byte.into()),
            _ => clean += &format!("%{byte:02X}"),
        }
    }
    // Names of computers with other letters have a form of their own.
    let start = text.find("://").map_or(0, |at| at + 3);
    let end = text[start..]
        .find(['/', '?', '#'])
        .map_or(text.len(), |at| start + at);
    if !text[start..end].is_ascii() {
        let host: Vec<String> = text[start..end].split('.').map(crate::dns::ascii).collect();
        return parse(&format!(
            "{}{}{}",
            &text[..start],
            host.join("."),
            &text[end..]
        ));
    }
    let mut url = Url::parse(&clean).map_err(|err| {
        let reason = if err.contains("No host") {
            "Invalid host name"
        } else {
            "Bad port number"
        };
        format!("{text}: {reason}.")
    })?;
    url.shorten();
    Ok(url)
}

pub fn wget() -> Outcome {
    let usage = |message: String| {
        let hint = "Usage: wget [OPTION]... [URL]...\n\nTry `wget --help' for more options.";
        (2, format!("{message}\n{hint}"))
    };
    let found = OPTIONS.parse(args::all()).map_err(usage)?;
    if found.has('\u{1}') {
        print!("{HELP}");
        return Ok(0);
    }
    if found.has('V') {
        println!(
            "Wget {SAME_AS} (ristux) {}\n\n+https +ipv6 +large-file +ssl/rustls",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(0);
    }
    if let Some(letter) = found
        .options
        .iter()
        .filter(|it| it.0 == 'n')
        .find_map(|it| {
            let value = text(it.1.as_deref().unwrap_or_default());
            value.chars().find(|it| !"cvpdH".contains(*it))
        })
    {
        return Err(usage(format!("-n{letter}: invalid option")));
    }
    let value = |letter| found.value(letter).map(text);
    let has = |letter| found.has(letter);
    let no = |letter: char| {
        found
            .options
            .iter()
            .any(|it| it.0 == 'n' && it.1.as_ref().is_some_and(|it| it.contains(&(letter as u8))))
    };
    let mut names: Vec<String> = found.rest.iter().map(|it| text(it)).collect();
    if names.is_empty() && !has('i') {
        let hint = "Usage: wget [OPTION]... [URL]...\n\nTry `wget --help' for more options.";
        return Err((1, format!("missing URL\n{hint}")));
    }
    if has('O') && (has('N') || has('m')) {
        eprintln!(
            "WARNING: timestamping does nothing in combination with -O. See the manual\nfor details.\n"
        );
    }
    if (no('c') || has('\u{100}')) && (has('N') || has('m')) {
        return Err(usage(
            "Can't timestamp and not clobber old files at the same time.".into(),
        ));
    }
    // The same program goes on without the terminal.
    const BACKGROUND: &str = "RISTUX_WGET_BACKGROUND";
    if has('b') && env::var_os(BACKGROUND).is_none() {
        let name = value('o').or_else(|| value('a')).unwrap_or_else(|| {
            let with = |number: u32| {
                if number == 0 {
                    "wget-log".into()
                } else {
                    format!("wget-log.{number}")
                }
            };
            (0..)
                .map(with)
                .find(|it: &String| !Path::new(it).exists())
                .unwrap_or_default()
        });
        let program = env::current_exe().map_err(|err| (1, describe(&err)))?;
        let mut command = Command::new(program);
        command
            .arg0("wget")
            .args(env::args_os().skip(1))
            .env(BACKGROUND, &name);
        command.process_group(0).stdin(std::process::Stdio::null());
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = command.spawn().map_err(|err| (1, describe(&err)))?;
        println!(
            "Continuing in background, pid {}.\nOutput will be written to {}.",
            child.id(),
            quoted(&name)
        );
        return Ok(0);
    }
    let level = match (has('q'), no('v') || has('\u{101}')) {
        (true, _) => Level::Quiet,
        (_, true) => Level::Terse,
        _ => Level::Verbose,
    };
    let log_name = value('o')
        .or_else(|| value('a'))
        .or_else(|| env::var(BACKGROUND).ok());
    let out: Box<dyn Write> = match log_name.as_deref() {
        None => Box::new(io::stderr()),
        Some("-") => Box::new(io::stdout()),
        Some(name) => {
            let mut options = OpenOptions::new();
            options
                .create(true)
                .write(true)
                .append(has('a'))
                .truncate(!has('a'));
            Box::new(
                options
                    .open(name)
                    .map_err(|err| (1, format!("{name}: {}", describe(&err))))?,
            )
        }
    };
    let progress = value('\u{108}').unwrap_or_default();
    let is_terminal =
        log_name.is_none() && io::stderr().is_terminal() || progress.contains(":force");
    let has_bar = is_terminal && !progress.starts_with("dot");
    let log = Log {
        level,
        out,
        has_progress: level == Level::Verbose || has('\u{107}'),
        width: has_bar.then(terminal::width),
    };
    let seconds = |letter: char| match value(letter) {
        Some(text) => {
            let time = time(&text);
            time.map(Some)
                .ok_or_else(|| usage(format!("Invalid time period {}", quoted(&text))))
        }
        None => Ok(None),
    };
    let all_time = seconds('T')?;
    let usual = |letter| -> Result<Option<Duration>, (u8, String)> {
        Ok(seconds(letter)?.or(all_time).filter(|it| !it.is_zero()))
    };
    let own_certificate = value('\u{127}').map(|it| (it.clone(), value('\u{128}').unwrap_or(it)));
    let way = Way {
        only_ip: if has('4') {
            Some(4)
        } else {
            has('6').then_some(6)
        },
        connect_time: usual('\u{10e}')?,
        idle_time: usual('\u{10f}')?
            .or_else(|| all_time.is_none().then_some(Duration::from_secs(900))),
        trust: Trust {
            accepts_all: has('\u{125}'),
            authorities: value('\u{126}'),
            certificate: own_certificate,
        },
        ..Way::default()
    };
    let tries = match value('t').as_deref() {
        None => 20,
        Some("inf") => 0,
        Some(number) => number
            .parse()
            .map_err(|_| usage(format!("--tries: Invalid number {}.", quoted(number))))?,
    };
    let mut jar = Jar::default();
    if let Some(name) = value('\u{120}') {
        let file = fs::read(&name).and_then(|bytes| jar.read(&bytes));
        if let Err(err) = file {
            eprintln!(
                "Cannot open cookies file {}: {}",
                quoted(&name),
                describe(&err)
            );
        }
    }
    let mut password = value('\u{118}');
    if has('\u{119}') {
        eprint!(
            "Password for user {}: ",
            quoted(&value('\u{117}').unwrap_or_default())
        );
        password = Some(ask_secret().map_err(|err| (1, describe(&err)))?);
    }
    let target = match value('O') {
        None => Target::Files,
        Some(name) if name == "-" => {
            // SAFETY: this only makes another number for the output.
            let file = unsafe { std::os::fd::BorrowedFd::borrow_raw(1) }.try_clone_to_owned();
            Target::Together(file.map_err(|err| (3, describe(&err)))?.into(), name)
        }
        Some(name) => {
            let mut options = OpenOptions::new();
            options
                .create(true)
                .write(true)
                .append(has('c'))
                .truncate(!has('c'));
            let file = options
                .open(&name)
                .map_err(|err| (1, format!("{name}: {}", describe(&err))))?;
            Target::Together(file, name)
        }
    };
    if let Some(name) = value('i') {
        let read = match name.as_str() {
            "-" => io::read_to_string(io::stdin().lock()),
            _ => fs::read(&name).map(|it| text(&it)),
        };
        let list = read.map_err(|err| {
            (
                1,
                format!("{name}: {}\nNo URLs found in {name}.", describe(&err)),
            )
        })?;
        let base = value('B').and_then(|it| parse(&it).ok());
        for line in list.lines().map(str::trim).filter(|it| !it.is_empty()) {
            names.push(match &base {
                Some(base) => base
                    .join(line)
                    .map_or_else(|_| line.to_owned(), |it| it.to_string()),
                None => line.to_owned(),
            });
        }
    }
    let is_many = names.len() > 1 || has('i');
    let is_recursive = has('r') || has('m') || has('p');
    let start = Instant::now();
    let mut wget = Wget {
        found,
        log,
        way,
        jar,
        target,
        spare: None,
        tries,
        password,
        is_recursive,
        has_asked: HashSet::new(),
        files: 0,
        bytes: 0,
        time: Duration::ZERO,
        status: 0,
    };
    for (index, name) in names.iter().enumerate() {
        let url = match parse(name) {
            Ok(url) => url,
            Err(message) => {
                wget.log.short(&format!("{message}\n"));
                wget.note(1);
                continue;
            }
        };
        if index > 0 {
            wget.wait();
        }
        if is_recursive {
            wget.recurse(url);
        } else if let Err(status) = wget.fetch(&url, None) {
            wget.note(status);
        }
    }
    if (is_many || is_recursive) && wget.bytes > 0 {
        let end = format!(
            "FINISHED --{}--\nTotal wall clock time: {}\nDownloaded: {} files, {} in {} ({})\n",
            time_now(),
            spoken_time(start.elapsed()),
            wget.files,
            spoken(wget.bytes),
            spoken_time(wget.time),
            spoken_rate(wget.bytes, wget.time)
        );
        wget.log.short(&end);
    }
    if let Some(name) = wget.value('\u{121}')
        && let Err(err) = fs::write(&name, wget.jar.text())
    {
        eprintln!(
            "Cannot open cookies file {}: {}",
            quoted(&name),
            describe(&err)
        );
    }
    Ok(wget.status)
}

/// Reads a line without showing it.
fn ask_secret() -> io::Result<String> {
    let file = 0;
    // SAFETY: an all-zero `termios` is valid, and the calls get a valid pointer to it.
    let old = unsafe {
        let mut old: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(file, &raw mut old) == 0).then_some(old)
    };
    if let Some(mut quiet) = old {
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: the settings came from the same terminal.
        unsafe { libc::tcsetattr(file, libc::TCSANOW, &raw const quiet) };
    }
    let mut line = String::new();
    let result = io::stdin().lock().read_line(&mut line);
    if let Some(old) = old {
        // SAFETY: as above
        unsafe { libc::tcsetattr(file, libc::TCSANOW, &raw const old) };
        eprintln!();
    }
    result.map(|_| line.trim_end_matches('\n').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_here() {
        assert_eq!(file_name(".."), "%2E%2E");
        assert_eq!(file_name("a%2f..%2Fb"), "a%2F..%2Fb");
        assert_eq!(file_name("a%0Ab%20c"), "a%0Ab c");
        let mut head = Head::default();
        let mut given = |value: &str| {
            head.fields = vec![("Content-Disposition".into(), value.into())];
            given_name(&head)
        };
        assert_eq!(
            given("attachment; filename=\"../../etc/x\"").as_deref(),
            Some("x")
        );
        assert_eq!(
            given("attachment; filename=\"..\"").as_deref(),
            Some("%2E%2E")
        );
        assert_eq!(
            given("attachment; filename=a; filename*=UTF-8''n%C3%A4").as_deref(),
            Some("nä")
        );
        assert_eq!(given("attachment"), None);
    }

    #[test]
    fn numbers() {
        assert_eq!(
            [spoken(12), spoken(204_800), spoken(1536)],
            ["12", "200K", "1.5K"]
        );
        assert_eq!(
            [
                decimal(0.0),
                decimal(0.04),
                decimal(0.21),
                decimal(1.26),
                decimal(12.3)
            ],
            ["0", "0.04", "0.2", "1.3", "12"]
        );
        assert_eq!(
            [size("20k"), size("1.5m"), size("x")],
            [Some(20_480), Some(1_572_864), None]
        );
        assert_eq!(
            relative(Path::new("h/a/x.html"), Path::new("h/b/y?.png")),
            "../b/y%3F.png"
        );
    }

    #[test]
    fn robots() {
        let text = "User-agent: other\nDisallow: /\n\nUser-agent: *\nAllow: /a/b\nDisallow: /a\n";
        let found = rules(text);
        assert!(may_visit(&found, "/a/b") && !may_visit(&found, "/a/c") && may_visit(&found, "/"));
        assert!(rules("User-agent: wget\nDisallow:\nUser-agent: *\nDisallow: /").is_empty());
    }
}
