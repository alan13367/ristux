//! The first thing that a computer shows when it starts from the installer: it tries or
//! installs Ristux.

extern crate alloc;

mod computer;
#[path = "../../../../userland/src/disk_install/mod.rs"]
mod disk_install;
mod install;
#[path = "../../../../userland/src/keyboards.rs"]
mod keyboards;
mod pages;
mod screen;
mod zones;

use ristux_language::{LANGUAGES, Language, later, tr, translate};
use std::{
    fs,
    ops::Range,
    path::Path,
    process::{Command, ExitCode},
    time::{Duration, Instant},
};

use ristux_programs::describe;

use computer::Disk;
use install::Settings;
use keyboards::{KEYBOARDS, Keyboard};
use pages::{Direction, Event, Field, Item, Mark, Page, Row, ask, show_progress};
use screen::Screen;

const HELP: &str = "\
Usage: ristux-setup [--answers FILE]
Try or install Ristux, on a computer that was started from the installer.

      --answers FILE  install without questions. The file has lines with
                      language=, keyboard=, zone=, disk=, erase= with the name of the disk again,
                      user=, host=, password=, start=desktop or terminal,
                      passphrase= to encrypt the disk, and
                      then=restart or poweroff.
                      beside=, with the name of the disk instead of erase=,
                      uses only its free space
      --help          display this help and exit
      --version       output version information and exit
";

/// Tells `init` to start a session, instead of this program again.
const TRY: u8 = 10;
const TRY_DESKTOP: u8 = 11;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match arguments[..] {
        ["--help"] => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        ["--version"] => {
            println!("ristux-setup {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        [] => check_start().and_then(|()| talk()),
        ["--answers", file] => check_start().and_then(|()| follow(file)),
        _ => {
            eprint!("{HELP}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(status) => ExitCode::from(status),
        Err(message) => {
            eprintln!("ristux-setup: {message}");
            ExitCode::FAILURE
        }
    }
}

/// A running system would destroy itself.
fn check_start() -> Result<(), String> {
    let line = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    // SAFETY: this only asks.
    let is_root = unsafe { libc::geteuid() } == 0;
    match line
        .split_whitespace()
        .any(|word| word == "ristux.mode=live")
    {
        false => Err("start the computer from the installer first".to_owned()),
        true if !is_root => Err("only root can install a system".to_owned()),
        true => Ok(()),
    }
}

/// Installs with the answers in a file.
fn follow(path: &str) -> Result<u8, String> {
    let text = fs::read_to_string(path).map_err(|err| format!("{path}: {}", describe(&err)))?;
    let mut settings = Settings {
        keyboard: keyboard().unwrap_or_default(),
        zone: "Etc/UTC".to_owned(),
        language: "en".to_owned(),
        host: "ristux".to_owned(),
        ..Settings::default()
    };
    let (mut erase, mut beside, mut then) = (String::new(), String::new(), String::new());
    let mut start = String::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = line.split_once('=').ok_or(format!("no answer: {line}"))?;
        let place = match name {
            "keyboard" => &mut settings.keyboard,
            "language" => &mut settings.language,
            "zone" => &mut settings.zone,
            "disk" => &mut settings.disk,
            "erase" => &mut erase,
            "beside" => &mut beside,
            "user" => &mut settings.user,
            "host" => &mut settings.host,
            "password" => &mut settings.password,
            "passphrase" => &mut settings.passphrase,
            "start" => &mut start,
            "then" => &mut then,
            _ => return Err(format!("unknown question: {name}")),
        };
        value.clone_into(place);
    }
    settings.has_desktop = start != "terminal" && has_screen();
    let disks = computer::disks();
    let is_beside = !beside.is_empty();
    // Only places that the pages would offer, too.
    let place = places(&disks)
        .into_iter()
        .find(|place| place.disk == settings.disk && place.space.is_some() == is_beside);
    let problem = if !disks.iter().any(|disk| disk.name == settings.disk) {
        "no such disk"
    } else if is_beside && !erase.is_empty() {
        "erase= and beside= exclude each other"
    } else if is_beside && beside != settings.disk {
        "beside= has to say the name of the disk"
    } else if !is_beside && erase != settings.disk {
        "erase= has to say the name of the disk"
    } else if place.is_none() {
        "the disk has no free space that Ristux can use"
    } else if find_keyboard(&settings.keyboard).is_none() {
        "no such keyboard"
    } else if ristux_language::find(&settings.language).is_none() {
        "no such language"
    } else if !zones::all().contains(&settings.zone) {
        "no such time zone"
    } else if !matches!(&*start, "" | "desktop" | "terminal") {
        "start= has to be desktop or terminal"
    } else if !install::is_user_name(&settings.user) || settings.user == "root" {
        "user= has no name for a user"
    } else if !install::is_host_name(&settings.host) {
        "host= has no name for a computer"
    } else if settings.password.is_empty() {
        "password= is missing"
    } else if !settings.passphrase.is_empty() && !install::can_encrypt() {
        "this processor has no instructions to encrypt a disk"
    } else {
        ""
    };
    if !problem.is_empty() {
        return Err(problem.to_owned());
    }
    settings.space = place.and_then(|place| place.space);
    let mut last = String::new();
    install::install(&settings, &mut |what, _| {
        if what != last {
            println!("{what}...");
            what.clone_into(&mut last);
        }
    })?;
    println!("Ristux is installed on {}.", settings.disk);
    if matches!(&*then, "restart" | "poweroff") {
        leave(if then == "restart" {
            "reboot"
        } else {
            "poweroff"
        });
    }
    Ok(0)
}

/// Restarts the computer, or turns it off.
fn leave(command: &str) {
    if Command::new(command)
        .status()
        .is_ok_and(|status| status.success())
    {
        // This program is ended soon.
        std::thread::sleep(Duration::from_secs(60));
    }
}

const SET_KEYBOARD: libc::c_ulong = 0x5281;
const GET_KEYBOARD: libc::c_ulong = 0x5280;

fn keyboard() -> Option<String> {
    let mut name = [0u8; 16];
    // SAFETY: the kernel writes up to 16 bytes.
    let result = unsafe { libc::ioctl(0, GET_KEYBOARD as _, name.as_mut_ptr()) };
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len());
    let name = str::from_utf8(&name[..end]).ok()?;
    (result >= 0).then(|| name.to_owned())
}

fn find_keyboard(name: &str) -> Option<&'static Keyboard> {
    KEYBOARDS.iter().find(|keyboard| keyboard.name == name)
}

