//! `panel`: the bar at an edge of the screen, with the programs, the clock, and the state of the
//! computer. The desktop starts it.

use ristux_language::tr;
use std::{
    os::fd::{AsFd, BorrowedFd},
    time::{Duration, SystemTime},
};

use ristux_shell::{
    Wish,
    applications::{self, Application},
    ask, complain,
    notices::Notice,
    reminders::Reminders,
    start,
    status::{self, Load, Network, Output, Time, Volume, day_name, month, month_name, short},
};
use ristux_toolkit::{
    Align, Element, Length, Program, column, icon, icon_button, keys, layers, line, row, run_panel,
    settings::{
        Desktop, Side,
        panels::{Panel as Look, Part, SECTIONS},
    },
    slider, space, switch, text,
    theme::Paint,
    title,
    window::{Action, Key, Keys, Layer, Other, Place, Window, Workspace},
};
use ristux_volumes::{Volume as Stick, Watch};

/// Between a panel that does not touch the edges and the edges.
const FREE: i32 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Menu {
    Calendar,
    Sound,
    Power,
}

#[derive(Clone, Debug)]
enum Message {
    Launcher,
    /// Shows a program, or starts it.
    Program(String),
    /// Starts it once more.
    Another(String),
    Others,
    /// Shows a workspace, from 0.
    Workspace(usize),
    /// The one so many steps further.
    Along(i32),
    Tick,
    Toggle(Menu),
    Close,
    Month(i32),
    Level(f32),
    Louder(i32),
    Mute,
    /// Opens the settings for it.
    Network,
    Ask(Wish),
    /// Sticks came, went, or were opened.
    Sticks,
    /// Somebody has changed alarms or events.
    Reminders,
    /// Opens the calendar for the day.
    Agenda(i32),
}

struct Panel {
    /// Which one of several, from 0.
    number: usize,
    settings: Desktop,
    load: Load,
    /// How much of the memory is used.
    memory: f32,
    programs: Vec<Application>,
    windows: Vec<Other>,
    workspaces: Vec<Workspace>,
    menu: Option<Menu>,
    time: Time,
    /// What the calendar shows.
    shown: (i32, i32),
    network: Network,
    has_radio: bool,
    volume: Option<Volume>,
    /// When the message about updates that was shown last is from.
    reminded: Option<SystemTime>,
    /// What the service for sticks says. While this program listens, they open by themselves.
    watch: Option<Watch>,
    /// Nothing until it has said something.
    sticks: Option<Vec<Stick>>,
    reminders: Reminders,
}

fn panel_place(settings: &Desktop, number: usize, screen: (i32, i32), has_menu: bool) -> Place {
    let look = &settings.panels[number];
    let px = |length| ristux_toolkit::pixels(settings, length);
    let height = px(look.height);
    let free = if look.is_floating { px(FREE) } else { 0 };
    let is_top = look.side == Side::Top;
    // A menu gets all of the screen, so that a click beside it closes it.
    let own = if has_menu {
        (screen.1 - free).max(height)
    } else {
        height
    };
    Place {
        layer: Layer::Top,
        size: (0, own),
        sides: [is_top, true, !is_top, true],
        margin: [free; 4],
        room: height,
        keys: if has_menu { Keys::Always } else { Keys::Never },
    }
}

/// What to tell about sticks: a title, a text, and an icon.
fn stick_news(before: &[Stick], now: &[Stick]) -> Vec<(String, String, &'static str)> {
    let mut news = Vec::new();
    for stick in now {
        let old = before.iter().find(|old| old.name == stick.name);
        let was_open = old.is_some_and(|old| old.place.is_some());
        let had_problem = old.is_some_and(|old| old.problem == stick.problem);
        if stick.place.is_some() && !was_open {
            let body = tr!("You find it at the side of Files.");
            news.push((tr!("{} is open", stick.title), body.into(), "usb"));
        } else if !stick.problem.is_empty() && !had_problem {
            let title = tr!("{} cannot be opened", stick.title);
            news.push((title, stick.problem.clone(), "triangle-alert"));
        }
    }
    let is_lost =
        |old: &&Stick| old.place.is_some() && now.iter().all(|stick| stick.name != old.name);
    for stick in before.iter().filter(is_lost) {
        let title = tr!("{} was pulled out", stick.title);
        let body = tr!("Use the button in Files first the next time, so that nothing gets lost.");
        news.push((title, body.into(), "triangle-alert"));
    }
    news
}

