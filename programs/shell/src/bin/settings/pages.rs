//! The pages about the whole computer, and the question before something changes there.

use ristux_language::{Language, tr};
use std::{
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};

use ristux_shell::status;
use ristux_toolkit::{
    Align, Element, Length, button, column, field, icon, icon_button, main_button, row, space,
    switch, text, theme::Paint, title,
};

use crate::{
    Message, Page, choices, group,
    keyboards::KEYBOARDS,
    setting,
    system::{self, Card, Change, Clock, Firewall, Fixed, Person},
};

/// More results of a search help nobody.
const MOST_FOUND: usize = 12;

/// What somebody types on one of these pages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Entry {
    Address,
    Router,
    Names,
    Port,
    Person,
    OldPassword,
    NewPassword,
    AgainPassword,
    Zone,
    Time,
    Password,
}

const ENTRIES: usize = Entry::Password as usize + 1;

#[derive(Clone, Debug)]
pub enum Wish {
    Type(Entry, String),
    /// A card, and whether its address is set by hand.
    ByHand(String, bool),
    SetCard(String),
    Firewall(bool),
    Allow,
    RemoveRule(String),
    /// Shows the fields for a new user.
    NewPerson,
    Administrator,
    AddPerson,
    RemovePerson(String),
    /// Shows the fields for the password of somebody.
    AskPassword(String),
    SetPassword,
    Zone(String),
    AutomaticTime(bool),
    SetTime,
    ConsoleLayout(String),
    /// A value for `LANG`.
    SystemLanguage(&'static str),
    LookForUpdates,
    Update,
    GoBack,
    /// The answers to the question.
    Confirm,
    Cancel,
    /// The thread has said something.
    News,
}

enum News {
    Line(String),
    /// Whether `sudo` wants a password.
    Asks(bool),
    End(Result<(), String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    /// It is not known yet whether there has to be a password.
    Looking,
    Asks {
        needs_password: bool,
    },
    Works,
}

struct Question {
    change: Change,
    stage: Stage,
    problem: Option<String>,
    /// What the command has said last.
    line: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum People {
    #[default]
    List,
    Add,
}

pub struct Computer {
    cards: Vec<Card>,
    /// The card whose address is typed.
    by_hand: Option<String>,
    firewall: Firewall,
    people: Vec<Person>,
    people_form: People,
    /// Whose password is typed.
    password_of: Option<String>,
    makes_administrator: bool,
    clock: Clock,
    zones: Vec<String>,
    versions: Vec<String>,
    /// The layout of the consoles.
    pub console_layout: String,
    pub system_language: &'static Language,
    entries: [String; ENTRIES],
    question: Option<Question>,
    /// What was wrong with what somebody typed, or what has worked.
    note: Option<(bool, String)>,
    news: (Sender<News>, Receiver<News>),
    /// Wakes the window when there are news.
    bell: Option<(UnixStream, UnixStream)>,
}

fn wish(wish: Wish) -> Message {
    Message::Computer(wish)
}

fn dim(words: impl Into<String>) -> Element<Message> {
    text(words).text_size(12.0).paint(Paint::Dim).wrapped()
}

/// Something in the middle of a group that takes all of its width.
fn block(parts: Vec<Element<Message>>) -> Element<Message> {
    column(parts).gap(10).wide().padding(12, 16)
}

/// The network's own numbers for an address that it gave are a good start for one by hand.
fn guess(card: &Card) -> Fixed {
    card.fixed.clone().unwrap_or_else(|| Fixed {
        address: card
            .addresses
            .iter()
            .find(|address| !address.contains(':'))
            .cloned()
            .unwrap_or_default(),
        router: system::router(&card.name),
        names: names_in(&std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default()),
    })
}

fn names_in(text: &str) -> String {
    let names = text
        .lines()
        .filter_map(|line| line.strip_prefix("nameserver "));
    names.map(str::trim).collect::<Vec<_>>().join(" ")
}

impl Computer {
    pub fn new() -> Self {
        let bell = UnixStream::pair().ok();
        let bell = bell.filter(|(end, _)| end.set_nonblocking(true).is_ok());
        Self {
            cards: Vec::new(),
            by_hand: None,
            firewall: Firewall::default(),
            people: Vec::new(),
            people_form: People::List,
            password_of: None,
            makes_administrator: false,
            clock: Clock::default(),
            zones: Vec::new(),
            versions: Vec::new(),
            console_layout: String::from("us"),
            system_language: ristux_language::of_system(),
            entries: Default::default(),
            question: None,
            note: None,
            news: channel(),
            bell,
        }
    }