fn set_keyboard(name: &str) {
    let mut bytes = [0u8; 16];
    bytes[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: the kernel reads 16 bytes.
    unsafe { libc::ioctl(0, SET_KEYBOARD as _, bytes.as_ptr()) };
}

/// Whether a desktop can be shown here.
fn has_screen() -> bool {
    fs::exists("/dev/dri/card0").unwrap_or(false)
}

/// All answers so far, so that going back shows them again.
struct Talk {
    screen: Screen,
    settings: Settings,
    repeated: String,
    repeated_passphrase: String,
    disks: Vec<Disk>,
}

fn item(name: &str, detail: &str) -> Item {
    Item {
        name: name.to_owned(),
        detail: detail.to_owned(),
        problem: None,
    }
}

fn choice(items: Vec<Item>, chosen: usize) -> Field {
    Field::Choice {
        label: String::new(),
        items,
        chosen,
    }
}

/// Somewhere to install.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Place {
    disk: String,
    /// None for the whole disk.
    space: Option<Range<u64>>,
}

impl Place {
    fn item(&self, disks: &[Disk], needed: u64) -> Item {
        let disk = disks.iter().find(|disk| disk.name == self.disk);
        let Some(disk) = disk else {
            return item(&self.disk, "");
        };
        let is_empty = disk.systems.is_empty() && disk.content == tr!("Empty");
        let (name, detail, bytes) = match self.space {
            Some(_) => (
                tr!("Free space on {}", disk.title()),
                tr!(
                    "Uses {}, and keeps all else. {}",
                    computer::size(disk.free_bytes()),
                    disk.holds()
                ),
                disk.free_bytes(),
            ),
            None if is_empty => (disk.title(), disk.holds(), disk.bytes),
            None => (
                tr!("All of {}", disk.title()),
                tr!("Erases everything. {}", disk.holds()),
                disk.bytes,
            ),
        };
        let problem = tr!("Too small: Ristux needs {}", computer::size(needed));
        Item {
            name,
            detail,
            problem: (bytes < needed).then_some(problem),
        }
    }
}