impl Panel {
    fn new(number: usize) -> Self {
        let time = Time::now();
        Self {
            number,
            settings: Desktop::default(),
            load: Load::default(),
            memory: 0.0,
            programs: applications::with_hidden(),
            windows: Vec::new(),
            workspaces: Vec::new(),
            menu: None,
            time,
            shown: (time.year, time.month),
            network: Network::read(),
            has_radio: ristux_wifi::ask::is_there(),
            volume: Volume::read(),
            reminded: None,
            watch: None,
            sticks: None,
            reminders: Reminders::new(),
        }
    }

    fn look(&self) -> &Look {
        &self.settings.panels[self.number]
    }

    /// Whether this one tells of sticks and updates. One of them is enough.
    fn is_first(&self) -> bool {
        let mut panels = self.settings.panels.iter();
        panels.position(|it| it.is_shown) == Some(self.number)
    }

    fn shows(&self, part: Part) -> bool {
        self.look().parts.contains(&part)
    }

    /// Shows what is new, once in a session.
    fn remind(&mut self) {
        if !self.is_first() {
            return;
        }
        let Some((time, body)) = status::updates() else {
            return;
        };
        if self.reminded.replace(time) == Some(time) {
            return;
        }
        let notice = Notice {
            title: tr!("There are updates").into(),
            body,
            icon: "download".into(),
            millis: Some(20_000),
            ..Notice::default()
        };
        if let Err(error) = notice.send() {
            complain("panel", &error);
        }
    }

    /// Rings, and tells what begins soon. The others do not do it again.
    fn ring(&mut self) {
        if !self.is_first() {
            return;
        }
        for notice in self.reminders.look() {
            if let Err(error) = notice.send() {
                complain("panel", &error);
            }
        }
    }

    /// Tells what has happened to sticks.
    fn look_at_sticks(&mut self) {
        let sticks = match self.watch.as_mut().map(Watch::news) {
            Some(Ok(Some(sticks))) => sticks,
            // The service has ended. `Tick` tries it again.
            Some(Err(_)) => {
                self.watch = None;
                return;
            }
            _ => return,
        };
        let Some(before) = self.sticks.replace(sticks.clone()) else {
            return;
        };
        for (title, body, icon) in stick_news(&before, &sticks) {
            let notice = Notice {
                title,
                body,
                icon: icon.into(),
                ..Notice::default()
            };
            if let Err(error) = notice.send() {
                complain("panel", &error);
            }
        }
    }

    fn program(&self, id: &str) -> Option<&Application> {
        let all = || self.programs.iter();
        let by_window = || all().find(|app| !app.window.is_empty() && app.window == id);
        all().find(|app| app.id == id).or_else(by_window)
    }

    fn set_menu(&mut self, menu: Option<Menu>, window: &mut Window) {
        self.menu = menu;
        self.shown = (self.time.year, self.time.month);
        window.set_place(&panel_place(
            &self.settings,
            self.number,
            window.screen(),
            menu.is_some(),
        ));
    }

    fn start(&mut self, id: &str) {
        if self.program(id).is_none() {
            self.programs = applications::with_hidden();
        }
        if let Some(app) = self.program(id)
            && let Err(error) = start::application(app)
        {
            complain("panel", &format!("{}: {error}", app.name));
        }
    }

    /// The next window of a program, or none if it was the one in front and only has one.
    fn show_program(&mut self, id: &str, window: &Window) {
        let windows: Vec<&Other> = self.windows.iter().filter(|it| it.name == id).collect();
        let active = windows.iter().position(|it| it.is_active);
        match (windows.as_slice(), active) {
            ([], _) => self.start(id),
            ([only], Some(_)) => window.act(only, Action::Minimize),
            (all, active) => {
                let next = active.map_or(0, |active| (active + 1) % all.len());
                window.act(all[next], Action::Activate);
            }
        }
    }

