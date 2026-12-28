//! `logs [SERVICE]`: what the services and the kernel have said, with a search.

use std::{
    collections::BTreeSet,
    os::fd::BorrowedFd,
    process::{Child, Command, Stdio},
    time::Duration,
};

use ristux_language::tr;
use ristux_shell::{
    complain,
    errand::output,
    parts::{choices, dim, entry, nothing, problem, split},
};
use ristux_toolkit::{
    Element, Length, Program, column, field, icon_button, list, pixels, row, run,
    space, switch, text,
    theme::Paint,
    window::{Options, Selection, Window},
};

const PAUSE: Duration = Duration::from_secs(2);
/// More lines take long to read, and nobody reads them.
const MOST_LINES: &str = "5000";
const KERNEL: &str = "kernel";

#[derive(Clone, Debug)]
enum Message {
    /// One service, `KERNEL`, or everything.
    Source(Option<String>),
    Search(String),
    /// Only from this priority on.
    Level(u8),
    Follow,
    Choose(usize),
    Copy,
    Read,
    Tick,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Line {
    time: String,
    /// Who has said it.
    name: String,
    text: String,
    /// From 0 for the worst to 7, as `syslog` counts.
    level: u8,
}

struct Logs {
    source: Option<String>,
    names: Vec<String>,
    lines: Vec<Line>,
    /// The places of those that fit to the search.
    found: Vec<usize>,
    search: String,
    level: u8,
    follows: bool,
    chosen: Option<usize>,
    /// The command that reads them now.
    reader: Option<Child>,
    problem: Option<String>,
}

/// A value of a line of JSON, as `journalctl -o json` writes them: only texts and numbers.
fn value(line: &str, name: &str) -> Option<String> {
    let start = line.find(&format!("\"{name}\""))? + name.len() + 2;
    let rest = line[start..].trim_start().strip_prefix(':')?.trim_start();
    let Some(rest) = rest.strip_prefix('"') else {
        let end = rest.find([',', '}'])?;
        return Some(rest[..end].trim().into());
    };
    let mut result = String::new();
    let mut letters = rest.chars();
    loop {
        match letters.next()? {
            '"' => return Some(result),
            '\\' => match letters.next()? {
                'n' => result.push('\n'),
                't' => result.push('\t'),
                'u' => {
                    let digits: String = letters.by_ref().take(4).collect();
                    let code = u32::from_str_radix(&digits, 16).ok()?;
                    result.push(char::from_u32(code).unwrap_or(' '));
                }
                other => result.push(other),
            },
            other => result.push(other),
        }
    }
}

fn parse(line: &str) -> Option<Line> {
    let micros: i64 = value(line, "time")?.parse().ok()?;
    let time = ristux_shell::status::Time::at(micros / 1_000_000);
    let clean = |text: String| {
        text.chars().map(|it| if it.is_control() { ' ' } else { it }).collect::<String>()
    };
    Some(Line {
        time: format!(
            "{:02}-{:02} {:02}:{:02}:{:02}",
            time.month + 1,
            time.day,
            time.hour,
            time.minute,
            time.second
        ),
        name: value(line, "name").unwrap_or_default(),
        text: clean(value(line, "message")?),
        level: value(line, "priority").and_then(|it| it.parse().ok()).unwrap_or(6),
    })
}

/// A line of `dmesg`, such as `[    1.25] Text`.
fn parse_kernel(line: &str) -> Option<Line> {
    let (time, text) = line.strip_prefix('[')?.split_once(']')?;
    Some(Line {
        time: format!("{} s", time.trim()),
        name: KERNEL.into(),
        text: text.trim().into(),
        level: 6,
    })
}

impl Logs {
    fn new(source: Option<String>) -> Self {
        let mut logs = Self {
            source,
            names: Vec::new(),
            lines: Vec::new(),
            found: Vec::new(),
            search: String::new(),
            level: 7,
            follows: true,
            chosen: None,
            reader: None,
            problem: None,
        };
        logs.names = logs.all_names();
        logs.start();
        logs
    }

