//! `software`: finds programs that were made for Linux, adds and removes them, and shows what the
//! system has. `linux` and `pkg` do the work.

use std::{
    os::fd::{AsFd, BorrowedFd},
    process::{Child, Command, Stdio},
    time::Duration,
};

use ristux_language::{later, tr, translate};
use ristux_shell::{
    applications::{self, Application},
    asking::{Answer, Asking, End},
    complain,
    errand::{Change, Step, output},
    parts::{dim, entry, group, nothing, problem, split},
    start,
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, field, icon, list, main_button, pixels, row,
    run, scroll, text,
    theme::Paint,
    title,
    window::{Options, Window},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Page {
    Find,
    Added,
    System,
}

const PAGES: [(Page, &str, &str); 3] = [
    (Page::Find, "search", later!("Find")),
    (Page::Added, "package", later!("Added")),
    (Page::System, "cpu", later!("Of the system")),
];

/// Some that many people look for: the package, and what it is.
const KNOWN: [(&str, &str, &str); 12] = [
    ("firefox-esr", "globe", later!("Web browser")),
    ("gimp", "image", later!("Changes pictures")),
    ("inkscape", "pencil", later!("Draws with shapes")),
    ("libreoffice", "file-text", later!("Texts, tables, and slides")),
    ("mpv", "film", later!("Plays films")),
    ("evince", "file", later!("Shows PDF files")),
    ("thunderbird", "copy", later!("Mail and calendars")),
    ("audacity", "mic", later!("Records and cuts sound")),
    ("nodejs", "square-terminal", later!("Runs JavaScript")),
    ("python3", "file-code", later!("Runs Python")),
    ("ffmpeg", "square-terminal", later!("Converts films and music")),
    ("neovim", "square-terminal", later!("Editor in the terminal")),
];

#[derive(Clone, Debug)]
enum Message {
    Show(Page),
    Search(String),
    /// The search has not changed for a moment.
    Go,
    Found,
    Look(String),
    Add(String),
    Remove(String),
    /// A system for programs of Linux.
    GetSystem,
    Upgrade,
    Open(usize),
    Updates,
    Answer(Answer),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Package {
    name: String,
    version: String,
    text: String,
    is_there: bool,
}

struct Software {
    page: Page,
    search: String,
    is_new: bool,
    finder: Option<Child>,
    found: Vec<Package>,
    /// For which words `found` is.
    searched: String,
    added: Vec<Package>,
    system: Vec<Package>,
    /// Those for Linux with a window.
    programs: Vec<Application>,
    has_system: bool,
    asking: Asking,
    problem: Option<String>,
    note: Option<String>,
}

/// Reads lines such as `* htop 3.5.3-r0 Shows processes`, with or without the sign.
fn parse(text: &str, is_there: bool) -> Vec<Package> {
    let packages = text.lines().filter_map(|line| {
        let (line, has_mark) = match line.strip_prefix("* ") {
            Some(line) => (line, true),
            None => (line.trim_start(), false),
        };
        let mut words = line.splitn(3, ' ');
        Some(Package {
            name: words.next().filter(|name| !name.is_empty())?.into(),
            version: words.next()?.into(),
            text: words.next().unwrap_or_default().into(),
            is_there: is_there || has_mark,
        })
    });
    packages.collect()
}

impl Software {
    fn new() -> Self {
        let mut software = Self {
            page: Page::Find,
            search: String::new(),
            is_new: false,
            finder: None,
            found: Vec::new(),
            searched: String::new(),
            added: Vec::new(),
            system: Vec::new(),
            programs: Vec::new(),
            has_system: false,
            asking: Asking::default(),
            problem: None,
            note: None,
        };
        software.read();
        software
    }

    fn read(&mut self) {
        self.has_system = !output(&["/bin/linux", "list"]).trim().is_empty();
        self.added = match self.has_system {
            true => parse(&output(&["/bin/linux", "packages"]), true),
            false => Vec::new(),
        };
        self.programs = applications::all();
        self.programs.retain(|app| !app.is_own());
        let is_there = |name: &str| self.added.iter().any(|it| it.name == name);
        for package in &mut self.found {
            package.is_there = is_there(&package.name);
        }
    }

    fn show(&mut self, page: Page) {
        (self.page, self.problem, self.note) = (page, None, None);
        if page == Page::System && self.system.is_empty() {
            self.system = parse(&output(&["/bin/pkg", "list"]), true);
        }
    }

    /// Asks the server, in another process because that takes some seconds.
    fn find(&mut self) {
        self.is_new = false;
        if let Some(mut finder) = self.finder.take() {
            let _ = finder.kill();
            let _ = finder.wait();
        }
        self.searched = self.search.trim().to_owned();
        if self.searched.is_empty() {
            self.found.clear();
            return;
        }
        let mut command = Command::new("/bin/linux");
        let words = self.searched.split_whitespace().filter(|word| !word.starts_with('-'));
        let command = command.arg("search").args(words).stdin(Stdio::null());
        match command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
            Ok(child) => self.finder = Some(child),
            Err(error) => self.problem = Some(error.to_string()),
        }
    }

    fn found(&mut self) {
        let Some(output) = self.finder.take().and_then(|it| it.wait_with_output().ok()) else {
            return;
        };
        self.found = parse(&String::from_utf8_lossy(&output.stdout), false);
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.lines().last().unwrap_or_default().to_owned();
        self.problem = (!output.status.success()).then_some(said);
    }

    // What is shown

    fn package(package: &Package) -> Element<Message> {
        let name = package.name.clone();
        let button = match package.is_there {
            true => button(tr!("Remove"), Message::Remove(name)),
            false => main_button(tr!("Add"), Message::Add(name)),
        };
        let names = row([title(&*package.name), dim(&*package.version)]).gap(8);
        let words = column([names, dim(&*package.text)]).gap(2).wide();
        row([words, button]).gap(12).wide().padding(8, 14).across(Align::Middle)
    }

    fn find_page(&self) -> Vec<Element<Message>> {
        const HEIGHT: i32 = 58;
        if !self.has_system {
            let get = main_button(tr!("Get Alpine Linux"), Message::GetSystem);
            let comment = tr!(
                "They come with a small system of their own, in a directory. It changes nothing \
                 else."
            );
            let words = nothing("package", tr!("Programs for Linux run here, too"), comment);
            return vec![words, row([get]).wide().along(Align::Middle)];
        }
        let hint = tr!("Search for a program");
        let mut parts =
            vec![field(&*self.search, hint, Message::Search).submit(Message::Go).focused()];
        if self.finder.is_some() {
            parts.push(dim(tr!("Searching…")));
        }
        if self.searched.is_empty() {
            let known = KNOWN.iter().map(|(name, sign, about)| {
                let is_there = self.added.iter().any(|it| it.name == *name);
                let words = column([title(*name), dim(translate(about))]).gap(1).wide();
                let mut line = vec![icon(sign, 22).paint(Paint::Accent), words];
                if is_there {
                    line.push(icon("circle-check", 16).paint(Paint::Dim));
                }
                row(line)
                    .gap(12)
                    .wide()
                    .padding(11, 14)
                    .radius(10)
                    .fill(Paint::Raised)
                    .border(Paint::Border)
                    .on_click(Message::Look((*name).into()))
            });
            let known: Vec<_> = known.collect();
            let mut known = known.into_iter();
            let mut rows = Vec::new();
            while let Some(first) = known.next() {
                rows.push(row([first].into_iter().chain(known.next())).gap(10).wide());
            }
            parts.push(scroll(column(rows).gap(10).wide()));
        } else if self.found.is_empty() && self.finder.is_none() && self.problem.is_none() {
            parts.push(nothing("search", tr!("Nothing found"), tr!("Try an English word")));
        } else {
            let found = self.found.clone();
            let line = move |at: usize| Self::package(&found[at]).height(Length::Fixed(HEIGHT));
            parts.push(list(self.found.len(), HEIGHT, None, line));
        }
        parts
    }

    fn added_page(&self) -> Vec<Element<Message>> {
        if self.added.is_empty() {
            let comment = tr!("What you add is here then");
            return vec![nothing("package", tr!("Nothing was added yet"), comment)];
        }
        let mut parts = Vec::new();
        let programs = self.programs.iter().enumerate().map(|(at, app)| {
            let open = button(tr!("Open"), Message::Open(at));
            let words = column([title(&*app.name), dim(&*app.comment)]).gap(2).wide();
            row([words, open]).gap(12).wide().padding(8, 14).across(Align::Middle)
        });
        let programs: Vec<_> = programs.collect();
        if !programs.is_empty() {
            parts.extend([title(tr!("With windows")), group(programs)]);
        }
        let upgrade = button(tr!("Get new versions"), Message::Upgrade);
        parts.push(row([title(tr!("Packages")).wide(), upgrade]).wide());
        parts.push(group(self.added.iter().map(Self::package)));
        vec![scroll(column(parts).gap(12).wide())]
    }

    fn system_page(&self) -> Vec<Element<Message>> {
        let comment = tr!("They get new versions together, with the updates of the system.");
        let updates = button(tr!("Updates…"), Message::Updates);
        let packages = self.system.iter().map(|it| {
            let line = [text(&*it.name).wide(), dim(&*it.version)];
            row(line).gap(12).wide().padding(9, 14)
        });
        vec![
            row([dim(comment).wrapped().wide(), updates]).gap(12).wide(),
            scroll(group(packages)),
        ]
    }
}

impl Program for Software {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let pages = PAGES.map(|(page, sign, name)| {
            entry(sign, translate(name), page == self.page, Message::Show(page))
        });
        let mut content: Vec<_> = self.problem.iter().map(|it| problem(&**it)).collect();
        content.extend(self.note.iter().map(|it| dim(&**it)));
        content.extend(match self.page {
            Page::Find => self.find_page(),
            Page::Added => self.added_page(),
            Page::System => self.system_page(),
        });
        let content = column(content).gap(14).fill_all().padding(18, 20);
        self.asking.over(split(pages, content), Message::Answer)
    }

    fn key(&self, key: &ristux_toolkit::window::Key, is_typing: bool) -> Option<Message> {
        self.asking.key(key, is_typing).map(Message::Answer)
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let finder = self.finder.iter().filter_map(|it| it.stdout.as_ref());
        let asking = self.asking.file().into_iter();
        let asking = asking.map(|it| (it, Message::Answer(Answer::News)));
        asking.chain(finder.map(|it| (it.as_fd(), Message::Found))).collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        self.is_new.then_some((Duration::from_millis(600), Message::Go))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Show(page) => self.show(page),
            Message::Search(search) => (self.search, self.is_new) = (search, true),
            Message::Go => {
                (self.problem, self.note) = (None, None);
                self.find();
            }
            Message::Found => self.found(),
            Message::Look(name) => {
                self.search = name;
                self.find();
            }
            Message::Add(name) => {
                let step = Step::new(["linux", "install", &name]);
                self.asking.ask(Change::new(tr!("Add {}", name), [step]));
            }
            Message::Remove(name) => {
                let step = Step::new(["linux", "uninstall", &name]);
                let warning = tr!("What only it has needed goes, too. Your files stay.");
                self.asking.ask(Change::new(tr!("Remove {}", name), [step]).warning(warning));
            }
            Message::GetSystem => {
                let step = Step::new(["linux", "add", "alpine"]);
                self.asking.ask(Change::new(tr!("Get Alpine Linux"), [step]));
            }
            Message::Upgrade => {
                let step = Step::new(["linux", "upgrade"]);
                self.asking.ask(Change::new(tr!("Get new versions"), [step]));
            }
            Message::Open(at) => {
                let result = self.programs.get(at).map(start::application);
                self.problem = result.and_then(Result::err).map(|error| error.to_string());
            }
            Message::Updates => {
                let words = ["/bin/settings", "updates"].map(String::from);
                self.problem = start::start(&words, None).err().map(|it| it.to_string());
            }
            Message::Answer(answer) => match self.asking.update(answer) {
                Some(End::Done(_)) => {
                    (self.problem, self.note) = (None, Some(tr!("It is done").into()));
                    self.read();
                }
                Some(End::Refused(text)) => (self.problem, self.note) = (Some(text), None),
                Some(End::Failed) | None => {}
            },
        }
    }
}

fn main() {
    let result = run(Software::new(), |desktop| {
        Window::new(&Options {
            title: tr!("Software"),
            name: "software",
            size: (pixels(desktop, 860), pixels(desktop, 600)),
            smallest: (pixels(desktop, 620), pixels(desktop, 400)),
        })
    });
    if let Err(error) = result {
        complain("software", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_are_read() {
        let text = "* htop 3.5.3-r0 Shows processes\n  musl 1.2 C\nbase 0.1.0\n\nalone\n";
        let packages = parse(text, false);
        let found: Vec<_> =
            packages.iter().map(|it| (&*it.name, &*it.text, it.is_there)).collect();
        let wanted =
            [("htop", "Shows processes", true), ("musl", "C", false), ("base", "", false)];
        assert_eq!(found, wanted);
    }
}
