//! What is shown besides the answer: the progress, and facts at the end.

use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

use ristux_programs::{dates, http::url::Url};

use crate::{Facts, options::Options};

/// A date as in the head of an answer.
pub fn date(time: i64) -> String {
    String::from_utf8_lossy(&dates::format(
        b"%a, %d %b %Y %H:%M:%S GMT",
        time,
        &dates::parts(time, true),
    ))
    .into_owned()
}

pub struct Progress {
    is_shown: bool,
    has_bar: bool,
    begin: Instant,
    last: Option<Instant>,
    has_started: bool,
    received: (u64, Option<u64>),
    sent: (u64, Option<u64>),
}

/// A number with at most five characters.
fn short(number: u64) -> String {
    match number {
        0..100_000 => number.to_string(),
        _ => {
            let mut value = number as f64;
            for unit in ["k", "M", "G", "T"] {
                value /= 1024.0;
                if value < 100.0 && unit != "k" {
                    return format!("{value:.1}{unit}");
                }
                if value < 10_000.0 {
                    return format!("{value:.0}{unit}");
                }
            }
            format!("{:.0}P", value / 1024.0)
        }
    }
}

fn clock(seconds: Option<u64>) -> String {
    match seconds {
        None | Some(0) => String::from("--:--:--"),
        Some(seconds) => format!(
            "{:2}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        ),
    }
}

impl Progress {
    pub fn new(options: &Options, has_file: bool) -> Self {
        let is_elsewhere = has_file || !io::stdout().is_terminal();
        Self {
            is_shown: is_elsewhere && !options.is_silent && !options.hides_progress,
            has_bar: options.has_bar,
            begin: Instant::now(),
            last: None,
            has_started: false,
            received: (0, None),
            sent: (0, None),
        }
    }

    pub fn start(&mut self) {
        if !self.is_shown || self.has_started {
            return;
        }
        self.has_started = true;
        if !self.has_bar {
            eprintln!(
                "  % Total    % Received % Xferd  Average Speed   Time    Time     Time  Current"
            );
            eprintln!(
                "                                 Dload  Upload   Total   Spent    Left  Speed"
            );
        }
    }

    pub fn received(&mut self, count: u64, all: Option<u64>) {
        self.received = (count, all);
        self.update();
    }

    pub fn sent(&mut self, count: u64, all: Option<u64>) {
        self.sent = (count, all);
        if self.is_shown {
            self.start();
            self.update();
        }
    }

    fn update(&mut self) {
        // A log needs only the end.
        let is_due = self.last.unwrap_or(self.begin).elapsed() >= Duration::from_millis(500);
        if self.is_shown && is_due && io::stderr().is_terminal() {
            self.last = Some(Instant::now());
            self.draw();
        }
    }

    pub fn end(&mut self) {
        if self.is_shown && self.has_started {
            self.draw();
            eprintln!();
            self.is_shown = false;
        }
    }

    fn draw(&self) {
        let share = |(count, all): (u64, Option<u64>)| match all {
            Some(all) if all > 0 => count.saturating_mul(100) / all,
            _ if count > 0 => 100,
            _ => 0,
        };
        let is_sending = self.sent.0 > self.received.0;
        let main = if is_sending { self.sent } else { self.received };
        if self.has_bar {
            let marks = (72 * share(main) / 100) as usize;
            eprint!("\r{:<72} {:3}.0%", "#".repeat(marks), share(main));
            let _ = io::stderr().flush();
            return;
        }
        let spent = self.begin.elapsed();
        let speed = |count: u64| (count as f64 / spent.as_secs_f64().max(0.001)) as u64;
        let all = self.received.1.unwrap_or(self.received.0) + self.sent.1.unwrap_or(self.sent.0);
        let left = main
            .1
            .map(|all| (all - main.0.min(all)) / speed(main.0).max(1));
        eprint!(
            "\r{:3} {:>5} {:3} {:>5} {:3} {:>5} {:>6} {:>6} {} {} {} {:>5}",
            share((self.received.0 + self.sent.0, Some(all))),
            short(all),
            share(self.received),
            short(self.received.0),
            share(self.sent),
            short(self.sent.0),
            short(speed(self.received.0)),
            short(speed(self.sent.0)),
            clock(left.map(|left| left + spent.as_secs())),
            clock(Some(spent.as_secs())),
            clock(left),
            short(speed(main.0)),
        );
        let _ = io::stderr().flush();
    }
}

fn quote(text: &str) -> String {
    let mut result = String::from("\"");
    for char in text.chars() {
        match char {
            '"' => result += "\\\"",
            '\\' => result += "\\\\",
            '\n' => result += "\\n",
            '\r' => result += "\\r",
            '\t' => result += "\\t",
            char if u32::from(char) < 32 => result += &format!("\\u{:04x}", u32::from(char)),
            char => result.push(char),
        }
    }
    result + "\""
}

/// All names for `-w` with their values. Those with `true` are numbers.
fn variables(facts: &Facts) -> Vec<(&'static str, Option<String>, bool)> {
    let seconds = |time: Duration| Some(format!("{:.6}", time.as_secs_f64()));
    let number = |number: u64| Some(number.to_string());
    let text = |text: String| Some(text);
    let whole = facts.total.as_secs_f64().max(0.000_001);
    let before = facts.redirect_time;
    let later = |time: Duration| {
        if time.is_zero() {
            seconds(time)
        } else {
            seconds(before + time)
        }
    };
    let ip = |address: &Option<std::net::SocketAddr>| {
        text(
            address
                .map(|address| address.ip().to_string())
                .unwrap_or_default(),
        )
    };
    let port = |address: &Option<std::net::SocketAddr>| {
        number(address.map_or(0, |address| address.port().into()))
    };
    let version = match facts.head.version.as_str() {
        "" => "0",
        "1.0" => "1",
        version => version,
    };
    let scheme = facts
        .last_url
        .as_ref()
        .map(|url| url.scheme.clone())
        .unwrap_or_default();
    let status = facts.head.status;
    vec![
        (
            "content_type",
            facts.head.get("content-type").map(str::to_owned),
            false,
        ),
        (
            "errormsg",
            facts
                .failure
                .as_ref()
                .map(|failure| failure.message.clone()),
            false,
        ),
        (
            "exitcode",
            number(
                facts
                    .failure
                    .as_ref()
                    .map_or(0, |failure| failure.status.into()),
            ),
            true,
        ),
        ("filename_effective", facts.file.clone(), false),
        ("http_code", text(format!("{status:03}")), true),
        ("http_version", text(version.to_owned()), false),
        ("local_ip", ip(&facts.local), false),
        ("local_port", port(&facts.local), true),
        ("method", text(facts.method.clone()), false),
        ("num_connects", number(facts.connects), true),
        ("num_headers", number(facts.head.fields.len() as u64), true),
        ("num_redirects", number(facts.redirects), true),
        ("num_retries", number(facts.retries.into()), true),
        ("redirect_url", facts.location.clone(), false),
        ("remote_ip", ip(&facts.remote), false),
        ("remote_port", port(&facts.remote), true),
        ("response_code", text(format!("{status:03}")), true),
        ("scheme", text(scheme), false),
        ("size_download", number(facts.downloaded), true),
        ("size_header", number(facts.head_size), true),
        ("size_request", number(facts.request_size), true),
        ("size_upload", number(facts.uploaded), true),
        (
            "speed_download",
            number((facts.downloaded as f64 / whole) as u64),
            true,
        ),
        (
            "speed_upload",
            number((facts.uploaded as f64 / whole) as u64),
            true,
        ),
        ("ssl_verify_result", number(0), true),
        ("time_appconnect", later(facts.times.secured), true),
        ("time_connect", later(facts.times.connect), true),
        ("time_namelookup", later(facts.times.lookup), true),
        ("time_pretransfer", later(facts.times.ready), true),
        ("time_redirect", seconds(before), true),
        ("time_starttransfer", later(facts.times.first), true),
        ("time_total", seconds(facts.total), true),
        ("url", text(facts.url.clone()), false),
        (
            "url_effective",
            text(
                facts
                    .last_url
                    .as_ref()
                    .map_or_else(|| facts.url.clone(), Url::to_string),
            ),
            false,
        ),
        ("urlnum", number(facts.index as u64), true),
    ]
}

pub fn write_out(format: &str, facts: &Facts) {
    let variables = variables(facts);
    let mut errors = String::new();
    let mut out = String::new();
    let mut is_error = false;
    let mut rest = format;
    while let Some(char) = rest.chars().next() {
        rest = &rest[char.len_utf8()..];
        let text = match (char, rest.chars().next()) {
            ('\\', Some(letter)) => {
                rest = &rest[letter.len_utf8()..];
                match letter {
                    'n' => "\n".into(),
                    'r' => "\r".into(),
                    't' => "\t".into(),
                    other => format!("\\{other}"),
                }
            }
            ('%', Some('%')) => {
                rest = &rest[1..];
                "%".into()
            }
            ('%', _) if rest.starts_with("header{") && rest.contains('}') => {
                let (name, after) = rest["header{".len()..].split_once('}').unwrap_or_default();
                rest = after;
                facts.head.get(name).unwrap_or_default().to_owned()
            }
            ('%', Some('{')) if rest.contains('}') => {
                let (name, after) = rest[1..].split_once('}').unwrap_or((&rest[1..], ""));
                rest = after;
                match name {
                    "stdout" => {
                        is_error = false;
                        String::new()
                    }
                    "stderr" => {
                        is_error = true;
                        String::new()
                    }
                    "onerror" if facts.failure.is_none() => break,
                    "onerror" => String::new(),
                    "json" => json(&variables),
                    "header_json" => head_json(facts),
                    _ => match variables.iter().find(|(known, ..)| *known == name) {
                        Some((_, value, _)) => value.clone().unwrap_or_default(),
                        _ => {
                            eprintln!("curl: unknown --write-out variable: '{name}'");
                            String::new()
                        }
                    },
                }
            }
            _ => char.to_string(),
        };
        if is_error {
            errors += &text
        } else {
            out += &text
        }
    }
    let _ = io::stdout().write_all(out.as_bytes());
    eprint!("{errors}");
}

fn json(variables: &[(&str, Option<String>, bool)]) -> String {
    let field = |(name, value, is_number): &(&str, Option<String>, bool)| {
        let value = match (value, is_number) {
            (None, _) => String::from("null"),
            // Numbers do not start with zeros.
            (Some(value), true) if !value.contains('.') => match value.trim_start_matches('0') {
                "" => String::from("0"),
                value => value.to_owned(),
            },
            (Some(value), true) => value.clone(),
            (Some(value), false) => quote(value),
        };
        format!("\"{name}\":{value}")
    };
    format!(
        "{{{}}}",
        variables.iter().map(field).collect::<Vec<_>>().join(",")
    )
}

fn head_json(facts: &Facts) -> String {
    let mut fields: Vec<(String, Vec<String>)> = Vec::new();
    for (name, value) in &facts.head.fields {
        let name = name.to_ascii_lowercase();
        match fields.iter_mut().find(|field| field.0 == name) {
            Some(field) => field.1.push(quote(value)),
            None => fields.push((name, vec![quote(value)])),
        }
    }
    let lines: Vec<String> = fields
        .iter()
        .map(|(name, values)| format!("{}:[{}]", quote(name), values.join(",")))
        .collect();
    format!("{{{}\n}}", lines.join(",\n"))
}