    fn all_names(&self) -> Vec<String> {
        let units = output(&["/bin/systemctl", "list-units", "--all"]);
        let units = units.lines().filter_map(|line| {
            let name = line.split_whitespace().next()?.strip_suffix(".service")?;
            Some(name.to_owned())
        });
        let wanted = self.source.iter().filter(|it| *it != KERNEL).cloned();
        units.chain(wanted).collect::<BTreeSet<_>>().into_iter().collect()
    }

    /// Reads all lines in another process, because that can take a moment.
    fn start(&mut self) {
        if self.reader.is_some() {
            return;
        }
        let mut command;
        if self.source.as_deref() == Some(KERNEL) {
            command = Command::new("/bin/dmesg");
        } else {
            command = Command::new("/bin/journalctl");
            command.args(["--no-pager", "-o", "json", "-n", MOST_LINES]);
            if let Some(name) = &self.source {
                command.args(["-u", name]);
            }
        }
        let command = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        match command.spawn() {
            Ok(child) => self.reader = Some(child),
            Err(error) => self.problem = Some(error.to_string()),
        }
    }

    fn read(&mut self) {
        let Some(output) = self.reader.take().and_then(|it| it.wait_with_output().ok()) else {
            return;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let is_kernel = self.source.as_deref() == Some(KERNEL);
        let parse = if is_kernel { parse_kernel } else { parse };
        let lines: Vec<Line> = text.lines().filter_map(parse).collect();
        let problem = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        self.problem = Some(problem).filter(|it| !it.is_empty() && lines.is_empty());
        if lines != self.lines {
            self.lines = lines;
            self.search();
        }
    }

    fn search(&mut self) {
        let words: Vec<String> = self.search.split_whitespace().map(str::to_lowercase).collect();
        let fits = |line: &Line| {
            line.level <= self.level
                && words.iter().all(|word| {
                    line.text.to_lowercase().contains(word)
                        || line.name.to_lowercase().contains(word)
                })
        };
        let lines = self.lines.iter().enumerate();
        self.found = lines.filter(|(_, line)| fits(line)).map(|(at, _)| at).collect();
        if self.follows {
            self.chosen = self.found.len().checked_sub(1);
        } else {
            self.chosen = self.chosen.filter(|at| *at < self.found.len());
        }
    }

    fn content(&self) -> Element<Message> {
        const HEIGHT: i32 = 26;
        let search = field(&*self.search, tr!("Search"), Message::Search).focused();
        let levels = choices([
            (tr!("All"), self.level == 7, Message::Level(7)),
            (tr!("Warnings"), self.level == 4, Message::Level(4)),
            (tr!("Errors"), self.level == 3, Message::Level(3)),
        ]);
        let follow = row([text(tr!("Follow")), switch(self.follows, Message::Follow)]).gap(10);
        let bar = row([search, levels, follow]).gap(14).wide();
        let has_names = self.source.is_none();
        let lines: Vec<Line> = self.found.iter().map(|at| self.lines[*at].clone()).collect();
        let (count, chosen) = (lines.len(), self.chosen);
        let picked = chosen.and_then(|at| lines.get(at)).cloned();
        let rows = list(count, HEIGHT, chosen, move |at| {
            let line = &lines[at];
            let paint = match line.level {
                ..=3 => Paint::Danger,
                4 => Paint::Accent,
                _ => Paint::Text,
            };
            let time = dim(&*line.time).width(Length::Fixed(112));
            let name = has_names.then(|| {
                text(&*line.name).text_size(12.5).paint(Paint::Dim).width(Length::Fixed(110))
            });
            let words = text(&*line.text).text_size(12.5).paint(paint).wide();
            let line = row([time].into_iter().chain(name).chain([words]))
                .gap(10)
                .wide()
                .height(Length::Fixed(HEIGHT))
                .padding(0, 10)
                .radius(5)
                .on_click(Message::Choose(at));
            if chosen == Some(at) { line.fill(Paint::Chosen) } else { line }
        });
        let problems = self.problem.iter().map(|it| problem(&**it));
        let mut parts: Vec<_> = [bar].into_iter().chain(problems).collect();
        if count == 0 {
            let comment = tr!("Nobody has said anything that fits");
            parts.push(nothing("file-text", tr!("No messages"), comment));
        } else {
            parts.push(rows);
        }
        // Long lines do not fit into the list.
        if let Some(line) = picked {
            let copy = icon_button("copy", Message::Copy).label(tr!("Copy"));
            let words = text(line.text).text_size(13.0).wrapped().wide();
            let whole = row([words, copy]).gap(10).wide().padding(10, 14);
            parts.push(whole.radius(10).fill(Paint::Raised).border(Paint::Border));
        }
        parts.push(dim(tr!("{} messages", count)));
        column(parts).gap(10).fill_all().padding(14, 14)
    }
}

impl Program for Logs {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let source = self.source.as_deref();
        let fixed = [
            entry("list", tr!("Everything"), source.is_none(), Message::Source(None)),
            entry(
                "cpu",
                tr!("Kernel"),
                source == Some(KERNEL),
                Message::Source(Some(KERNEL.into())),
            ),
            space().height(Length::Fixed(8)),
        ];
        let names = self.names.iter().map(|name| {
            let wish = Message::Source(Some(name.clone()));
            entry("server", name, source == Some(name), wish)
        });
        split(fixed.into_iter().chain(names), self.content())
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        use std::os::fd::AsFd;
        let output = self.reader.iter().filter_map(|it| it.stdout.as_ref());
        output.map(|it| (it.as_fd(), Message::Read)).collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        self.follows.then_some((PAUSE, Message::Tick))
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Source(source) => {
                if let Some(mut reader) = self.reader.take() {
                    let _ = reader.kill();
                    let _ = reader.wait();
                }
                (self.source, self.chosen) = (source, None);
                self.lines.clear();
                self.found.clear();
                self.start();
            }
            Message::Search(search) => {
                self.search = search;
                self.search();
            }
            Message::Level(level) => {
                self.level = level;
                self.search();
            }
            Message::Follow => {
                self.follows ^= true;
                self.search();
            }
            Message::Choose(at) => {
                // Otherwise it would go away again.
                (self.follows, self.chosen) = (false, Some(at));
            }
            Message::Copy => {
                let line = self.chosen.and_then(|at| self.lines.get(*self.found.get(at)?));
                if let Some(line) = line {
                    window.copy(Selection::Clipboard, &line.text);
                }
            }
            Message::Read => self.read(),
            Message::Tick => self.start(),
        }
    }
}