    /// Reads what a page shows.
    pub fn read(&mut self, page: Page) {
        match page {
            Page::Network => self.cards = system::cards(),
            Page::Firewall => self.firewall = Firewall::read(),
            Page::Users => self.people = system::people(),
            Page::Time => {
                self.clock = Clock::read();
                if self.zones.is_empty() {
                    self.zones = system::zones();
                }
            }
            Page::Updates => self.versions = system::versions(),
            Page::Keyboard => self.console_layout = system::console_layout(),
            Page::Language => self.system_language = ristux_language::of_system(),
            _ => {}
        }
    }

    /// Another page has been chosen.
    pub fn show(&mut self, page: Page) {
        self.note = None;
        self.by_hand = None;
        self.password_of = None;
        self.people_form = People::List;
        self.entries = Default::default();
        self.read(page);
    }

    pub fn file(&self) -> Option<BorrowedFd<'_>> {
        self.bell.as_ref().map(|(end, _)| end.as_fd())
    }

    pub fn has_question(&self) -> bool {
        self.question.is_some()
    }

    fn entry(&self, entry: Entry) -> &str {
        &self.entries[entry as usize]
    }

    fn field(&self, entry: Entry, hint: &str) -> Element<Message> {
        field(self.entry(entry), hint, move |text| {
            wish(Wish::Type(entry, text))
        })
    }

    fn labelled(&self, label: &str, field: Element<Message>) -> Element<Message> {
        row([text(label).width(Length::Fixed(120)), field])
            .gap(12)
            .wide()
    }

    // What the pages show

    pub fn view(&self, page: Page) -> Element<Message> {
        let mut parts = Vec::new();
        if let Some((is_problem, note)) = &self.note {
            let (sign, paint) = match is_problem {
                true => ("triangle-alert", Paint::Danger),
                false => ("circle-check", Paint::Accent),
            };
            let note = [icon(sign, 18).paint(paint), text(&**note).wrapped().wide()];
            parts.push(
                row(note)
                    .gap(12)
                    .wide()
                    .padding(10, 14)
                    .radius(10)
                    .border(paint),
            );
        }
        parts.push(match page {
            Page::Network => self.network(),
            Page::Firewall => self.firewall(),
            Page::Users => self.users(),
            Page::Time => self.time(),
            Page::Updates => self.updates(),
            _ => space(),
        });
        column(parts).gap(16).wide()
    }

    fn network(&self) -> Element<Message> {
        if self.cards.is_empty() {
            let comment = tr!("This computer has none, or there is no driver for it");
            return group([setting(tr!("No network card"), comment, space())]);
        }
        column(self.cards.iter().map(|card| self.card(card)))
            .gap(16)
            .wide()
    }

    fn card(&self, card: &Card) -> Element<Message> {
        let state = match (card.is_up, card.addresses.is_empty()) {
            (false, _) => tr!("Not connected"),
            (true, true) => tr!("Connected, without an address yet"),
            (true, false) => tr!("Connected"),
        };
        let is_edited = self.by_hand.as_ref() == Some(&card.name);
        let is_by_hand = is_edited || card.fixed.is_some();
        let choose = |is_by_hand| wish(Wish::ByHand(card.name.clone(), is_by_hand));
        let how = choices([
            (tr!("Automatic"), !is_by_hand, choose(false)),
            (tr!("By hand"), is_by_hand, choose(true)),
        ]);
        let mut parts = vec![setting(&card.name, state, how)];
        if !card.addresses.is_empty() {
            parts.push(setting(
                tr!("Addresses"),
                &card.addresses.join("\n"),
                space(),
            ));
        }
        if is_edited {
            parts.push(block(vec![
                self.labelled(
                    tr!("Address"),
                    self.field(Entry::Address, "192.168.1.10/24").focused(),
                ),
                self.labelled(tr!("Router"), self.field(Entry::Router, "192.168.1.1")),
                self.labelled(
                    tr!("Name servers"),
                    self.field(Entry::Names, "1.1.1.1 9.9.9.9"),
                ),
                row([
                    space().wide(),
                    main_button(tr!("Use"), wish(Wish::SetCard(card.name.clone()))),
                ])
                .wide(),
            ]));
        }
        group(parts)
    }

