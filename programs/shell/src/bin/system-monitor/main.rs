//! `system-monitor [PAGE]`: the processes, how busy the computer is, and the services that run in
//! the background.

mod model;

use std::{
    collections::HashMap,
    os::fd::BorrowedFd,
    time::{Duration, Instant},
};

use ristux_language::{later, tr, translate};
use ristux_shell::{
    asking::{Answer, Asking, End},
    complain,
    errand::{Change, Step, output},
    parts::{bar, choices, dim, entry, group, nothing, problem, setting, size, split},
    start,
    status::facts,
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, field, icon, icon_button, list, pixels, row,
    run, scroll, space, switch, text,
    theme::Paint,
    title,
    window::{Key, Options, Window},
};

use model::{History, Order, Process, Service, Usage};

const PAUSE: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Page {
    Processes,
    Usage,
    Services,
}

const PAGES: [(Page, &str, &str, &str); 3] = [
    (Page::Processes, "processes", "list", later!("Processes")),
    (Page::Usage, "usage", "activity", later!("Usage")),
    (Page::Services, "services", "server", later!("Services")),
];

#[derive(Clone, Debug)]
enum Message {
    Show(Page),
    Search(String),
    Order(Order),
    Mine,
    Choose(i32),
    /// Asks the chosen process to end, or ends it at once.
    End(bool),
    Turn(String, bool),
    Restart(String),
    Enable(String, bool),
    Logs(String),
    Answer(Answer),
    Tick,
}

struct Monitor {
    page: Page,
    processes: Vec<Process>,
    /// What is shown of them now.
    shown: Vec<Process>,
    search: String,
    order: Order,
    is_only_mine: bool,
    /// The number of a process.
    chosen: Option<i32>,
    usage: Usage,
    services: Vec<Service>,
    users: HashMap<u32, String>,
    last: Instant,
    asking: Asking,
    problem: Option<String>,
}

fn me() -> u32 {
    // SAFETY: it only returns a number.
    unsafe { libc::getuid() }
}

/// The last minutes, with the newest on the right. `most` is what fills the height.
fn graph(history: &History, most: f32, (width, height): (i32, i32), paint: Paint) -> Element<Message> {
    const BAR: i32 = 4;
    let count = (width / BAR).max(1) as usize;
    let bars = history.end(count.min(History::LENGTH)).map(|value| {
        let share = if most > 0.0 { (value / most).clamp(0.0, 1.0) } else { 0.0 };
        let filled = (share * height as f32).round() as i32;
        let filled = if value > 0.0 { filled.max(1) } else { 0 };
        column([
            space().size(BAR - 1, height - filled),
            space().size(BAR - 1, filled).fill(paint),
        ])
        .width(Length::Fixed(BAR))
    });
    row(bars).along(Align::End).size(width, height).radius(6).fill(Paint::Field)
}

fn percent(share: f32) -> String {
    format!("{:.0} %", share * 100.0)
}

fn speed(bytes: f32) -> String {
    format!("{}/s", size(bytes as u64))
}

impl Monitor {
    fn new(page: Page) -> Self {
        let mut monitor = Self {
            page,
            processes: Vec::new(),
            shown: Vec::new(),
            search: String::new(),
            order: Order::default(),
            is_only_mine: false,
            chosen: None,
            usage: Usage::default(),
            services: Vec::new(),
            users: model::users(),
            last: Instant::now(),
            asking: Asking::default(),
            problem: None,
        };
        monitor.read(0.0);
        monitor
    }

    fn read(&mut self, passed: f32) {
        // The history goes on, whatever is shown.
        self.usage.read(passed);
        match self.page {
            Page::Processes => {
                self.processes = model::processes(&self.processes, passed);
                self.sort();
            }
            Page::Services => {
                let units = output(&["/bin/systemctl", "list-units", "--all"]);
                let files = output(&["/bin/systemctl", "list-unit-files"]);
                self.services = model::services(&units, &files);
            }
            Page::Usage => {}
        }
    }

    fn sort(&mut self) {
        let user = me();
        let fits = |it: &&Process| {
            it.fits(&self.search) && (!self.is_only_mine || it.user == user)
        };
        let mut shown: Vec<Process> = self.processes.iter().filter(fits).cloned().collect();
        model::sort(&mut shown, self.order);
        self.shown = shown;
        let is_there = |pid: &i32| self.shown.iter().any(|it| it.pid == *pid);
        self.chosen = self.chosen.filter(is_there);
    }

