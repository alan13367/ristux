//! `calendar [YEAR-MONTH-DAY]`: a month and what is on its days. The file has the format of all
//! calendars, so that others can be added, and the panel reminds of what begins soon.

use std::{fs, time::Duration};

use ristux_language::tr;
use ristux_shell::{
    agenda::{Agenda, Event, Every, Repeat, date, day_number},
    alarms::time_of_day,
    choosing::{Chooser, What},
    complain,
    parts::{choices, dim, group, problem, setting},
    status::{Time, day_name, month, month_name},
};
use ristux_toolkit::{
    Align, Element, Length, Program, Style, button, column, field, icon_button, keys, main_button,
    pixels, row, run, scroll,
    settings::Desktop,
    space, text,
    theme::Paint,
    title,
    window::{Key, Options, Window},
};

const SIDE: i32 = 300;

#[derive(Clone, Copy, Debug)]
enum Entry {
    Title,
    Place,
    From,
    To,
}

#[derive(Clone, Debug)]
enum Message {
    Month(i32),
    Today,
    Day(i32),
    New,
    Edit(usize),
    Type(Entry, String),
    Repeat(Option<Every>),
    Longer(i32),
    Save,
    Remove,
    Cancel,
    Import,
    Export,
    Chosen,
    Tick,
}

#[derive(Default)]
struct Form {
    /// Which one is changed, or nothing for a new one.
    place: Option<usize>,
    title: String,
    location: String,
    from: String,
    to: String,
    days: i32,
    repeat: Option<Repeat>,
}

struct Calendar {
    agenda: Agenda,
    /// The year and the month that is shown.
    shown: (i32, i32),
    /// The number of the chosen day.
    day: i32,
    form: Option<Form>,
    /// Whether a file is read or written.
    chooser: Option<(Chooser, bool)>,
    has_24_hours: bool,
    note: Option<(bool, String)>,
}

fn today() -> i32 {
    let now = Time::now();
    day_number(now.year, now.month, now.day)
}

/// Nothing for nothing, and an error for what is no time.
fn minutes(typed: &str) -> Result<Option<i32>, String> {
    if typed.trim().is_empty() {
        return Ok(None);
    }
    let minutes = time_of_day(typed);
    minutes.map(Some).ok_or_else(|| tr!("Type a time such as 7:30").into())
}

impl Form {
    fn of(event: &Event, place: usize) -> Self {
        let time = |minutes: i32| format!("{}:{:02}", minutes / 60 % 24, minutes % 60);
        Self {
            place: Some(place),
            title: event.title.clone(),
            location: event.place.clone(),
            from: event.time.map(|(from, _)| time(from)).unwrap_or_default(),
            to: event.time.map(|(from, length)| time(from + length)).unwrap_or_default(),
            days: event.days,
            repeat: event.repeat,
        }
    }

    fn fill(&self, event: &mut Event) -> Result<(), String> {
        const HOUR: i32 = 60;
        let title = self.title.trim();
        if title.is_empty() {
            return Err(tr!("It needs a name.").into());
        }
        let (from, to) = (minutes(&self.from)?, minutes(&self.to)?);
        event.time = match (from, to) {
            (None, Some(_)) => return Err(tr!("When does it begin?").into()),
            (None, None) => None,
            (Some(from), None) => Some((from, HOUR)),
            // Until after midnight.
            (Some(from), Some(to)) => Some((from, (to - from).rem_euclid(24 * HOUR))),
        };
        event.title = title.into();
        event.place = self.location.trim().into();
        event.days = if event.time.is_some() { 1 } else { self.days.max(1) };
        event.repeat = self.repeat;
        Ok(())
    }
}

/// Something that no other event has.
fn new_id() -> String {
    use std::io::Read;
    let mut bytes = [0; 16];
    let _ = fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    format!("{:032x}@ristux", u128::from_le_bytes(bytes))
}

impl Calendar {
    fn new(day: i32) -> Self {
        let (year, month, _) = date(day);
        Self {
            agenda: Agenda::read(),
            shown: (year, month),
            day,
            form: None,
            chooser: None,
            has_24_hours: true,
            note: None,
        }
    }

    fn show(&mut self, day: i32) {
        let (year, month, _) = date(day);
        (self.day, self.shown, self.form) = (day, (year, month), None);
    }

    fn change(&mut self, change: impl FnOnce(&mut Agenda)) {
        // Another window may have changed it.
        let mut agenda = Agenda::read();
        change(&mut agenda);
        self.note = agenda.write().err().map(|error| (true, error.to_string()));
        self.agenda = agenda;
    }