    fn firewall(&self) -> Element<Message> {
        let is_on = self.firewall.is_on;
        let comment =
            tr!("Others only reach what is listed here. What this computer asks for always works.");
        let mut parts = vec![setting(
            tr!("Firewall"),
            comment,
            switch(is_on, wish(Wish::Firewall(!is_on))),
        )];
        parts.extend(self.firewall.rules.iter().map(|rule| {
            let remove = icon_button("trash-2", wish(Wish::RemoveRule(rule.clone())));
            let (rule, remark) = rule.split_once(" comment ").unwrap_or((rule, ""));
            setting(rule, remark.trim_matches('\''), remove)
        }));
        let add = row([
            self.field(Entry::Port, tr!("8080/tcp, or a service such as http"))
                .submit(wish(Wish::Allow)),
            button(tr!("Allow"), wish(Wish::Allow)),
        ]);
        parts.push(add.gap(8).wide().padding(12, 16));
        group(parts)
    }

    fn passwords(&self) -> [Element<Message>; 2] {
        [
            (Entry::NewPassword, tr!("New password")),
            (Entry::AgainPassword, tr!("The same again")),
        ]
        .map(|(entry, label)| self.labelled(label, self.field(entry, "").secret()))
    }

    fn users(&self) -> Element<Message> {
        let mut parts = Vec::new();
        for person in &self.people {
            let kind = match (person.is_me, person.is_administrator) {
                (true, true) => tr!("You, and an administrator"),
                (true, false) => tr!("You"),
                (false, true) => tr!("Administrator"),
                (false, false) => "",
            };
            let ask = wish(Wish::AskPassword(person.name.clone()));
            let mut buttons = vec![button(tr!("Password"), ask)];
            if !person.is_me {
                let remove = wish(Wish::RemovePerson(person.name.clone()));
                buttons.push(icon_button("trash-2", remove));
            }
            parts.push(setting(&person.name, kind, row(buttons).gap(8)));
            if self.password_of.as_ref() == Some(&person.name) {
                let mut fields = Vec::new();
                if person.is_me {
                    let old = self.field(Entry::OldPassword, "").secret().focused();
                    fields.push(self.labelled(tr!("Password now"), old));
                }
                fields.extend(self.passwords());
                let set = main_button(tr!("Change"), wish(Wish::SetPassword));
                fields.push(row([space().wide(), set]).wide());
                parts.push(block(fields));
            }
        }
        if self.people_form == People::List {
            let add = button(tr!("Add"), wish(Wish::NewPerson));
            parts.push(setting(
                tr!("Somebody else"),
                tr!("With files of their own"),
                add,
            ));
            return group(parts);
        }
        let name = self.labelled(
            tr!("Name"),
            self.field(Entry::Person, tr!("small letters")).focused(),
        );
        let [password, again] = self.passwords();
        let is_administrator = switch(self.makes_administrator, wish(Wish::Administrator));
        let administrator = row([
            text(tr!("Administrator, who may change the system")).wide(),
            is_administrator,
        ]);
        let add = main_button(tr!("Add"), wish(Wish::AddPerson));
        parts.push(block(vec![
            name,
            password,
            again,
            administrator.wide(),
            row([space().wide(), add]).wide(),
        ]));
        group(parts)
    }

    fn time(&self) -> Element<Message> {
        let is_on = self.clock.is_automatic;
        let toggle = switch(is_on, wish(Wish::AutomaticTime(!is_on)));
        let now = status::Time::now();
        let now = format!(
            "{} {} {}, {}",
            now.day,
            status::month_name(now.month),
            now.year,
            now.clock(true, false)
        );
        let mut parts = vec![
            setting(tr!("Time from the network"), "", toggle),
            setting(tr!("Now"), "", text(now).paint(Paint::Dim)),
        ];
        if !is_on {
            let set = row([
                self.field(Entry::Time, "2027-01-31 18:30")
                    .submit(wish(Wish::SetTime)),
                button(tr!("Set"), wish(Wish::SetTime)),
            ]);
            parts.push(set.gap(8).wide().padding(12, 16));
        }
        let mut zone = vec![
            setting(
                tr!("Time zone"),
                "",
                text(&*self.clock.zone).paint(Paint::Dim),
            ),
            block(vec![self.field(Entry::Zone, tr!("Search for a city"))]),
        ];
        zone.extend(self.found_zones().into_iter().map(|name| {
            row([text(&*name).wide()])
                .wide()
                .padding(9, 16)
                .on_click(wish(Wish::Zone(name)))
        }));
        column([group(parts), group(zone)]).gap(16).wide()
    }

