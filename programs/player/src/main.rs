//! `player [FILE]...`: plays music and films. Of one file, it also plays those beside it.
//!
//! `player --no-window FILE...` plays without a window, from a terminal or a script.

mod clock;
mod engine;
mod film;
mod track;

use ristux_language::tr;
use std::{
    cell::RefCell,
    env,
    error::Error,
    os::{fd::BorrowedFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use ristux_shell::{applications, complain, kinds};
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
    film::Screen,
    track::{About, Pictures, Track},
};

const HELP: &str = "\
Usage: player [--no-window] [FILE]...
Play music: MP3, AAC, ALAC, FLAC, Vorbis, and WAV, also in MP4 and Matroska.
Play films in H.264, which the GPU decodes. Another program opens the others.

  -n, --no-window   play the sound of all files one after the other, and end
      --report      end after a film, and say how well it was shown
      --help        show this help

Of one file or directory, the window lists everything beside it. A click on a
film pauses it, and two clicks or F show it on the whole screen.
";
/// In units of elements.
const COVER: i32 = 200;
/// How far an arrow key goes, in seconds.
const JUMP: f64 = 5.0;
/// The height of what is below a film
const BAR: i32 = 56;
/// On the whole screen, it is only there for so long after the pointer has moved.
const BAR_STAYS: Duration = Duration::from_secs(3);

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
    /// The film was clicked so many times.
    Click(u32),
    Fullscreen(bool),
    Moved,
    HideBar,
}

struct Player {
    engine: Engine,
    state: State,
    paths: Vec<PathBuf>,
    current: usize,
    /// The cover in its size on the screen, and the file it is from.
    cover: RefCell<Option<(usize, Rc<Picture>)>>,
    desktop: Desktop,
    /// Where films are shown, after the first one
    screen: Option<Screen>,
    /// The file that `screen` knows of
    known: Option<Arc<About>>,
    is_fullscreen: bool,
    has_bar: bool,
    moved: Instant,
    /// It ends with the film.
    reports: bool,
    is_over: bool,
}

/// The kind of a file, from its name
fn kind(path: &Path) -> &'static str {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    kinds::by_name(&name).unwrap_or_default()
}

fn is_film(path: &Path) -> bool {
    kind(path).starts_with("video/")
}

/// All music or all films in a directory, by name.
fn all_in(directory: &Path, films: bool) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    let paths = entries.map(|entry| entry.path());
    let start = if films { "video/" } else { "audio/" };
    let mut paths: Vec<PathBuf> = paths.filter(|it| kind(it).starts_with(start)).collect();
    paths.sort_unstable();
    paths
}