    fn save(&mut self) {
        let Some(form) = &self.form else {
            return;
        };
        let old = form.place.and_then(|place| self.agenda.events.get(place)).cloned();
        let is_new = old.is_none();
        let day = self.day;
        let mut event = old.unwrap_or_else(|| Event::new(new_id(), day));
        if let Err(problem) = form.fill(&mut event) {
            self.note = Some((true, problem));
            return;
        }
        self.form = None;
        self.change(|agenda| {
            let place = agenda.events.iter().position(|it| !is_new && it.id == event.id);
            match place {
                Some(place) => agenda.events[place] = event,
                None => agenda.events.push(event),
            }
        });
    }

    fn remove(&mut self) {
        let place = self.form.take().and_then(|form| form.place);
        if let Some(event) = place.and_then(|place| self.agenda.events.get(place)).cloned() {
            self.change(|agenda| agenda.events.retain(|it| *it != event));
        }
    }

    fn choose(&mut self, reads: bool) {
        let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
        let name = std::path::Path::new(&home).join("calendar.ics");
        let result = match reads {
            true => Chooser::new(What::Open, tr!("Add a calendar"), None),
            false => Chooser::new(What::Save, tr!("Save the calendar"), Some(&name)),
        };
        match result {
            Ok(chooser) => self.chooser = Some((chooser, reads)),
            Err(error) => self.note = Some((true, error.to_string())),
        }
    }

    fn chosen(&mut self) {
        let Some((chooser, reads)) = self.chooser.take() else {
            return;
        };
        let Some(path) = chooser.finish().into_iter().next() else {
            return;
        };
        if !reads {
            let result = fs::write(&path, self.agenda.to_text());
            self.note = result.err().map(|error| (true, error.to_string()));
            return;
        }
        let events = match fs::read(&path) {
            Ok(bytes) => Agenda::parse(&String::from_utf8_lossy(&bytes)).events,
            Err(error) => {
                self.note = Some((true, error.to_string()));
                return;
            }
        };
        if events.is_empty() {
            self.note = Some((true, tr!("There are no events in this file.").into()));
            return;
        }
        let count = events.len();
        self.change(|agenda| {
            // The same one again is a newer version of it.
            agenda.events.retain(|old| old.id.is_empty() || events.iter().all(|it| it.id != old.id));
            agenda.events.extend(events);
        });
        if self.note.is_none() {
            self.note = Some((false, tr!("{} events were added", count)));
        }
    }

    // What is shown

    fn clock(&self, minutes: i32) -> String {
        let time = Time { hour: minutes / 60 % 24, minute: minutes % 60, ..Time::default() };
        time.clock(self.has_24_hours, false)
    }

    fn month(&self, height: i32) -> Element<Message> {
        const LINE: i32 = 19;
        let (year, number) = self.shown;
        let (days, first) = month(year, number);
        let weeks = (first + days + 6) / 7;
        let cell_height = ((height - 126) / weeks).max(48);
        let most = ((cell_height - 30) / LINE).max(0) as usize;
        let start = day_number(year, number, 1) - first;
        let today = today();
        let names = (1..=7).map(|day| {
            let name: String = day_name(day % 7).chars().take(3).collect();
            text(name).text_size(12.0).paint(Paint::Dim).wide().along(Align::Middle)
        });
        let rows = (0..weeks).map(|week| {
            row((0..7).map(|weekday| {
                let day = start + week * 7 + weekday;
                let (_, its_month, label) = date(day);
                let is_other = its_month != number;
                let label = text(label.to_string()).text_size(13.0);
                let label = match day == today {
                    true => row([label.paint(Paint::OnAccent).style(Style::Strong)])
                        .fill(Paint::Accent),
                    false if is_other => row([label.paint(Paint::Dim)]),
                    false => row([label]),
                };
                let label = label.centered().size(26, 22).radius(11);
                let found = self.agenda.on(day);
                let shown = if found.len() > most { most.saturating_sub(1) } else { found.len() };
                let events = found.iter().take(shown).map(|at| {
                    let words = text(&*self.agenda.events[*at].title).text_size(11.5);
                    let sign = space().size(3, 12).radius(1).fill(Paint::Accent);
                    row([sign, words.wide()]).gap(4).wide().height(Length::Fixed(LINE))
                });
                let more = (found.len() > shown).then(|| {
                    dim(tr!("{} more", found.len() - shown)).text_size(11.0)
                });
                let cell = column([label].into_iter().chain(events).chain(more));
                let cell = cell
                    .wide()
                    .height(Length::Fixed(cell_height))
                    .padding(4, 5)
                    .radius(8)
                    .label(format!("{}, {}", tr!("Day {}", date(day).2), found.len()))
                    .on_click(Message::Day(day));
                match day == self.day {
                    true => cell.fill(Paint::Chosen).border(Paint::Accent),
                    false if is_other => cell,
                    false => cell.fill(Paint::Raised).border(Paint::Border),
                }
            }))
            .gap(4)
            .wide()
        });
        let bar = row([
            title(format!("{} {year}", month_name(number))).text_size(20.0).wide(),
            icon_button("chevron-left", Message::Month(-1)).label(tr!("Month before")),
            button(tr!("Today"), Message::Today),
            icon_button("chevron-right", Message::Month(1)).label(tr!("Next month")),
        ]);
        column([bar.gap(6).wide(), row(names).wide(), column(rows).gap(4).wide()])
            .gap(10)
            .wide()
    }