    fn program_button(&self, id: &str) -> Element<Message> {
        let windows = || self.windows.iter().filter(|it| it.name == id);
        let is_active = windows().any(|it| it.is_active);
        let count = windows().count() as i32;
        let picture = match self.program(id) {
            Some(app) => app.icon(22),
            None => icon("app-window", 22),
        };
        let mark = match (count, is_active) {
            (0, _) => space().size(4, 3),
            (_, true) => space().size(18, 3).radius(1).fill(Paint::Accent),
            _ => space().size(6, 3).radius(1).fill(Paint::Dim),
        };
        let looks = layers([
            row([picture]).centered().fill_all(),
            row([mark]).wide().along(Align::Middle),
        ])
        .along(Align::End)
        .fill_all();
        let button = row([looks])
            .width(Length::Fixed(44))
            .height(Length::Fill)
            .padding(3, 3)
            .radius(9)
            .name(id)
            .label(self.program(id).map_or(id, |app| &*app.name))
            .on_click(Message::Program(id.into()))
            .on_second_click({
                let id = id.to_string();
                move |_| Message::Another(id.clone())
            });
        if is_active {
            button.fill(Paint::Hovered)
        } else {
            button
        }
    }

    /// One button for each workspace, if there are several.
    fn pager(&self) -> Option<Element<Message>> {
        let buttons = self.workspaces.iter().enumerate().map(|(index, it)| {
            let label = text(it.name.clone()).text_size(12.0);
            let label = match it.is_active {
                true => label.paint(Paint::OnAccent),
                false => label.paint(Paint::Dim),
            };
            let button = row([label])
                .centered()
                .size(22, 22)
                .radius(6)
                .name(&format!("workspace-{}", it.name))
                .label(tr!("Workspace {}", it.name))
                .on_click(Message::Workspace(index))
                .on_wheel(Message::Along);
            match it.is_active {
                true => button.fill(Paint::Accent),
                false => button,
            }
        });
        let pager = row(buttons).gap(2).height(Length::Fill).padding(0, 6);
        (self.workspaces.len() > 1).then_some(pager)
    }

    fn programs(&self) -> Element<Message> {
        let mut ids: Vec<&str> = self.look().programs.iter().map(|it| &**it).collect();
        ids.retain(|id| self.program(id).is_some() || self.windows.iter().any(|it| it.name == *id));
        for window in &self.windows {
            if !ids.contains(&&*window.name) {
                ids.push(&window.name);
            }
        }
        let buttons = ids.into_iter().map(|id| self.program_button(id));
        row(buttons).gap(4).height(Length::Fill)
    }

    fn clock(&self) -> Element<Message> {
        let settings = &self.settings;
        let clock = self.time.clock(settings.has_24_hours, settings.has_seconds);
        let day = short(day_name(self.time.weekday));
        let name = short(month_name(self.time.month));
        let date = format!("{day} {} {name}", self.time.day);
        let clock = match self.look().height {
            _ if !settings.has_date => column([title(clock)]),
            40.. => column([
                title(clock).text_size(13.0),
                text(date).text_size(11.0).paint(Paint::Dim),
            ])
            .centered(),
            _ => row([title(clock), text(date).paint(Paint::Dim)]).gap(8),
        };
        row([clock])
            .centered()
            .height(Length::Fill)
            .padding(0, 10)
            .radius(9)
            .on_click(Message::Toggle(Menu::Calendar))
    }

