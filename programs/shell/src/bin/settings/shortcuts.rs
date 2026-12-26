//! The page with the combinations of keys. A click on one takes it away, and a click on something
//! that the desktop can do writes its name into the field for a new one.

use ristux_language::{later, tr, translate};
use ristux_toolkit::{
    Align, Element, Length, button, column, field, icon, row,
    settings::{
        Desktop, Settings,
        shortcuts::{Action, Combination, Key, change},
    },
    text,
    theme::Paint,
};

use super::{Message, group, setting};

/// What it is called in the file, and here.
const ACTIONS: [(&str, &str); 22] = [
    ("terminal", later!("Open a terminal")),
    ("close", later!("Close the window")),
    ("next-window", later!("Next window")),
    ("up", later!("Full size, or forward")),
    ("down", later!("Own size, minimize, or back")),
    ("left", later!("Left half, or forward")),
    ("right", later!("Right half, or back")),
    ("larger", later!("Larger window")),
    ("smaller", later!("Smaller window")),
    ("tile", later!("Arrange windows side by side")),
    ("previous-workspace", later!("Previous workspace")),
    ("next-workspace", later!("Next workspace")),
    (
        "move-to-previous",
        later!("Take the window to the previous one"),
    ),
    ("move-to-next", later!("Take the window to the next one")),
    ("screenshot", later!("Picture of a part of the screen")),
    ("screenshot-all", later!("Picture of the screen")),
    ("screenshot-window", later!("Picture of the window")),
    ("zoom-in", later!("Magnify the screen")),
    ("zoom-out", later!("Magnify it less")),
    ("lock", later!("Lock the screen")),
    ("log-out", later!("Log out")),
    ("none", later!("Nothing")),
];

#[derive(Clone, Debug)]
pub enum Edit {
    Keys(String),
    Does(String),
    Add,
    Remove(Combination),
}

/// What is typed for a new one.
#[derive(Default)]
pub struct Shortcuts {
    keys: String,
    does: String,
}

/// With capital letters, as on the keys.
fn name(combination: &Combination) -> String {
    let name = combination.to_string();
    let parts = name.split('+').map(|part| {
        let mut characters = part.chars();
        let first = characters.next().into_iter().flat_map(char::to_uppercase);
        first.chain(characters).collect::<String>()
    });
    parts.collect::<Vec<_>>().join("+")
}

fn is_digit(combination: &Combination) -> bool {
    matches!(combination.key, Key::Character('1'..='9'))
}

impl Shortcuts {
    /// What a new one would do. Whatever is not known is a command.
    fn wanted(&self) -> Option<(Combination, Action)> {
        let does = self.does.trim();
        let action = Action::parse(does).or_else(|| Action::parse(&format!("run {does}")));
        Combination::parse(&self.keys).zip(action)
    }

    pub fn update(&mut self, edit: Edit, file: &mut Settings) {
        match edit {
            Edit::Keys(text) => self.keys = text,
            Edit::Does(text) => self.does = text,
            Edit::Add => {
                if let Some((keys, action)) = self.wanted() {
                    change(file, keys, &action);
                    *self = Self::default();
                }
            }
            Edit::Remove(keys) => change(file, keys, &Action::None),
        }
    }

    pub fn view(&self, desktop: &Desktop) -> Element<Message> {
        let chip = |keys: &Combination| {
            row([text(name(keys)).text_size(12.0), icon("x", 12)])
                .gap(6)
                .height(Length::Fixed(24))
                .padding(0, 8)
                .radius(6)
                .fill(Paint::Field)
                .border(Paint::Border)
                .name(&keys.to_string())
                .on_click(Message::Shortcut(Edit::Remove(*keys)))
        };
        let keys = field(&*self.keys, "super+e", |it| {
            Message::Shortcut(Edit::Keys(it))
        });
        let hint = tr!("A command, or a click below");
        let does = field(&*self.does, hint, |it| Message::Shortcut(Edit::Does(it)));
        let add = button(tr!("Add"), Message::Shortcut(Edit::Add));
        let new = row([
            keys.submit(Message::Shortcut(Edit::Add))
                .width(Length::Fixed(150)),
            does.submit(Message::Shortcut(Edit::Add)).wide(),
            add.off(self.wanted().is_none()),
        ]);
        let new = column([text(tr!("New shortcut")), new.gap(8).wide()]);
        let own = desktop.shortcuts.iter().filter_map(|(keys, action)| {
            let Action::Run(command) = action else {
                return None;
            };
            let command = text(command.clone()).wide();
            Some(row([command, chip(keys)]).gap(16).wide().padding(9, 16))
        });
        let actions = ACTIONS.iter().map(|(id, label)| {
            let action = Action::parse(id);
            let all = desktop.shortcuts.iter();
            let chips = all
                .filter(|(_, it)| Some(*it) == action.as_ref() && **it != Action::None)
                .map(|(keys, _)| chip(keys));
            row([
                text(translate(label)).wide(),
                row(chips).gap(6).along(Align::End),
            ])
            .gap(16)
            .wide()
            .height(Length::Fixed(42))
            .padding(0, 16)
            .name(*id)
            .on_click(Message::Shortcut(Edit::Does((*id).into())))
        });
        let digits = |action: fn(usize) -> Action| {
            let all = desktop.shortcuts.iter();
            all.filter(|(keys, it)| is_digit(keys) && **it == action(1))
                .map(|(keys, _)| name(keys).replace('1', "1 … 9"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let digits = [
            (tr!("Show a workspace"), digits(Action::Workspace)),
            (tr!("Take the window there"), digits(Action::MoveTo)),
        ];
        let digits = digits.map(|(name, keys)| setting(name, "", text(keys).paint(Paint::Dim)));
        let own: Vec<_> = own.collect();
        let own = (!own.is_empty()).then(|| group(own));
        let parts = [group([new.gap(12).wide().padding(12, 16)])];
        column(
            parts
                .into_iter()
                .chain(own)
                .chain([group(digits), group(actions)]),
        )
        .gap(16)
    }
}
