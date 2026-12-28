//! `launcher`: finds programs by what the user types, and starts them. The desktop starts it with
//! the Super key, and ends it with the same key.

use ristux_language::tr;
use ristux_shell::{
    start_task,
    Wish,
    applications::{self, Application},
    ask,
    calculation::{calculate, shown},
    complain, start,
};
use ristux_toolkit::{
    Align, Element, Length, Program, column, field, icon, keys, layers, line, list, row, run_panel,
    space, text,
    theme::Paint,
    title,
    window::{Key, Keys, Layer, Place, Window},
};

const ROW: i32 = 52;
const MOST_ROWS: usize = 8;

/// Something to choose.
#[derive(Clone, Debug)]
struct Choice {
    icon: String,
    name: String,
    comment: String,
    act: Act,
}

#[derive(Clone, Debug)]
enum Act {
    Start(Application),
    /// A command in a terminal.
    Run(String),
    /// Goes on in the calculator.
    Calculate(String),
    /// A task for a model.
    Let(String),
    Ask(Wish),
}

#[derive(Clone, Debug)]
enum Message {
    Text(String),
    Move(i32),
    Choose(Option<usize>),
    Close,
}

struct Launcher {
    programs: Vec<Application>,
    wanted: String,
    choices: Vec<Choice>,
    chosen: usize,
    is_over: bool,
}

fn choice(icon: &str, name: &str, comment: &str, act: Act) -> Choice {
    Choice {
        icon: icon.into(),
        name: name.into(),
        comment: comment.into(),
        act,
    }
}

/// What comes out if this is something to calculate, and not only a number.
fn result(wanted: &str) -> Option<String> {
    let is_number = wanted.trim().parse::<f64>().is_ok();
    let has_digit = wanted.contains(|it: char| it.is_ascii_digit());
    let is_wanted = has_digit && !is_number;
    is_wanted.then(|| calculate(wanted, 0.0).ok().map(shown))?
}

fn find(programs: &[Application], wanted: &str) -> Vec<Choice> {
    let words = wanted.trim().to_lowercase();
    let ranked = programs
        .iter()
        .filter_map(|app| Some((app.rank(&words)?, app)));
    let mut ranked: Vec<(u32, &Application)> = ranked.collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    let mut choices: Vec<Choice> = ranked
        .into_iter()
        .map(|(_, app)| choice("", &app.name, &app.comment, Act::Start(app.clone())))
        .collect();
    if words.is_empty() {
        return choices;
    }
    if let Some(result) = result(wanted) {
        let act = Act::Calculate(wanted.trim().into());
        let result = format!("= {result}");
        choices.insert(
            0,
            choice("calculator", &result, tr!("Go on in the calculator"), act),
        );
    }
    let wishes = [
        (
            "lock",
            tr!("Lock"),
            tr!("Hides everything until you type your password"),
            Wish::Lock,
        ),
        (
            "log-out",
            tr!("Log out"),
            tr!("Ends all programs of the desktop"),
            Wish::LogOut,
        ),
        (
            "rotate-cw",
            tr!("Restart"),
            tr!("Starts the computer again"),
            Wish::Restart,
        ),
        (
            "power",
            tr!("Turn off"),
            tr!("Ends all programs and turns the computer off"),
            Wish::PowerOff,
        ),
    ];
    for (icon, name, comment, wish) in wishes {
        let others: &[&str] = match wish {
            Wish::Lock => &[],
            Wish::LogOut => &["logout", "exit"],
            Wish::Restart => &["reboot"],
            _ => &["power off", "poweroff", "shutdown", "shut down"],
        };
        let name_in_small = name.to_lowercase();
        let mut names = others.iter().copied().chain([&*name_in_small]);
        let is_wanted = names.any(|name| name.starts_with(&words));
        if is_wanted {
            choices.push(choice(icon, name, comment, Act::Ask(wish)));
        }
    }
    let command = wanted.trim();
    let name = tr!("Run `{}`", command);
    choices.push(choice(
        "terminal",
        &name,
        tr!("In a terminal"),
        Act::Run(command.into()),
    ));
    // A sentence, and not something to calculate.
    let is_sentence = command.split_whitespace().count() > 2;
    if is_sentence && command.starts_with(char::is_alphabetic) {
        let name = tr!("Let a model do it");
        let comment = tr!("It uses the screen, if you allow it");
        choices.push(choice("sparkles", name, comment, Act::Let(command.into())));
    }
    choices
}

impl Launcher {
    fn new() -> Self {
        let programs = applications::all();
        Self {
            choices: find(&programs, ""),
            programs,
            wanted: String::new(),
            chosen: 0,
            is_over: false,
        }
    }