    fn side(&self) -> Element<Message> {
        let (_, month, day) = date(self.day);
        let weekday = day_name((self.day + 4).rem_euclid(7));
        let mut parts = vec![title(format!("{weekday}, {day} {}", month_name(month))).wrapped()];
        match &self.note {
            Some((true, text)) => parts.push(problem(&**text)),
            Some((false, text)) => parts.push(dim(&**text)),
            None => {}
        }
        if let Some(form) = &self.form {
            parts.push(self.form(form));
            return column(parts).gap(14).wide().padding(18, 16);
        }
        let found = self.agenda.on(self.day);
        if found.is_empty() {
            parts.push(dim(tr!("Nothing on this day")));
        } else {
            parts.push(group(found.into_iter().map(|at| {
                let event = &self.agenda.events[at];
                let time = match event.time {
                    None => tr!("All day").to_owned(),
                    Some((from, 0)) => self.clock(from),
                    Some((from, length)) => {
                        format!("{} – {}", self.clock(from), self.clock(from + length))
                    }
                };
                let about = match &*event.place {
                    "" => time,
                    place => format!("{time} · {place}"),
                };
                let name = text(&*event.title).wrapped();
                column([name, dim(about)]).wide().padding(10, 14).on_click(Message::Edit(at))
            })));
        }
        parts.push(main_button(tr!("New event"), Message::New).wide());
        parts.push(space().height(Length::Fixed(8)));
        let files = [
            button(tr!("Add a file…"), Message::Import).wide(),
            button(tr!("Save as…"), Message::Export).wide(),
        ];
        parts.push(row(files).gap(8).wide());
        column(parts).gap(14).wide().padding(18, 16)
    }

    fn form(&self, form: &Form) -> Element<Message> {
        let entry = |value: &str, hint: &str, entry| {
            let typed = move |text| Message::Type(entry, text);
            field(value, hint, typed).submit(Message::Save)
        };
        let every = form.repeat.map(|repeat| repeat.every);
        let repeat = [
            (None, tr!("Once")),
            (Some(Every::Day), tr!("Day")),
            (Some(Every::Week), tr!("Week")),
        ];
        let repeat_rarely = [(Some(Every::Month), tr!("Month")), (Some(Every::Year), tr!("Year"))];
        let choose = |all: &[(Option<Every>, &'static str)]| {
            choices(all.iter().map(|(it, name)| (*name, *it == every, Message::Repeat(*it))))
        };
        let times = row([
            entry(&form.from, tr!("From"), Entry::From),
            entry(&form.to, tr!("Until"), Entry::To),
        ]);
        let mut parts = vec![
            entry(&form.title, tr!("What is it?"), Entry::Title).focused(),
            entry(&form.location, tr!("Where?"), Entry::Place),
            times.gap(8).wide(),
            dim(tr!("Without a time, it is all of the day.")),
        ];
        if form.from.trim().is_empty() {
            let count = row([
                icon_button("minus", Message::Longer(-1)).off(form.days <= 1),
                text(form.days.to_string()),
                icon_button("plus", Message::Longer(1)),
            ]);
            parts.push(setting(tr!("Days"), "", count.gap(4)).padding(0, 0));
        }
        parts.push(column([dim(tr!("Every")), choose(&repeat), choose(&repeat_rarely)]).gap(6));
        let mut buttons = Vec::new();
        if form.place.is_some() {
            buttons.push(icon_button("trash-2", Message::Remove).label(tr!("Delete")));
        }
        buttons.push(space().wide());
        buttons.push(button(tr!("Cancel"), Message::Cancel));
        buttons.push(main_button(tr!("Save"), Message::Save));
        parts.push(row(buttons).gap(8).wide());
        column(parts).gap(10).wide()
    }
}

impl Program for Calendar {
    type Message = Message;

