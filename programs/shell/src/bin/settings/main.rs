//! `settings`: changes how the desktop looks and works, and what belongs to the whole computer.
//! What is about one user is a line of `~/.config/ristux/desktop.conf`, which people can edit as
//! well. For the rest, `sudo` runs the same commands that somebody would type.

/// The names of the keyboards that the kernel has.
#[allow(dead_code)]
#[path = "../../../../../userland/src/keyboards.rs"]
mod keyboards;
mod pages;
mod shortcuts;
mod system;

use ristux_language::{LANGUAGES, later, tr, translate};
use std::{os::fd::BorrowedFd, path::Path, time::Duration};

use ristux_shell::{
    complain, start,
    status::{self, Volume},
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column,
    drawing::families::{self, Family},
    field, icon, keys, layers, line, row, run, scroll,
    settings::{
        self, Background, Desktop, Settings, Side, color, color_name,
        panels::{self, Part, SECTIONS},
    },
    slider, space, switch, text,
    theme::{Paint, brightness},
    title,
    window::{Key, Options, Window},
};

use pages::{Computer, Wish};
use shortcuts::Edit;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Page {
    Look,
    Panel,
    Windows,
    Shortcuts,
    Input,
    Keyboard,
    Language,
    Terminal,
    Sound,
    Network,
    Firewall,
    Users,
    Time,
    Updates,
    About,
}

const PAGES: [(Page, &str, &str); 15] = [
    (Page::Look, "palette", later!("Appearance")),
    (Page::Panel, "panel-bottom", later!("Panel and clock")),
    (Page::Windows, "app-window", later!("Windows")),
    (Page::Shortcuts, "command", later!("Shortcuts")),
    (Page::Input, "mouse", later!("Mouse")),
    (Page::Keyboard, "keyboard", later!("Keyboard")),
    (Page::Language, "languages", later!("Language")),
    (Page::Terminal, "square-terminal", later!("Terminal")),
    (Page::Sound, "volume-2", later!("Sound")),
    (Page::Network, "ethernet-port", later!("Network")),
    (Page::Firewall, "shield", later!("Firewall")),
    (Page::Users, "users", later!("Users")),
    (Page::Time, "clock", later!("Date and time")),
    (Page::Updates, "refresh-cw", later!("Updates")),
    (Page::About, "info", later!("About this computer")),
];

/// For `settings PAGE`.
const NAMES: [(&str, Page); 15] = [
    ("appearance", Page::Look),
    ("panel", Page::Panel),
    ("windows", Page::Windows),
    ("shortcuts", Page::Shortcuts),
    ("mouse", Page::Input),
    ("keyboard", Page::Keyboard),
    ("language", Page::Language),
    ("terminal", Page::Terminal),
    ("sound", Page::Sound),
    ("network", Page::Network),
    ("firewall", Page::Firewall),
    ("users", Page::Users),
    ("time", Page::Time),
    ("updates", Page::Updates),
    ("about", Page::About),
];

/// What a panel can have. The room between its two ends is always there.
const PARTS: [(Part, &str); 10] = [
    (Part::Launcher, later!("Launcher")),
    (Part::Programs, later!("Programs")),
    (Part::Title, later!("Title of the window")),
    (Part::Workspaces, later!("Workspaces")),
    (Part::Processor, later!("Load of the processors")),
    (Part::Memory, later!("Used memory")),
    (Part::Network, later!("Network")),
    (Part::Sound, later!("Sound")),
    (Part::Clock, later!("Clock")),
    (Part::Power, later!("Turn off")),
];

const ACCENTS: [u32; 8] = [
    0x4c_8d_ff, 0x8b_6c_ff, 0xe0_5c_a8, 0xe5_55_61, 0xf0_8a_3c, 0xd9_b0_2f, 0x3f_b9_6b, 0x2f_b5_b5,
];

const BACKGROUNDS: [(u32, u32); 8] = [
    (0x2b_3a_55, 0x15_1b_29),
    (0x1f_4e_5f, 0x0b_1d_26),
    (0x4a_2f_6b, 0x17_10_2a),
    (0x6b_2f_45, 0x24_10_1a),
    (0x2f_5d_43, 0x0f_21_18),
    (0x3a_3d_44, 0x14_16_1a),
    (0xb8_cd_e6, 0x7f_9c_c4),
    (0xf0_d9_c0, 0xd8_a7_8c),
];

