//! `screen-asker`: asks the user whether a program may see or use the screen. Only the desktop
//! starts it (`programs/desktop/src/control.rs`), and nothing that other programs do reaches it. Its
//! status is the answer.

use std::{
    env,
    process::ExitCode,
    time::{Duration, Instant},
};

use ristux_language::tr;
use ristux_shell::complain;
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, icon, keys, main_button, row, run_panel,
    text,
    theme::Paint,
    title,
    window::{Key, Keys, Layer, Place, Window},
};

const MAY_LOOK: u8 = 10;
const MAY_USE: u8 = 11;
/// Whoever was about to click or type something else does not allow anything by mistake.
const WAIT: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug)]
enum Message {
    Ready,
    Answer(u8),
}

struct Asker {
    wants_use: bool,
    command: String,
    parents: String,
    start: Instant,
    is_ready: bool,
    answer: Option<u8>,
}

impl Program for Asker {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let question = match self.wants_use {
            true => tr!("May a program use this computer for you?"),
            false => tr!("May a program look at your screen?"),
        };
        let meaning = match self.wants_use {
            true => tr!(
                "It sees all windows, and can click and type in them, like you. A frame around the screen shows it, and Super+Esc stops it."
            ),
            false => tr!(
                "It sees all windows, but cannot do anything with them. A frame around the screen shows it, and Super+Esc stops it."
            ),
        };
        let mut who = vec![text(&*self.command).wrapped().wide()];
        if !self.parents.is_empty() {
            who.push(
                text(tr!("Started by: {}", self.parents))
                    .paint(Paint::Dim)
                    .wrapped()
                    .wide(),
            );
        }
        let who = column(who).gap(4).wide().padding(10, 12).radius(8);
        let is_off = !self.is_ready;
        let mut answers = vec![main_button(tr!("Do not allow"), Message::Answer(0))];
        answers.push(button(tr!("Only look"), Message::Answer(MAY_LOOK)).off(is_off));
        if self.wants_use {
            answers.push(button(tr!("Look and use"), Message::Answer(MAY_USE)).off(is_off));
        }
        let card = column([
            row([icon("eye", 24).paint(Paint::Accent), title(question)]).gap(12),
            who.fill(Paint::Field),
            text(meaning).wrapped().wide(),
            row(answers).gap(8).along(Align::End).wide(),
        ])
        .gap(16)
        .padding(22, 22)
        .radius(14)
        .fill(Paint::Raised)
        .border(Paint::Border)
        .shadow()
        .width(Length::Fixed(560));
        column([card]).fill_all().centered()
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Ready => self.is_ready = true,
            Message::Answer(answer) if answer == 0 || self.is_ready => self.answer = Some(answer),
            Message::Answer(_) => {}
        }
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        (key.code == keys::ESCAPE).then_some(Message::Answer(0))
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        let rest = WAIT.saturating_sub(self.start.elapsed());
        (!self.is_ready).then_some((rest, Message::Ready))
    }

    fn is_over(&self) -> bool {
        self.answer.is_some()
    }
}

fn main() -> ExitCode {
    let mut arguments = env::args().skip(1);
    let mut next = || arguments.next().unwrap_or_default();
    let mut asker = Asker {
        wants_use: next() == "use",
        command: next(),
        parents: next(),
        start: Instant::now(),
        is_ready: false,
        answer: None,
    };
    let place = Place {
        layer: Layer::Overlay,
        size: (0, 0),
        sides: [true; 4],
        margin: [0; 4],
        room: 0,
        keys: Keys::Always,
    };
    match run_panel(&mut asker, |_| Window::new_panel("screen-asker", &place)) {
        Ok(()) => ExitCode::from(asker.answer.unwrap_or(0)),
        Err(error) => {
            complain("screen-asker", &error);
            ExitCode::FAILURE
        }
    }
}