    fn part(&self, part: Part) -> Option<Element<Message>> {
        let small = |name: &str, message| {
            row([icon(name, 18)])
                .centered()
                .width(Length::Fixed(34))
                .height(Length::Fill)
                .radius(9)
                .on_click(message)
        };
        let share = |name: &str, share: f32| {
            let label = text(format!("{:.0} %", share * 100.0)).width(Length::Fixed(38));
            row([icon(name, 16), label])
                .gap(6)
                .centered()
                .height(Length::Fill)
                .padding(0, 6)
        };
        Some(match part {
            Part::Launcher => row([icon("layout-grid", 22).paint(Paint::Accent)])
                .centered()
                .width(Length::Fixed(44))
                .height(Length::Fill)
                .radius(9)
                .label(tr!("Programs"))
                .on_click(Message::Launcher),
            Part::Programs => self.programs(),
            Part::Title => {
                let active = self.windows.iter().find(|it| it.is_active);
                let name = active.map_or_else(String::new, |it| it.title.clone());
                row([text(name)]).height(Length::Fill).padding(0, 8)
            }
            Part::Space => space().wide(),
            Part::Workspaces => self.pager()?,
            Part::Processor => share("cpu", self.load.share),
            Part::Memory => share("memory-stick", self.memory),
            Part::Network => {
                let network = match (self.network.is_online, self.network.is_wireless) {
                    (true, true) => "wifi",
                    (true, false) => "ethernet-port",
                    (false, _) if self.has_radio => "wifi-off",
                    (false, _) => "globe",
                };
                small(network, Message::Network).label(tr!("Network"))
            }
            Part::Sound => small(self.volume?.icon(), Message::Toggle(Menu::Sound))
                .label(tr!("Sound"))
                .on_wheel(|by| Message::Louder(-by)),
            Part::Clock => self.clock(),
            Part::Power => small("power", Message::Toggle(Menu::Power)).label(tr!("End the session")),
        })
    }

    fn bar(&self) -> Element<Message> {
        let look = self.look();
        let parts = look.parts.iter().filter_map(|part| self.part(*part));
        let bar = row(parts)
            .gap(4)
            .wide()
            .height(Length::Fixed(look.height))
            .padding(if look.height < 36 { 2 } else { 4 }, 6)
            .fill(Paint::Panel);
        match look.is_floating {
            true => bar.radius(12).border(Paint::Border),
            false => bar,
        }
    }

    fn calendar(&self) -> Element<Message> {
        let (year, number) = self.shown;
        let (days, first) = month(year, number);
        let cell = |label: String| text(label).wide().along(Align::Middle);
        let head = (1..=7).map(|day| day_name(day).chars().take(2).collect());
        let head = row(head.map(|day| cell(day).text_size(12.0).paint(Paint::Dim)));
        let weeks = (0..6).map(|week| {
            row((0..7).map(move |weekday| {
                let day = week * 7 + weekday - first + 1;
                let is_there = (1..=days).contains(&day);
                let label = if is_there {
                    day.to_string()
                } else {
                    String::new()
                };
                let is_today =
                    (year, number, day) == (self.time.year, self.time.month, self.time.day);
                let cell = match is_today {
                    true => cell(label)
                        .paint(Paint::OnAccent)
                        .style(ristux_toolkit::Style::Strong),
                    false => cell(label),
                };
                let cell = row([cell]).size(38, 32).radius(8);
                let cell = match is_there {
                    true => cell.on_click(Message::Agenda(day)),
                    false => cell,
                };
                if is_today {
                    cell.fill(Paint::Accent)
                } else {
                    cell
                }
            }))
        });
        let name = format!("{} {year}", month_name(number as i32));
        let bar = row([
            title(name).wide().text_size(15.0),
            icon_button("chevron-left", Message::Month(-1)),
            icon_button("chevron-right", Message::Month(1)),
        ])
        .wide();
        column([bar, head.wide(), column(weeks)])
            .gap(8)
            .width(Length::Fixed(266))
    }

    fn sound(&self) -> Element<Message> {
        let volume = self.volume.unwrap_or_default();
        let level = slider(volume.level, Message::Level).off(volume.is_muted);
        let label = format!("{:.0} %", volume.level * 100.0);
        let level = row([
            icon(volume.icon(), 18),
            level,
            text(label).width(Length::Fixed(46)),
        ]);
        let mute = row([
            text(tr!("Sound")).wide(),
            switch(!volume.is_muted, Message::Mute),
        ]);
        column([mute.wide(), level.gap(10)])
            .gap(12)
            .width(Length::Fixed(280))
    }

