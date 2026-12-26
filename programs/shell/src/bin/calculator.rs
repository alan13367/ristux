//! `calculator`: calculates what somebody types, and shows the result while they do.

use ristux_language::tr;
use ristux_shell::{
    calculation::{calculate, shown},
    complain,
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, field, keys, main_button, pixels, row, run,
    scroll, space, text,
    theme::Paint,
    window::{Key, Options, Selection, Window},
};

/// Older ones are forgotten.
const MOST_RESULTS: usize = 100;

/// The words on the buttons, and what they type if it is something else.
const BUTTONS: [[(&str, &str); 5]; 5] = [
    [("C", ""), ("(", "("), (")", ")"), ("%", "%"), ("÷", " ÷ ")],
    [("7", "7"), ("8", "8"), ("9", "9"), ("√", "√"), ("×", " × ")],
    [
        ("4", "4"),
        ("5", "5"),
        ("6", "6"),
        ("x²", "²"),
        ("−", " − "),
    ],
    [("1", "1"), ("2", "2"), ("3", "3"), ("^", "^"), ("+", " + ")],
    [
        ("0", "0"),
        (".", "."),
        ("π", "π"),
        ("Ans", "ans"),
        ("=", ""),
    ],
];

#[derive(Clone, Debug)]
enum Message {
    Change(String),
    Add(&'static str),
    Clear,
    Result,
    /// Uses a line of the history again.
    Use(String),
    Copy(String),
}

#[derive(Default)]
struct Calculator {
    typed: String,
    /// What was calculated before, and the results.
    before: Vec<(String, String)>,
    last: f64,
    problem: Option<String>,
}

impl Calculator {
    fn enter(&mut self) {
        if self.typed.trim().is_empty() {
            return;
        }
        match calculate(&self.typed, self.last) {
            Ok(value) => {
                let result = shown(value);
                let typed = std::mem::replace(&mut self.typed, result.clone());
                if typed.trim() != result {
                    self.before.push((typed, result));
                }
                let old = self.before.len().saturating_sub(MOST_RESULTS);
                self.before.drain(..old);
                self.last = value;
                self.problem = None;
            }
            Err(problem) => self.problem = Some(problem),
        }
    }
}

impl Program for Calculator {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        // The newest one is at the top, where it can always be seen.
        let before = self.before.iter().rev().map(|(typed, result)| {
            let used = row([text(&**typed).paint(Paint::Dim)])
                .wide()
                .padding(4, 8)
                .radius(6)
                .on_click(Message::Use(typed.clone()));
            let result = row([text(format!("= {result}"))])
                .padding(4, 8)
                .radius(6)
                .on_click(Message::Copy(result.clone()));
            row([used, result]).wide()
        });
        let now = match (&self.problem, calculate(&self.typed, self.last)) {
            (Some(problem), _) => text(&**problem).paint(Paint::Danger),
            (None, Ok(value)) if !self.typed.is_empty() => text(shown(value)).text_size(26.0),
            _ => text(" ").text_size(26.0),
        };
        let typed = field(&*self.typed, "2 (3 + 4)^2", Message::Change)
            .submit(Message::Result)
            .focused()
            .text_size(18.0)
            .height(Length::Fixed(44));
        let rows = BUTTONS.map(|line| {
            let buttons = line.map(|(label, typed)| {
                let button = match label {
                    "C" => button(label, Message::Clear),
                    "=" => main_button(label, Message::Result),
                    _ => button(label, Message::Add(typed)),
                };
                button.wide().height(Length::Fixed(40))
            });
            row(buttons).gap(8).wide()
        });
        let now = row([space().wide(), now])
            .wide()
            .height(Length::Fixed(40))
            .along(Align::End);
        column([
            scroll(column(before).gap(2).wide()),
            now,
            typed,
            column(rows).gap(8).wide(),
        ])
        .gap(10)
        .padding(14, 14)
        .fill_all()
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        (key.code == keys::ESCAPE).then_some(Message::Clear)
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Change(typed) => {
                self.typed = typed;
                self.problem = None;
            }
            Message::Add(typed) => {
                self.typed += typed;
                self.problem = None;
            }
            Message::Clear => {
                self.typed.clear();
                self.problem = None;
            }
            Message::Result => self.enter(),
            Message::Use(typed) => self.typed = typed,
            Message::Copy(result) => window.copy(Selection::Clipboard, &result),
        }
    }
}

fn main() {
    let words: Vec<String> = std::env::args().skip(1).filter(|it| it != "--").collect();
    let calculator = Calculator {
        typed: words.join(" "),
        ..Calculator::default()
    };
    let result = run(calculator, |desktop| {
        Window::new(&Options {
            title: tr!("Calculator"),
            name: "calculator",
            size: (pixels(desktop, 360), pixels(desktop, 500)),
            smallest: (pixels(desktop, 300), pixels(desktop, 400)),
        })
    });
    if let Err(error) = result {
        complain("calculator", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_are_kept() {
        let mut calculator = Calculator::default();
        for (typed, result) in [("6 * 7", "42"), ("ans / 2", "21")] {
            calculator.typed = typed.into();
            calculator.enter();
            assert_eq!(calculator.typed, result);
        }
        // The same number again is nothing new.
        calculator.enter();
        assert_eq!(calculator.before.len(), 2);
        calculator.typed = "1 /".into();
        calculator.enter();
        assert!(calculator.problem.is_some());
        assert_eq!(calculator.typed, "1 /");
    }
}