#[derive(Clone, Debug)]
enum Message {
    Show(Page),
    Set(&'static str, &'static str, String),
    Accent(String),
    Background(u32, u32),
    Picture(String),
    /// Which one the page is about.
    Panel(usize),
    Typed(String),
    Shortcut(shortcuts::Edit),
    UsePicture,
    Level(f32),
    Mute,
    Edit,
    Computer(Wish),
    /// Some time has passed, and what is shown may be old.
    Later,
}

struct Preferences {
    page: Page,
    panel: usize,
    /// The fonts that there are.
    families: Vec<Family>,
    desktop: Desktop,
    /// What the user types, which is only used when it makes sense.
    accent: String,
    picture: String,
    /// What is typed to try the keyboard.
    typed: String,
    shortcuts: shortcuts::Shortcuts,
    volume: Option<Volume>,
    computer: Computer,
    problem: Option<String>,
}

fn yes_or_no(is_on: bool) -> String {
    if is_on { "yes" } else { "no" }.into()
}

/// A line with a name on the left and something to change it on the right.
fn setting(name: &str, comment: &str, control: Element<Message>) -> Element<Message> {
    let mut names = vec![text(name)];
    if !comment.is_empty() {
        names.push(text(comment).text_size(12.0).paint(Paint::Dim).wrapped());
    }
    row([column(names).wide(), control])
        .gap(20)
        .wide()
        .padding(12, 16)
}

fn group(settings: impl IntoIterator<Item = Element<Message>>) -> Element<Message> {
    let mut parts = Vec::new();
    for setting in settings {
        if !parts.is_empty() {
            parts.push(line());
        }
        parts.push(setting);
    }
    column(parts)
        .wide()
        .radius(10)
        .fill(Paint::Raised)
        .border(Paint::Border)
}

/// Some values of which one is used.
fn choices<const N: usize>(all: [(&str, bool, Message); N]) -> Element<Message> {
    let parts = all.map(|(name, is_chosen, message)| {
        let part = row([text(name)])
            .height(Length::Fixed(28))
            .padding(0, 14)
            .radius(6)
            .on_click(message);
        if is_chosen {
            part.fill(Paint::Chosen)
        } else {
            part
        }
    });
    row(parts)
        .padding(3, 3)
        .gap(2)
        .radius(8)
        .fill(Paint::Field)
        .border(Paint::Border)
}

/// Whole numbers between two others.
fn number(
    value: f32,
    (first, last): (f32, f32),
    unit: &str,
    change: impl Fn(f32) -> Message + 'static,
) -> Element<Message> {
    let part = (value - first) / (last - first);
    let slider = slider(part, move |part| {
        change((first + part * (last - first)).round())
    });
    row([
        slider.width(Length::Fixed(180)),
        text(format!("{value:.0} {unit}"))
            .width(Length::Fixed(60))
            .along(Align::End),
    ])
    .gap(8)
}

/// The families that can be chosen. The usual one stands in the file as nothing.
fn fonts(
    families: &[Family],
    chosen: Option<&str>,
    (usual, is_mono): (&str, bool),
    choose: impl Fn(String) -> Message,
) -> Element<Message> {
    let families = families.iter().filter(|it| it.is_mono || !is_mono);
    let is_usual = chosen.is_none();
    group(families.map(|family| {
        let is_it = family.name == usual;
        let is_chosen = chosen == Some(&*family.name) || is_it && is_usual;
        let sign = is_chosen.then(|| icon("check", 18).paint(Paint::Accent));
        let name = if is_it {
            String::new()
        } else {
            family.name.clone()
        };
        row([text(family.name.clone()).wide()].into_iter().chain(sign))
            .wide()
            .padding(10, 16)
            .on_click(choose(name))
    }))
}

impl Preferences {
    fn new(page: Page) -> Self {
        let mut computer = Computer::new();
        computer.show(page);
        let families = families::families(Path::new("/usr/share/fonts"));
        Self {
            page,
            panel: 0,
            families,
            desktop: Desktop::default(),
            accent: String::new(),
            picture: String::new(),
            typed: String::new(),
            shortcuts: shortcuts::Shortcuts::default(),
            volume: Volume::read(),
            computer,
            problem: None,
        }
    }

    fn change(&mut self, change: impl FnOnce(&mut Settings)) {
        let path = settings::path();
        let result = Settings::read(&path).and_then(|mut file| {
            change(&mut file);
            file.save(&path)
        });
        self.problem = result
            .err()
            .map(|error| format!("{}: {error}", path.display()));
    }

