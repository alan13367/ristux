//! What combinations of keys do on the desktop.
//!
//! In the section `[shortcuts]`, each combination stands before what it does: `super+e = run files`.
//! So one combination can never have two meanings, and `none` takes one away.

use std::collections::BTreeMap;

use crate::Settings;

// As the keyboard maps of X11 number them, which the desktop uses.
pub const SHIFT: u8 = 1;
pub const CTRL: u8 = 4;
pub const ALT: u8 = 8;
pub const SUPER: u8 = 64;

const MODIFIERS: [(&str, u8); 4] = [
    ("super", SUPER),
    ("ctrl", CTRL),
    ("alt", ALT),
    ("shift", SHIFT),
];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Key {
    /// The key that types this, which is elsewhere on other keyboards.
    Character(char),
    /// The number that Linux gives to a key.
    Number(u16),
}

/// Keys that are the same on all keyboards.
const KEYS: [(&str, u16); 40] = [
    ("escape", 1),
    ("backspace", 14),
    ("tab", 15),
    ("enter", 28),
    ("space", 57),
    ("f1", 59),
    ("f2", 60),
    ("f3", 61),
    ("f4", 62),
    ("f5", 63),
    ("f6", 64),
    ("f7", 65),
    ("f8", 66),
    ("f9", 67),
    ("f10", 68),
    ("f11", 87),
    ("f12", 88),
    ("print", 99),
    ("home", 102),
    ("up", 103),
    ("pageup", 104),
    ("left", 105),
    ("right", 106),
    ("end", 107),
    ("down", 108),
    ("pagedown", 109),
    ("insert", 110),
    ("delete", 111),
    ("mute", 113),
    ("volume-down", 114),
    ("volume-up", 115),
    ("pause", 119),
    ("menu", 127),
    ("calculator", 140),
    ("mail", 155),
    ("next-song", 163),
    ("play", 164),
    ("previous-song", 165),
    ("home-page", 172),
    ("search", 217),
];

/// Characters that mean something in a line of the file.
const SIGNS: [(&str, char); 4] = [("plus", '+'), ("equal", '='), ("hash", '#'), ("minus", '-')];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Combination {
    pub modifiers: u8,
    pub key: Key,
}

impl Combination {
    /// `ctrl+alt+t`, in any order and with any case.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.to_lowercase();
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let name = parts.pop()?;
        let mut modifiers = 0;
        for part in parts {
            let part = match part {
                "control" => "ctrl",
                "win" | "meta" => "super",
                part => part,
            };
            let (_, modifier) = MODIFIERS.iter().find(|(name, _)| *name == part)?;
            modifiers |= modifier;
        }
        let mut characters = name.chars();
        let key = match (characters.next(), characters.next()) {
            (Some(character), None) if !character.is_whitespace() => Key::Character(character),
            _ => {
                let sign = SIGNS.iter().find(|(sign, _)| *sign == name);
                let key = KEYS.iter().find(|(key, _)| *key == name);
                sign.map(|(_, character)| Key::Character(*character))
                    .or(key.map(|(_, number)| Key::Number(*number)))?
            }
        };
        let types = matches!(key, Key::Character(_)) || key == Key::Number(57);
        // Otherwise nobody could type this any more.
        (!types || modifiers & !SHIFT != 0).then_some(Self { modifiers, key })
    }
}