/// What keeps other systems comes before what erases them.
fn places(disks: &[Disk]) -> Vec<Place> {
    let needed = install::needed_bytes();
    let place = |disk: &Disk, space| Place {
        disk: disk.name.clone(),
        space,
    };
    let beside = disks.iter().filter(|disk| disk.free_bytes() >= needed);
    let beside = beside.map(|disk| place(disk, disk.free.clone()));
    beside
        .chain(disks.iter().map(|disk| place(disk, None)))
        .collect()
}

/// What to do on the first page.
#[derive(Clone, Copy)]
enum First {
    /// Back to the question before.
    Language,
    Install,
    Desktop,
    Terminal,
    Later,
    Restart,
    TurnOff,
}

/// The user tries the system already, and has started this there.
fn is_in_window() -> bool {
    let terminal = std::fs::read_link("/proc/self/fd/0");
    terminal.is_ok_and(|path| path.starts_with("/dev/pts"))
}

fn talk() -> Result<u8, String> {
    let screen = Screen::open().map_err(|err| describe(&err))?;
    let mut talk = Talk {
        screen,
        settings: Settings {
            keyboard: keyboard().unwrap_or_default(),
            language: ristux_language::code().unwrap_or("en".to_owned()),
            host: "ristux".to_owned(),
            has_desktop: has_screen(),
            ..Settings::default()
        },
        repeated: String::new(),
        repeated_passphrase: String::new(),
        disks: Vec::new(),
    };
    // In a window, the desktop has a language already, and so has who comes back from trying.
    let mut asks = !is_in_window() && !Path::new("/etc/locale.conf").exists();
    loop {
        if asks {
            talk.ask_language();
        }
        asks = false;
        match talk.welcome() {
            First::Language => asks = true,
            First::Install => talk.install(),
            First::Desktop => return Ok(TRY_DESKTOP),
            First::Terminal => return Ok(TRY),
            First::Later => return Ok(0),
            First::Restart => leave("reboot"),
            First::TurnOff => leave("poweroff"),
        }
    }
}

/// Uses a language from now on, also for what is started later, such as the desktop.
fn use_language(language: &Language) -> Result<(), String> {
    ristux_language::choose(Some(language.code));
    let text = format!("LANG={}\n", language.locale);
    fs::write("/etc/locale.conf", text).map_err(|err| describe(&err))
}

impl Talk {
    /// The first page of all, in which everything changes with the language.
    fn ask_language(&mut self) {
        let now = &self.settings.language;
        let chosen = LANGUAGES.iter().position(|it| it.code == now);
        let items = LANGUAGES.iter().map(|language| item(language.name, ""));
        let mut page = Page {
            title: "Ristux".to_owned(),
            fields: vec![choice(items.collect(), chosen.unwrap_or(0))],
            ..Page::default()
        };
        let show = |page: &mut Page| {
            ristux_language::choose(Some(LANGUAGES[page.chosen(0)].code));
            page.text = tr!("Choose the language of the system.").to_owned();
            page.next = tr!("Continue").to_owned();
        };
        show(&mut page);
        ask(&mut self.screen, &mut page, |page, _| show(page));
        let language = &LANGUAGES[page.chosen(0)];
        // The memory of a system without a disk always has room for it.
        let _ = use_language(language);
        if language.code != self.settings.language {
            language.code.clone_into(&mut self.settings.language);
            // The best guess for the keyboard, which the next page asks for.
            let name = match language.code {
                "en" => "us",
                code => code,
            };
            if find_keyboard(name).is_some() {
                set_keyboard(name);
                name.clone_into(&mut self.settings.keyboard);
                self.settings.zone.clear();
            }
        }
    }