    fn found_zones(&self) -> Vec<String> {
        let wanted = self
            .entry(Entry::Zone)
            .trim()
            .to_lowercase()
            .replace(' ', "_");
        if wanted.is_empty() {
            return Vec::new();
        }
        let fits = |zone: &&String| zone.to_lowercase().contains(&wanted);
        let found = self.zones.iter().filter(fits).take(MOST_FOUND);
        found.cloned().collect()
    }

    fn updates(&self) -> Element<Message> {
        let news = match status::updates() {
            Some((_, text)) => text,
            None => tr!("Nothing new is known").into(),
        };
        let look = button(tr!("Look now"), wish(Wish::LookForUpdates));
        let get = main_button(tr!("Update"), wish(Wish::Update));
        let mut parts = vec![setting(tr!("Updates"), &news, row([look, get]).gap(8))];
        for version in &self.versions {
            let (number, state) = version.split_once("  ").unwrap_or((version, ""));
            let state = text(state.trim()).paint(Paint::Dim);
            parts.push(setting(&tr!("Ristux {}", number), "", state));
        }
        if self.versions.len() > 1 {
            let comment = tr!(
                "For when the new version does not do what it should. Your files stay as they are."
            );
            let back = button(tr!("Go back"), wish(Wish::GoBack));
            parts.push(setting(tr!("The version before"), comment, back));
        }
        group(parts)
    }

    /// Shown above everything else.
    pub fn question(&self) -> Option<Element<Message>> {
        let question = self.question.as_ref()?;
        let mut parts = vec![title(&*question.change.title).wrapped()];
        let commands = column([dim(question.change.commands())])
            .wide()
            .padding(8, 12)
            .radius(8)
            .fill(Paint::Field);
        parts.push(commands);
        if let Some(problem) = &question.problem {
            parts.push(text(&**problem).paint(Paint::Danger).wrapped().wide());
        }
        let cancel = button(tr!("Cancel"), wish(Wish::Cancel));
        match question.stage {
            Stage::Looking => parts.push(row([space().wide(), cancel]).wide()),
            Stage::Asks { needs_password } => {
                if needs_password {
                    parts.push(dim(tr!("Your own password, as for sudo")));
                    let password = self.field(Entry::Password, tr!("Password")).secret();
                    parts.push(password.submit(wish(Wish::Confirm)).focused());
                }
                let go = main_button(tr!("Continue"), wish(Wish::Confirm));
                parts.push(row([space().wide(), cancel, go]).gap(8).wide());
            }
            Stage::Works => {
                let line = match question.line.is_empty() {
                    true => tr!("One moment..."),
                    false => &*question.line,
                };
                parts.push(dim(line));
            }
        }
        Some(
            column(parts)
                .gap(12)
                .across(Align::Start)
                .width(Length::Fixed(420))
                .padding(18, 18)
                .radius(12)
                .fill(Paint::Raised)
                .border(Paint::Border)
                .shadow()
                .quiet()
                .name("question"),
        )
    }

    // What the pages do

    fn ask(&mut self, change: Result<Change, String>) {
        self.note = None;
        let change = match change {
            Ok(change) => change,
            Err(problem) => {
                self.note = Some((true, problem));
                return;
            }
        };
        let is_own = change.is_own;
        self.entries[Entry::Password as usize].clear();
        self.question = Some(Question {
            change,
            stage: Stage::Looking,
            problem: None,
            line: String::new(),
        });
        if is_own {
            // The old password, which the page has asked for, is enough.
            self.work();
            return;
        }
        self.start(|tell| tell(News::Asks(system::needs_password())));
    }

    /// Does something in a thread, because the window has to go on.
    fn start(&mut self, work: impl FnOnce(&dyn Fn(News)) + Send + 'static) {
        let bell = self.bell.as_ref().and_then(|(_, end)| end.try_clone().ok());
        let news = self.news.0.clone();
        thread::spawn(move || {
            work(&|new| {
                let _ = news.send(new);
                if let Some(mut bell) = bell.as_ref() {
                    let _ = bell.write_all(b".");
                }
            });
        });
    }

