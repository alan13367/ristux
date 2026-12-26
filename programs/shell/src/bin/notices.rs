//! `notices`: shows messages at the corner of the screen. The desktop starts it when one arrives,
//! and it ends when there are none left.

use std::{
    env,
    os::{
        fd::{AsFd, BorrowedFd, FromRawFd},
        unix::net::UnixDatagram,
    },
    process::ExitCode,
    time::{Duration, Instant},
};

use ristux_shell::{
    complain,
    notices::{MOST_BYTES, Notice},
};
use ristux_toolkit::{
    Align, Element, Length, Program, column, icon, icon_button, pixels, row, run_panel,
    settings::{Desktop, Side},
    space, text,
    theme::Paint,
    title,
    window::{Keys, Layer, Place, Window},
};

const WIDTH: i32 = 380;
const GAP: i32 = 10;
/// How many can be seen at the same time. The others wait.
const MOST_SHOWN: usize = 4;
const MOST: usize = 50;
const USUAL_TIME: Duration = Duration::from_secs(7);
const LEAST_TIME: Duration = Duration::from_millis(500);
const LINE: i32 = 18;
const LETTERS_IN_LINE: usize = 44;
const MOST_LINES: usize = 5;

#[derive(Clone, Copy, Debug)]
enum Message {
    Arrived,
    Close(u64),
    Tick,
}

struct Shown {
    number: u64,
    notice: Notice,
    /// When it goes away, from the time at which it can be seen.
    end: Option<Instant>,
}

struct Notices {
    socket: UnixDatagram,
    settings: Desktop,
    last_number: u64,
    /// The oldest one first.
    all: Vec<Shown>,
}

/// About as many lines as the text needs.
fn lines(body: &str) -> usize {
    let lines = body
        .lines()
        .map(|line| line.chars().count().div_ceil(LETTERS_IN_LINE).max(1));
    lines.sum::<usize>().min(MOST_LINES)
}

fn height(notice: &Notice) -> i32 {
    50 + lines(&notice.body) as i32 * LINE
}

impl Notices {
    /// Takes all that have arrived.
    fn take(&mut self) {
        let mut bytes = [0; MOST_BYTES];
        while let Ok(len) = self.socket.recv(&mut bytes) {
            let text = String::from_utf8_lossy(&bytes[..len]);
            let Some(notice) = Notice::from_text(&text) else {
                continue;
            };
            if self.settings.is_quiet && !notice.is_critical {
                continue;
            }
            self.last_number += 1;
            self.all.push(Shown {
                number: self.last_number,
                notice,
                end: None,
            });
        }
        let excess = self.all.len().saturating_sub(MOST);
        self.all.drain(..excess);
        self.start();
    }

    /// The time of those that can be seen now goes by.
    fn start(&mut self) {
        let now = Instant::now();
        let new = self.all.iter_mut().take(MOST_SHOWN);
        for shown in new.filter(|it| it.end.is_none() && !it.notice.is_critical) {
            let millis = shown.notice.millis.filter(|millis| *millis > 0);
            let time = millis.map_or(USUAL_TIME, |it| Duration::from_millis(it.into()));
            shown.end = now.checked_add(time.max(LEAST_TIME));
        }
    }

    fn height(&self) -> i32 {
        let shown = self.all.iter().take(MOST_SHOWN);
        let heights = shown.map(|it| height(&it.notice) + GAP);
        heights.sum::<i32>().max(1)
    }

    fn place(&self) -> Place {
        let px = |length| pixels(&self.settings, length);
        let is_below = self.settings.panels[0].side == Side::Top;
        Place {
            layer: Layer::Overlay,
            size: (px(WIDTH), px(self.height())),
            sides: [is_below, true, !is_below, false],
            margin: [px(GAP), px(GAP), 0, 0],
            room: 0,
            keys: Keys::Never,
        }
    }