    fn act(&mut self, number: usize) {
        let Some(choice) = self.choices.get(number) else {
            return;
        };
        self.is_over = true;
        let result = match &choice.act {
            Act::Start(app) => start::application(app),
            Act::Run(command) => {
                // The shell stays, so that the output can be read.
                let script = format!("{command}\nexec \"${{SHELL:-/bin/sh}}\"");
                let words = [
                    "/bin/terminal",
                    "-t",
                    command,
                    "-e",
                    "/bin/sh",
                    "-c",
                    &script,
                ];
                start::start(&words.map(String::from), None)
            }
            Act::Calculate(typed) => {
                start::start(&["/bin/calculator", "--", typed].map(String::from), None)
            }
            Act::Let(task) => start_task(task),
            Act::Ask(wish) => ask(*wish),
        };
        if let Err(error) = result {
            complain("launcher", &format!("{}: {error}", choice.name));
        }
    }
}

impl Program for Launcher {
    type Message = Message;

    fn view(&self, (_, height): (i32, i32)) -> Element<Message> {
        let search = row([
            icon("search", 20).paint(Paint::Dim),
            field(
                &*self.wanted,
                tr!("Search programs, or type a command"),
                Message::Text,
            )
            .fill(Paint::Own(0))
            .no_border()
            .submit(Message::Choose(None))
            .focused(),
        ])
        .wide()
        .padding(8, 14)
        .gap(4);
        let choices = self.choices.clone();
        let chosen = self.chosen;
        let rows = list(self.choices.len(), ROW, Some(chosen), move |number| {
            let choice = &choices[number];
            let names = column([
                title(&*choice.name),
                text(&*choice.comment).text_size(12.0).paint(Paint::Dim),
            ])
            .wide();
            let picture = match &choice.act {
                Act::Start(app) => app.icon(24),
                _ => icon(&choice.icon, 24),
            };
            let row = row([picture, names])
                .gap(14)
                .fill_all()
                .padding(0, 12)
                .radius(9)
                .on_click(Message::Choose(Some(number)));
            if number == chosen {
                row.fill(Paint::Chosen)
            } else {
                row
            }
        });
        let count = self.choices.len().min(MOST_ROWS) as i32;
        let rows = rows.height(Length::Fixed(count * ROW + 16)).padding(8, 8);
        let mut parts = vec![search];
        if count > 0 {
            parts.extend([line(), rows]);
        }
        let card = column(parts)
            .width(Length::Fixed(600))
            .radius(14)
            .fill(Paint::Raised)
            .border(Paint::Border)
            .shadow()
            .on_second_click(|_| Message::Move(0));
        layers([
            space().fill_all().on_click(Message::Close).quiet(),
            column([space().height(Length::Fixed(height / 6)), card]),
        ])
        .fill_all()
        .across(Align::Middle)
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Text(text) => {
                self.choices = find(&self.programs, &text);
                self.wanted = text;
                self.chosen = 0;
            }
            Message::Move(by) => {
                let count = self.choices.len() as i32;
                if count > 0 {
                    self.chosen = (self.chosen as i32 + by).rem_euclid(count) as usize;
                }
            }
            Message::Choose(number) => self.act(number.unwrap_or(self.chosen)),
            Message::Close => self.is_over = true,
        }
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        Some(match key.code {
            keys::ESCAPE => Message::Close,
            keys::UP => Message::Move(-1),
            keys::DOWN => Message::Move(1),
            keys::TAB if key.held.shift => Message::Move(-1),
            keys::TAB => Message::Move(1),
            _ => return None,
        })
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

fn main() {
    let place = Place {
        layer: Layer::Overlay,
        size: (0, 0),
        sides: [true; 4],
        margin: [0; 4],
        room: 0,
        keys: Keys::Always,
    };
    let result = run_panel(Launcher::new(), |_| Window::new_panel("launcher", &place));
    if let Err(error) = result {
        complain("launcher", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_can_always_be_run() {
        let names = |wanted: &str| -> Vec<String> {
            let choices = find(&[], wanted);
            choices.into_iter().map(|choice| choice.name).collect()
        };
        assert!(names("").is_empty());
        assert_eq!(names(" ls -l "), ["Run `ls -l`"]);
        assert_eq!(names("reb"), ["Restart", "Run `reb`"]);
        assert_eq!(names("shut"), ["Turn off", "Run `shut`"]);
        assert_eq!(names("log"), ["Log out", "Run `log`"]);
        assert_eq!(names("2 * 21"), ["= 42", "Run `2 * 21`"]);
        assert_eq!(names("2048"), ["Run `2048`"]);
        assert_eq!(names("7z x"), ["Run `7z x`"]);
        let sentence = names("make the text larger");
        assert_eq!(sentence, ["Run `make the text larger`", "Let a model do it"]);
    }
}
