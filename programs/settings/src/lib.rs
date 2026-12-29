//! What the user wants, from `~/.config/ristux/desktop.conf`.
//!
//! Every program of the desktop reads the same file, and hears when it changes. A value that makes
//! no sense is as if it were not there, and `Desktop::problems` says so.

mod file;
pub mod identity;
pub mod panels;
pub mod shortcuts;
mod watch;

use std::path::{Path, PathBuf};

pub use file::{Problem, Settings, directory};
pub use watch::Watcher;

use panels::{Panel, Part, SECTIONS};
use shortcuts::{Action, Combination, MOST_WORKSPACES, Shortcuts};

/// All there is, for people who write the file themselves. Everything is as it is without the file.
pub const TEMPLATE: &str = "\
# The settings of the desktop. They apply when this file is saved.
# Take the hash away in front of what should be different.

[appearance]
# style = dark            # or light
# accent = \"#f26b3a\"
# text-size = 14          # everything grows with it
# font = Inter            # see the settings program for others

[background]
# colors = \"#1c4643, #0b1416\"
# lights = yes            # soft ones over these colors, one of them in the accent color
# signs = yes             # large and faint ones, from the logo
# picture = /home/me/picture.png

[screen]
# size = 1920x1080@60    # one that the settings program offers; without it, that of the start

[panel]
# side = bottom           # or top
# height = 44
# floating = no
# programs = \"org.mozilla.firefox-esr, terminal, files, settings\"
# parts = \"launcher, programs, space, workspaces, network, sound, clock, power\"

[panel 2]
# shown = no              # and [panel 3], both with the same values as the first
# parts = \"title, space, processor, memory, clock\"

[clock]
# seconds = no
# 24-hours = yes
# date = yes

[mouse]
# natural-scrolling = no
# speed = 100             # per cent
# left-handed = no        # the left and the right button change places
# pointer-size = 100      # per cent, up to 400

[language]
# name = es               # or de, en, fr; without it, that of the system

[keyboard]
# layout = es             # as in `loadkeys`; without it, that of the consoles
# repeat-delay = 400      # milliseconds until a key repeats
# repeat-rate = 30        # how often in a second, or 0 for never
# sticky = no             # Shift, Ctrl, and Alt stay for the next key

[windows]
# tiled = no              # or yes: they share the screen, until Super+T
# gap = 8                 # between those that share it
# workspaces = 4          # up to 9
# shadows = yes
# rounding = 10           # of the corners, or 0
# buttons = right         # or left: where those in the title are
# focus = click           # or pointer: the window below it gets the keys

[shortcuts]
# super+e = \"run files\"  # or any other command
# super+q = none          # programs get these keys
#   close, next-window, left, right, up, down, tile, larger, smaller, zoom-in, zoom-out,
#   lock, log-out, terminal, screenshot, screenshot-all, screenshot-window, workspace-1, move-to-1,
#   previous-workspace, next-workspace, move-to-previous, move-to-next

[terminal]
# text-size = 15
# font = \"JetBrains Mono\"

[messages]
# quiet = no              # or only important ones

[lock]
# minutes = 15            # without anybody there, or 0 for never

[sound]
# output = \"HDMI\"         # the card for everything, as in `aplay -l`, instead of the best
";

/// For all users, below what each of them wants.
const SYSTEM: &str = "/etc/ristux/desktop.conf";