    fn welcome(&mut self) -> First {
        let problem = tr!("There is no screen that Ristux can use for it.");
        let install = item(
            tr!("Install Ristux"),
            tr!("Asks a few questions. Nothing is written before the last one."),
        );
        let desktop = Item {
            problem: (!has_screen()).then(|| problem.to_owned()),
            ..item(
                tr!("Try the desktop"),
                tr!("Log out to come back here. All changes are lost."),
            )
        };
        let terminal = item(
            tr!("Try the terminal"),
            tr!("Opens a shell. Its command exit comes back here."),
        );
        let mut choices = vec![(First::Install, install)];
        if is_in_window() {
            choices.push((
                First::Later,
                item(tr!("Not now"), tr!("Closes this window.")),
            ));
        } else {
            choices.extend([(First::Desktop, desktop), (First::Terminal, terminal)]);
        }
        choices.extend([
            (First::Restart, item(tr!("Restart"), "")),
            (First::TurnOff, item(tr!("Turn off"), "")),
        ]);
        let (firsts, items): (Vec<First>, Vec<Item>) = choices.into_iter().unzip();
        let mut page = Page {
            title: tr!("Welcome to Ristux").to_owned(),
            text: tr!(
                "This computer runs Ristux from memory now. Nothing has been changed on its \
                   disks."
            )
            .to_owned(),
            next: tr!("Continue").to_owned(),
            fields: vec![choice(items, 0)],
            has_back: !is_in_window(),
            ..Page::default()
        };
        match ask(&mut self.screen, &mut page, |_, _| {}) {
            Direction::Back => First::Language,
            Direction::Next => firsts[page.chosen(0)],
        }
    }

    /// One page after the other, until the system is installed or the user goes back to the
    /// first page.
    fn install(&mut self) {
        let steps = [
            Self::ask_keyboard,
            Self::ask_zone,
            Self::show_computer,
            Self::check_network,
            Self::ask_disk,
            Self::ask_passphrase,
            Self::ask_user,
            Self::ask_start,
            Self::confirm,
            Self::run,
        ];
        let mut at = 0;
        let mut direction = Direction::Next;
        while at < steps.len() {
            // A page without a question goes on in the same direction.
            direction = steps[at](self, direction);
            match direction {
                Direction::Next => at += 1,
                Direction::Back if at == 0 => return,
                Direction::Back => at -= 1,
            }
        }
    }

    fn page(step: usize, title: &str, text: &str, fields: Vec<Field>) -> Page {
        Page {
            step: Some(step),
            title: title.to_owned(),
            text: text.to_owned(),
            fields,
            next: tr!("Continue").to_owned(),
            has_back: true,
            problem: None,
        }
    }

    fn ask_keyboard(&mut self, _: Direction) -> Direction {
        let before = find_keyboard(&self.settings.keyboard);
        let chosen = KEYBOARDS
            .iter()
            .position(|keyboard| keyboard.name == self.settings.keyboard);
        let items = KEYBOARDS.iter().map(|keyboard| item(keyboard.title, ""));
        let mut page = Self::page(
            1,
            tr!("Which keyboard do you have?"),
            tr!(
                "The layout changes at once. A letter goes to the next name that starts with it. Type \
             something below to see whether it is right."
            ),
            vec![
                choice(items.collect(), chosen.unwrap_or(0)),
                Field::text(
                    tr!("Try it here"),
                    "",
                    tr!("for example: @ # - _ / \\ | ~ ñ"),
                ),
            ],
        );
        let direction = ask(&mut self.screen, &mut page, |page, event| {
            if event == Event::Changed(0) {
                set_keyboard(KEYBOARDS[page.chosen(0)].name);
            }
        });
        let keyboard = &KEYBOARDS[page.chosen(0)];
        keyboard.name.clone_into(&mut self.settings.keyboard);
        // The best guess, until the user chooses something else.
        let zone = &mut self.settings.zone;
        if zone.is_empty() || before.is_some_and(|before| before.zone == zone) {
            keyboard.zone.clone_into(zone);
        }
        direction
    }

