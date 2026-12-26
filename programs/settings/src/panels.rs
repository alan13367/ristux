//! What the bars at the edges of the screen show.

use crate::Side;

/// Something in a panel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Part {
    Launcher,
    Programs,
    /// The title of the window in front.
    Title,
    /// All room that is left. What comes behind is at the other end.
    Space,
    Workspaces,
    Processor,
    Memory,
    Network,
    Sound,
    Clock,
    Power,
}

impl Part {
    /// In their usual order.
    pub const ALL: [(Self, &str); 11] = [
        (Self::Launcher, "launcher"),
        (Self::Programs, "programs"),
        (Self::Title, "title"),
        (Self::Space, "space"),
        (Self::Workspaces, "workspaces"),
        (Self::Processor, "processor"),
        (Self::Memory, "memory"),
        (Self::Network, "network"),
        (Self::Sound, "sound"),
        (Self::Clock, "clock"),
        (Self::Power, "power"),
    ];

    pub fn name(self) -> &'static str {
        let found = Self::ALL.iter().find(|(part, _)| *part == self);
        found.map_or("", |(_, name)| name)
    }

    /// Several of them. If one is unknown, none counts.
    pub(crate) fn list(text: &str) -> Option<Vec<Self>> {
        let names = crate::list(text).into_iter();
        let find = |name: String| Self::ALL.iter().find(|(_, it)| *it == name);
        names.map(|name| Some(find(name)?.0)).collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Panel {
    pub is_shown: bool,
    pub side: Side,
    pub height: i32,
    /// It does not touch the edges of the screen.
    pub is_floating: bool,
    /// Programs that can be started from it, by the names of their files.
    pub programs: Vec<String>,
    pub parts: Vec<Part>,
}

/// Their sections in the file.
pub const SECTIONS: [&str; 3] = ["panel", "panel 2", "panel 3"];

impl Panel {
    pub(crate) fn usual(number: usize) -> Self {
        use Part::{Clock, Launcher, Memory, Network, Power, Processor, Programs, Sound, Space};
        let programs = ["org.mozilla.firefox-esr", "terminal", "files", "settings"];
        let main = vec![
            Launcher,
            Programs,
            Space,
            Part::Workspaces,
            Network,
            Sound,
            Clock,
            Power,
        ];
        let is_first = number == 0;
        Self {
            is_shown: is_first,
            side: if is_first { Side::Bottom } else { Side::Top },
            height: if is_first { 44 } else { 30 },
            is_floating: false,
            programs: programs.map(String::from).into(),
            parts: match is_first {
                true => main,
                false => vec![Part::Title, Space, Processor, Memory, Clock],
            },
        }
    }

    /// Shows a part or takes it away. A new one comes where it usually is.
    pub fn toggle(&self, part: Part) -> Vec<Part> {
        let mut parts = self.parts.clone();
        if parts.contains(&part) {
            parts.retain(|it| *it != part);
            return parts;
        }
        let place = |part: Part| Part::ALL.iter().position(|(it, _)| *it == part);
        let before = parts.iter().position(|it| place(*it) > place(part));
        parts.insert(before.unwrap_or(parts.len()), part);
        parts
    }
}

/// As the file has them.
pub fn names(parts: &[Part]) -> String {
    let names: Vec<&str> = parts.iter().map(|part| part.name()).collect();
    names.join(", ")
}