    fn power(&self) -> Element<Message> {
        let entry = |name, label, wish| {
            row([icon(name, 18), text(label)])
                .gap(12)
                .wide()
                .height(Length::Fixed(38))
                .padding(0, 12)
                .radius(8)
                .on_click(Message::Ask(wish))
        };
        column([
            entry("lock", tr!("Lock"), Wish::Lock),
            entry("log-out", tr!("Log out"), Wish::LogOut),
            line(),
            entry("rotate-cw", tr!("Restart"), Wish::Restart),
            entry("power", tr!("Turn off"), Wish::PowerOff),
        ])
        .gap(4)
        .width(Length::Fixed(200))
    }
}

impl Program for Panel {
    type Message = Message;

    fn view(&self, (_, height): (i32, i32)) -> Element<Message> {
        let content = match self.menu {
            // It is drawn as soon as there is room for it.
            Some(menu) if height > self.look().height => match menu {
                Menu::Calendar => self.calendar(),
                Menu::Sound => self.sound(),
                Menu::Power => self.power(),
            },
            _ => return column([self.bar()]),
        };
        let menu = row([content])
            .padding(14, 14)
            .radius(12)
            .fill(Paint::Raised)
            .border(Paint::Border)
            .shadow()
            // Clicks between the buttons do not close it.
            .on_second_click(|_| Message::Tick)
            .name("menu");
        let is_top = self.look().side == Side::Top;
        let side = if is_top { Align::Start } else { Align::End };
        let around = layers([
            space().fill_all().on_click(Message::Close).quiet(),
            row([menu]).padding(10, 10),
        ])
        .fill_all()
        .along(side)
        .across(Align::End);
        match is_top {
            true => column([self.bar(), around]).fill_all(),
            false => column([around, self.bar()]).fill_all(),
        }
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Launcher => {
                self.set_menu(None, window);
                if let Err(error) = ask(Wish::Launcher) {
                    complain("panel", &error);
                }
            }
            Message::Program(id) => self.show_program(&id, window),
            Message::Another(id) => self.start(&id),
            Message::Others => {
                let known = |programs: &Self, it: &Other| programs.program(&it.name).is_some();
                let is_new = |it: &Other| self.windows.iter().all(|old| old.name != it.name);
                let mut windows = window.others();
                // It may have been installed after the panel has started.
                if windows.iter().any(|it| is_new(it) && !known(self, it)) {
                    self.programs = applications::with_hidden();
                }
                // Some windows do not have the name of their program.
                for window in &mut windows {
                    if let Some(app) = self.program(&window.name) {
                        window.name.clone_from(&app.id);
                    }
                }
                self.windows = windows;
                self.workspaces = window.workspaces();
            }
            Message::Workspace(index) => {
                if let Some(workspace) = self.workspaces.get(index) {
                    window.show_workspace(workspace);
                }
            }
            Message::Along(by) => {
                let current = self.workspaces.iter().position(|it| it.is_active);
                let next = current.map(|at| at.saturating_add_signed(by.signum() as isize));
                if let Some(workspace) = next.and_then(|at| self.workspaces.get(at)) {
                    window.show_workspace(workspace);
                }
            }
            Message::Tick => {
                self.time = Time::now();
                self.network = Network::read();
                // A card may have come that somebody has chosen before.
                self.lead_sound();
                self.volume = Volume::read();
                if self.shows(Part::Processor) {
                    self.load.read();
                }
                if self.shows(Part::Memory) {
                    self.memory = status::used_memory();
                }
                self.remind();
                self.ring();
                if self.watch.is_none() && self.is_first() {
                    self.watch = Watch::new().ok();
                }
            }
            Message::Sticks => self.look_at_sticks(),
            Message::Reminders => self.reminders.read(),
            Message::Agenda(day) => {
                self.set_menu(None, window);
                let day = format!("{}-{}-{day}", self.shown.0, self.shown.1 + 1);
                if let Err(error) = start::start(&["/bin/calendar".into(), day], None) {
                    complain("panel", &error);
                }
            }
            Message::Toggle(menu) => {
                let menu = Some(menu).filter(|menu| self.menu != Some(*menu));
                self.set_menu(menu, window);
            }
            Message::Close => self.set_menu(None, window),
            Message::Month(by) => {
                let months = self.shown.0 * 12 + self.shown.1 + by;
                self.shown = (months.div_euclid(12), months.rem_euclid(12));
            }
            Message::Level(level) => self.set_volume(|volume| volume.level = level),
            Message::Louder(steps) => {
                self.set_volume(|volume| volume.level += steps as f32 * 0.05);
            }
            Message::Mute => self.set_volume(|volume| volume.is_muted ^= true),
            Message::Network => {
                let page = if self.has_radio { "wifi" } else { "network" };
                if let Err(error) = start::start(&["/bin/settings", page].map(String::from), None) {
                    complain("panel", &error);
                }
            }
            Message::Ask(wish) => {
                self.set_menu(None, window);
                if let Err(error) = ask(wish) {
                    complain("panel", &error);
                }
            }
        }
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        (key.code == keys::ESCAPE && self.menu.is_some()).then_some(Message::Close)
    }

    fn others(&self) -> Option<Message> {
        Some(Message::Others)
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let watch = self.watch.iter().map(|watch| (watch.as_fd(), Message::Sticks));
        let changes = self.reminders.file().filter(|_| self.is_first());
        watch.chain(changes.map(|file| (file, Message::Reminders))).collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        let seconds = match self.settings.has_seconds {
            true => 1,
            false if self.shows(Part::Processor) || self.shows(Part::Memory) => 2,
            // The network is looked at more often than the clock changes.
            false => (60 - self.time.second.clamp(0, 59) as u64).min(10),
        };
        let seconds = if self.is_first() { self.reminders.pause(seconds) } else { seconds };
        Some((Duration::from_secs(seconds), Message::Tick))
    }

    fn settings(&mut self, settings: &Desktop, window: &mut Window) {
        self.settings = settings.clone();
        if !self.is_first() {
            self.watch = None;
        } else if self.watch.is_none() {
            self.watch = Watch::new().ok();
        }
        self.lead_sound();
        self.memory = status::used_memory();
        self.set_menu(None, window);
    }
}