    fn work(&mut self) {
        let Some(question) = &mut self.question else {
            return;
        };
        let needs_password = question.stage
            == Stage::Asks {
                needs_password: true,
            };
        let password = std::mem::take(&mut self.entries[Entry::Password as usize]);
        let password = needs_password.then_some(password);
        question.stage = Stage::Works;
        question.problem = None;
        let change = question.change.clone();
        self.start(move |tell| {
            let result = change.run(password.as_deref(), &mut |line| {
                tell(News::Line(line.into()));
            });
            tell(News::End(result));
        });
    }

    fn hear(&mut self, page: Page) {
        if let Some((mut end, _)) = self.bell.as_ref().map(|(end, other)| (end, other)) {
            let mut bytes = [0; 256];
            while matches!(end.read(&mut bytes), Ok(1..)) {}
        }
        while let Ok(news) = self.news.1.try_recv() {
            let Some(question) = &mut self.question else {
                // The user did not wait for the answer.
                continue;
            };
            match news {
                News::Line(line) => question.line = line,
                News::Asks(needs_password) => {
                    if question.stage == Stage::Looking {
                        question.stage = Stage::Asks { needs_password };
                    }
                }
                News::End(Ok(())) => {
                    let line = std::mem::take(&mut question.line);
                    let done = match question.change.has_answer && !line.is_empty() {
                        true => line,
                        false => tr!("{}: done", question.change.title),
                    };
                    self.question = None;
                    self.show(page);
                    self.note = Some((false, done));
                }
                News::End(Err(problem)) if question.change.is_own => {
                    self.question = None;
                    self.note = Some((true, problem));
                }
                News::End(Err(problem)) => {
                    question.problem = Some(problem);
                    question.stage = Stage::Asks {
                        needs_password: true,
                    };
                    self.read(page);
                }
            }
        }
    }

    fn person(&self, name: &str) -> Option<&Person> {
        self.people.iter().find(|person| person.name == name)
    }