impl std::fmt::Display for Combination {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (name, modifier) in MODIFIERS {
            if self.modifiers & modifier != 0 {
                write!(formatter, "{name}+")?;
            }
        }
        match self.key {
            Key::Character(character) => match SIGNS.iter().find(|(_, sign)| *sign == character) {
                Some((name, _)) => formatter.write_str(name),
                None => write!(formatter, "{character}"),
            },
            Key::Number(number) => {
                let key = KEYS.iter().find(|(_, key)| *key == number);
                formatter.write_str(key.map_or("?", |(name, _)| name))
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// The program in front gets the keys.
    None,
    Close,
    NextWindow,
    Left,
    Right,
    Up,
    Down,
    /// Windows arrange themselves on this workspace, or no longer.
    Tile,
    /// Shows another workspace, from 1.
    Workspace(usize),
    /// Takes the window in front along.
    MoveTo(usize),
    PreviousWorkspace,
    NextWorkspace,
    MoveToPrevious,
    MoveToNext,
    Larger,
    Smaller,
    /// Shows a part of the screen larger.
    ZoomIn,
    ZoomOut,
    Lock,
    LogOut,
    Terminal,
    Screenshot,
    ScreenshotAll,
    ScreenshotWindow,
    /// A command for the shell.
    Run(String),
}

const ACTIONS: [(&str, Action); 22] = [
    ("none", Action::None),
    ("close", Action::Close),
    ("next-window", Action::NextWindow),
    ("left", Action::Left),
    ("right", Action::Right),
    ("up", Action::Up),
    ("down", Action::Down),
    ("tile", Action::Tile),
    ("previous-workspace", Action::PreviousWorkspace),
    ("next-workspace", Action::NextWorkspace),
    ("move-to-previous", Action::MoveToPrevious),
    ("move-to-next", Action::MoveToNext),
    ("larger", Action::Larger),
    ("smaller", Action::Smaller),
    ("zoom-in", Action::ZoomIn),
    ("zoom-out", Action::ZoomOut),
    ("lock", Action::Lock),
    ("log-out", Action::LogOut),
    ("terminal", Action::Terminal),
    ("screenshot", Action::Screenshot),
    ("screenshot-all", Action::ScreenshotAll),
    ("screenshot-window", Action::ScreenshotWindow),
];

/// The most that keys can reach directly.
pub const MOST_WORKSPACES: usize = 9;

impl std::fmt::Display for Action {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Run(command) => write!(formatter, "run {command}"),
            Self::Workspace(number) => write!(formatter, "workspace-{number}"),
            Self::MoveTo(number) => write!(formatter, "move-to-{number}"),
            action => {
                let found = ACTIONS.iter().find(|(_, it)| it == action);
                formatter.write_str(found.map_or("none", |(name, _)| name))
            }
        }
    }
}

impl Action {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(command) = text.strip_prefix("run ") {
            let command = command.trim();
            return (!command.is_empty()).then(|| Self::Run(command.into()));
        }
        let number = |text: &str| {
            let number = text.parse().ok();
            number.filter(|number| (1..=MOST_WORKSPACES).contains(number))
        };
        if let Some(number) = text.strip_prefix("workspace-").and_then(number) {
            return Some(Self::Workspace(number));
        }
        if let Some(number) = text.strip_prefix("move-to-").and_then(number) {
            return Some(Self::MoveTo(number));
        }
        let action = ACTIONS.iter().find(|(name, _)| *name == text);
        action.map(|(_, action)| action.clone())
    }
}

const USUAL: [(&str, &str); 32] = [
    ("alt+f4", "close"),
    ("super+q", "close"),
    ("alt+tab", "next-window"),
    ("super+tab", "next-window"),
    ("super+left", "left"),
    ("super+right", "right"),
    ("super+up", "up"),
    ("super+down", "down"),
    ("super+t", "tile"),
    ("super+pageup", "previous-workspace"),
    ("super+pagedown", "next-workspace"),
    ("ctrl+alt+left", "previous-workspace"),
    ("ctrl+alt+right", "next-workspace"),
    ("super+shift+pageup", "move-to-previous"),
    ("super+shift+pagedown", "move-to-next"),
    ("ctrl+alt+shift+left", "move-to-previous"),
    ("ctrl+alt+shift+right", "move-to-next"),
    ("super+ctrl+plus", "larger"),
    ("super+ctrl+equal", "larger"),
    ("super+ctrl+minus", "smaller"),
    ("super+plus", "zoom-in"),
    // The key of the plus sign on some keyboards.
    ("super+equal", "zoom-in"),
    ("super+minus", "zoom-out"),
    ("super+l", "lock"),
    ("ctrl+alt+backspace", "log-out"),
    ("ctrl+alt+t", "terminal"),
    ("super+enter", "terminal"),
    ("print", "screenshot"),
    ("super+shift+s", "screenshot"),
    ("shift+print", "screenshot-all"),
    ("alt+print", "screenshot-window"),
    ("calculator", "run calculator"),
];