    fn end(&mut self, is_forced: bool) {
        let chosen = self.shown.iter().find(|it| Some(it.pid) == self.chosen);
        let Some(process) = chosen else {
            return;
        };
        let (word, signal) = match is_forced {
            true => ("-KILL", libc::SIGKILL),
            false => ("-TERM", libc::SIGTERM),
        };
        if process.user != me() {
            let step = Step::new(["kill", word, &process.pid.to_string()]);
            let change = Change::new(tr!("End {} ({})", process.name, process.pid), [step]);
            let warning = tr!("It belongs to the system or to somebody else.");
            self.asking.ask(change.warning(warning));
            return;
        }
        // SAFETY: this only sends a signal.
        let result = unsafe { libc::kill(process.pid, signal) };
        self.problem = (result < 0).then(|| std::io::Error::last_os_error().to_string());
    }

    fn systemctl(&mut self, name: &str, word: &str, title: String) {
        let step = Step::new(["systemctl", word, name]);
        self.asking.ask(Change::new(title, [step]));
    }

    // What is shown

    fn processes(&self) -> Element<Message> {
        const HEIGHT: i32 = 34;
        const NUMBERS: Length = Length::Fixed(74);
        let heads = [
            (Order::Name, tr!("Name"), Length::Fixed(170)),
            (Order::Number, tr!("Number"), Length::Fixed(64)),
            (Order::Load, tr!("Processor"), NUMBERS),
            (Order::Memory, tr!("Memory"), NUMBERS),
        ];
        let heads = heads.map(|(order, name, width)| {
            let is_used = order == self.order;
            let name = text(name).text_size(12.0);
            let name = name.paint(if is_used { Paint::Accent } else { Paint::Dim });
            let head = row([name]).width(width).height(Length::Fixed(24)).radius(6);
            let head = if order == Order::Name { head } else { head.along(Align::End) };
            head.on_click(Message::Order(order))
        });
        let user = dim(tr!("User")).width(Length::Fixed(74));
        let command = dim(tr!("Command")).wide();
        let heads = row(heads.into_iter().chain([user, command])).gap(12).wide().padding(0, 14);

        let (shown, users, chosen) = (self.shown.clone(), self.users.clone(), self.chosen);
        let place = shown.iter().position(|it| Some(it.pid) == chosen);
        let rows = list(shown.len(), HEIGHT, place, move |at| {
            let process = &shown[at];
            let number = |words: String, width| {
                row([text(words)]).along(Align::End).width(width)
            };
            let user = users.get(&process.user).cloned();
            let user = user.unwrap_or_else(|| process.user.to_string());
            let busy = number(percent(process.load), NUMBERS);
            let line = row([
                text(&*process.name).width(Length::Fixed(170)),
                number(process.pid.to_string(), Length::Fixed(64)),
                busy,
                number(size(process.memory), NUMBERS),
                text(user).paint(Paint::Dim).width(Length::Fixed(74)),
                text(&*process.command).paint(Paint::Dim).wide(),
            ]);
            let line = line
                .gap(12)
                .wide()
                .height(Length::Fixed(HEIGHT))
                .padding(0, 14)
                .radius(6)
                .name(process.pid.to_string())
                .on_click(Message::Choose(process.pid));
            if chosen == Some(process.pid) { line.fill(Paint::Chosen) } else { line }
        });
        let search = field(&*self.search, tr!("Search"), Message::Search).focused();
        let whose = choices([
            (tr!("All"), !self.is_only_mine, Message::Mine),
            (tr!("Mine"), self.is_only_mine, Message::Mine),
        ]);
        let is_off = self.chosen.is_none();
        let buttons = [
            dim(tr!("{} processes", self.shown.len())).wide(),
            button(tr!("Kill"), Message::End(true)).off(is_off),
            button(tr!("End"), Message::End(false)).off(is_off),
        ];
        let problems = self.problem.iter().map(|it| problem(&**it));
        let parts = [row([search, whose]).gap(10).wide()].into_iter().chain(problems);
        let parts = parts.chain([heads, rows, row(buttons).gap(8).wide()]);
        column(parts).gap(8).fill_all().padding(14, 14)
    }