/// What to play, and what of it first.
fn find(mut paths: Vec<PathBuf>) -> (Vec<PathBuf>, usize) {
    if let [path] = paths.as_slice() {
        if path.is_dir() {
            return (all_in(path, false), 0);
        }
        let around = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => all_in(parent, is_film(path)),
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

    fn shows_film(&self) -> bool {
        let about = self.state.about.as_ref();
        about.is_some_and(|about| matches!(about.film, Pictures::Known(..)))
    }

    /// Lets the film have its part of the window.
    fn place_film(&self, window: &Window) {
        if let Some(screen) = &self.screen {
            let (width, height) = window.size();
            let bar = if self.has_bar { pixels(&self.desktop, BAR) } else { 0 };
            screen.set_area((width, (height - bar).max(1)));
        }
    }

    /// Shows the film of a new file.
    fn show_film(&mut self, window: &Window) {
        let is_known = match (&self.known, &self.state.about) {
            (Some(known), Some(about)) => Arc::ptr_eq(known, about),
            (known, about) => known.is_none() && about.is_none(),
        };
        if is_known {
            return;
        }
        self.known.clone_from(&self.state.about);
        let path = self.paths.get(self.current).filter(|_| self.shows_film());
        if path.is_some() && self.screen.is_none() {
            let clock = Arc::clone(&self.engine.clock);
            let screen = window.inlay().and_then(|inlay| {
                Ok(Screen::new(inlay, clock, self.engine.complainer()?)?)
            });
            match screen {
                Ok(screen) => self.screen = Some(screen),
                Err(error) => {
                    self.engine.clock.be_ready();
                    self.state.problem = Some(error.to_string());
                }
            }
        }
        if let Some(screen) = &self.screen {
            screen.open(path.map(PathBuf::as_path));
        }
        self.place_film(window);
    }

    fn time(&self, seconds: Option<f64>) -> Element<Message> {
        text(seconds.map(clock).unwrap_or_default())
            .text_size(12.0)
            .paint(Paint::Dim)
    }

    /// Where it is, how long it is, and a way to go somewhere else
    fn place(&self) -> Element<Message> {
        let about = self.state.about.as_ref();
        let length = about.and_then(|about| about.length);
        let part = length.map_or(0.0, |length| (self.state.position / length) as f32);
        row([
            self.time(Some(self.state.position)),
            slider(part.clamp(0.0, 1.0), Message::Seek)
                .wide()
                .off(length.is_none()),
            self.time(length),
        ])
        .gap(10)
        .wide()
        .across(Align::Middle)
    }

    fn play_button(&self) -> Element<Message> {
        let name = match self.state.is_playing {
            true => "pause",
            false => "play",
        };
        icon_button(name, Message::Toggle)
    }

    fn film_view(&self) -> Element<Message> {
        // The film is above this.
        let film = space()
            .fill_all()
            .label(self.title())
            .on_press(|_, count| Message::Click(count));
        if !self.has_bar {
            return film;
        }
        let is_alone = self.paths.len() < 2;
        let middle = match &self.state.problem {
            Some(problem) => row([text(&**problem).paint(Paint::Danger)]).wide(),
            None => self.place(),
        };
        let size = match self.is_fullscreen {
            true => "minimize",
            false => "maximize",
        };
        let bar = row([
            icon_button("skip-back", Message::Go(-1)).off(is_alone),
            self.play_button(),
            icon_button("skip-forward", Message::Go(1)).off(is_alone),
            middle,
            icon_button(size, Message::Fullscreen(!self.is_fullscreen)),
        ])
        .gap(10)
        .size(0, BAR)
        .wide()
        .padding(0, 14)
        .across(Align::Middle);
        column([film, bar]).fill_all()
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
        if self.shows_film() {
            return self.film_view();
        }
        let about = self.state.about.as_ref();
        let words = about.map(|about| {
            let words = [&about.artist, &about.album].into_iter().flatten();
            words.map(String::as_str).collect::<Vec<_>>().join(" – ")
        });
        let is_unknown = about.is_some_and(|about| about.film == Pictures::Unknown);
        let below = match &self.state.problem {
            Some(problem) => text(&**problem).paint(Paint::Danger),
            None if is_unknown => {
                text(tr!("There is only sound, because there is no decoder for this film."))
                    .paint(Paint::Dim)
            }
            None => text(words.unwrap_or_default()).paint(Paint::Dim),
        };
        let is_alone = self.paths.len() < 2;
        let buttons = row([
            icon_button("skip-back", Message::Go(-1)).off(is_alone),
            self.play_button()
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
            self.place(),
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
            let hint = tr!("Open music or a film from the files, or with `player FILE`.");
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
                let goes_on = self.state.has_ended && !self.shows_film() || is_broken;
                self.show_film(window);
                if self.reports && (self.state.has_ended || self.state.problem.is_some()) {
                    self.is_over = true;
                }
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
            Message::Click(count) => {
                // The second click takes back what the first one did.
                self.engine.play(!self.state.is_playing);
                if count == 2 {
                    window.set_fullscreen(!self.is_fullscreen);
                }
            }
            Message::Fullscreen(is_wanted) => window.set_fullscreen(is_wanted),
            Message::Moved => {
                self.moved = Instant::now();
                self.has_bar = true;
                self.place_film(window);
            }
            Message::HideBar => {
                self.has_bar = self.moved.elapsed() < BAR_STAYS;
                self.place_film(window);
            }
        }
        window.set_title(&self.title());
        window.stay_awake(self.shows_film() && self.state.is_playing);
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
            keys::ESCAPE if self.is_fullscreen => Message::Fullscreen(false),
            keys::F | keys::F11 if self.shows_film() => Message::Fullscreen(!self.is_fullscreen),
            _ => return None,
        })
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        vec![(self.engine.bell(), Message::News)]
    }

    fn settings(&mut self, desktop: &Desktop, window: &mut Window) {
        self.desktop = desktop.clone();
        *self.cover.borrow_mut() = None;
        self.place_film(window);
    }

    fn resized(&mut self, window: &mut Window) {
        self.is_fullscreen = window.is_fullscreen();
        self.has_bar = true;
        self.moved = Instant::now();
        self.place_film(window);
    }

    fn moved(&self) -> Option<Message> {
        let is_new = !self.has_bar || self.moved.elapsed() > BAR_STAYS / 3;
        (self.is_fullscreen && is_new).then_some(Message::Moved)
    }

    fn hides_pointer(&self) -> bool {
        self.shows_film() && !self.has_bar
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        let can_hide = self.shows_film() && self.state.is_playing && self.state.problem.is_none();
        let left = BAR_STAYS.saturating_sub(self.moved.elapsed());
        (self.is_fullscreen && self.has_bar && can_hide).then_some((left, Message::HideBar))
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

/// Starts another program for a film for which there is no decoder here, if there is one.
fn hand_over(path: &Path) {
    let is_unknown = |track: &Track| track.about.film == Pictures::Unknown;
    if Track::open(path).as_ref().is_ok_and(|it| !is_unknown(it)) {
        return;
    }
    let mut programs = applications::all();
    programs.retain(|app| !app.command(&[]).iter().any(|word| word.ends_with("/player")));
    let program = kinds::opener(&programs, kind(path));
    let command = program.map(|app| app.command(&[path.into()]));
    if let Some([program, words @ ..]) = command.as_deref() {
        let error = Command::new(program).args(words).exec();
        eprintln!("player: {program}: {error}");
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
    let (mut has_window, mut reports) = (true, false);
    let mut paths = Vec::new();
    let mut is_option = true;
    for word in env::args_os().skip(1) {
        match word.to_str() {
            Some("--") if is_option => is_option = false,
            Some("-n" | "--no-window") if is_option => has_window = false,
            Some("--report") if is_option => reports = true,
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
    let shows_film = paths.first().is_some_and(|path| is_film(path));
    if let [path] = paths.as_slice()
        && shows_film
        && !reports
    {
        hand_over(path);
    }
    let (size, lowest) = match shows_film {
        true => ((960, 540 + BAR), 240),
        false => ((420, 600), 420),
    };
    let result: Result<(), Box<dyn Error>> = Engine::new().map_err(Into::into).and_then(|engine| {
        let (paths, first) = find(paths);
        let mut player = Player {
            engine,
            state: State::default(),
            paths,
            current: first,
            cover: RefCell::new(None),
            desktop: Desktop::default(),
            screen: None,
            known: None,
            is_fullscreen: false,
            has_bar: true,
            moved: Instant::now(),
            reports,
            is_over: false,
        };
        player.open(first);
        let title = player.title();
        run(&mut player, |desktop| {
            Window::new(&Options {
                title: &title,
                name: "player",
                size: (pixels(desktop, size.0), pixels(desktop, size.1)),
                smallest: (pixels(desktop, 320), pixels(desktop, lowest)),
            })
        })?;
        if reports {
            print_report(&player);
        }
        Ok(())
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain("player", &error);
            ExitCode::FAILURE
        }
    }
}

fn print_report(player: &Player) {
    let report = player.screen.as_ref().map(Screen::report);
    let report = report.unwrap_or_default();
    let away = report.away / f64::from(report.shown.max(1));
    println!(
        "{} pictures shown, {} left out; {:.1} ms from the sound, at most {:.1} ms",
        report.shown,
        report.left_out,
        away * 1000.0,
        report.most_away * 1000.0
    );
    if let Some(problem) = &player.state.problem {
        println!("problem: {problem}");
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
        for name in ["b.mp3", "a.FLAC", "c.txt", "d.wav", "e.mkv", "f.mp4"] {
            std::fs::write(path(name), "").unwrap();
        }
        let all = vec![path("a.FLAC"), path("b.mp3"), path("d.wav")];
        assert_eq!(find(vec![path("b.mp3")]), (all.clone(), 1));
        assert_eq!(find(vec![directory.clone()]), (all, 0));
        // Whoever names a file means it, whatever its name is.
        assert_eq!(find(vec![path("c.txt")]), (vec![path("c.txt")], 0));
        let films = vec![path("e.mkv"), path("f.mp4")];
        assert_eq!(find(vec![path("f.mp4")]), (films, 1));
        let two = vec![path("d.wav"), path("a.FLAC")];
        assert_eq!(find(two.clone()), (two, 0));
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