/// The settings of the desktop.
pub fn path() -> PathBuf {
    directory().join("desktop.conf")
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Side {
    #[default]
    Bottom,
    Top,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Background {
    /// From this color at the top to that one at the bottom.
    Colors(u32, u32),
    Picture(PathBuf),
}

/// In pixels, and how many pictures in a second.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenSize {
    pub width: i32,
    pub height: i32,
    pub rate: i32,
}

impl ScreenSize {
    /// `1920x1080@60`, or without the rate, which is 60 then.
    pub fn parse(text: &str) -> Option<Self> {
        let (size, rate) = text.split_once('@').unwrap_or((text, "60"));
        let (width, height) = size.split_once('x')?;
        Some(Self {
            width: between(width, 320, 16384)?,
            height: between(height, 200, 16384)?,
            rate: between(rate, 1, 1000)?,
        })
    }
}

impl std::fmt::Display for ScreenSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}@{}", self.width, self.height, self.rate)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Desktop {
    pub is_dark: bool,
    /// For what is chosen or important, as red, green, and blue.
    pub accent: u32,
    pub text_size: f32,
    /// The names of families. Without one, the desktop has its own.
    pub font: Option<String>,
    pub terminal_font: Option<String>,
    pub background: Background,
    /// Without one, the screen has the size with which the computer has started.
    pub screen: Option<ScreenSize>,
    /// One that the user has not seen yet. The desktop goes back from it after some time.
    pub screen_trial: Option<ScreenSize>,
    /// Soft lights over the colors of the background.
    pub has_lights: bool,
    /// Large and faint signs from the logo over the colors of the background.
    pub has_signs: bool,
    /// The middle button of the mouse and the wheel stay as they are, and content follows the wheel.
    pub has_natural_scrolling: bool,
    /// How far the pointer goes, in per cent of how far the mouse says.
    pub pointer_speed: i32,
    pub is_left_handed: bool,
    /// In per cent.
    pub pointer_size: i32,
    /// Two letters. Without them, the desktop has the language of the system.
    pub language: Option<String>,
    /// A name for `loadkeys`. Without one, the desktop has the layout of the consoles.
    pub keyboard_layout: Option<String>,
    /// How many milliseconds a key is held before it repeats.
    pub repeat_delay: i32,
    /// How often it repeats in a second, or 0 for never.
    pub repeat_rate: i32,
    /// Shift and the like count for the next key when they are pressed alone.
    pub has_sticky_keys: bool,
    pub is_tiled: bool,
    /// Between windows that arrange themselves.
    pub gap: i32,
    pub workspaces: usize,
    pub has_shadows: bool,
    /// The radius of the corners of windows.
    pub rounding: i32,
    /// Where the buttons in titles are.
    pub has_buttons_left: bool,
    /// The window below the pointer gets the keys, without a click.
    pub focus_follows_pointer: bool,
    pub shortcuts: Shortcuts,
    pub panels: [Panel; SECTIONS.len()],
    pub has_seconds: bool,
    pub has_24_hours: bool,
    pub has_date: bool,
    pub terminal_text_size: f32,
    /// Only important messages are shown.
    pub is_quiet: bool,
    /// How long nobody does anything before the screen locks, or 0.
    pub lock_minutes: u32,
    /// The name of the sound card for everything, or none for the best.
    pub sound_output: Option<String>,
    pub problems: Vec<Problem>,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            is_dark: true,
            accent: identity::EMBER,
            text_size: 14.0,
            font: None,
            terminal_font: None,
            background: Background::Colors(identity::VERDIGRIS, identity::DEEP),
            screen: None,
            screen_trial: None,
            has_lights: true,
            has_signs: true,
            has_natural_scrolling: false,
            pointer_speed: 100,
            is_left_handed: false,
            pointer_size: 100,
            language: None,
            keyboard_layout: None,
            repeat_delay: 400,
            repeat_rate: 30,
            has_sticky_keys: false,
            is_tiled: false,
            gap: 8,
            workspaces: 4,
            has_shadows: true,
            rounding: 10,
            has_buttons_left: false,
            focus_follows_pointer: false,
            shortcuts: shortcuts::usual(),
            panels: std::array::from_fn(Panel::usual),
            has_seconds: false,
            has_24_hours: true,
            has_date: true,
            terminal_text_size: 15.0,
            is_quiet: false,
            lock_minutes: 15,
            sound_output: None,
            problems: Vec::new(),
        }
    }
}

/// `#rrggbb`, as red, green, and blue.
pub fn color(text: &str) -> Option<u32> {
    let digits = text.strip_prefix('#')?;
    let is_hexadecimal = digits.bytes().all(|digit| digit.is_ascii_hexdigit());
    (digits.len() == 6 && is_hexadecimal)
        .then(|| u32::from_str_radix(digits, 16).ok())
        .flatten()
}

pub fn color_name(color: u32) -> String {
    format!("#{color:06x}")
}

pub fn list(text: &str) -> Vec<String> {
    let parts = text.split([',', ' ']).filter(|part| !part.is_empty());
    parts.map(String::from).collect()
}

/// Puts a value where it belongs if it makes sense.
fn put<T>(place: &mut T, value: Option<T>) -> bool {
    match value {
        Some(value) => {
            *place = value;
            true
        }
        None => false,
    }
}

fn is_on(text: &str) -> Option<bool> {
    match text {
        "yes" | "true" | "on" => Some(true),
        "no" | "false" | "off" => Some(false),
        _ => None,
    }
}

/// Whether it is the second one.
fn one_of(text: &str, first: &str, second: &str) -> Option<bool> {
    (text == first || text == second).then(|| text == second)
}

fn between<T: std::str::FromStr + PartialOrd>(text: &str, first: T, last: T) -> Option<T> {
    let number = text.parse().ok();
    number.filter(|number| *number >= first && *number <= last)
}

impl Desktop {
    pub fn read() -> Self {
        Self::read_from(&[Path::new(SYSTEM), &path()])
    }