    fn view(&self, (_, height): (i32, i32)) -> Element<Message> {
        let month = scroll(self.month(height).padding(18, 18));
        let edge = space().width(Length::Fixed(1)).height(Length::Fill).fill(Paint::Border);
        let side = scroll(self.side()).width(Length::Fixed(SIDE));
        row([month, edge, side]).fill_all()
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Message> {
        match key.code {
            keys::ESCAPE if self.form.is_some() => Some(Message::Cancel),
            _ if is_typing || self.form.is_some() => None,
            keys::LEFT => Some(Message::Day(self.day - 1)),
            keys::RIGHT => Some(Message::Day(self.day + 1)),
            keys::UP => Some(Message::Day(self.day - 7)),
            keys::DOWN => Some(Message::Day(self.day + 7)),
            keys::PAGE_UP => Some(Message::Month(-1)),
            keys::PAGE_DOWN => Some(Message::Month(1)),
            keys::ENTER | keys::KEYPAD_ENTER => Some(Message::New),
            _ => None,
        }
    }

    fn files(&self) -> Vec<(std::os::fd::BorrowedFd<'_>, Message)> {
        let chooser = self.chooser.iter().filter_map(|(chooser, _)| chooser.file());
        chooser.map(|it| (it, Message::Chosen)).collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        // The day changes, and other windows may write.
        Some((Duration::from_secs(30), Message::Tick))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Month(by) => {
                let months = self.shown.0 * 12 + self.shown.1 + by;
                self.shown = (months.div_euclid(12), months.rem_euclid(12));
                let (_, _, day) = date(self.day);
                let (days, _) = month(self.shown.0, self.shown.1);
                self.day = day_number(self.shown.0, self.shown.1, day.min(days));
                self.form = None;
            }
            Message::Today => self.show(today()),
            Message::Day(day) => {
                self.note = None;
                self.show(day);
            }
            Message::New => {
                self.note = None;
                self.form = Some(Form { days: 1, ..Form::default() });
            }
            Message::Edit(at) => {
                self.note = None;
                self.form = self.agenda.events.get(at).map(|event| Form::of(event, at));
            }
            Message::Type(entry, text) => {
                let Some(form) = &mut self.form else {
                    return;
                };
                match entry {
                    Entry::Title => form.title = text,
                    Entry::Place => form.location = text,
                    Entry::From => form.from = text,
                    Entry::To => form.to = text,
                }
            }
            Message::Repeat(every) => {
                let repeat = |every| Repeat { every, interval: 1, until: None, count: None };
                self.form.iter_mut().for_each(|form| form.repeat = every.map(repeat));
            }
            Message::Longer(by) => {
                self.form.iter_mut().for_each(|form| form.days = (form.days + by).clamp(1, 366));
            }
            Message::Save => self.save(),
            Message::Remove => self.remove(),
            Message::Cancel => (self.form, self.note) = (None, None),
            Message::Import => self.choose(true),
            Message::Export => self.choose(false),
            Message::Chosen => self.chosen(),
            Message::Tick => {
                if self.form.is_none() {
                    self.agenda = Agenda::read();
                }
            }
        }
    }

    fn settings(&mut self, desktop: &Desktop, _: &mut Window) {
        self.has_24_hours = desktop.has_24_hours;
    }
}

fn main() {
    let day = match std::env::args().nth(1) {
        None => today(),
        Some(typed) => {
            let parts: Vec<i32> = typed.split('-').filter_map(|it| it.parse().ok()).collect();
            match parts[..] {
                [year @ 1..=9999, month @ 1..=12, day @ 1..=31] => day_number(year, month - 1, day),
                _ => {
                    eprintln!("usage: calendar [YEAR-MONTH-DAY]");
                    std::process::exit(2);
                }
            }
        }
    };
    let result = run(Calendar::new(day), |desktop| {
        Window::new(&Options {
            title: tr!("Calendar"),
            name: "calendar",
            size: (pixels(desktop, 960), pixels(desktop, 640)),
            smallest: (pixels(desktop, 760), pixels(desktop, 480)),
        })
    });
    if let Err(error) = result {
        complain("calendar", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_make_events() {
        let form = |from: &str, to: &str| Form {
            title: " Dinner ".into(),
            from: from.into(),
            to: to.into(),
            days: 3,
            ..Form::default()
        };
        let filled = |form: &Form| {
            let mut event = Event::default();
            form.fill(&mut event).map(|()| event)
        };
        let event = filled(&form("20:00", "2130")).unwrap();
        assert_eq!((&*event.title, event.time, event.days), ("Dinner", Some((1200, 90)), 1));
        assert_eq!(filled(&form("23", "1:30")).unwrap().time, Some((1380, 150)));
        assert_eq!(filled(&form("9", "")).unwrap().time, Some((540, 60)));
        let event = filled(&form("", "")).unwrap();
        assert_eq!((event.time, event.days), (None, 3));
        assert!(filled(&form("", "9")).is_err() && filled(&form("25", "")).is_err());
        assert!(filled(&Form::default()).is_err());
        // It looks the same in the form again.
        let again = Form::of(&filled(&form("20:00", "2130")).unwrap(), 0);
        assert_eq!((&*again.from, &*again.to), ("20:00", "21:30"));
    }
}
