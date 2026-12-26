//! `player [FILE]...`: plays music. Of one file, it also plays those beside it.
//!
//! `player --no-window FILE...` plays without a window, from a terminal or a script.

mod engine;
mod track;

use ristux_language::tr;
use std::{
    cell::RefCell,
    env,
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
};

use ristux_shell::{complain, kinds};
use ristux_toolkit::{
    Align, Element, Program, column,
    drawing::{paint::Picture, pictures},
    icon, icon_button, keys, line, list, picture, pixels, row, run,
    settings::Desktop,
    slider, space, text,
    theme::Paint,
    title,
    window::{Key, Options, Window},
};

use crate::{
    engine::{Engine, Output, State},
    track::Track,
};

const HELP: &str = "\
Usage: player [--no-window] [FILE]...
Play music: MP3, AAC, ALAC, FLAC, Vorbis, and WAV, also in MP4 and Matroska.

  -n, --no-window   play all files one after the other, and end
      --help        show this help

Of one file or directory, the window lists everything beside it.
";
/// In units of elements.
const COVER: i32 = 200;
/// How far an arrow key goes, in seconds.
const JUMP: f64 = 5.0;

#[derive(Clone, Debug)]
enum Message {
    /// The thread has said something.
    News,
    Toggle,
    Go(isize),
    Open(usize),
    /// A part of the whole length.
    Seek(f32),
    Jump(f64),
}

struct Player {
    engine: Engine,
    state: State,
    paths: Vec<PathBuf>,
    current: usize,
    /// The cover in its size on the screen, and the file it is from.
    cover: RefCell<Option<(usize, Rc<Picture>)>>,
    desktop: Desktop,
}

fn is_music(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    kinds::by_name(&name).is_some_and(|kind| kind.starts_with("audio/"))
}

/// All music in a directory, by name.
fn music_in(directory: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    let paths = entries.map(|entry| entry.path());
    let mut paths: Vec<PathBuf> = paths.filter(|path| is_music(path)).collect();
    paths.sort_unstable();
    paths
}

/// What to play, and what of it first.
fn find(mut paths: Vec<PathBuf>) -> (Vec<PathBuf>, usize) {
    if let [path] = paths.as_slice() {
        if path.is_dir() {
            return (music_in(path), 0);
        }
        let around = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => music_in(parent),
            _ => Vec::new(),
        };
        if let Some(at) = around.iter().position(|it| it == path) {
            return (around, at);
        }
    }
    paths.retain(|path| !path.is_dir());
    (paths, 0)
}

fn clock(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    match seconds / 3600 {
        0 => format!("{}:{:02}", seconds / 60, seconds % 60),
        hours => format!("{hours}:{:02}:{:02}", seconds / 60 % 60, seconds % 60),
    }
}