impl Panel {
    fn lead_sound(&self) {
        if self.is_first() {
            Output::choose(self.settings.sound_output.as_deref());
        }
    }

    fn set_volume(&mut self, change: impl Fn(&mut Volume)) {
        if let Some(volume) = &mut self.volume {
            change(volume);
            volume.level = volume.level.clamp(0.0, 1.0);
            volume.set();
        }
    }
}

fn main() {
    // `panel 2` is the second one.
    let number = std::env::args().nth(1).and_then(|it| it.parse().ok());
    let number: usize = number.unwrap_or(1).clamp(1, SECTIONS.len()) - 1;
    let result = run_panel(Panel::new(number), |settings| {
        Window::new_panel("panel", &panel_place(settings, number, (0, 0), false))
    });
    if let Err(error) = result {
        complain("panel", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticks_come_and_go() {
        let stick = |place: Option<&str>, problem: &str| Stick {
            name: "sdb1".into(),
            title: "DATA".into(),
            place: place.map(Into::into),
            problem: problem.into(),
            ..Stick::default()
        };
        let titles = |before: &[Stick], now: &[Stick]| {
            let news = stick_news(before, now).into_iter();
            news.map(|(title, ..)| title).collect::<Vec<_>>()
        };
        let (closed, open) = (stick(None, ""), stick(Some("/media/a/DATA"), ""));
        let broken = stick(None, "it is damaged");
        assert_eq!(titles(&[], &[closed.clone()]), [""; 0]);
        assert_eq!(titles(&[closed.clone()], &[open.clone()]), ["DATA is open"]);
        assert_eq!(titles(&[], &[broken.clone()]), ["DATA cannot be opened"]);
        assert_eq!(titles(&[broken.clone()], &[broken]), [""; 0]);
        // It was closed first, or not.
        assert_eq!(titles(&[open.clone()], &[closed.clone()]), [""; 0]);
        assert_eq!(titles(&[closed], &[]), [""; 0]);
        assert_eq!(titles(&[open], &[]), ["DATA was pulled out"]);
    }
}