    fn ask_zone(&mut self, _: Direction) -> Direction {
        /// The list, with the zone in it if it fits what is searched.
        fn list(all: &[String], wanted: &str, zone: &str) -> Field {
            let fitting: Vec<&String> = zones::search(all, wanted).collect();
            let chosen = fitting.iter().position(|name| *name == zone);
            let items = fitting.iter().map(|name| item(&zones::title(name), ""));
            let mut items: Vec<Item> = items.collect();
            if items.is_empty() {
                items.push(Item {
                    problem: Some(tr!("Try a larger city nearby.").to_owned()),
                    ..item(tr!("No place has this name"), "")
                });
            }
            choice(items, chosen.unwrap_or(0))
        }
        fn show_time(page: &mut Page, zone: &str) {
            let time = zones::time_in(zone);
            page.text = tr!("Type a part of a name to search. There it is {} now.", time);
        }
        fn chosen(page: &Page, all: &[String]) -> Option<String> {
            zones::search(all, page.typed(0))
                .nth(page.chosen(1))
                .cloned()
        }
        let all = zones::all();
        let mut zone = self.settings.zone.clone();
        let fields = vec![
            Field::text(tr!("Search"), "", tr!("a large city, such as Madrid")),
            list(&all, "", &zone),
        ];
        let mut page = Self::page(2, tr!("Where are you?"), "", fields);
        show_time(&mut page, &zone);
        let direction = ask(&mut self.screen, &mut page, |page, event| {
            if event == Event::Changed(0) {
                page.fields[1] = list(&all, page.typed(0), &zone);
            }
            match chosen(page, &all) {
                Some(new) => zone = new,
                None if event == Event::Next => {
                    page.problem = Some(tr!("Choose a place from the list.").to_owned());
                }
                None => {}
            }
            show_time(page, &zone);
        });
        self.settings.zone = zone;
        direction
    }

    fn show_computer(&mut self, _: Direction) -> Direction {
        self.disks = computer::disks();
        let rows = computer::report(&self.disks);
        let count = |mark| rows.iter().filter(|row| row.mark == mark).count();
        let text = match (count(Mark::Bad), count(Mark::Warning)) {
            (0, 0) => tr!("Everything in this computer works."),
            (0, _) => tr!("Ristux has no driver yet for what is marked below. The rest works."),
            _ => tr!("Something does not work. You can install Ristux without it."),
        };
        let mut page = Self::page(3, tr!("This computer"), text, vec![Field::Table(rows)]);
        // What is plugged in now shows up, too.
        ask(&mut self.screen, &mut page, |page, event| {
            if event == Event::Tick {
                page.fields = vec![Field::Table(computer::report(&computer::disks()))];
            }
        })
    }

    fn check_network(&mut self, direction: Direction) -> Direction {
        if computer::address().is_some() {
            return direction;
        }
        const WITHOUT: &str = later!(
            "There is no connection yet. Plug in a cable, or an adapter for \
             USB, or share the connection of a phone with a cable. Ristux can also be installed \
             without a network."
        );
        let mut page = Self::page(4, tr!("Network"), translate(WITHOUT), Vec::new());
        page.next = tr!("Continue without").to_owned();
        ask(&mut self.screen, &mut page, |page, event| {
            if event != Event::Tick {
                return;
            }
            match computer::address() {
                Some(address) => {
                    page.text = tr!("Connected. This computer has the address {}.", address);
                    page.next = tr!("Continue").to_owned();
                }
                None => {
                    page.text = translate(WITHOUT).to_owned();
                    page.next = tr!("Continue without").to_owned();
                }
            }
        })
    }

