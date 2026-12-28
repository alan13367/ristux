//! The page for the size of the screen.
//!
//! The desktop shows a new size only for a while. If nobody says here that it can be seen, the old
//! one comes back, first by this program, and otherwise by the desktop.

use std::time::{Duration, Instant};

use ristux_language::tr;
use ristux_toolkit::{
    Element, button, main_button, row,
    settings::{ScreenSize, Settings},
    text,
    theme::Paint,
    window::Window,
};

use ristux_shell::parts::{group, setting};

use crate::Message;

/// How long the user has to answer.
const TRIAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug)]
pub enum Change {
    Try(ScreenSize),
    Keep,
    Back,
}

#[derive(Default)]
pub struct Sizes {
    all: Vec<ScreenSize>,
    trial: Option<(ScreenSize, Instant)>,
}

impl Sizes {
    /// Takes what the desktop says about the screen.
    pub fn look(&mut self, window: &Window) {
        let sizes = window.screen_sizes().iter();
        self.all = sizes
            .map(|&(width, height, rate)| ScreenSize { width, height, rate })
            .collect();
    }

    pub fn has_trial(&self) -> bool {
        self.trial.is_some()
    }

    /// What there is to change once the time is over.
    pub fn is_late(&self) -> bool {
        self.trial.is_some_and(|(_, start)| start.elapsed() >= TRIAL)
    }

    pub fn update(&mut self, change: Change, file: &mut Settings) {
        match change {
            Change::Try(size) => {
                self.trial = Some((size, Instant::now()));
                file.set("screen", "try", &size.to_string());
            }
            Change::Keep => {
                if let Some((size, _)) = self.trial.take() {
                    file.set("screen", "size", &size.to_string());
                }
                file.remove("screen", "try");
            }
            Change::Back => {
                self.trial = None;
                file.remove("screen", "try");
            }
        }
    }

    pub fn view(&self) -> Vec<Element<Message>> {
        let now = self.all.first().copied();
        let mut parts = Vec::new();
        if let Some((_, start)) = self.trial {
            let left = TRIAL.saturating_sub(start.elapsed()).as_secs() + 1;
            let comment = tr!("The old one comes back in {} s.", left);
            let buttons = row([
                button(tr!("Go back"), Message::Size(Change::Back)),
                main_button(tr!("Keep it"), Message::Size(Change::Keep)),
            ]);
            parts.push(group([setting(
                tr!("Can you see this well?"),
                &comment,
                buttons.gap(8),
            )]));
        }
        // Each size once, with all rates that it can have.
        let mut sizes: Vec<(i32, i32)> = Vec::new();
        for size in &self.all {
            if !sizes.contains(&(size.width, size.height)) {
                sizes.push((size.width, size.height));
            }
        }
        sizes.sort_unstable_by_key(|(width, height)| std::cmp::Reverse((width * height, *width)));
        let is_only_one = self.all.len() < 2;
        parts.push(group(sizes.into_iter().map(|(width, height)| {
            let mut rates: Vec<ScreenSize> = self.all.clone();
            rates.retain(|it| (it.width, it.height) == (width, height));
            rates.sort_unstable_by_key(|it| it.rate);
            let rates = rates.into_iter().map(|size| {
                let label = format!("{} Hz", size.rate);
                let choose = Message::Size(Change::Try(size));
                let name = format!("{width} × {height}, {label}");
                let button = button(label, choose).name(name);
                if Some(size) == now {
                    button.fill(Paint::Chosen)
                } else {
                    button
                }
            });
            setting(&format!("{width} × {height}"), "", row(rates).gap(6))
        })));
        let comment = if is_only_one {
            tr!("This computer can only use the size with which it has started.")
        } else {
            tr!("Large screens are easier to read with larger text, which is in “Appearance”.")
        };
        parts.push(text(comment).text_size(12.0).paint(Paint::Dim).wrapped());
        parts
    }
}