    fn look(&self) -> Element<Message> {
        let desktop = &self.desktop;
        let style = |name: &str| Message::Set("appearance", "style", name.into());
        let style = choices([
            (tr!("Dark"), desktop.is_dark, style("dark")),
            (tr!("Light"), !desktop.is_dark, style("light")),
        ]);
        let accents = ACCENTS.map(|accent| {
            let is_chosen = accent == desktop.accent;
            let sign = if brightness(accent) > 0.62 {
                0xff10_1318
            } else {
                0xffff_ffff
            };
            let check = icon("check", 16).paint(Paint::Own(sign));
            row(is_chosen.then_some(check))
                .centered()
                .size(28, 28)
                .radius(14)
                .fill(Paint::Own(0xff00_0000 | accent))
                .on_click(Message::Accent(color_name(accent)))
        });
        let own = field(&*self.accent, "#rrggbb", Message::Accent).width(Length::Fixed(100));
        let accents = column([
            row([text(tr!("Accent color")).wide(), own]).wide(),
            row(accents).gap(10),
        ]);
        let size = number(desktop.text_size, (10.0, 24.0), "px", |size| {
            Message::Set("appearance", "text-size", format!("{size}"))
        });
        let backgrounds = BACKGROUNDS.map(|(top, bottom)| {
            let is_chosen = desktop.background == Background::Colors(top, bottom);
            let half = |color| space().fill_all().fill(Paint::Own(0xff00_0000 | color));
            let border = if is_chosen {
                Paint::Accent
            } else {
                Paint::Border
            };
            column([half(top), half(bottom)])
                .size(56, 40)
                .padding(3, 3)
                .radius(6)
                .border(border)
                .on_click(Message::Background(top, bottom))
        });
        let picture = row([
            field(
                &*self.picture,
                tr!("Path of a PNG or JPEG file"),
                Message::Picture,
            )
            .submit(Message::UsePicture),
            button(tr!("Use"), Message::UsePicture),
        ])
        .gap(8)
        .wide();
        let background = column([text(tr!("Background")), row(backgrounds).gap(8), picture]);
        let minutes = number(desktop.lock_minutes as f32, (0.0, 60.0), "min", |minutes| {
            Message::Set("lock", "minutes", format!("{minutes}"))
        });
        let lock = tr!("When nobody is there, after this time. 0 is for never.");
        column([
            group([
                setting(tr!("Style"), "", style),
                accents.gap(12).wide().padding(12, 16),
                setting(
                    tr!("Size"),
                    tr!("Of text, and of everything around it"),
                    size,
                ),
            ]),
            group([background.gap(12).wide().padding(12, 16)]),
            group([setting(tr!("Lock the screen"), lock, minutes)]),
            setting(
                tr!("Font"),
                tr!("Files in ~/.local/share/fonts are fonts, too"),
                space(),
            ),
            fonts(
                &self.families,
                desktop.font.as_deref(),
                ("Inter", false),
                |name| Message::Set("appearance", "font", name),
            ),
        ])
    }

    fn panel(&self) -> Element<Message> {
        let desktop = &self.desktop;
        let (section, look) = (SECTIONS[self.panel], &desktop.panels[self.panel]);
        let which = choices([0, 1, 2].map(|number| {
            let name = [tr!("First"), tr!("Second"), tr!("Third")][number];
            (name, number == self.panel, Message::Panel(number))
        }));
        let side = |name: &str| Message::Set(section, "side", name.into());
        let is_top = look.side == Side::Top;
        let side = choices([
            (tr!("Top"), is_top, side("top")),
            (tr!("Bottom"), !is_top, side("bottom")),
        ]);
        let height = number(look.height as f32, (24.0, 72.0), "px", move |height| {
            Message::Set(section, "height", format!("{height}"))
        });
        let toggle = |section, name, is_on: bool| {
            switch(is_on, Message::Set(section, name, yes_or_no(!is_on)))
        };
        let parts = PARTS.iter().map(|(part, name)| {
            let parts = panels::names(&look.toggle(*part));
            let is_there = look.parts.contains(part);
            let part = switch(is_there, Message::Set(section, "parts", parts));
            row([text(translate(name)).wide(), part])
                .wide()
                .padding(8, 16)
        });
        column([
            group([
                setting(tr!("Panel"), "", which),
                setting(tr!("Shown"), "", toggle(section, "shown", look.is_shown)),
                setting(tr!("Side of the screen"), "", side),
                setting(tr!("Height"), "", height),
                setting(
                    tr!("Floating"),
                    tr!("It does not touch the edges of the screen"),
                    toggle(section, "floating", look.is_floating),
                ),
            ]),
            group(parts),
            group([
                setting(
                    tr!("Seconds"),
                    "",
                    toggle("clock", "seconds", desktop.has_seconds),
                ),
                setting(
                    tr!("24 hours"),
                    "",
                    toggle("clock", "24-hours", desktop.has_24_hours),
                ),
            ]),
            group([setting(
                tr!("Do not disturb"),
                tr!("Only important messages are shown"),
                toggle("messages", "quiet", desktop.is_quiet),
            )]),
        ])
    }