    pub fn update(&mut self, wish: Wish, page: Page) {
        match wish {
            Wish::Type(entry, text) => self.entries[entry as usize] = text,
            Wish::ByHand(name, true) => {
                let Some(card) = self.cards.iter().find(|card| card.name == name) else {
                    return;
                };
                let fixed = guess(card);
                self.entries[Entry::Address as usize] = fixed.address;
                self.entries[Entry::Router as usize] = fixed.router;
                self.entries[Entry::Names as usize] = fixed.names;
                self.by_hand = Some(name);
            }
            Wish::ByHand(name, false) => {
                let is_fixed = |card: &Card| card.name == name && card.fixed.is_some();
                if self.cards.iter().any(is_fixed) {
                    self.ask(system::set_card(&name, None));
                }
                self.by_hand = None;
            }
            Wish::SetCard(name) => {
                let fixed = Fixed {
                    address: self.entry(Entry::Address).trim().into(),
                    router: self.entry(Entry::Router).trim().into(),
                    names: self.entry(Entry::Names).trim().into(),
                };
                self.ask(system::set_card(&name, Some(&fixed)));
            }
            Wish::Firewall(is_on) => {
                let (title, word) = match is_on {
                    true => (tr!("Turn the firewall on"), "enable"),
                    false => (
                        tr!("Turn the firewall off, so that others reach everything"),
                        "disable",
                    ),
                };
                let step = system::Step::new(["ufw", "--force", word]);
                self.ask(Ok(Change::new(title, [step])));
            }
            Wish::Allow => self.ask(system::allow(self.entry(Entry::Port))),
            Wish::RemoveRule(rule) => self.ask(Ok(system::remove_rule(&rule))),
            Wish::NewPerson => {
                self.password_of = None;
                self.entries = Default::default();
                self.makes_administrator = false;
                self.people_form = People::Add;
            }
            Wish::Administrator => self.makes_administrator ^= true,
            Wish::AddPerson => self.ask(system::add_person(
                self.entry(Entry::Person).trim(),
                self.entry(Entry::NewPassword),
                self.entry(Entry::AgainPassword),
                self.makes_administrator,
            )),
            Wish::RemovePerson(name) => self.ask(Ok(system::remove_person(&name))),
            Wish::AskPassword(name) => {
                self.people_form = People::List;
                self.entries = Default::default();
                self.password_of =
                    Some(name).filter(|name| self.password_of.as_ref() != Some(name));
            }
            Wish::SetPassword => {
                let name = self.password_of.clone().unwrap_or_default();
                let Some(person) = self.person(&name) else {
                    return;
                };
                let change = system::set_password(
                    person,
                    self.entry(Entry::OldPassword),
                    self.entry(Entry::NewPassword),
                    self.entry(Entry::AgainPassword),
                );
                self.ask(change);
            }
            Wish::Zone(zone) => self.ask(Ok(system::set_zone(&zone))),
            Wish::AutomaticTime(is_on) => self.ask(Ok(system::set_automatic(is_on))),
            Wish::SetTime => self.ask(system::set_time(self.entry(Entry::Time))),
            Wish::ConsoleLayout(name) => self.ask(Ok(system::set_console_layout(&name))),
            Wish::SystemLanguage(locale) => self.ask(Ok(system::set_language(locale))),
            Wish::LookForUpdates => self.ask(Ok(system::look_for_updates())),
            Wish::Update => self.ask(Ok(system::update())),
            Wish::GoBack => self.ask(Ok(system::go_back())),
            Wish::Confirm => {
                let stage = self.question.as_ref().map(|question| question.stage);
                if matches!(stage, Some(Stage::Asks { .. })) {
                    self.work();
                }
            }
            Wish::Cancel => {
                // A command that runs is not stopped in the middle.
                if self
                    .question
                    .as_ref()
                    .is_some_and(|it| it.stage != Stage::Works)
                {
                    self.question = None;
                }
            }
            Wish::News => self.hear(page),
        }
    }
}

/// All layouts, of which one is used.
pub fn layouts(chosen: &str) -> Element<Message> {
    group(KEYBOARDS.iter().map(|keyboard| {
        let is_chosen = keyboard.name == chosen;
        let sign = is_chosen.then(|| icon("check", 18).paint(Paint::Accent));
        let name = [
            text(keyboard.title).wide(),
            text(keyboard.name).paint(Paint::Dim),
        ];
        row(name.into_iter().chain(sign))
            .gap(12)
            .wide()
            .padding(10, 16)
            .on_click(Message::Set("keyboard", "layout", keyboard.name.into()))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn computer() -> Computer {
        let mut computer = Computer::new();
        computer.people = vec![
            Person {
                name: "alice".into(),
                is_administrator: true,
                is_me: true,
            },
            Person {
                name: "bob".into(),
                is_administrator: false,
                is_me: false,
            },
        ];
        computer.zones = ["Europe/Madrid", "America/New_York"]
            .map(String::from)
            .into();
        computer
    }

    #[test]
    fn mistakes_are_said_and_nothing_starts() {
        let mut computer = computer();
        computer.update(Wish::NewPerson, Page::Users);
        for (entry, text) in [
            (Entry::Person, "carol"),
            (Entry::NewPassword, "one"),
            (Entry::AgainPassword, "two"),
        ] {
            computer.update(Wish::Type(entry, text.into()), Page::Users);
        }
        computer.update(Wish::AddPerson, Page::Users);
        assert!(!computer.has_question());
        assert!(
            computer
                .note
                .as_ref()
                .is_some_and(|(is_problem, _)| *is_problem)
        );
        // What was typed is still there.
        assert_eq!(computer.entry(Entry::Person), "carol");
    }

    #[test]
    fn nothing_is_done_before_the_answer() {
        let mut computer = computer();
        computer.update(Wish::RemovePerson("bob".into()), Page::Users);
        // It is not known yet whether there is a password.
        computer.update(Wish::Confirm, Page::Users);
        let question = computer.question.as_mut().unwrap();
        assert_eq!(question.stage, Stage::Looking);
        assert_eq!(question.change.commands(), "userdel bob");
        question.stage = Stage::Asks {
            needs_password: true,
        };
        assert!(computer.question().is_some());
        computer.update(Wish::Cancel, Page::Users);
        assert!(!computer.has_question());
    }

    #[test]
    fn cities_are_found() {
        let mut computer = computer();
        assert!(computer.found_zones().is_empty());
        for (typed, found) in [("new y", "America/New_York"), ("MADR", "Europe/Madrid")] {
            computer.update(Wish::Type(Entry::Zone, typed.into()), Page::Time);
            assert_eq!(computer.found_zones(), [found]);
        }
    }

    #[test]
    fn name_servers_are_read() {
        assert_eq!(
            names_in("# x\nnameserver 10.0.2.3\nnameserver ::1\n"),
            "10.0.2.3 ::1"
        );
    }
}