    fn usage(&self, width: i32) -> Element<Message> {
        const HEIGHT: i32 = 90;
        const MARGIN: i32 = 24;
        let inner = width - 2 * MARGIN - 32;
        let card = |name: &str, now: String, content: Vec<Element<Message>>| {
            let head = row([title(name).wide(), text(now).paint(Paint::Dim)]).wide();
            let parts = [head].into_iter().chain(content);
            column(parts)
                .gap(10)
                .wide()
                .padding(14, 16)
                .radius(10)
                .fill(Paint::Raised)
                .border(Paint::Border)
        };
        let usage = &self.usage;
        // Two of them beside each other, with a bar for each.
        let count = usage.each.len();
        let half = (inner - 24) / 2;
        let cores = usage.each.iter().enumerate().map(|(at, share)| {
            let name = dim(tr!("Processor {}", at + 1)).width(Length::Fixed(86));
            let share_text = dim(percent(*share)).width(Length::Fixed(40));
            row([name, bar(*share, (half - 146).max(20), Paint::Accent), share_text])
                .gap(10)
                .width(Length::Fixed(half))
        });
        let mut cores: Vec<_> = cores.collect();
        let mut lines = Vec::new();
        // With very many, the graph says enough.
        while !cores.is_empty() && count <= 32 {
            let rest = cores.split_off(cores.len().min(2));
            lines.push(row(cores).gap(24));
            cores = rest;
        }
        let size_of = (inner, HEIGHT);
        let mut processor = vec![graph(&usage.processor, 1.0, size_of, Paint::Accent)];
        processor.push(column(lines).gap(8));
        let (used, all) = usage.memory_now;
        let memory = vec![graph(&usage.memory, 1.0, size_of, Paint::Accent)];
        // Little traffic should not look like much.
        let most = usage.received.most().max(usage.sent.most()).max(10_000.0);
        let traffic = |name: &str, sign: &str, history: &History| {
            let words = [icon(sign, 14).paint(Paint::Dim), dim(name), dim(speed(history.last()))];
            let graph = graph(history, most, (half, HEIGHT), Paint::Accent);
            column([row(words).gap(6), graph]).gap(6)
        };
        let traffic = row([
            traffic(tr!("Received"), "arrow-down", &usage.received),
            traffic(tr!("Sent"), "arrow-up", &usage.sent),
        ]);
        let about = facts().into_iter().map(|(name, value)| {
            row([dim(name).width(Length::Fixed(110)), dim(value).wide()]).gap(12).wide()
        });
        let parts = [
            card(tr!("Processors"), percent(usage.processor.last()), processor),
            card(tr!("Memory"), tr!("{} of {}", size(used), size(all)), memory),
            card(tr!("Network"), String::new(), vec![traffic.gap(24)]),
            card(tr!("Computer"), String::new(), vec![column(about).gap(6).wide()]),
        ];
        scroll(column(parts).gap(16).wide().padding(20, MARGIN))
    }

    fn services(&self) -> Element<Message> {
        if self.services.is_empty() {
            return nothing("server", tr!("No services"), "");
        }
        let lines = self.services.iter().map(|service| {
            let is_running = service.state == "active";
            let paint = match &*service.state {
                "active" => Paint::Accent,
                "failed" => Paint::Danger,
                _ => Paint::Border,
            };
            let sign = space().size(9, 9).radius(5).fill(paint);
            let state = match &*service.state {
                "active" => tr!("Runs"),
                "failed" => tr!("Has failed"),
                _ => tr!("Does not run"),
            };
            let name = &service.name;
            let restart = icon_button("rotate-cw", Message::Restart(name.clone()));
            let logs = icon_button("file-text", Message::Logs(name.clone()));
            let start = match service.is_enabled {
                true => tr!("Starts with the system"),
                false => tr!("Only when somebody starts it"),
            };
            let enable = Message::Enable(name.clone(), !service.is_enabled);
            let controls = row([
                logs.label(tr!("Messages of {}", name)),
                restart.label(tr!("Restart {}", name)).off(!is_running),
                button(tr!("Automatic"), enable)
                    .fill(if service.is_enabled { Paint::Chosen } else { Paint::Raised })
                    .label(tr!("{}: {}", name, start)),
                switch(is_running, Message::Turn(name.clone(), !is_running))
                    .label(tr!("{}: {}", name, state)),
            ]);
            let comment = [&*service.about, state, start].join(" · ");
            let line = setting(name, &comment, controls.gap(8)).padding(0, 0);
            row([sign, line]).gap(14).wide().padding(10, 16)
        });
        let problems = self.problem.iter().map(|it| problem(&**it));
        let parts = problems.chain([group(lines)]);
        scroll(column(parts).gap(14).wide().padding(20, 24))
    }
}

