//! `settings`: changes how the desktop looks and works, and what belongs to the whole computer.
//! What is about one user is a line of `~/.config/ristux/desktop.conf`, which people can edit as
//! well. For the rest, `sudo` runs the same commands that somebody would type.

/// The names of the keyboards that the kernel has.
#[allow(dead_code)]
#[path = "../../../../../userland/src/keyboards.rs"]
mod keyboards;
mod pages;
mod shortcuts;
mod sizes;
mod system;
mod wifi;

use ristux_language::{LANGUAGES, later, tr, translate};
use std::{
    os::fd::BorrowedFd,
    path::Path,
    rc::Rc,
    time::Duration,
};

use ristux_shell::{
    asking::Answer,
    choosing::{Chooser, What},
    complain,
    parts::{choices, entry, fact, group, problem, setting, split},
    start,
    status::{self, Output, Volume},
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column,
    drawing::{
        families::{self, Family},
        logo,
        paint::Picture,
    },
    field, icon, picture, row, run, scroll,
    settings::{
        self, Background, Desktop, Settings, Side, color, color_name,
        identity,
        panels::{self, Part, SECTIONS},
    },
    slider, space, switch, text,
    theme::{Paint, sign_on},
    title,
    window::{Key, Options, Window},
};

use pages::{Computer, Wish};
use shortcuts::Edit;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Page {
    Look,
    Screen,
    Panel,
    Windows,
    Shortcuts,
    Input,
    Keyboard,
    Language,
    Terminal,
    Sound,
    Network,
    Wifi,
    Firewall,
    Users,
    Time,
    Updates,
    About,
}

const PAGES: [(Page, &str, &str); 17] = [
    (Page::Look, "palette", later!("Appearance")),
    (Page::Screen, "monitor", later!("Screen")),
    (Page::Panel, "panel-bottom", later!("Panel and clock")),
    (Page::Windows, "app-window", later!("Windows")),
    (Page::Shortcuts, "command", later!("Shortcuts")),
    (Page::Input, "mouse", later!("Mouse")),
    (Page::Keyboard, "keyboard", later!("Keyboard")),
    (Page::Language, "languages", later!("Language")),
    (Page::Terminal, "square-terminal", later!("Terminal")),
    (Page::Sound, "volume-2", later!("Sound")),
    (Page::Network, "ethernet-port", later!("Network")),
    (Page::Wifi, "wifi", later!("Wi-Fi")),
    (Page::Firewall, "shield", later!("Firewall")),
    (Page::Users, "users", later!("Users")),
    (Page::Time, "clock", later!("Date and time")),
    (Page::Updates, "refresh-cw", later!("Updates")),
    (Page::About, "info", later!("About this computer")),
];