    fn windows(&self) -> Element<Message> {
        let desktop = &self.desktop;
        let is_on = desktop.is_tiled;
        let tiled = Message::Set("windows", "tiled", yes_or_no(!is_on));
        let gap = number(desktop.gap as f32, (0.0, 64.0), "px", |gap| {
            Message::Set("windows", "gap", format!("{gap}"))
        });
        let count = number(desktop.workspaces as f32, (1.0, 9.0), "", |count| {
            Message::Set("windows", "workspaces", format!("{count}"))
        });
        let help = tr!("New windows share the screen. Super+T changes it for one workspace.");
        column([
            group([
                setting(tr!("Arrange side by side"), help, switch(is_on, tiled)),
                setting(tr!("Space between them"), "", gap),
            ]),
            group([setting(
                tr!("Workspaces"),
                tr!("Each one has its own windows. The panel shows them if there are several."),
                count,
            )]),
        ])
    }

    fn input(&self) -> Element<Message> {
        let is_on = self.desktop.has_natural_scrolling;
        let message = Message::Set("mouse", "natural-scrolling", yes_or_no(!is_on));
        group([setting(
            tr!("Natural scrolling"),
            tr!("The content follows the wheel, as on a phone"),
            switch(is_on, message),
        )])
    }

    fn keyboard(&self) -> Element<Message> {
        let desktop = &self.desktop;
        let console = &self.computer.console_layout;
        let chosen = desktop.keyboard_layout.as_deref().unwrap_or(console);
        let delay = number(
            desktop.repeat_delay as f32,
            (100.0, 1000.0),
            "ms",
            |delay| Message::Set("keyboard", "repeat-delay", format!("{delay}")),
        );
        let rate = number(desktop.repeat_rate as f32, (0.0, 60.0), "/ s", |rate| {
            Message::Set("keyboard", "repeat-rate", format!("{rate}"))
        });
        let comment = tr!(
            "The layout here is only for your desktop. The login and the consoles have one for everybody."
        );
        let is_sticky = desktop.has_sticky_keys;
        let sticky = Message::Set("keyboard", "sticky", yes_or_no(!is_sticky));
        let sticky = setting(
            tr!("Sticky keys"),
            tr!("Shift, Ctrl, and Alt wait for the next key. Pressed twice, they stay."),
            switch(is_sticky, sticky),
        );
        let use_there = Message::Computer(Wish::ConsoleLayout(chosen.into()));
        let is_same = chosen == console;
        let everybody = button(tr!("Use there, too"), use_there).off(is_same);
        column([
            group([
                setting(tr!("Try it here"), "", self.trial()),
                setting(tr!("A key repeats after"), "", delay),
                setting(tr!("How often"), tr!("0 is for never"), rate),
                sticky,
            ]),
            group([setting(tr!("Login and consoles"), comment, everybody)]),
            pages::layouts(chosen),
        ])
    }

    fn language(&self) -> Element<Message> {
        let system = self.computer.system_language;
        let own = self.desktop.language.as_deref();
        let chosen = own.and_then(ristux_language::find).unwrap_or(system);
        let list = group(LANGUAGES.iter().map(|language| {
            let is_chosen = language.code == chosen.code;
            let sign = is_chosen.then(|| icon("check", 18).paint(Paint::Accent));
            row([text(language.name).wide()].into_iter().chain(sign))
                .wide()
                .padding(10, 16)
                .on_click(Message::Set("language", "name", language.code.into()))
        }));
        let use_there = Message::Computer(Wish::SystemLanguage(chosen.locale));
        let everybody = button(tr!("Use there, too"), use_there).off(chosen.code == system.code);
        let own = tr!("Of your desktop. Programs use it when they start again.");
        let others = tr!("The login, and users who have not chosen one");
        column([
            group([setting(tr!("Language"), own, space())]),
            list,
            group([setting(tr!("Everybody"), others, everybody)]),
        ])
    }

