//! `settings`: changes how the desktop looks and works, and what belongs to the whole computer.
//! What is about one user is a line of `~/.config/ristux/desktop.conf`, which people can edit as
//! well. For the rest, `sudo` runs the same commands that somebody would type.

/// The names of the keyboards that the kernel has.
#[allow(dead_code)]
#[path = "../../../../../userland/src/keyboards.rs"]
mod keyboards;
mod pages;
mod system;

use ristux_language::{LANGUAGES, later, tr, translate};
use std::{os::fd::BorrowedFd, time::Duration};

use ristux_shell::{
    complain, start,
    status::{self, Volume},
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, field, icon, keys, layers, line, row, run,
    scroll,
    settings::{self, Background, Desktop, Settings, Side, color, color_name},
    slider, space, switch, text,
    theme::{Paint, brightness},
    title,
    window::{Key, Options, Window},
};

use pages::{Computer, Wish};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Page {
    Look,
    Panel,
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

const PAGES: [(Page, &str, &str); 13] = [
    (Page::Look, "palette", later!("Appearance")),
    (Page::Panel, "panel-bottom", later!("Panel and clock")),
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
    Typed(String),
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
    desktop: Desktop,
    /// What the user types, which is only used when it makes sense.
    accent: String,
    picture: String,
    /// What is typed to try the keyboard.
    typed: String,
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

impl Preferences {
    fn new() -> Self {
        Self {
            page: Page::Look,
            desktop: Desktop::default(),
            accent: String::new(),
            picture: String::new(),
            typed: String::new(),
            volume: Volume::read(),
            computer: Computer::new(),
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
        ])
    }

    fn panel(&self) -> Element<Message> {
        let desktop = &self.desktop;
        let side = |name: &str| Message::Set("panel", "side", name.into());
        let is_top = desktop.panel_side == Side::Top;
        let side = choices([
            (tr!("Top"), is_top, side("top")),
            (tr!("Bottom"), !is_top, side("bottom")),
        ]);
        let height = number(desktop.panel_height as f32, (28.0, 72.0), "px", |height| {
            Message::Set("panel", "height", format!("{height}"))
        });
        let toggle = |section, name, is_on: bool| {
            switch(is_on, Message::Set(section, name, yes_or_no(!is_on)))
        };
        column([
            group([
                setting(tr!("Side of the screen"), "", side),
                setting(tr!("Height"), "", height),
                setting(
                    tr!("Floating"),
                    tr!("It does not touch the edges of the screen"),
                    toggle("panel", "floating", desktop.is_panel_floating),
                ),
            ]),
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
        let use_there = Message::Computer(Wish::ConsoleLayout(chosen.into()));
        let is_same = chosen == console;
        let everybody = button(tr!("Use there, too"), use_there).off(is_same);
        column([
            group([
                setting(tr!("Try it here"), "", self.trial()),
                setting(tr!("A key repeats after"), "", delay),
                setting(tr!("How often"), tr!("0 is for never"), rate),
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
        group([setting(
            tr!("Size of the text"),
            tr!("Ctrl and + or - change it in one window"),
            size,
        )])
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
    let result = run(Preferences::new(), |desktop| {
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
