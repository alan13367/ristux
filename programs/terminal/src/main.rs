//! `terminal`: a terminal in a window of the desktop.
//!
//! `terminal [-d DIRECTORY] [-t TITLE] [-e PROGRAM [ARGUMENT...]]` starts the shell of the user,
//! or a program, and ends with it.

mod boxes;
mod keys;
mod marked;
mod view;

use ristux_language::tr;
use std::{
    env,
    error::Error,
    ffi::OsString,
    os::fd::AsFd,
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use ristux_drawing::text::Fonts;
use ristux_pty::{Decoder, Shell, command};
use ristux_settings::{Desktop, Watcher};
use ristux_shell::notices::Notice;
use ristux_terminal::{Mouse, Terminal};
use ristux_window::{
    Description, Event, Held, Key, LEFT_BUTTON, MIDDLE_BUTTON, Options, Pointer, Selection, Shape, Things,
    Window, Wish, files, watch,
};

use crate::{
    marked::{By, Marked},
    view::View,
};

const USAGE: &str = "usage: terminal [-d DIRECTORY] [-t TITLE] [-e PROGRAM [ARGUMENT...]]";
/// How many lines stay after they have left the screen.
const MOST_HISTORY: usize = 10_000;
/// How far a step of the wheel goes.
const WHEEL_LINES: usize = 3;
/// A program that says it is in the middle of a picture may forget to finish it.
const LONGEST_DRAWING: Duration = Duration::from_millis(200);
/// How much is read before the window is looked at again.
const MOST_AT_ONCE: usize = 256 * 1024;

#[derive(Default)]
struct Wishes {
    directory: Option<PathBuf>,
    title: Option<String>,
    command: Vec<OsString>,
}

fn read_arguments(mut arguments: impl Iterator<Item = OsString>) -> Result<Wishes, String> {
    let mut wishes = Wishes::default();
    while let Some(argument) = arguments.next() {
        let text = argument.to_string_lossy();
        let mut value = || {
            let missing = || format!("{text} needs a value\n{USAGE}");
            arguments.next().ok_or_else(missing)
        };
        match &*text {
            "-d" | "--directory" => wishes.directory = Some(value()?.into()),
            "-t" | "--title" => wishes.title = Some(value()?.to_string_lossy().into_owned()),
            "-e" | "--" => {
                wishes.command = vec![value()?];
                wishes.command.extend(arguments);
                break;
            }
            _ => return Err(format!("unknown argument: {text}\n{USAGE}")),
        }
    }
    if wishes.command.is_empty() {
        let shell = env::var_os("SHELL").filter(|shell| !shell.is_empty());
        wishes.command = vec![shell.unwrap_or_else(|| "/bin/sh".into())];
    }
    Ok(wishes)
}

struct App {
    window: Window,
    settings: Desktop,
    /// Without it, changes of the settings are seen at the next start.
    watcher: Option<Watcher>,
    terminal: Terminal,
    shell: Shell,
    view: View,
    decoder: Decoder,
    /// How many lines before the end the window shows.
    back: usize,
    marked: Marked,
    /// The button that is held, and whether the program in the terminal hears of it.
    held: Option<(u32, bool)>,
    last_place: (usize, usize),
    title: Option<String>,
    is_dirty: bool,
    drawing_since: Option<Instant>,
    is_over: bool,
}

impl App {
    fn new(wishes: Wishes) -> Result<Self, Box<dyn Error>> {
        let settings = Desktop::read();
        ristux_language::choose(settings.language.as_deref());
        let mut view = View::new(Fonts::default(), settings.terminal_text_size);
        view.choose_font(settings.terminal_font.as_deref());
        let name = wishes.title.as_deref().unwrap_or(tr!("Terminal"));
        let window = Window::new(&Options {
            title: name,
            name: "terminal",
            size: view.window_size((26, 90)),
            smallest: view.window_size((2, 10)),
        })?;
        let size = view.grid(window.size());
        let mut terminal = Terminal::new(size.0, size.1);
        terminal.most_history = MOST_HISTORY;
        terminal.returns_at_line_end = false;
        terminal.scheme = view::SCHEME;
        let shell = Shell::start(command(&wishes.command, wishes.directory.as_deref()), size)
            .map_err(|error| format!("{}: {error}", wishes.command[0].display()))?;
        Ok(Self {
            window,
            settings,
            watcher: Watcher::new(&ristux_settings::path()).ok(),
            terminal,
            shell,
            view,
            decoder: Decoder::default(),
            back: 0,
            marked: Marked::default(),
            held: None,
            last_place: (0, 0),
            title: wishes.title,
            is_dirty: true,
            drawing_since: None,
            is_over: false,
        })
    }

    fn run(&mut self) -> Result<u8, Box<dyn Error>> {
        loop {
            while let Some(event) = self.window.next_event() {
                self.event(event)?;
            }
            if self.is_over {
                // The kernel hangs up when the terminal closes.
                return Ok(0);
            }
            let timeout = self.draw()?;
            let mut files = vec![
                watch(self.shell.terminal(), false),
                watch(self.shell.end(), false),
            ];
            let has_input = self.shell.has_input();
            files.extend(has_input.then(|| watch(self.shell.terminal(), true)));
            let watcher = self.watcher.as_ref();
            files.extend(watcher.map(|watcher| watch(watcher.as_fd(), false)));
            self.window.wait(&mut files, timeout)?;
            let ready: Vec<bool> = files.iter().map(|file| file.is_ready).collect();
            drop(files);
            let (output, end, input) = (ready[0], ready[1], has_input && ready[2]);
            if let Some(watcher) = watcher
                && ready.last() == Some(&true)
            {
                watcher.clear();
                self.apply_settings()?;
            }
            if input {
                self.shell.write();
            }
            if output {
                self.read();
            }
            if end {
                return Ok(self.shell.status());
            }
        }
    }

    fn apply_settings(&mut self) -> Result<(), Box<dyn Error>> {
        let before = self.settings.terminal_text_size;
        self.settings = Desktop::read();
        ristux_language::choose(self.settings.language.as_deref());
        if self
            .view
            .choose_font(self.settings.terminal_font.as_deref())
        {
            self.resize()?;
        }
        // Who has chosen another size for this window keeps it.
        if self.view.size == before && self.settings.terminal_text_size != before {
            self.zoom(self.settings.terminal_text_size - before)?;
        }
        Ok(())
    }

    /// Shows what is new, or says how long that can wait.
    fn draw(&mut self) -> Result<Option<Duration>, Box<dyn Error>> {
        if !self.is_dirty || !self.window.can_show() {
            return Ok(None);
        }
        if self.terminal.modes.is_drawing {
            let since = *self.drawing_since.get_or_insert_with(Instant::now);
            let rest = LONGEST_DRAWING.saturating_sub(since.elapsed());
            if !rest.is_zero() {
                return Ok(Some(rest));
            }
        }
        self.drawing_since = None;
        self.is_dirty = false;
        let has_focus = self.window.has_focus();
        let changes = self.view.draw(
            self.window.picture(),
            &self.terminal,
            self.back,
            &self.marked,
            has_focus,
        );
        self.window.show(&changes)?;
        if self.title.is_none() {
            let title = match self.terminal.title() {
                "" => tr!("Terminal"),
                title => title,
            };
            self.window.set_title(title);
        }
        Ok(None)
    }

    /// Passes on a message for the user, unless the user is looking at this window.
    fn pass_notice(&mut self) {
        let Some((title, body)) = self.terminal.take_notice() else {
            return;
        };
        if self.window.has_focus() {
            return;
        }
        let title = [&*title, self.terminal.title(), tr!("Terminal")]
            .into_iter()
            .find(|it| !it.is_empty());
        let notice = Notice {
            title: title.unwrap_or_default().into(),
            body,
            icon: "square-terminal".into(),
            ..Notice::default()
        };
        // When too many wait already, this one is lost.
        let _ = notice.send();
    }

    /// Reads what the program writes.
    fn read(&mut self) {
        let mut bytes = [0; 16 * 1024];
        let mut count = 0;
        let gone = self.terminal.gone;
        while count < MOST_AT_ONCE {
            match self.shell.read(&mut bytes) {
                Some(0) => break,
                Some(len) => {
                    count += len;
                    let terminal = &mut self.terminal;
                    self.decoder
                        .decode(&bytes[..len], |character| terminal.write(character));
                }
                // The end of the program comes, too.
                None => {
                    std::thread::sleep(Duration::from_millis(1));
                    break;
                }
            }
        }
        self.pass_notice();
        let replies = self.terminal.take_replies();
        if !replies.is_empty() {
            self.shell.type_text(&replies);
        }
        // Who looks at earlier lines still sees the same ones.
        if self.back > 0 {
            self.back += (self.terminal.gone - gone) as usize;
        }
        self.back = self.back.min(self.terminal.history().len());
        self.is_dirty |= count > 0;
    }

    fn event(&mut self, event: Event) -> Result<(), Box<dyn Error>> {
        match event {
            Event::Resized => self.resize()?,
            Event::Close => self.is_over = true,
            Event::Focus(has_focus) => {
                self.is_dirty = true;
                if self.terminal.modes.tells_focus {
                    self.shell
                        .type_text(if has_focus { b"\x1b[I" } else { b"\x1b[O" });
                }
            }
            Event::Key(key) => self.key(&key)?,
            Event::Pointer(pointer, place, held) => self.pointer(pointer, place, held)?,
            Event::Pasted(text) => {
                self.look_at_end();
                let text = keys::pasted(&text, &self.terminal.modes);
                self.shell.type_text(&text);
            }
            Event::Above(..) => self.window.wish(Wish::Copy),
            Event::Dropped(dropped) => {
                let text = match dropped.things {
                    Things::Files(paths) => files::for_shell(&paths),
                    Things::Text(text) => text,
                };
                self.look_at_end();
                let text = keys::pasted(text.as_bytes(), &self.terminal.modes);
                self.shell.type_text(&text);
            }
            Event::Asked(number) => self.window.describe(number, &self.describe())?,
            Event::Gone | Event::Others | Event::Replaced => {}
        }
        Ok(())
    }

    /// The rows that can be seen, for whoever does not look at the picture.
    fn describe(&self) -> Description {
        let mut all = Description::default();
        let columns = self.terminal.columns;
        let history = self.terminal.history();
        let earlier = history.iter().skip(history.len() - self.back);
        let rows = earlier.map(Vec::as_slice);
        let rows = rows.chain(self.terminal.cells().chunks(columns));
        let cursor = self.terminal.position().0 + self.back;
        for (number, row) in rows.take(self.terminal.rows).enumerate() {
            let text: String = row
                .iter()
                .filter(|cell| !cell.is_tail())
                .map(|cell| match cell.has(ristux_terminal::HIDDEN) {
                    true => ' ',
                    false => cell.character,
                })
                .collect();
            let is_here = number == cursor;
            if is_here || !text.trim().is_empty() {
                let (place, size) = self.view.row(number, columns);
                let more = if is_here { "cursor" } else { "" };
                all.add(place, size, "line", text.trim_end(), more);
            }
        }
        all
    }

    fn resize(&mut self) -> Result<(), Box<dyn Error>> {
        self.view.set_text_size(self.view.size);
        let (rows, columns) = self.view.grid(self.window.size());
        self.is_dirty = true;
        if (rows, columns) != (self.terminal.rows, self.terminal.columns) {
            self.terminal.resize(rows, columns);
            self.marked.clear();
            self.back = self.back.min(self.terminal.history().len());
            self.shell.set_size((rows, columns))?;
        }
        Ok(())
    }

    fn look_at_end(&mut self) {
        self.is_dirty |= self.back != 0;
        self.back = 0;
    }

    fn scroll(&mut self, lines: isize) {
        let most = self.terminal.history().len();
        let back = self.back.saturating_add_signed(lines).min(most);
        self.is_dirty |= self.back != back;
        self.back = back;
    }

    /// Keys for the terminal itself. Returns whether it was one.
    fn shortcut(&mut self, key: &Key) -> Result<bool, Box<dyn Error>> {
        const INSERT: u16 = 110;
        const PAGE_UP: u16 = 104;
        const PAGE_DOWN: u16 = 109;
        const HOME: u16 = 102;
        const END: u16 = 107;
        const F11: u16 = 87;
        let page = self.terminal.rows as isize - 1;
        let Held {
            shift, ctrl, alt, ..
        } = key.held;
        let sign = key.sign.to_ascii_lowercase();
        match (ctrl, shift, alt, key.code) {
            (false, true, false, PAGE_UP) => self.scroll(page),
            (false, true, false, PAGE_DOWN) => self.scroll(-page),
            (false, true, false, HOME) => self.scroll(isize::MAX),
            (false, true, false, END) => self.scroll(isize::MIN),
            (false, true, false, INSERT) => self.window.paste(Selection::Primary)?,
            (false, false, false, F11) => {
                let is_wanted = !self.window.is_fullscreen();
                self.window.set_fullscreen(is_wanted);
            }
            (true, true, false, _) if sign == 'c' => {
                if !self.marked.is_empty() {
                    let text = self.marked.text(&self.terminal);
                    self.window.copy(Selection::Clipboard, &text);
                }
            }
            (true, true, false, _) if sign == 'v' => self.window.paste(Selection::Clipboard)?,
            (true, _, false, _) if matches!(sign, '+' | '=') => self.zoom(1.0)?,
            (true, false, false, _) if sign == '-' => self.zoom(-1.0)?,
            (true, false, false, _) if sign == '0' => {
                self.zoom(self.settings.terminal_text_size - self.view.size)?
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn zoom(&mut self, by: f32) -> Result<(), Box<dyn Error>> {
        self.view.set_text_size(self.view.size + by);
        self.resize()
    }

    fn key(&mut self, key: &Key) -> Result<(), Box<dyn Error>> {
        if self.shortcut(key)? {
            return Ok(());
        }
        let bytes = keys::typed(key, &self.terminal.modes);
        if !bytes.is_empty() {
            self.look_at_end();
            if !self.marked.is_empty() {
                self.marked.clear();
                self.is_dirty = true;
            }
            self.shell.type_text(&bytes);
        }
        Ok(())
    }

    fn pointer(
        &mut self,
        pointer: Pointer,
        place: (f64, f64),
        keys: Held,
    ) -> Result<(), Box<dyn Error>> {
        let (column, row, is_right) = self.view.at(place);
        let modes = self.terminal.modes;
        // With Shift, the mouse belongs to the terminal.
        let mut is_for_program = modes.mouse != Mouse::Nothing && !keys.shift && self.back == 0;
        if let Some((_, was_for_program)) = self.held {
            is_for_program = was_for_program;
        }
        self.window.set_shape(match is_for_program {
            true => Shape::Default,
            false => Shape::Text,
        });
        let button = self.held.map(|(button, _)| button);
        let has_moved = self.last_place != (column, row);
        self.last_place = (column, row);
        match pointer {
            Pointer::Press(button, _) if self.held.is_none() => {
                self.held = Some((button, is_for_program));
            }
            Pointer::Release(button) if self.held.is_some_and(|it| it.0 == button) => {
                self.held = None;
            }
            _ => {}
        }
        if is_for_program {
            if pointer != Pointer::Move || has_moved {
                let bytes = keys::mouse(pointer, button, (column, row), keys, &modes);
                self.shell.type_text(&bytes);
            }
            return Ok(());
        }
        let line = self.terminal.gone - self.back as u64 + row as u64;
        match pointer {
            Pointer::Press(LEFT_BUTTON, count) => {
                let by = By::clicks(count);
                self.marked
                    .start(&self.terminal, (line, column), is_right, by);
                self.is_dirty = true;
            }
            Pointer::Press(MIDDLE_BUTTON, _) => self.window.paste(Selection::Primary)?,
            Pointer::Move if button == Some(LEFT_BUTTON) => {
                self.marked.pull(&self.terminal, (line, column), is_right);
                self.is_dirty = true;
            }
            Pointer::Release(LEFT_BUTTON) if !self.marked.is_empty() => {
                let text = self.marked.text(&self.terminal);
                self.window.copy(Selection::Primary, &text);
            }
            Pointer::Wheel(steps) if self.terminal.is_alternate() => {
                // An editor or a pager moves instead.
                let key: &[u8] = match (steps < 0, modes.has_application_keys) {
                    (true, false) => b"\x1b[A",
                    (true, true) => b"\x1bOA",
                    (false, false) => b"\x1b[B",
                    (false, true) => b"\x1bOB",
                };
                let count = steps.unsigned_abs().min(20) as usize * WHEEL_LINES;
                self.shell.type_text(&key.repeat(count));
            }
            Pointer::Wheel(steps) => self.scroll(-(steps as isize) * WHEEL_LINES as isize),
            _ => {}
        }
        Ok(())
    }
}

fn main() -> ExitCode {
    let wishes = match read_arguments(env::args_os().skip(1)) {
        Ok(wishes) => wishes,
        Err(error) => {
            eprintln!("terminal: {error}");
            return ExitCode::from(2);
        }
    };
    let result = App::new(wishes).and_then(|mut app| app.run());
    match result {
        Ok(status) => ExitCode::from(status),
        Err(error) if ristux_window::is_end(&*error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("terminal: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_may_come_in_parts() {
        let mut decoder = Decoder::default();
        let mut text = String::new();
        for part in [&b"a\xe2"[..], b"\x82", b"\xacb\xff", b"c\xe2", b"d"] {
            decoder.decode(part, |character| text.push(character));
        }
        assert_eq!(text, "a€b\u{fffd}c\u{fffd}d");
    }

    #[test]
    fn arguments_are_understood() {
        let read = |arguments: &[&str]| read_arguments(arguments.iter().map(OsString::from));
        let wishes = read(&["-t", "Title", "-e", "ls", "-d"]).unwrap();
        assert_eq!(wishes.command, ["ls", "-d"]);
        assert_eq!(wishes.title.as_deref(), Some("Title"));
        assert_eq!(read(&[]).unwrap().command.len(), 1);
        assert!(read(&["-d"]).is_err() && read(&["-x"]).is_err());
    }
}