    /// A field that keeps nothing.
    fn trial(&self) -> Element<Message> {
        field(&*self.typed, tr!("Type something"), Message::Typed).width(Length::Fixed(240))
    }

    fn terminal(&self) -> Element<Message> {
        let size = number(self.desktop.terminal_text_size, (9.0, 32.0), "px", |size| {
            Message::Set("terminal", "text-size", format!("{size}"))
        });
        column([
            group([setting(
                tr!("Size of the text"),
                tr!("Ctrl and + or - change it in one window"),
                size,
            )]),
            setting(
                tr!("Font"),
                tr!("Files in ~/.local/share/fonts are fonts, too"),
                space(),
            ),
            fonts(
                &self.families,
                self.desktop.terminal_font.as_deref(),
                ("JetBrains Mono", true),
                |name| Message::Set("terminal", "font", name),
            ),
        ])
    }

    fn sound(&self) -> Element<Message> {
        let Some(volume) = self.volume else {
            let comment = tr!("There is none, or your account is not in the group `audio`");
            return group([setting(tr!("No sound card"), comment, space())]);
        };
        let level = row([
            slider(volume.level, Message::Level)
                .width(Length::Fixed(180))
                .off(volume.is_muted),
            text(format!("{:.0} %", volume.level * 100.0))
                .width(Length::Fixed(48))
                .along(Align::End),
        ]);
        group([
            setting(tr!("Sound"), "", switch(!volume.is_muted, Message::Mute)),
            setting(tr!("Volume"), "", level.gap(8)),
        ])
    }

    fn about(&self) -> Element<Message> {
        group(status::facts().into_iter().map(|(name, value)| {
            let value = text(value).paint(Paint::Dim).wrapped().along(Align::End);
            row([text(name).width(Length::Fixed(110)), value.wide()])
                .gap(16)
                .wide()
                .padding(12, 16)
        }))
    }
}

