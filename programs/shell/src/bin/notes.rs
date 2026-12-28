//! `notes`: short texts that save themselves. Each one is a file in `~/Notes`, so that everything
//! else can use them, too.

use std::{
    cell::RefCell,
    env, fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime},
};

use ristux_language::tr;
use ristux_shell::{
    alarms::save,
    complain,
    parts::{dim, edge, nothing, problem},
    status::Time,
    work,
};
use ristux_toolkit::{
    Element, Length, Program, column, editor, field, icon_button, keys, list, pixels, row, run,
    space,
    theme::Paint,
    title,
    window::{Key, Options, Window},
};

/// How long after the last key a note is written.
const PAUSE: Duration = Duration::from_millis(800);
const LARGEST: u64 = 1 << 20;

#[derive(Clone, Debug)]
enum Message {
    New,
    Show(PathBuf),
    Search(String),
    Edited,
    Remove,
    Save,
    Close,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Note {
    path: PathBuf,
    text: String,
    changed: SystemTime,
}

/// The first line with something in it, without the signs of a heading.
fn name(text: &str) -> String {
    let lines = text.lines().map(|line| line.trim_start_matches('#').trim());
    let line = lines.into_iter().find(|line| !line.is_empty());
    line.unwrap_or(tr!("Empty note")).chars().take(80).collect()
}

/// What comes after the first line.
fn rest(text: &str) -> String {
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    lines.skip(1).take(3).collect::<Vec<_>>().join(" ").chars().take(120).collect()
}

/// A name for the file of a new note, which stays when the text changes.
fn file_name(time: &Time) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}.{:02}.{:02}.md",
        time.year,
        time.month + 1,
        time.day,
        time.hour,
        time.minute,
        time.second
    )
}

