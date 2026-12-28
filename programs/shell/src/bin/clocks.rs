//! `clocks [PAGE]`: alarms, a timer, a stopwatch, and the time elsewhere. The panel rings, so this
//! window does not have to be open.

use std::time::{Duration, Instant};

use ristux_language::{later, tr, translate};
use ristux_shell::{
    alarms::{Alarm, Alarms, Timer, now, time_of_day},
    complain,
    errand::output,
    parts::{choices, dim, entry, group, nothing, problem, setting, split},
    status::{Time, day_name},
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, field, icon_button, main_button, pixels, row,
    run, scroll,
    settings::Desktop,
    space, switch, text,
    theme::Paint,
    window::{Options, Window},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Page {
    Alarms,
    Timer,
    Stopwatch,
    World,
}

const PAGES: [(Page, &str, &str, &str); 4] = [
    (Page::Alarms, "alarms", "bell", later!("Alarms")),
    (Page::Timer, "timer", "timer", later!("Timer")),
    (Page::Stopwatch, "stopwatch", "clock", later!("Stopwatch")),
    (Page::World, "world", "globe", later!("World")),
];
/// Minutes that are used often.
const TIMES: [i64; 6] = [1, 3, 5, 10, 25, 60];
/// More results of a search help nobody.
const MOST_FOUND: usize = 8;

#[derive(Clone, Debug)]
enum Message {
    Show(Page),
    /// What somebody types: the time or the length, and a name.
    When(String),
    Name(String),
    Day(usize),
    Add,
    Turn(usize),
    Remove(usize),
    StartTimer(i64),
    StopTimer(usize),
    Go,
    Lap,
    Reset,
    Search(String),
    AddCity(String),
    RemoveCity(usize),
    Tick,
}

#[derive(Default)]
struct Stopwatch {
    before: Duration,
    since: Option<Instant>,
    laps: Vec<Duration>,
}

impl Stopwatch {
    fn time(&self) -> Duration {
        self.before + self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

struct Clocks {
    page: Page,
    alarms: Alarms,
    when: String,
    name: String,
    days: [bool; 7],
    stopwatch: Stopwatch,
    search: String,
    zones: Vec<String>,
    /// What each city is ahead of Greenwich, in minutes.
    ahead: Vec<i32>,
    has_24_hours: bool,
    problem: Option<String>,
}

/// Reads minutes, `1:30` for minutes and seconds, or such as `1h 5m`, as seconds.
fn length_of(typed: &str) -> Option<i64> {
    const MOST: i64 = 100 * 3600;
    let typed = typed.trim().to_lowercase();
    let seconds = if let Some((minutes, seconds)) = typed.split_once(':') {
        minutes.parse::<i64>().ok()?.checked_mul(60)?.checked_add(seconds.parse().ok()?)?
    } else if let Ok(minutes) = typed.parse::<i64>() {
        minutes.checked_mul(60)?
    } else {
        let mut all = 0i64;
        let mut number = String::new();
        for letter in typed.chars().filter(|it| !it.is_whitespace()) {
            if letter.is_ascii_digit() {
                number.push(letter);
                continue;
            }
            let unit = match letter {
                'h' => 3600,
                'm' => 60,
                's' => 1,
                _ => return None,
            };
            all = all.checked_add(number.parse::<i64>().ok()?.checked_mul(unit)?)?;
            number.clear();
        }
        all
    };
    (1..=MOST).contains(&seconds).then_some(seconds)
}

fn length_text(seconds: i64) -> String {
    match seconds / 3600 {
        0 => format!("{:02}:{:02}", seconds / 60, seconds % 60),
        hours => format!("{hours}:{:02}:{:02}", seconds / 60 % 60, seconds % 60),
    }
}

fn exact(time: Duration) -> String {
    let tenths = time.subsec_millis() / 100;
    format!("{}.{tenths}", length_text(time.as_secs() as i64))
}

fn days_text(days: [bool; 7]) -> String {
    match days {
        [true, true, true, true, true, true, true] => tr!("Every day").into(),
        [false, true, true, true, true, true, false] => tr!("Monday to Friday").into(),
        [true, false, false, false, false, false, true] => tr!("At the weekend").into(),
        days if days == [false; 7] => tr!("Once").into(),
        days => {
            // From Monday, as the calendar.
            let names = (1..=7).filter(|day| days[day % 7]).map(|day| day_name(day as i32 % 7));
            names.collect::<Vec<_>>().join(", ")
        }
    }
}

/// `+0530` as minutes.
fn offset(text: &str) -> Option<i32> {
    let text = text.trim();
    let digits: i32 = text.get(1..)?.parse().ok()?;
    let minutes = digits / 100 * 60 + digits % 100;
    Some(if text.starts_with('-') { -minutes } else { minutes })
}

fn ahead_of(zone: &str) -> i32 {
    let output = output(&["/bin/env", &format!("TZ={zone}"), "date", "+%z"]);
    offset(&output).unwrap_or(0)
}

fn city_name(zone: &str) -> String {
    zone.rsplit('/').next().unwrap_or(zone).replace('_', " ")
}

fn large(words: String) -> Element<Message> {
    row([text(words).text_size(60.0)]).wide().along(Align::Middle).padding(14, 0)
}

impl Clocks {
    fn new(page: Page) -> Self {
        let mut clocks = Self {
            page,
            alarms: Alarms::read(),
            when: String::new(),
            name: String::new(),
            days: [false; 7],
            stopwatch: Stopwatch::default(),
            search: String::new(),
            zones: Vec::new(),
            ahead: Vec::new(),
            has_24_hours: true,
            problem: None,
        };
        clocks.show(page);
        clocks
    }

    fn show(&mut self, page: Page) {
        self.page = page;
        self.problem = None;
        self.when.clear();
        self.name.clear();
        if page == Page::World {
            self.ahead = self.alarms.cities.iter().map(|zone| ahead_of(zone)).collect();
            if self.zones.is_empty() {
                let zones = output(&["/bin/timedatectl", "list-timezones"]);
                self.zones = zones.lines().map(String::from).collect();
            }
        }
    }

    /// Changes the file, in which the panel may have changed something in between.
    fn change(&mut self, change: impl FnOnce(&mut Alarms)) {
        let mut alarms = Alarms::read();
        change(&mut alarms);
        self.problem = alarms.write().err().map(|error| error.to_string());
        self.alarms = Alarms::parse(&alarms.to_text());
    }

    fn add(&mut self) {
        let name = self.name.trim().to_owned();
        match self.page {
            Page::Timer => match length_of(&self.when) {
                Some(seconds) => self.start_timer(seconds, name),
                None => self.problem = Some(tr!("Type minutes, or such as 1h 30m").into()),
            },
            _ => {
                let Some(minutes) = time_of_day(&self.when) else {
                    self.problem = Some(tr!("Type a time such as 7:30").into());
                    return;
                };
                let days = std::mem::take(&mut self.days);
                self.change(|alarms| {
                    alarms.alarms.push(Alarm { minutes, is_on: true, days, name });
                });
                self.when.clear();
                self.name.clear();
            }
        }
    }

    fn start_timer(&mut self, seconds: i64, name: String) {
        self.change(|alarms| alarms.timers.push(Timer { end: now() + seconds, name }));
        self.when.clear();
        self.name.clear();
    }

    fn clock(&self, minutes: i32) -> String {
        let time = Time { hour: minutes / 60, minute: minutes % 60, ..Time::default() };
        time.clock(self.has_24_hours, false)
    }

    // What is shown

    fn alarms(&self) -> Vec<Element<Message>> {
        let when = field(&*self.when, "7:30", Message::When).submit(Message::Add).focused();
        let name = field(&*self.name, tr!("Name, if it needs one"), Message::Name);
        let days = (1..=7).map(|day| {
            let name: String = day_name(day as i32 % 7).chars().take(2).collect();
            (name, self.days[day % 7], Message::Day(day % 7))
        });
        let days: Vec<_> = days.collect();
        let days = choices(days.iter().map(|(name, is_on, wish)| (&**name, *is_on, wish.clone())));
        let first = row([when.width(Length::Fixed(110)), name.submit(Message::Add)]);
        let second = row([days, space().wide(), main_button(tr!("Add"), Message::Add)]);
        let form = column([first.gap(10).wide(), second.wide()]).gap(12).wide();
        let mut parts = vec![group([form.padding(14, 16)])];
        let lines = self.alarms.alarms.iter().enumerate().map(|(at, alarm)| {
            let paint = if alarm.is_on { Paint::Text } else { Paint::Dim };
            let time = text(self.clock(alarm.minutes)).text_size(26.0).paint(paint);
            let name = if alarm.name.is_empty() { tr!("Alarm") } else { &alarm.name };
            let about = column([text(name).paint(paint), dim(days_text(alarm.days))]).wide();
            row([
                time.width(Length::Fixed(130)),
                about,
                icon_button("trash-2", Message::Remove(at)).label(tr!("Delete")),
                switch(alarm.is_on, Message::Turn(at)),
            ])
            .gap(12)
            .wide()
            .padding(10, 16)
        });
        let lines: Vec<_> = lines.collect();
        if !lines.is_empty() {
            parts.push(group(lines));
        }
        parts.push(dim(tr!("They ring while you are logged in, also when this window is closed.")));
        parts
    }

    fn timer(&self) -> Vec<Element<Message>> {
        let hint = tr!("Minutes, or 1h 30m");
        let when = field(&*self.when, hint, Message::When).submit(Message::Add).focused();
        let name = field(&*self.name, tr!("Name, if it needs one"), Message::Name);
        let form = row([
            when.width(Length::Fixed(190)),
            name.submit(Message::Add),
            main_button(tr!("Start"), Message::Add),
        ]);
        let quick = TIMES.map(|minutes| {
            button(tr!("{} min", minutes), Message::StartTimer(minutes * 60)).wide()
        });
        let form = column([form.gap(10).wide(), row(quick).gap(8).wide()]).gap(12).wide();
        let mut parts = vec![group([form.padding(14, 16)])];
        for (at, timer) in self.alarms.timers.iter().enumerate() {
            let left = large(length_text((timer.end - now()).max(0)));
            let name = if timer.name.is_empty() { tr!("Timer") } else { &timer.name };
            let end = Time::at(timer.end).clock(self.has_24_hours, false);
            let stop = button(tr!("Stop"), Message::StopTimer(at));
            let line = setting(name, &tr!("Rings at {}", end), stop);
            parts.push(group([left, line]));
        }
        parts
    }

    fn stopwatch(&self) -> Vec<Element<Message>> {
        let watch = &self.stopwatch;
        let runs = watch.since.is_some();
        let go = main_button(if runs { tr!("Stop") } else { tr!("Start") }, Message::Go);
        let other = match runs {
            true => button(tr!("Lap"), Message::Lap),
            false => button(tr!("Reset"), Message::Reset).off(watch.time().is_zero()),
        };
        let buttons = row([other, go]).gap(10).wide().along(Align::Middle);
        let mut parts = vec![column([large(exact(watch.time())), buttons]).wide()];
        let laps = watch.laps.iter().enumerate().rev().map(|(at, lap)| {
            let before = at.checked_sub(1).map_or(Duration::ZERO, |at| watch.laps[at]);
            row([
                text(tr!("Lap {}", at + 1)).wide(),
                text(exact(lap.saturating_sub(before))),
                text(exact(*lap)).paint(Paint::Dim),
            ])
            .gap(24)
            .wide()
            .padding(9, 16)
        });
        let laps: Vec<_> = laps.collect();
        if !laps.is_empty() {
            parts.push(group(laps));
        }
        parts
    }

    fn world(&self) -> Vec<Element<Message>> {
        let here = Time::now();
        let mut lines = vec![field(&*self.search, tr!("Search for a city"), Message::Search)];
        let wanted = self.search.trim().to_lowercase().replace(' ', "_");
        if !wanted.is_empty() {
            let fits = |zone: &&String| zone.to_lowercase().contains(&wanted);
            let found = self.zones.iter().filter(fits).take(MOST_FOUND);
            lines.extend(found.map(|zone| {
                let name = [text(city_name(zone)).wide(), dim(&**zone)];
                let line = row(name).gap(12).wide().padding(8, 12).radius(6);
                line.on_click(Message::AddCity(zone.clone()))
            }));
        }
        let mut parts = vec![group([column(lines).gap(4).wide().padding(12, 16)])];
        let cities = self.alarms.cities.iter().zip(&self.ahead).enumerate();
        let cities = cities.map(|(at, (zone, ahead))| {
            let time = Time::at_greenwich(now() + i64::from(*ahead) * 60);
            let sign = if *ahead < 0 { "−" } else { "+" };
            let zone_text = match ahead.abs() % 60 {
                0 => format!("UTC{sign}{}", ahead.abs() / 60),
                rest => format!("UTC{sign}{}:{rest:02}", ahead.abs() / 60),
            };
            let day = match time.weekday == here.weekday {
                true => tr!("Today"),
                false => day_name(time.weekday),
            };
            let clock = text(time.clock(self.has_24_hours, false)).text_size(24.0);
            let remove = icon_button("x", Message::RemoveCity(at)).label(tr!("Remove {}", zone));
            let about = format!("{day} · {zone_text}");
            setting(&city_name(zone), &about, row([clock, remove]).gap(12))
        });
        let cities: Vec<_> = cities.collect();
        parts.push(match cities.is_empty() {
            true => {
                let comment = tr!("Search for one above to see its time here");
                nothing("globe", tr!("No cities yet"), comment)
            }
            false => group(cities),
        });
        parts
    }
}

impl Program for Clocks {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let pages = PAGES.map(|(page, _, sign, name)| {
            entry(sign, translate(name), page == self.page, Message::Show(page))
        });
        let content = match self.page {
            Page::Alarms => self.alarms(),
            Page::Timer => self.timer(),
            Page::Stopwatch => self.stopwatch(),
            Page::World => self.world(),
        };
        let problems = self.problem.iter().map(|it| problem(&**it));
        let content = column(problems.chain(content)).gap(16).wide().padding(20, 24);
        split(pages, scroll(content))
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        let millis = match self.page {
            Page::Stopwatch if self.stopwatch.since.is_some() => 100,
            Page::Stopwatch => return None,
            Page::Timer if !self.alarms.timers.is_empty() => 250,
            Page::Alarms | Page::Timer => 2000,
            Page::World => 5000,
        };
        Some((Duration::from_millis(millis), Message::Tick))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Show(page) => self.show(page),
            Message::When(when) => self.when = when,
            Message::Name(name) => self.name = name,
            Message::Day(day) => self.days[day] ^= true,
            Message::Add => self.add(),
            Message::Turn(at) => self.change(|alarms| {
                alarms.alarms.get_mut(at).into_iter().for_each(|alarm| alarm.is_on ^= true);
            }),
            Message::Remove(at) => self.change(|alarms| {
                if at < alarms.alarms.len() {
                    alarms.alarms.remove(at);
                }
            }),
            Message::StartTimer(seconds) => {
                let name = self.name.trim().to_owned();
                self.start_timer(seconds, name);
            }
            Message::StopTimer(at) => self.change(|alarms| {
                if at < alarms.timers.len() {
                    alarms.timers.remove(at);
                }
            }),
            Message::Go => {
                let time = self.stopwatch.time();
                self.stopwatch.since = match self.stopwatch.since {
                    Some(_) => None,
                    None => Some(Instant::now()),
                };
                self.stopwatch.before = time;
            }
            Message::Lap => {
                let time = self.stopwatch.time();
                self.stopwatch.laps.push(time);
            }
            Message::Reset => self.stopwatch = Stopwatch::default(),
            Message::Search(search) => self.search = search,
            Message::AddCity(zone) => {
                self.search.clear();
                if !self.alarms.cities.contains(&zone) {
                    self.change(|alarms| alarms.cities.push(zone));
                }
                self.show(Page::World);
            }
            Message::RemoveCity(at) => {
                self.change(|alarms| {
                    if at < alarms.cities.len() {
                        alarms.cities.remove(at);
                    }
                });
                self.show(Page::World);
            }
            // The panel takes those that have rung.
            Message::Tick => self.alarms = Alarms::read(),
        }
    }

    fn settings(&mut self, desktop: &Desktop, _: &mut Window) {
        self.has_24_hours = desktop.has_24_hours;
    }
}

fn main() {
    let wanted = std::env::args().nth(1);
    let page = PAGES.iter().find(|(_, name, ..)| Some(*name) == wanted.as_deref());
    if wanted.is_some() && page.is_none() {
        let names = PAGES.map(|(_, name, ..)| name).join(", ");
        eprintln!("usage: clocks [PAGE]\nThe pages are {names}.");
        std::process::exit(2);
    }
    let page = page.map_or(Page::Alarms, |(page, ..)| *page);
    let result = run(Clocks::new(page), |desktop| {
        Window::new(&Options {
            title: tr!("Clocks"),
            name: "clocks",
            size: (pixels(desktop, 760), pixels(desktop, 540)),
            smallest: (pixels(desktop, 620), pixels(desktop, 400)),
        })
    });
    if let Err(error) = result {
        complain("clocks", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_are_understood() {
        for (typed, seconds) in [("5", 300), ("1:30", 90), ("1h 5m", 3900), ("45s", 45)] {
            assert_eq!(length_of(typed), Some(seconds), "{typed}");
        }
        for wrong in ["", "0", "h", "5x", "101h", "99999999999999999999", "9223372036854775807"] {
            assert_eq!(length_of(wrong), None, "{wrong}");
        }
        assert_eq!((length_text(65), length_text(3661)), ("01:05".into(), "1:01:01".into()));
        assert_eq!(exact(Duration::from_millis(61_250)), "01:01.2");
        assert_eq!((offset("+0530\n"), offset("-0330"), offset("")), (Some(330), Some(-210), None));
    }
}