impl Program for Preferences {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let pages = PAGES.map(|(page, picture, name)| {
            let entry = row([icon(picture, 18), text(translate(name)).wide()])
                .gap(12)
                .wide()
                .height(Length::Fixed(38))
                .padding(0, 12)
                .radius(8)
                .on_click(Message::Show(page));
            if page == self.page {
                entry.fill(Paint::Chosen)
            } else {
                entry
            }
        });
        let edit = row([icon("file-text", 18), text(tr!("Edit as text")).wide()])
            .gap(12)
            .wide()
            .height(Length::Fixed(38))
            .padding(0, 12)
            .radius(8)
            .on_click(Message::Edit);
        let side = column(
            pages
                .into_iter()
                .chain([space().height(Length::Fill), edit]),
        )
        .gap(2)
        .width(Length::Fixed(210))
        .height(Length::Fill)
        .padding(12, 10);
        let content = match self.page {
            Page::Look => self.look(),
            Page::Panel => self.panel(),
            Page::Windows => self.windows(),
            Page::Shortcuts => self.shortcuts.view(&self.desktop),
            Page::Input => self.input(),
            Page::Keyboard => self.keyboard(),
            Page::Language => self.language(),
            Page::Terminal => self.terminal(),
            Page::Sound => self.sound(),
            Page::About => self.about(),
            page => self.computer.view(page),
        };
        let mut problems: Vec<String> = self.problem.iter().cloned().collect();
        problems.extend(
            self.desktop
                .problems
                .iter()
                .map(|problem| tr!("Line {} of the settings: {}", problem.line, problem.text)),
        );
        let problems = problems.into_iter().map(|problem| {
            row([
                icon("triangle-alert", 18).paint(Paint::Danger),
                text(problem).wrapped().wide(),
            ])
            .gap(12)
            .wide()
            .padding(10, 14)
            .radius(10)
            .border(Paint::Danger)
        });
        let name = PAGES.iter().find(|(page, ..)| *page == self.page);
        let name = title(name.map_or("", |(_, _, name)| translate(name))).text_size(20.0);
        let all = [name].into_iter().chain(problems).chain([content.gap(16)]);
        let content = column(all).gap(16).wide().padding(20, 24);
        let all = row([
            scroll(side).width(Length::Fixed(210)),
            space()
                .width(Length::Fixed(1))
                .height(Length::Fill)
                .fill(Paint::Border),
            scroll(content),
        ])
        .fill_all();
        let question = self.computer.question().map(|question| {
            let shade = space().fill_all().fill(Paint::Own(0x6000_0000));
            [
                shade.quiet().on_press(|_, _| Message::Computer(Wish::News)),
                question,
            ]
        });
        layers([all].into_iter().chain(question.into_iter().flatten()))
            .fill_all()
            .along(Align::Middle)
            .across(Align::Middle)
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Message> {
        if !self.computer.has_question() {
            return None;
        }
        match key.code {
            keys::ESCAPE => Some(Message::Computer(Wish::Cancel)),
            keys::ENTER | keys::KEYPAD_ENTER if !is_typing && !key.is_repeated => {
                Some(Message::Computer(Wish::Confirm))
            }
            _ => None,
        }
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let bell = self.computer.file();
        bell.into_iter()
            .map(|bell| (bell, Message::Computer(Wish::News)))
            .collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        // Cables are plugged in, and the time goes on.
        matches!(self.page, Page::Network | Page::Time)
            .then_some((Duration::from_secs(3), Message::Later))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Show(page) => {
                self.page = page;
                self.volume = Volume::read();
                self.computer.show(page);
            }
            Message::Set(section, name, value) => {
                self.change(|file| file.set(section, name, &value));
            }
            Message::Accent(text) => {
                self.accent = text;
                if let Some(accent) = color(&self.accent) {
                    self.change(|file| file.set("appearance", "accent", &color_name(accent)));
                }
            }
            Message::Background(top, bottom) => self.change(|file| {
                file.remove("background", "picture");
                let colors = format!("{}, {}", color_name(top), color_name(bottom));
                file.set("background", "colors", &colors);
            }),
            Message::Shortcut(edit) => {
                let is_typing = matches!(edit, Edit::Keys(_) | Edit::Does(_));
                let mut shortcuts = std::mem::take(&mut self.shortcuts);
                if is_typing {
                    shortcuts.update(edit, &mut Settings::default());
                } else {
                    self.change(|file| shortcuts.update(edit, file));
                }
                self.shortcuts = shortcuts;
            }
            Message::Panel(number) => self.panel = number,
            Message::Typed(text) => self.typed = text,
            Message::Computer(wish) => self.computer.update(wish, self.page),
            Message::Later => {
                if !self.computer.has_question() {
                    self.computer.read(self.page);
                }
            }
            Message::Picture(path) => self.picture = path,
            Message::UsePicture => {
                let path = self.picture.trim().to_string();
                self.change(|file| match &*path {
                    "" => file.remove("background", "picture"),
                    path => file.set("background", "picture", path),
                });
            }
            Message::Level(level) => self.set_volume(|volume| volume.level = level),
            Message::Mute => self.set_volume(|volume| volume.is_muted ^= true),
            Message::Edit => {
                // It may not be there yet, and an editor needs its directory.
                self.change(|file| {
                    if file.to_string().is_empty() {
                        *file = Settings::parse(settings::TEMPLATE);
                    }
                });
                let path = settings::path().to_string_lossy().into_owned();
                let words = [
                    "/bin/terminal",
                    "-t",
                    tr!("Settings"),
                    "-e",
                    "/bin/edit",
                    &path,
                ];
                if let Err(error) = start::start(&words.map(String::from), None) {
                    self.problem = Some(error.to_string());
                }
            }
        }
    }

    fn settings(&mut self, desktop: &Desktop, _: &mut Window) {
        self.desktop = desktop.clone();
        self.accent = color_name(desktop.accent);
        if let Background::Picture(path) = &desktop.background {
            self.picture = path.to_string_lossy().into_owned();
        }
    }
}

impl Preferences {
    fn set_volume(&mut self, change: impl Fn(&mut Volume)) {
        if let Some(volume) = &mut self.volume {
            change(volume);
            volume.set();
        }
    }
}

fn main() {
    let name = std::env::args().nth(1);
    let page = NAMES.iter().find(|(it, _)| Some(*it) == name.as_deref());
    if name.is_some() && page.is_none() {
        let names = NAMES.map(|(name, _)| name).join(", ");
        eprintln!("usage: settings [PAGE]\nThe pages are {names}.");
        std::process::exit(2);
    }
    let page = page.map_or(Page::Look, |(_, page)| *page);
    let result = run(Preferences::new(page), |desktop| {
        let px = |length| ristux_toolkit::pixels(desktop, length);
        Window::new(&Options {
            title: tr!("Settings"),
            name: "settings",
            size: (px(820), px(600)),
            smallest: (px(560), px(320)),
        })
    });
    if let Err(error) = result {
        complain("settings", &error);
        std::process::exit(1);
    }
}