fn main() {
    let source = std::env::args().nth(1);
    if source.as_ref().is_some_and(|it| it.starts_with('-')) {
        eprintln!("usage: logs [SERVICE]");
        std::process::exit(2);
    }
    let result = run(Logs::new(source), |desktop| {
        Window::new(&Options {
            title: tr!("Messages of the system"),
            name: "logs",
            size: (pixels(desktop, 1000), pixels(desktop, 620)),
            smallest: (pixels(desktop, 700), pixels(desktop, 400)),
        })
    });
    if let Err(error) = result {
        complain("logs", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_read() {
        let line = r#"{"time":"1798451051000000", "priority" : "4","name":"wifi","message":"a \"b\" \u00f1\nc"}"#;
        let found = parse(line).unwrap();
        assert_eq!((&*found.name, &*found.text, found.level), ("wifi", "a \"b\" ñ c", 4));
        assert_eq!(value(r#"{"A":5,"B":"x"}"#, "A").as_deref(), Some("5"));
        for wrong in ["", "{}", r#"{"message":"x"}"#, r#"{"time":"1","message":"x"#] {
            assert_eq!(parse(wrong), None);
        }
        let found = parse_kernel("[    1.250000] USB: a [b] is there").unwrap();
        assert_eq!((&*found.time, &*found.text), ("1.250000 s", "USB: a [b] is there"));
    }
}