    pub fn read_from(paths: &[&Path]) -> Self {
        let mut desktop = Self::default();
        for path in paths {
            match Settings::read(path) {
                Ok(settings) => desktop.apply(&settings),
                Err(error) => desktop.problems.push(Problem {
                    line: 0,
                    text: format!("{}: {error}", path.display()),
                }),
            }
        }
        desktop
    }

    fn apply(&mut self, settings: &Settings) {
        self.problems.extend(settings.problems.iter().cloned());
        for (line, section, name, value) in settings.values() {
            let is_good = match (section, name) {
                ("appearance", "style") => put(
                    &mut self.is_dark,
                    match value {
                        "dark" => Some(true),
                        "light" => Some(false),
                        _ => None,
                    },
                ),
                ("appearance", "accent") => put(&mut self.accent, color(value)),
                ("appearance", "text-size") => put(&mut self.text_size, between(value, 9.0, 32.0)),
                ("background", "colors") => {
                    let colors: Option<Vec<u32>> = list(value).iter().map(|it| color(it)).collect();
                    let colors = match colors.as_deref() {
                        Some([one]) => Some(Background::Colors(*one, *one)),
                        Some([one, two]) => Some(Background::Colors(*one, *two)),
                        _ => None,
                    };
                    put(&mut self.background, colors)
                }
                ("background", "lights") => put(&mut self.has_lights, is_on(value)),
                ("background", "signs") => put(&mut self.has_signs, is_on(value)),
                ("background", "picture") => {
                    let picture = Background::Picture(value.into());
                    put(&mut self.background, (!value.is_empty()).then_some(picture))
                }
                ("screen", "size") => put(&mut self.screen, ScreenSize::parse(value).map(Some)),
                ("screen", "try") => {
                    put(&mut self.screen_trial, ScreenSize::parse(value).map(Some))
                }
                ("mouse", "natural-scrolling") => {
                    put(&mut self.has_natural_scrolling, is_on(value))
                }
                ("mouse", "speed") => put(&mut self.pointer_speed, between(value, 10, 500)),
                ("mouse", "left-handed") => put(&mut self.is_left_handed, is_on(value)),
                ("mouse", "pointer-size") => put(&mut self.pointer_size, between(value, 50, 400)),
                ("language", "name") => {
                    let is_code =
                        value.len() == 2 && value.bytes().all(|it| it.is_ascii_lowercase());
                    put(&mut self.language, is_code.then(|| Some(value.into())))
                }
                ("keyboard", "layout") => {
                    let layout = (!value.is_empty()).then(|| Some(value.into()));
                    put(&mut self.keyboard_layout, layout)
                }
                ("keyboard", "repeat-delay") => {
                    put(&mut self.repeat_delay, between(value, 100, 2000))
                }
                ("keyboard", "repeat-rate") => put(&mut self.repeat_rate, between(value, 0, 100)),
                ("appearance", "font") => {
                    self.font = Some(value.to_string()).filter(|name| !name.is_empty());
                    true
                }
                ("terminal", "font") => {
                    self.terminal_font = Some(value.to_string()).filter(|name| !name.is_empty());
                    true
                }
                ("keyboard", "sticky") => put(&mut self.has_sticky_keys, is_on(value)),
                ("windows", "tiled") => put(&mut self.is_tiled, is_on(value)),
                ("windows", "gap") => put(&mut self.gap, between(value, 0, 64)),
                ("windows", "workspaces") => {
                    put(&mut self.workspaces, between(value, 1, MOST_WORKSPACES))
                }
                ("windows", "shadows") => put(&mut self.has_shadows, is_on(value)),
                ("windows", "rounding") => put(&mut self.rounding, between(value, 0, 24)),
                ("windows", "buttons") => {
                    put(&mut self.has_buttons_left, one_of(value, "right", "left"))
                }
                ("windows", "focus") => {
                    put(&mut self.focus_follows_pointer, one_of(value, "click", "pointer"))
                }
                ("shortcuts", keys) => match Combination::parse(keys) {
                    Some(keys) => {
                        let action = Action::parse(value);
                        let is_known = action.is_some();
                        self.shortcuts.extend(action.map(|action| (keys, action)));
                        is_known
                    }
                    None => {
                        self.problems.push(Problem {
                            line,
                            text: format!("`{keys}` is no combination of keys"),
                        });
                        continue;
                    }
                },
                (section, name) if SECTIONS.contains(&section) => {
                    let number = SECTIONS.iter().position(|it| *it == section);
                    let panel = &mut self.panels[number.unwrap_or(0)];
                    match name {
                        "shown" => put(&mut panel.is_shown, is_on(value)),
                        "side" => put(
                            &mut panel.side,
                            match value {
                                "top" => Some(Side::Top),
                                "bottom" => Some(Side::Bottom),
                                _ => None,
                            },
                        ),
                        "height" => put(&mut panel.height, between(value, 24, 96)),
                        "floating" => put(&mut panel.is_floating, is_on(value)),
                        "programs" => {
                            panel.programs = list(value);
                            true
                        }
                        "parts" => put(&mut panel.parts, Part::list(value)),
                        _ => {
                            self.problems.push(Problem {
                                line,
                                text: format!("there is no `{name}` in [{section}]"),
                            });
                            continue;
                        }
                    }
                }
                ("clock", "seconds") => put(&mut self.has_seconds, is_on(value)),
                ("clock", "24-hours") => put(&mut self.has_24_hours, is_on(value)),
                ("clock", "date") => put(&mut self.has_date, is_on(value)),
                ("terminal", "text-size") => {
                    put(&mut self.terminal_text_size, between(value, 7.0, 48.0))
                }
                ("messages", "quiet") => put(&mut self.is_quiet, is_on(value)),
                ("lock", "minutes") => put(&mut self.lock_minutes, between(value, 0, 1440)),
                ("sound", "output") => {
                    self.sound_output = (!value.is_empty()).then(|| value.into());
                    true
                }
                _ => {
                    self.problems.push(Problem {
                        line,
                        text: format!("there is no `{name}` in [{section}]"),
                    });
                    continue;
                }
            };
            if !is_good {
                self.problems.push(Problem {
                    line,
                    text: format!("`{name}` cannot be `{value}`"),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_of_the_screen() {
        let size = |text| ScreenSize::parse(text).map(|size| size.to_string());
        assert_eq!(size("3840x2160@30").as_deref(), Some("3840x2160@30"));
        assert_eq!(size("1920x1080").as_deref(), Some("1920x1080@60"));
        for wrong in ["", "1920", "1920x", "1x1", "1920x1080@", "1920x1080@0", "-1920x1080"] {
            assert_eq!(size(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn values_get_a_meaning() {
        let mut desktop = Desktop::default();
        desktop.apply(&Settings::parse(
            "[appearance]\nstyle = light\naccent = \"#ff8000\"\ntext-size = 200\n\
             [background]\ncolors = \"#000000, #ffffff\"\n[panel]\nside = top\nsize = 3\n\
             programs = \"terminal files\"\n[clock]\nseconds = maybe\n",
        ));
        assert!(!desktop.is_dark && desktop.accent == 0xff8000);
        assert_eq!(desktop.background, Background::Colors(0, 0xffffff));
        assert_eq!(desktop.panels[0].side, Side::Top);
        assert_eq!(desktop.panels[0].programs, ["terminal", "files"]);
        assert_eq!(desktop.text_size, Desktop::default().text_size);
        let lines: Vec<usize> = desktop.problems.iter().map(|it| it.line).collect();
        assert_eq!(lines, [4, 9, 12]);
    }

    #[test]
    fn panels_have_parts() {
        let mut desktop = Desktop::default();
        desktop.apply(&Settings::parse(
            "[panel 2]\nshown = yes\nparts = \"clock, space, power\"\n[panel]\nparts = nothing\n",
        ));
        assert_eq!(desktop.problems.len(), 1);
        assert_eq!(desktop.panels[0], Desktop::default().panels[0]);
        let panel = &desktop.panels[1];
        assert!(panel.is_shown && panel.side == Side::Top);
        assert_eq!(panels::names(&panel.parts), "clock, space, power");
        assert_eq!(panels::names(&panel.toggle(Part::Clock)), "space, power");
        let more = panel.toggle(Part::Launcher);
        assert_eq!(panels::names(&more), "launcher, clock, space, power");
    }

    #[test]
    fn the_template_has_what_is_usual() {
        let text = TEMPLATE.replace("\n# ", "\n");
        let lines = text
            .lines()
            .filter(|line| line.starts_with('[') || line.contains(" = "));
        let mut lines: Vec<&str> = lines.collect();
        lines.retain(|line| {
            !["size", "picture", "layout", "name", "super", "font", "output"]
                .iter()
                .any(|it| line.starts_with(it))
        });
        let settings = Settings::parse(&lines.join("\n"));
        assert_eq!(settings.values().count(), 33);
        let mut desktop = Desktop::default();
        desktop.apply(&settings);
        assert_eq!(desktop, Desktop::default());
        let mut desktop = Desktop::default();
        desktop.apply(&Settings::parse(TEMPLATE));
        assert_eq!(desktop, Desktop::default());
    }

    #[test]
    fn colors_have_names() {
        assert_eq!(color("#12aBff"), Some(0x12abff));
        assert_eq!(
            (color("#123"), color("red"), color("#+12345")),
            (None, None, None)
        );
        assert_eq!(color_name(0xff), "#0000ff");
    }
}