fn name_of(path: &Path) -> String {
    let name = path.file_stem().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

impl Player {
    fn open(&mut self, at: usize) {
        if let Some(path) = self.paths.get(at) {
            self.current = at;
            self.engine.open(path);
        }
    }

    fn title(&self) -> String {
        let about = self.state.about.as_ref();
        let title = about.and_then(|about| about.title.clone());
        let name = || self.paths.get(self.current).map(|path| name_of(path));
        title.or_else(name).unwrap_or(tr!("Player").into())
    }

    fn cover(&self) -> Element<Message> {
        let about = self.state.about.as_ref();
        let cover = about.and_then(|about| about.cover.as_ref());
        let Some(cover) = cover else {
            return row([icon("music", 72).paint(Paint::Dim)])
                .size(COVER, COVER)
                .centered()
                .radius(14)
                .fill(Paint::Raised);
        };
        let mut known = self.cover.borrow_mut();
        if let Some((_, scaled)) = known.as_ref().filter(|it| it.0 == self.current) {
            return picture(Rc::clone(scaled));
        }
        let size = pixels(&self.desktop, COVER);
        let longest = cover.width.max(cover.height).max(1);
        let side = |side: i32| (i64::from(side) * i64::from(size) / i64::from(longest)).max(1);
        let (width, height) = (side(cover.width) as i32, side(cover.height) as i32);
        let scaled = Rc::new(pictures::scaled(cover, width, height));
        *known = Some((self.current, Rc::clone(&scaled)));
        picture(scaled)
    }
}

impl Program for Player {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let about = self.state.about.as_ref();
        let words = about.map(|about| {
            let words = [&about.artist, &about.album].into_iter().flatten();
            words.map(String::as_str).collect::<Vec<_>>().join(" – ")
        });
        let below = match &self.state.problem {
            Some(problem) => text(&**problem).paint(Paint::Danger),
            None => text(words.unwrap_or_default()).paint(Paint::Dim),
        };
        let length = about.and_then(|about| about.length);
        let part = length.map_or(0.0, |length| (self.state.position / length) as f32);
        let time = |seconds: Option<f64>| {
            text(seconds.map(clock).unwrap_or_default())
                .text_size(12.0)
                .paint(Paint::Dim)
        };
        let place = row([
            time(Some(self.state.position)),
            slider(part.clamp(0.0, 1.0), Message::Seek)
                .wide()
                .off(length.is_none()),
            time(length),
        ])
        .gap(10)
        .wide()
        .across(Align::Middle);
        let is_alone = self.paths.len() < 2;
        let main = if self.state.is_playing {
            "pause"
        } else {
            "play"
        };
        let buttons = row([
            icon_button("skip-back", Message::Go(-1)).off(is_alone),
            icon_button(main, Message::Toggle)
                .size(48, 48)
                .radius(24)
                .fill(Paint::Raised)
                .border(Paint::Border)
                .off(self.paths.is_empty()),
            icon_button("skip-forward", Message::Go(1)).off(is_alone),
        ])
        .gap(18)
        .across(Align::Middle);
        let top = column([
            self.cover(),
            title(self.title()).text_size(17.0),
            below,
            place,
            buttons,
        ])
        .gap(10)
        .wide()
        .padding(18, 24)
        .across(Align::Middle);

        let names: Vec<String> = self.paths.iter().map(|path| name_of(path)).collect();
        let current = self.current;
        let rows = list(names.len(), 34, Some(current), move |number| {
            let name = text(&*names[number]).wide();
            let mark = match number == current {
                true => icon("volume-2", 14).paint(Paint::Accent),
                false => space().size(14, 14),
            };
            let row = row([mark, name])
                .gap(10)
                .fill_all()
                .padding(0, 12)
                .radius(7)
                .across(Align::Middle)
                .on_click(Message::Open(number));
            if number == current {
                row.fill(Paint::Chosen)
            } else {
                row
            }
        });
        let mut parts = vec![top];
        if self.paths.is_empty() {
            let hint = tr!("Open music from the files, or with `player FILE`.");
            parts.push(row([text(hint).paint(Paint::Dim)]).wide().centered());
        } else if !is_alone {
            parts.extend([line(), rows.padding(8, 8)]);
        }
        column(parts).fill_all()
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::News => {
                self.state = self.engine.state();
                // A file that cannot be played does not hold up the others.
                let is_broken = self.state.problem.is_some() && self.state.about.is_none();
                let goes_on = self.state.has_ended || is_broken;
                if goes_on && self.current + 1 < self.paths.len() {
                    self.open(self.current + 1);
                }
            }
            Message::Toggle => self.engine.play(!self.state.is_playing),
            Message::Go(by) => {
                // After some seconds, the way back leads to the start first.
                if by < 0 && self.state.position > 3.0 {
                    self.engine.seek(0.0);
                } else if !self.paths.is_empty() {
                    let count = self.paths.len() as isize;
                    self.open((self.current as isize + by).rem_euclid(count) as usize);
                }
            }
            Message::Open(at) => self.open(at),
            Message::Seek(part) => {
                let length = self.state.about.as_ref().and_then(|about| about.length);
                if let Some(length) = length {
                    self.state.position = length * f64::from(part);
                    self.engine.seek(self.state.position);
                }
            }
            Message::Jump(by) => {
                self.state.position = (self.state.position + by).max(0.0);
                self.engine.seek(self.state.position);
            }
        }
        window.set_title(&self.title());
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        if key.held.ctrl || key.held.alt {
            return None;
        }
        Some(match key.code {
            keys::SPACE => Message::Toggle,
            keys::LEFT => Message::Jump(-JUMP),
            keys::RIGHT => Message::Jump(JUMP),
            keys::UP | keys::PAGE_UP => Message::Go(-1),
            keys::DOWN | keys::PAGE_DOWN => Message::Go(1),
            _ => return None,
        })
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        vec![(self.engine.bell(), Message::News)]
    }

    fn settings(&mut self, desktop: &Desktop, _: &mut Window) {
        self.desktop = desktop.clone();
        *self.cover.borrow_mut() = None;
    }
}