fn read(directory: &Path) -> io::Result<Vec<Note>> {
    let entries = match fs::read_dir(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let notes = entries.flatten().filter_map(|entry| {
        let path = entry.path();
        let ending = path.extension()?.to_str()?;
        let about = fs::metadata(&path).ok()?;
        let is_note = matches!(ending, "md" | "txt") && about.is_file() && about.len() <= LARGEST;
        // Other files are not ours to change.
        let text = is_note.then(|| fs::read_to_string(&path).ok())??;
        Some(Note { path, text, changed: about.modified().ok()? })
    });
    let mut notes: Vec<Note> = notes.collect();
    notes.sort_by(|one, two| two.changed.cmp(&one.changed).then(one.path.cmp(&two.path)));
    Ok(notes)
}

struct Notes {
    directory: PathBuf,
    notes: Vec<Note>,
    /// The one in the window. It may not have a file yet.
    shown: Option<PathBuf>,
    document: Rc<RefCell<ristux_toolkit::document::Document>>,
    is_changed: bool,
    search: String,
    problem: Option<String>,
    is_over: bool,
}

impl Notes {
    fn new(directory: PathBuf) -> Self {
        let mut notes = Self {
            directory,
            notes: Vec::new(),
            shown: None,
            document: Rc::default(),
            is_changed: false,
            search: String::new(),
            problem: None,
            is_over: false,
        };
        notes.read();
        if let Some(path) = notes.notes.first().map(|note| note.path.clone()) {
            notes.show(path);
        }
        notes
    }

    fn read(&mut self) {
        match read(&self.directory) {
            Ok(notes) => self.notes = notes,
            Err(error) => {
                self.problem = Some(format!("{}: {error}", self.directory.display()));
            }
        }
    }

    fn put(&mut self, text: &str) {
        let mut document = ristux_toolkit::document::Document::new(text);
        document.set_colors(ristux_toolkit::highlight::Highlighter::new("md"));
        *self.document.borrow_mut() = document;
        self.is_changed = false;
    }

    fn show(&mut self, path: PathBuf) {
        self.save();
        let text = self.notes.iter().find(|note| note.path == path);
        let text = text.map(|note| note.text.clone()).unwrap_or_default();
        self.put(&text);
        self.shown = Some(path);
    }

    fn start(&mut self) {
        self.save();
        let name = file_name(&Time::now());
        self.shown = Some(work::free_name(&self.directory, name.as_ref()));
        self.search.clear();
        self.put("");
    }

    /// Writes the note in the window. One that was never anything gets no file.
    fn save(&mut self) {
        let Some(path) = self.shown.clone().filter(|_| self.is_changed) else {
            return;
        };
        let text = self.document.borrow().text();
        if text.trim().is_empty() && !path.exists() {
            self.is_changed = false;
            return;
        }
        match save(&path, &text) {
            Ok(()) => (self.is_changed, self.problem) = (false, None),
            Err(error) => self.problem = Some(format!("{}: {error}", path.display())),
        }
        self.read();
    }

    fn remove(&mut self) {
        let Some(path) = self.shown.take() else {
            return;
        };
        self.is_changed = false;
        if path.exists() {
            let trash = work::trash().ok_or_else(|| io::ErrorKind::NotFound.into());
            let result = trash.map_err(|error: io::Error| (path.clone(), error));
            let result = result.and_then(|trash| work::throw(&path, &trash, &Time::now()));
            self.problem = result.err().map(|(_, error)| error.to_string());
        }
        self.read();
        match self.notes.first().map(|note| note.path.clone()) {
            Some(path) => self.show(path),
            None => self.put(""),
        }
    }

    fn found(&self) -> Vec<Note> {
        let words: Vec<String> = self.search.split_whitespace().map(str::to_lowercase).collect();
        let fits = |note: &&Note| {
            let text = note.text.to_lowercase();
            words.iter().all(|word| text.contains(word))
        };
        self.notes.iter().filter(fits).cloned().collect()
    }
}

impl Program for Notes {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        const HEIGHT: i32 = 62;
        let found = self.found();
        let shown = self.shown.clone();
        let place = found.iter().position(|note| Some(&note.path) == shown.as_ref());
        let count = found.len();
        let rows = list(count, HEIGHT, place, move |at| {
            let note = &found[at];
            let about = [title(name(&note.text)), dim(rest(&note.text))];
            let line = column(about)
                .gap(3)
                .wide()
                .height(Length::Fixed(HEIGHT - 4))
                .padding(9, 12)
                .radius(8)
                .name(note.path.to_string_lossy())
                .on_click(Message::Show(note.path.clone()));
            if Some(&note.path) == shown.as_ref() { line.fill(Paint::Chosen) } else { line }
        });
        let search = field(&*self.search, tr!("Search"), Message::Search);
        let new = icon_button("plus", Message::New).label(tr!("New note"));
        let side = column([row([search, new]).gap(8).wide(), rows])
            .gap(10)
            .width(Length::Fixed(260))
            .height(Length::Fill)
            .padding(12, 12);
        let content = if self.shown.is_some() {
            let changed = if self.is_changed { tr!("Not saved yet") } else { tr!("Saved") };
            let remove = icon_button("trash-2", Message::Remove).label(tr!("Move to the trash"));
            let bar = row([dim(changed), space().wide(), remove]).wide().padding(6, 12);
            let problems = self.problem.iter().map(|it| problem(&**it));
            let parts = problems.chain([bar, editor(&self.document, Message::Edited)]);
            column(parts).fill_all()
        } else {
            nothing("sticky-note", tr!("No notes yet"), tr!("Ctrl+N starts one"))
        };
        row([side, edge(), content]).fill_all()
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        match key.code {
            keys::ESCAPE if !self.search.is_empty() => Some(Message::Search(String::new())),
            _ if key.held.ctrl && key.sign == 'n' => Some(Message::New),
            _ if key.held.ctrl && key.sign == 's' => Some(Message::Save),
            _ => None,
        }
    }

    fn close(&self) -> Option<Message> {
        self.is_changed.then_some(Message::Close)
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        self.is_changed.then_some((PAUSE, Message::Save))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::New => self.start(),
            Message::Show(path) => self.show(path),
            Message::Search(search) => self.search = search,
            Message::Edited => self.is_changed = true,
            Message::Remove => self.remove(),
            Message::Save => self.save(),
            Message::Close => {
                self.save();
                // What could not be written would be lost.
                self.is_over = !self.is_changed;
            }
        }
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

fn main() {
    let home = env::var_os("HOME").unwrap_or_else(|| "/".into());
    let result = run(Notes::new(Path::new(&home).join("Notes")), |desktop| {
        Window::new(&Options {
            title: tr!("Notes"),
            name: "notes",
            size: (pixels(desktop, 860), pixels(desktop, 580)),
            smallest: (pixels(desktop, 560), pixels(desktop, 360)),
        })
    });
    if let Err(error) = result {
        complain("notes", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_have_names() {
        assert_eq!(name("\n# Shopping \n- milk"), "Shopping");
        assert_eq!(rest("# Shopping\n\n- milk\n- bread"), "- milk - bread");
        assert_eq!((name(" \n"), rest("one")), ("Empty note".into(), String::new()));
    }

    #[test]
    fn notes_are_written_and_found() {
        let directory = env::temp_dir().join(format!("ristux-notes-{}", std::process::id()));
        let mut notes = Notes::new(directory.clone());
        assert!(notes.shown.is_none());
        notes.start();
        notes.is_changed = true;
        notes.save();
        assert!(!directory.exists(), "an empty one leaves nothing");
        for text in ["Milk and bread", "Call Bob"] {
            notes.start();
            notes.document.borrow_mut().insert(text);
            notes.is_changed = true;
            notes.save();
        }
        assert_eq!((notes.notes.len(), notes.problem.as_ref()), (2, None));
        notes.search = "BREAD milk".into();
        assert_eq!(notes.found().len(), 1);
        fs::write(directory.join("picture.png"), "x").unwrap();
        notes.read();
        assert_eq!(notes.notes.len(), 2);
        fs::remove_dir_all(directory).unwrap();
    }
}