    /// Where Ristux could go: beside other systems, or on a whole disk.
    fn places(&self) -> Vec<Place> {
        places(&self.disks)
    }

    fn ask_disk(&mut self, _: Direction) -> Direction {
        const TEXT: &str = later!("Nothing is written before you confirm it on the last page.");
        fn show(page: &mut Page, disks: &[Disk], wanted: Option<&Place>) {
            let places = places(disks);
            let needed = install::needed_bytes();
            let items: Vec<Item> = places
                .iter()
                .map(|place| place.item(disks, needed))
                .collect();
            let can_use = |index: &usize| items[*index].problem.is_none();
            let same = places.iter().position(|place| Some(place) == wanted);
            let chosen = same
                .filter(can_use)
                .or_else(|| (0..items.len()).find(can_use));
            let table = |items: Vec<Item>| {
                let rows = items.into_iter().map(|item| Row {
                    mark: Mark::Bad,
                    name: item.name,
                    detail: item.problem.unwrap_or_default(),
                });
                Field::Table(rows.collect())
            };
            page.text = match (chosen, disks.is_empty()) {
                (Some(_), _) => translate(TEXT),
                (None, true) => tr!("No disk was found. Plug one in, or go back."),
                (None, false) => tr!("No disk is large enough."),
            }
            .to_owned();
            page.fields = match chosen {
                Some(chosen) => vec![choice(items, chosen)],
                None => vec![table(items)],
            };
        }
        let mut page = Self::page(5, tr!("Where should Ristux go?"), "", Vec::new());
        let wanted = Place {
            disk: self.settings.disk.clone(),
            space: self.settings.space.clone(),
        };
        show(&mut page, &self.disks, Some(&wanted));
        let disks = &mut self.disks;
        let direction = ask(&mut self.screen, &mut page, |page, event| match event {
            Event::Tick => {
                let found = computer::disks();
                if places(&found) != places(disks) {
                    let wanted = places(disks).get(page.chosen(0)).cloned();
                    show(page, &found, wanted.as_ref());
                    *disks = found;
                }
            }
            Event::Next if !matches!(page.fields[..], [Field::Choice { .. }]) => {
                page.problem = Some(tr!("Ristux needs a disk.").to_owned());
            }
            _ => {}
        });
        if let Some(place) = self.places().into_iter().nth(page.chosen(0)) {
            (self.settings.disk, self.settings.space) = (place.disk, place.space);
        }
        direction
    }

    fn ask_passphrase(&mut self, direction: Direction) -> Direction {
        if !install::can_encrypt() {
            return direction;
        }
        let old = &self.settings.passphrase;
        let items = vec![
            item(
                tr!("Do not encrypt it"),
                tr!("Who has the disk can read all files."),
            ),
            item(
                tr!("Encrypt it"),
                tr!("Each start asks for the passphrase. If you forget it, all is lost."),
            ),
        ];
        let questions = [
            Field::secret(tr!("Passphrase"), old),
            Field::secret(tr!("Passphrase again"), &self.repeated_passphrase),
        ];
        let mut fields = vec![choice(items, usize::from(!old.is_empty()))];
        if !old.is_empty() {
            fields.extend(questions.clone());
        }
        let text = tr!(
            "This protects your files when somebody takes the computer or the disk. Several \
                    words are better than one."
        );
        let mut page = Self::page(5, tr!("Should the disk be encrypted?"), text, fields);
        let direction = ask(&mut self.screen, &mut page, |page, event| match event {
            Event::Changed(0) => {
                page.fields.truncate(1);
                if page.chosen(0) == 1 {
                    page.fields.extend(questions.clone());
                }
            }
            Event::Next if page.chosen(0) == 1 => {
                let problem = match page.typed(1) {
                    "" => tr!("Type a passphrase, or choose not to encrypt the disk."),
                    typed if typed.chars().count() < 8 => tr!("Use at least 8 characters."),
                    typed if typed != page.typed(2) => tr!("The passphrases are not the same."),
                    _ => return,
                };
                page.problem = Some(problem.to_owned());
            }
            _ => {}
        });
        let is_wanted = page.chosen(0) == 1;
        for (index, place) in [
            (1, &mut self.settings.passphrase),
            (2, &mut self.repeated_passphrase),
        ] {
            place.clear();
            if is_wanted {
                place.push_str(page.typed(index));
            }
        }
        direction
    }