/// Plays one file after the other, and says what it plays.
fn play_all(paths: &[PathBuf]) -> ExitCode {
    let mut status = ExitCode::SUCCESS;
    for path in paths {
        let result = Track::open(path).and_then(|mut track| {
            let title = track.about.title.take().unwrap_or_else(|| name_of(path));
            let artist = track.about.artist.take();
            let artist = artist.map(|artist| format!("{artist} – "));
            let length = track.about.length.map(|it| format!(" ({})", clock(it)));
            let (artist, length) = (artist.unwrap_or_default(), length.unwrap_or_default());
            println!("{artist}{title}{length}");
            let mut output = Output::new(track.rate)?;
            let mut rate = track.rate;
            loop {
                output.play(track.pairs())?;
                if track.read()?.is_empty() {
                    break;
                }
                if track.rate != rate {
                    output.finish()?;
                    output = Output::new(track.rate)?;
                    rate = track.rate;
                }
            }
            Ok(output.finish()?)
        });
        if let Err(error) = result {
            eprintln!("player: {}: {error}", path.display());
            status = ExitCode::FAILURE;
        }
    }
    status
}

fn main() -> ExitCode {
    let mut has_window = true;
    let mut paths = Vec::new();
    let mut is_option = true;
    for word in env::args_os().skip(1) {
        match word.to_str() {
            Some("--") if is_option => is_option = false,
            Some("-n" | "--no-window") if is_option => has_window = false,
            Some("--help") if is_option => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            Some(option) if is_option && option.len() > 1 && option.starts_with('-') => {
                eprintln!("player: unknown option `{option}`\n{HELP}");
                return ExitCode::from(2);
            }
            _ => {
                let path = PathBuf::from(word);
                paths.push(std::path::absolute(&path).unwrap_or(path));
            }
        }
    }
    if !has_window {
        return play_all(&paths);
    }
    let result = Engine::new().map_err(Into::into).and_then(|engine| {
        let (paths, first) = find(paths);
        let mut player = Player {
            engine,
            state: State::default(),
            paths,
            current: first,
            cover: RefCell::new(None),
            desktop: Desktop::default(),
        };
        player.open(first);
        let title = player.title();
        run(player, |desktop| {
            Window::new(&Options {
                title: &title,
                name: "player",
                size: (pixels(desktop, 420), pixels(desktop, 600)),
                smallest: (pixels(desktop, 320), pixels(desktop, 420)),
            })
        })
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain("player", &error);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_short() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(125.9), "2:05");
        assert_eq!(clock(3725.0), "1:02:05");
    }

    #[test]
    fn what_is_beside_a_file_is_played_too() {
        let directory = env::temp_dir().join(format!("player-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = |name: &str| directory.join(name);
        for name in ["b.mp3", "a.FLAC", "c.txt", "d.wav"] {
            std::fs::write(path(name), "").unwrap();
        }
        let all = vec![path("a.FLAC"), path("b.mp3"), path("d.wav")];
        assert_eq!(find(vec![path("b.mp3")]), (all.clone(), 1));
        assert_eq!(find(vec![directory.clone()]), (all, 0));
        // Whoever names a file means it, whatever its name is.
        assert_eq!(find(vec![path("c.txt")]), (vec![path("c.txt")], 0));
        let two = vec![path("d.wav"), path("a.FLAC")];
        assert_eq!(find(two.clone()), (two, 0));
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