impl Program for Monitor {
    type Message = Message;

    fn view(&self, (width, _): (i32, i32)) -> Element<Message> {
        const SIDE: i32 = 227;
        let pages = PAGES.map(|(page, _, sign, name)| {
            entry(sign, translate(name), page == self.page, Message::Show(page))
        });
        let content = match self.page {
            Page::Processes => self.processes(),
            Page::Usage => self.usage((width - SIDE).max(300)),
            Page::Services => self.services(),
        };
        self.asking.over(split(pages, content), Message::Answer)
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Message> {
        use ristux_toolkit::keys;
        if let Some(answer) = self.asking.key(key, is_typing) {
            return Some(Message::Answer(answer));
        }
        let at = self.shown.iter().position(|it| Some(it.pid) == self.chosen);
        let next = match (key.code, at) {
            _ if self.page != Page::Processes => return None,
            (keys::DOWN, None) => 0,
            (keys::DOWN, Some(at)) => at + 1,
            (keys::UP, Some(at)) => at.checked_sub(1)?,
            (keys::DELETE, Some(_)) if !is_typing => return Some(Message::End(false)),
            _ => return None,
        };
        self.shown.get(next).map(|it| Message::Choose(it.pid))
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let asking = self.asking.file().into_iter();
        asking.map(|it| (it, Message::Answer(Answer::News))).collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        Some((PAUSE, Message::Tick))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Show(page) => {
                (self.page, self.problem) = (page, None);
                self.read(0.0);
            }
            Message::Search(search) => {
                self.search = search;
                self.sort();
            }
            Message::Order(order) => {
                self.order = order;
                self.sort();
            }
            Message::Mine => {
                self.is_only_mine ^= true;
                self.sort();
            }
            Message::Choose(pid) => self.chosen = Some(pid),
            Message::End(is_forced) => self.end(is_forced),
            Message::Turn(name, is_on) => {
                let (word, title) = match is_on {
                    true => ("start", tr!("Start {}", name)),
                    false => ("stop", tr!("Stop {}", name)),
                };
                self.systemctl(&name, word, title);
            }
            Message::Restart(name) => self.systemctl(&name, "restart", tr!("Restart {}", name)),
            Message::Enable(name, is_on) => {
                let (word, title) = match is_on {
                    true => ("enable", tr!("Start {} with the system", name)),
                    false => ("disable", tr!("Do not start {} with the system", name)),
                };
                self.systemctl(&name, word, title);
            }
            Message::Logs(name) => {
                if let Err(error) = start::start(&["/bin/logs".into(), name], None) {
                    self.problem = Some(error.to_string());
                }
            }
            Message::Answer(answer) => {
                let end = self.asking.update(answer);
                if let Some(End::Refused(text)) = &end {
                    self.problem = Some(text.clone());
                }
                if end.is_some() {
                    self.read(0.0);
                }
            }
            Message::Tick => {
                let passed = self.last.elapsed();
                // Other messages make the timer start again, but they do not come this often.
                if passed >= PAUSE / 2 {
                    self.last = Instant::now();
                    self.read(passed.as_secs_f32());
                }
            }
        }
    }
}

fn main() {
    let wanted = std::env::args().nth(1);
    let page = match wanted.as_deref() {
        None => Page::Processes,
        Some(name) => match PAGES.iter().find(|(_, it, ..)| *it == name) {
            Some((page, ..)) => *page,
            None => {
                let names = PAGES.map(|(_, name, ..)| name).join(", ");
                eprintln!("usage: system-monitor [PAGE]\nThe pages are {names}.");
                std::process::exit(2);
            }
        },
    };
    let result = run(Monitor::new(page), |desktop| {
        Window::new(&Options {
            title: tr!("System monitor"),
            name: "system-monitor",
            size: (pixels(desktop, 960), pixels(desktop, 640)),
            smallest: (pixels(desktop, 700), pixels(desktop, 420)),
        })
    });
    if let Err(error) = result {
        complain("system-monitor", &error);
        std::process::exit(1);
    }
}