    fn ask_user(&mut self, _: Direction) -> Direction {
        let settings = &self.settings;
        let mut page = Self::page(
            6,
            tr!("Who will use this computer?"),
            tr!("This user can also change the system, with the command sudo."),
            vec![
                Field::text(
                    tr!("Your user name"),
                    &settings.user,
                    tr!("small letters, such as ana"),
                ),
                Field::text(tr!("Name of the computer"), &settings.host, ""),
                Field::secret(tr!("Password"), &settings.password),
                Field::secret(tr!("Password again"), &self.repeated),
            ],
        );
        let direction = ask(&mut self.screen, &mut page, |page, event| {
            if event != Event::Next {
                return;
            }
            let problem = if !install::is_user_name(page.typed(0)) {
                tr!("The user name needs small letters, digits, - or _, and starts with a letter.")
            } else if page.typed(0) == "root" {
                tr!("root is the name of the administrator. Choose another one.")
            } else if !install::is_host_name(page.typed(1)) {
                tr!("The name of the computer needs letters, digits, or hyphens.")
            } else if page.typed(2).is_empty() {
                tr!("Choose a password.")
            } else if page.typed(2) != page.typed(3) {
                tr!("The passwords are not the same.")
            } else {
                return;
            };
            page.problem = Some(problem.to_owned());
        });
        page.typed(0).clone_into(&mut self.settings.user);
        page.typed(1).clone_into(&mut self.settings.host);
        page.typed(2).clone_into(&mut self.settings.password);
        page.typed(3).clone_into(&mut self.repeated);
        direction
    }

    fn ask_start(&mut self, direction: Direction) -> Direction {
        if !has_screen() {
            return direction;
        }
        let items = vec![
            item(tr!("The desktop"), tr!("Windows, a panel, and a mouse.")),
            item(tr!("The terminal"), tr!("Text only, and a little faster.")),
        ];
        let chosen = usize::from(!self.settings.has_desktop);
        let mut page = Self::page(
            6,
            tr!("What should come first?"),
            tr!(
                "Both are always there. Ctrl+Alt+F7 shows the desktop, and Ctrl+Alt+F1 the terminal."
            ),
            vec![choice(items, chosen)],
        );
        let direction = ask(&mut self.screen, &mut page, |_, _| {});
        self.settings.has_desktop = page.chosen(0) == 0;
        direction
    }