pub type Shortcuts = BTreeMap<Combination, Action>;

/// What there is without any settings.
pub fn usual() -> Shortcuts {
    let mut all = Shortcuts::new();
    let mut add = |combination: &str, action: &str| {
        let pair = Combination::parse(combination).zip(Action::parse(action));
        all.extend(pair);
    };
    for (combination, action) in USUAL {
        add(combination, action);
    }
    for number in 1..=MOST_WORKSPACES {
        add(&format!("super+{number}"), &format!("workspace-{number}"));
        add(
            &format!("super+shift+{number}"),
            &format!("move-to-{number}"),
        );
    }
    all
}

/// Gives a combination a meaning in the file. What is usual needs no line there.
pub fn change(file: &mut Settings, keys: Combination, action: &Action) {
    let old = file.values().filter_map(|(_, section, name, _)| {
        let is_it = section == "shortcuts" && Combination::parse(name) == Some(keys);
        is_it.then(|| name.to_string())
    });
    for name in old.collect::<Vec<_>>() {
        file.remove("shortcuts", &name);
    }
    if usual().get(&keys).unwrap_or(&Action::None) != action {
        file.set("shortcuts", &keys.to_string(), &action.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combinations_are_read_and_written() {
        for (text, name) in [
            ("super+e", "super+e"),
            ("Shift + Ctrl+F5", "ctrl+shift+f5"),
            ("alt+plus", "alt+plus"),
            ("win+ñ", "super+ñ"),
            ("print", "print"),
        ] {
            let combination = Combination::parse(text).unwrap();
            assert_eq!(combination.to_string(), name);
            assert_eq!(Combination::parse(name), Some(combination));
        }
        // These would make typing impossible, or are no keys.
        for text in [
            "e",
            "shift+e",
            "space",
            "",
            "super+",
            "hyper+e",
            "super+nokey",
        ] {
            assert_eq!(Combination::parse(text), None, "{text}");
        }
    }

    #[test]
    fn changes_need_few_lines() {
        let mut file = Settings::parse("[shortcuts]\nwin+E = run files\n");
        let keys = |text| Combination::parse(text).unwrap();
        change(&mut file, keys("super+e"), &Action::Run("edit a b".into()));
        change(&mut file, keys("super+q"), &Action::None);
        assert_eq!(file.get("shortcuts", "super+e"), Some("run edit a b"));
        assert_eq!(file.get("shortcuts", "super+q"), Some("none"));
        change(&mut file, keys("super+e"), &Action::None);
        change(&mut file, keys("super+q"), &Action::Close);
        assert_eq!(file.to_string(), "[shortcuts]\n");
    }

    #[test]
    fn everything_usual_makes_sense() {
        assert_eq!(usual().len(), USUAL.len() + 2 * MOST_WORKSPACES);
        for (name, action) in ACTIONS {
            assert_eq!(action.to_string(), name);
            assert_eq!(Action::parse(name), Some(action));
        }
        assert_eq!(Action::parse("run a b"), Some(Action::Run("a b".into())));
        assert_eq!(Action::parse("workspace-3"), Some(Action::Workspace(3)));
        for wrong in ["", "run", "run ", "workspace-0", "move-to-10", "fly"] {
            assert_eq!(Action::parse(wrong), None, "{wrong}");
        }
    }
}