    fn card(&self, shown: &Shown) -> Element<Message> {
        let notice = &shown.notice;
        let sign = match (&*notice.icon, notice.is_critical) {
            ("", true) => "triangle-alert",
            ("", false) => "info",
            (name, _) => name,
        };
        let mut words = vec![title(&*notice.title).wide()];
        if !notice.body.is_empty() {
            words.push(text(&*notice.body).wrapped().wide());
        }
        let words = column(words).gap(4).wide();
        let close = Message::Close(shown.number);
        row([
            icon(sign, 22).paint(Paint::Accent),
            words,
            icon_button("x", close),
        ])
        .gap(12)
        .across(Align::Start)
        .wide()
        .height(Length::Fixed(height(notice)))
        .padding(12, 14)
        .radius(12)
        .fill(Paint::Raised)
        .border(Paint::Border)
        .on_click(close)
        .quiet()
    }
}

impl Program for Notices {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let cards = self.all.iter().take(MOST_SHOWN).map(|it| self.card(it));
        let mut cards: Vec<Element<Message>> = cards.collect();
        cards.push(space());
        // The newest one is next to the panel.
        column(cards).gap(GAP).fill_all()
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Arrived => self.take(),
            Message::Close(number) => self.all.retain(|it| it.number != number),
            Message::Tick => {
                let now = Instant::now();
                self.all.retain(|it| it.end.is_none_or(|end| end > now));
            }
        }
        self.start();
        window.set_place(&self.place());
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        vec![(self.socket.as_fd(), Message::Arrived)]
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        let end = self.all.iter().filter_map(|it| it.end).min()?;
        let rest = end.saturating_duration_since(Instant::now());
        Some((rest + Duration::from_millis(1), Message::Tick))
    }

    fn settings(&mut self, settings: &Desktop, window: &mut Window) {
        self.settings = settings.clone();
        window.set_place(&self.place());
    }

    fn is_over(&self) -> bool {
        self.all.is_empty()
    }
}

/// The socket that the desktop has opened.
fn socket() -> Option<UnixDatagram> {
    let number: i32 = env::var("RISTUX_NOTICES").ok()?.parse().ok()?;
    // SAFETY: the desktop has opened it for this program, and nothing else here knows the number.
    (number > 2).then(|| unsafe { UnixDatagram::from_raw_fd(number) })
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let socket = socket().ok_or("this has to be started by the desktop")?;
    socket.set_nonblocking(true)?;
    let mut notices = Notices {
        socket,
        settings: Desktop::read(),
        last_number: 0,
        all: Vec::new(),
    };
    notices.take();
    if notices.all.is_empty() {
        return Ok(());
    }
    let place = notices.place();
    run_panel(notices, |_| Window::new_panel("notices", &place))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain("notices", &error);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_wait_and_go_away() {
        let (socket, theirs) = UnixDatagram::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut notices = Notices {
            socket,
            settings: Desktop::default(),
            last_number: 0,
            all: Vec::new(),
        };
        let mut notice = Notice {
            title: "one".into(),
            ..Notice::default()
        };
        for number in 0..6 {
            notice.is_critical = number == 0;
            theirs.send(notice.to_text().as_bytes()).unwrap();
        }
        theirs.send(b"").unwrap();
        notices.take();
        assert_eq!(notices.all.len(), 6);
        let has_end: Vec<bool> = notices.all.iter().map(|it| it.end.is_some()).collect();
        assert_eq!(has_end, [false, true, true, true, false, false]);
        assert_eq!(notices.height(), 4 * (50 + GAP));
        for _ in 0..2 * MOST {
            theirs.send(notice.to_text().as_bytes()).unwrap();
            notices.take();
        }
        assert_eq!(notices.all.len(), MOST);
    }

    #[test]
    fn long_text_needs_more_lines() {
        assert_eq!((lines(""), lines("a"), lines("a\n\nb")), (0, 1, 3));
        assert_eq!(
            (lines(&"x".repeat(100)), lines(&"x\n".repeat(99))),
            (3, MOST_LINES)
        );
    }
}