    fn confirm(&mut self, _: Direction) -> Direction {
        let settings = &self.settings;
        let disk = self.disks.iter().find(|disk| disk.name == settings.disk);
        let Some(disk) = disk else {
            return Direction::Back;
        };
        let keyboard = find_keyboard(&settings.keyboard);
        let row = |mark, name: &str, detail: &str| Row {
            mark,
            name: name.to_owned(),
            detail: detail.to_owned(),
        };
        let first = match settings.has_desktop {
            true => tr!("The desktop"),
            false => tr!("The terminal"),
        };
        let mut rows = vec![
            row(
                Mark::None,
                tr!("Keyboard"),
                keyboard.map_or("", |keyboard| keyboard.title),
            ),
            row(Mark::None, tr!("Time zone"), &zones::title(&settings.zone)),
            row(Mark::None, tr!("User"), &settings.user),
            row(Mark::None, tr!("Computer"), &settings.host),
            row(Mark::None, tr!("Comes first"), first),
            row(Mark::None, tr!("Disk"), &disk.title()),
        ];
        if !settings.passphrase.is_empty() {
            let detail = tr!("Yes. Do not forget the passphrase.");
            rows.push(row(Mark::None, tr!("Encrypted"), detail));
        }
        let name = disk.name.clone();
        let question = match &settings.space {
            Some(_) => {
                let size = computer::size(disk.free_bytes());
                let kept = match disk.systems.is_empty() {
                    true => tr!("All partitions that are there").to_owned(),
                    false => tr!("{}, and all partitions", disk.systems.join(", ")),
                };
                rows.push(row(Mark::None, tr!("Uses"), &tr!("{} that are free", size)));
                rows.push(row(Mark::Good, tr!("Kept"), &kept));
                tr!("Type {} to install on this disk", name)
            }
            None => {
                let erased = match disk.systems.is_empty() {
                    true => tr!("Everything on {}", name),
                    false => tr!("{}, and all files on {}", disk.systems.join(", "), name),
                };
                rows.push(row(Mark::Warning, tr!("Erased"), &erased));
                tr!("Type {} to erase this disk", name)
            }
        };
        let mut page = Self::page(
            7,
            tr!("Ready to install"),
            tr!("This is the last question. Nothing has been written yet."),
            vec![Field::Table(rows), Field::text(&question, "", "")],
        );
        page.next = tr!("Install").to_owned();
        ask(&mut self.screen, &mut page, |page, event| {
            if event == Event::Next && page.typed(1).trim() != name {
                page.problem = Some(tr!("Type {} to go on, or go back.", name));
            }
        })
    }

    fn run(&mut self, _: Direction) -> Direction {
        let start = Instant::now();
        let screen = &mut self.screen;
        let result = install::install(&self.settings, &mut |what, percent| {
            let passed = start.elapsed();
            let left = match percent {
                5..100 => {
                    let left = passed.as_secs_f64() * (100 - percent) as f64 / percent as f64;
                    about(Duration::from_secs_f64(left))
                }
                _ => String::new(),
            };
            show_progress(screen, 7, tr!("Installing Ristux"), what, percent, &left);
        });
        let mut page = Self::page(7, "", "", Vec::new());
        page.has_back = false;
        match result {
            Ok(has_entry) => {
                page.title = tr!("Ristux is installed").to_owned();
                let user = &self.settings.user;
                page.text = tr!(
                    "Remove the stick or disc, and then restart. Log in as {}.",
                    user
                );
                if self.settings.space.is_some() {
                    page.text += "\n\n";
                    page.text += match has_entry {
                        true => {
                            tr!(
                                "Ristux starts first now. To start another system, choose it in \
                                 the boot menu of the computer, which has a key such as F7, F11, \
                                 or F12."
                            )
                        }
                        false => {
                            tr!("The computer did not accept a new entry in its boot menu. \
                                 Choose the disk there, with a key such as F7, F11, or F12.")
                        }
                    };
                }
                page.next = tr!("Restart").to_owned();
                ask(&mut self.screen, &mut page, |_, _| {});
                leave("reboot");
                Direction::Next
            }
            Err(message) => {
                page.title = tr!("The installation did not work").to_owned();
                let disk = match self.settings.space {
                    Some(_) => tr!("What was on the disk before is still there."),
                    None => tr!("The disk has no system now."),
                };
                let again = tr!("You can try again, also with another disk.");
                page.text = format!("{}\n\n{disk} {again}", tr!("The reason: {}.", message));
                page.next = tr!("Try again").to_owned();
                ask(&mut self.screen, &mut page, |_, _| {});
                Direction::Back
            }
        }
    }
}

/// How long something takes, roughly.
fn about(left: Duration) -> String {
    match left.as_secs() {
        0..10 => tr!("A few seconds left").to_owned(),
        seconds @ 10..60 => tr!("About {} seconds left", seconds.div_ceil(10) * 10),
        60..90 => tr!("About a minute left").to_owned(),
        seconds => tr!("About {} minutes left", (seconds + 30) / 60),
    }
}