/// For `settings PAGE`.
const NAMES: [(&str, Page); 17] = [
    ("appearance", Page::Look),
    ("screen", Page::Screen),
    ("panel", Page::Panel),
    ("windows", Page::Windows),
    ("shortcuts", Page::Shortcuts),
    ("mouse", Page::Input),
    ("keyboard", Page::Keyboard),
    ("language", Page::Language),
    ("terminal", Page::Terminal),
    ("sound", Page::Sound),
    ("network", Page::Network),
    ("wifi", Page::Wifi),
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

const ACCENTS: [u32; 9] = [
    identity::EMBER,
    identity::PATINA,
    0x4c_8d_ff,
    0x8b_6c_ff,
    0xe0_5c_a8,
    0xe5_55_61,
    0xd9_b0_2f,
    0x3f_b9_6b,
    0x2f_b5_b5,
];

const BACKGROUNDS: [(u32, u32); 9] = [
    (identity::VERDIGRIS, identity::DEEP),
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
    /// Opens the window with files, and takes what was chosen there.
    ChoosePicture,
    Chosen,
    Level(f32),
    Mute,
    Edit,
    Computer(Wish),
    Wifi(wifi::Wish),
    Size(sizes::Change),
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
    /// While the user chooses a picture.
    chooser: Option<Chooser>,
    /// What is typed to try the keyboard.
    typed: String,
    shortcuts: shortcuts::Shortcuts,
    volume: Option<Volume>,
    outputs: Vec<Output>,
    computer: Computer,
    sizes: sizes::Sizes,
    wifi: wifi::Wifi,
    /// Of the system, for the page about the computer.
    logo: Rc<Picture>,
    problem: Option<String>,
}

fn yes_or_no(is_on: bool) -> String {
    if is_on { "yes" } else { "no" }.into()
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
        let mut wifi = wifi::Wifi::new();
        if page == Page::Wifi {
            wifi.show();
        }
        let families = families::families(Path::new("/usr/share/fonts"));
        Self {
            page,
            panel: 0,
            families,
            desktop: Desktop::default(),
            accent: String::new(),
            picture: String::new(),
            chooser: None,
            typed: String::new(),
            shortcuts: shortcuts::Shortcuts::default(),
            volume: Volume::read(),
            outputs: Output::all(),
            computer,
            sizes: sizes::Sizes::default(),
            wifi,
            logo: Rc::new(logo::tile(72)),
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
            let check = icon("check", 16).paint(Paint::Own(sign_on(accent)));
            row(is_chosen.then_some(check))
                .centered()
                .size(28, 28)
                .radius(14)
                .fill(Paint::Own(0xff00_0000 | accent))
                .label(color_name(accent))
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
                .label(format!("{}, {}", color_name(top), color_name(bottom)))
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
            button(tr!("Choose…"), Message::ChoosePicture).off(self.chooser.is_some()),
        ])
        .gap(8)
        .wide();
        let has_lights = desktop.has_lights;
        let lights = Message::Set("background", "lights", yes_or_no(!has_lights));
        let is_picture = matches!(desktop.background, Background::Picture(_));
        let lights = row([
            text(tr!("Soft lights")).wide().paint(Paint::Dim),
            switch(has_lights, lights),
        ]);
        let has_signs = desktop.has_signs;
        let signs = Message::Set("background", "signs", yes_or_no(!has_signs));
        let signs = row([
            text(tr!("Signs from the logo")).wide().paint(Paint::Dim),
            switch(has_signs, signs),
        ]);
        let extras = [lights.wide(), signs.wide()];
        let extras = extras.into_iter().filter(|_| !is_picture);
        let parts = [text(tr!("Background")), row(backgrounds).gap(8)];
        let background = column(parts.into_iter().chain(extras).chain([picture]));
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
                setting(tr!("Date"), "", toggle("clock", "date", desktop.has_date)),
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
        let toggle = |name, is_on: bool| {
            switch(is_on, Message::Set("windows", name, yes_or_no(!is_on)))
        };
        let set = |name, value: &str| Message::Set("windows", name, value.into());
        let rounding = number(desktop.rounding as f32, (0.0, 24.0), "px", |rounding| {
            Message::Set("windows", "rounding", format!("{rounding}"))
        });
        let is_left = desktop.has_buttons_left;
        let buttons = choices([
            (tr!("Left"), is_left, set("buttons", "left")),
            (tr!("Right"), !is_left, set("buttons", "right")),
        ]);
        let follows = desktop.focus_follows_pointer;
        let focus = choices([
            (tr!("Click"), !follows, set("focus", "click")),
            (tr!("Pointer"), follows, set("focus", "pointer")),
        ]);
        let help = tr!("New windows share the screen. Super+T changes it for one workspace.");
        column([
            group([
                setting(tr!("Shadows"), "", toggle("shadows", desktop.has_shadows)),
                setting(tr!("Round corners"), "", rounding),
                setting(tr!("Buttons in the title"), "", buttons),
                setting(
                    tr!("What chooses a window"),
                    tr!("With the pointer, the window below it gets the keys without a click."),
                    focus,
                ),
            ]),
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
        let desktop = &self.desktop;
        let speed = number(desktop.pointer_speed as f32, (20.0, 300.0), "%", |speed| {
            Message::Set("mouse", "speed", format!("{speed}"))
        });
        let size = number(desktop.pointer_size as f32, (100.0, 400.0), "%", |size| {
            Message::Set("mouse", "pointer-size", format!("{size}"))
        });
        let is_left = desktop.is_left_handed;
        let left_handed = Message::Set("mouse", "left-handed", yes_or_no(!is_left));
        group([
            setting(tr!("Speed of the pointer"), "", speed),
            setting(tr!("Size of the pointer"), "", size),
            setting(
                tr!("Natural scrolling"),
                tr!("The content follows the wheel, as on a phone"),
                switch(is_on, message),
            ),
            setting(
                tr!("Left-handed"),
                tr!("The left and the right button change places"),
                switch(is_left, left_handed),
            ),
        ])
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
        let volume = group([
            setting(tr!("Sound"), "", switch(!volume.is_muted, Message::Mute)),
            setting(tr!("Volume"), "", level.gap(8)),
        ]);
        if self.outputs.len() < 2 {
            return volume;
        }
        let chosen = self.desktop.sound_output.as_deref();
        let entry = |name: &str, value: &str, is_chosen: bool| {
            let sign = is_chosen.then(|| icon("check", 18).paint(Paint::Accent));
            row([text(name).wide()].into_iter().chain(sign))
                .wide()
                .padding(10, 16)
                .on_click(Message::Set("sound", "output", value.into()))
        };
        let automatic = entry(tr!("Automatic"), "", chosen.is_none());
        let outputs = self.outputs.iter();
        let outputs = outputs.map(|it| entry(&it.name, &it.name, chosen == Some(&*it.name)));
        let outputs = group([automatic].into_iter().chain(outputs));
        column([volume, title(tr!("Played by")), outputs]).gap(16)
    }

    fn about(&self) -> Element<Message> {
        let about = tr!("A system for people and their agents");
        let name = column([
            title("Ristux").text_size(26.0),
            text(about).paint(Paint::Dim),
        ]);
        let head = row([picture(Rc::clone(&self.logo)), name.gap(4)]).gap(18);
        let facts = status::facts().into_iter();
        let facts = group(facts.map(|(name, value)| fact(name, value)));
        column([head.padding(8, 8), facts]).gap(16).wide()
    }
}

impl Program for Preferences {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let has_radio = ristux_wifi::ask::is_there();
        // Most computers with a cable have no radio.
        let is_there = |page| page != Page::Wifi || has_radio || self.page == page;
        let pages = PAGES.into_iter().filter(|(page, ..)| is_there(*page));
        let pages = pages.map(|(page, picture, name)| {
            entry(picture, translate(name), page == self.page, Message::Show(page))
        });
        let edit = entry("file-text", tr!("Edit as text"), false, Message::Edit);
        let side = pages.chain([space().height(Length::Fill), edit]);
        let content = match self.page {
            Page::Look => self.look(),
            Page::Screen => column(self.sizes.view()),
            Page::Panel => self.panel(),
            Page::Windows => self.windows(),
            Page::Shortcuts => self.shortcuts.view(&self.desktop),
            Page::Input => self.input(),
            Page::Keyboard => self.keyboard(),
            Page::Language => self.language(),
            Page::Terminal => self.terminal(),
            Page::Sound => self.sound(),
            Page::About => self.about(),
            Page::Wifi => self.wifi.view(),
            page => self.computer.view(page),
        };
        let mut problems: Vec<String> = self.problem.iter().cloned().collect();
        problems.extend(
            self.desktop
                .problems
                .iter()
                .map(|problem| tr!("Line {} of the settings: {}", problem.line, problem.text)),
        );
        let problems = problems.into_iter().map(problem);
        let name = PAGES.iter().find(|(page, ..)| *page == self.page);
        let name = title(name.map_or("", |(_, _, name)| translate(name))).text_size(20.0);
        let all = [name].into_iter().chain(problems).chain([content.gap(16)]);
        let content = column(all).gap(16).wide().padding(20, 24);
        self.computer.over(split(side, scroll(content)))
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Message> {
        self.computer.key(key, is_typing)
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let bell = self.computer.file().into_iter();
        let output = self.chooser.iter().filter_map(Chooser::file);
        let wifi = self.wifi.files().into_iter();
        bell.map(|bell| (bell, Message::Computer(Wish::Answer(Answer::News))))
            .chain(output.map(|it| (it, Message::Chosen)))
            .chain(wifi.map(|it| (it, Message::Wifi(wifi::Wish::News))))
            .collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        // The time to answer goes on, also on another page.
        if self.sizes.has_trial() || self.page == Page::Screen {
            return Some((Duration::from_millis(500), Message::Later));
        }
        // Cables are plugged in, and the time goes on.
        matches!(self.page, Page::Network | Page::Wifi | Page::Time)
            .then_some((Duration::from_secs(3), Message::Later))
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        self.sizes.look(window);
        match message {
            Message::Show(page) => {
                self.page = page;
                self.volume = Volume::read();
                self.outputs = Output::all();
                self.computer.show(page);
                if page == Page::Wifi {
                    self.wifi.show();
                }
            }
            Message::Wifi(wish) => self.wifi.update(wish),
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
            Message::Size(change) => {
                let mut sizes = std::mem::take(&mut self.sizes);
                self.change(|file| sizes.update(change, file));
                self.sizes = sizes;
            }
            Message::Later => {
                if self.sizes.is_late() {
                    self.update(Message::Size(sizes::Change::Back), window);
                }
                if self.page == Page::Wifi {
                    self.wifi.read();
                } else if !self.computer.has_question() {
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
            Message::ChoosePicture => {
                match Chooser::new(What::Open, tr!("Background"), None) {
                    Ok(chooser) => self.chooser = Some(chooser),
                    Err(error) => self.problem = Some(error.to_string()),
                }
            }
            Message::Chosen => {
                let chosen = self.chooser.take().map(Chooser::finish).unwrap_or_default();
                if let Some(path) = chosen.first() {
                    self.picture = path.to_string_lossy().into_owned();
                    let path = self.picture.clone();
                    self.change(|file| file.set("background", "picture", &path));
                }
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

    fn settings(&mut self, desktop: &Desktop, window: &mut Window) {
        self.sizes.look(window);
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
            size: (px(860), px(684)),
            smallest: (px(560), px(320)),
        })
    });
    if let Err(error) = result {
        complain("settings", &error);
        std::process::exit(1);
    }
}
