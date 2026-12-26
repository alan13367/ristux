//! `editor [FILE]`: writes text and code in a window.
//!
//! Other programs change files, too, above all agents. So it looks whether the file on the disk is
//! still the one that it has read, takes a new one if nothing was changed here, and asks otherwise.

use ristux_language::tr;
use std::{
    cell::RefCell,
    env,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    time::Duration,
};

use ristux_shell::complain;
use ristux_toolkit::{
    Align, Element, Length, Program, button, column,
    document::Document,
    editor, field,
    highlight::Highlighter,
    icon_button, keys, line, main_button, pixels, row, run, space, text,
    theme::Paint,
    window::{Key, Options, Window},
};

/// Larger files are not text that somebody writes.
const MOST_BYTES: u64 = 64 << 20;
/// How often it looks at the file.
const LOOK: Duration = Duration::from_secs(2);

/// What is known about a file, to notice that it has become another one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp(u64, u64, i64, i64, u64);

impl Stamp {
    fn new(data: &Metadata) -> Self {
        Self(
            data.dev(),
            data.ino(),
            data.mtime(),
            data.mtime_nsec(),
            data.len(),
        )
    }

    fn of(path: &Path) -> Option<Self> {
        fs::metadata(path).ok().as_ref().map(Self::new)
    }
}

/// How the lines of a file end.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Breaks {
    #[default]
    Unix,
    Windows,
}

fn read(path: &Path) -> Result<(String, Breaks, Stamp), String> {
    let wrong = |error: io::Error| format!("{}: {error}", path.display());
    let mut file = File::open(path).map_err(wrong)?;
    let data = file.metadata().map_err(wrong)?;
    if !data.is_file() {
        return Err(tr!("{} is no file", path.display()));
    }
    if data.len() > MOST_BYTES {
        return Err(tr!("{} is too large to be edited", path.display()));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(wrong)?;
    let text = String::from_utf8(bytes)
        .ok()
        .filter(|it| !it.contains('\0'));
    let text = text.ok_or_else(|| tr!("{} is not text", path.display()))?;
    // Files with both kinds keep what they have.
    let breaks = text.matches('\n').count();
    if breaks > 0 && text.matches("\r\n").count() == breaks {
        return Ok((
            text.replace("\r\n", "\n"),
            Breaks::Windows,
            Stamp::new(&data),
        ));
    }
    Ok((text, Breaks::Unix, Stamp::new(&data)))
}

/// Writes a file so that either the old or the new one is there, whatever happens.
fn write(path: &Path, text: &[u8]) -> io::Result<Stamp> {
    // A link stays one.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let old = fs::metadata(path).ok();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let new = path.with_file_name(format!(".{name}.{}.new", std::process::id()));
    let result = replace(path, &new, old.as_ref(), text);
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    match (result, old) {
        (Ok(Some(stamp)), _) => Ok(stamp),
        (Err(error), None) => Err(error),
        // Somebody may write to the file, but not into its directory, or it belongs to others.
        _ => {
            let mut file = File::create(path)?;
            file.write_all(text)?;
            file.sync_all()?;
            Ok(Stamp::new(&file.metadata()?))
        }
    }
}

/// Puts a new file in the place of the old one. Nothing if that would change its owner or cut a
/// second name off.
fn replace(
    path: &Path,
    new: &Path,
    old: Option<&Metadata>,
    text: &[u8],
) -> io::Result<Option<Stamp>> {
    if old.is_some_and(|old| old.nlink() > 1) {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    // Nobody else may read a file before it has its permissions.
    options.mode(if old.is_some() { 0o600 } else { 0o666 });
    let mut file = options.open(new)?;
    let data = file.metadata()?;
    if let Some(old) = old {
        if (old.uid(), old.gid()) != (data.uid(), data.gid()) {
            fs::remove_file(new)?;
            return Ok(None);
        }
        // Whoever may not write to it wants it to stay.
        OpenOptions::new().write(true).open(path)?;
        file.set_permissions(PermissionsExt::from_mode(old.mode() & 0o7777))?;
    }
    file.write_all(text)?;
    file.sync_all()?;
    fs::rename(new, path)?;
    Ok(Some(Stamp::new(&file.metadata()?)))
}

/// The part of the window that asks for something, below the buttons.
#[derive(Clone, Debug, PartialEq)]
enum Bar {
    /// Looks for something, and may put something else there.
    Find,
    Line(String),
    /// The file on the disk is another one.
    Changed,
    /// There are changes that would be lost.
    Lost(Then),
}

/// What comes after the user has said what to do with changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Then {
    Close,
    New,
    Open,
}

#[derive(Clone, Debug)]
enum Message {
    Edited,
    New,
    Open,
    Save,
    SaveAs,
    Undo,
    Redo,
    Find,
    Wanted(String),
    With(String),
    Next(bool),
    Replace,
    ReplaceAll,
    AskLine,
    Line(String),
    GoToLine,
    CloseBar,
    /// The other program with the list of files has ended.
    Chosen,
    Look,
    Reload,
    /// The file on the disk does not matter.
    Keep,
    Close,
    SaveFirst,
    Discard,
}

struct Editor {
    document: Rc<RefCell<Document>>,
    path: Option<PathBuf>,
    breaks: Breaks,
    /// What the file was like when it was read or written.
    stamp: Option<Stamp>,
    bar: Option<Bar>,
    /// What is put in the place of what was found.
    with: String,
    /// How often something is there, and which one is marked.
    count: (usize, Option<usize>),
    /// Something that went wrong, or that was done.
    note: Option<(String, bool)>,
    chooser: Option<(Child, bool)>,
    /// What happens as soon as it is saved.
    then: Option<Then>,
    is_over: bool,
}

/// The name of the language of a file.
fn language(path: &Path) -> Option<Highlighter> {
    let name = path.file_name()?.to_string_lossy();
    let ending = name.rsplit_once('.').map_or(&*name, |(_, ending)| ending);
    Highlighter::new(ending)
}

impl Editor {
    fn new(path: Option<PathBuf>) -> Self {
        let mut editor = Self {
            document: Rc::default(),
            path: None,
            breaks: Breaks::default(),
            stamp: None,
            bar: None,
            with: String::new(),
            count: (0, None),
            note: None,
            chooser: None,
            then: None,
            is_over: false,
        };
        if let Some(path) = path {
            editor.open(path);
        }
        editor
    }

    fn put(&mut self, text: &str) {
        let mut document = Document::new(text);
        document.set_colors(self.path.as_deref().and_then(language));
        *self.document.borrow_mut() = document;
        self.bar = None;
        self.note = None;
    }

    /// Reads a file. One that is not there yet will be there after it was saved.
    fn open(&mut self, path: PathBuf) {
        match read(&path) {
            Ok((text, breaks, stamp)) => {
                self.path = Some(path);
                self.breaks = breaks;
                self.stamp = Some(stamp);
                self.put(&text);
            }
            Err(_) if !path.exists() => {
                self.path = Some(path);
                self.breaks = Breaks::default();
                self.stamp = None;
                self.put("");
            }
            Err(problem) => self.note = Some((problem, true)),
        }
    }

    fn save(&mut self) {
        let Some(path) = self.path.clone() else {
            self.choose(true);
            return;
        };
        let mut text = self.document.borrow().text();
        if self.breaks == Breaks::Windows {
            text = text.replace('\n', "\r\n");
        }
        match write(&path, text.as_bytes()) {
            Ok(stamp) => {
                self.stamp = Some(stamp);
                self.document.borrow_mut().set_saved();
                self.note = Some((tr!("Saved").into(), false));
                if matches!(self.bar, Some(Bar::Changed | Bar::Lost(_))) {
                    self.bar = None;
                }
                if let Some(then) = self.then.take() {
                    self.go_on(then);
                }
            }
            Err(error) => {
                self.then = None;
                self.note = Some((format!("{}: {error}", path.display()), true));
            }
        }
    }

    /// Lets the user choose a file in another window.
    fn choose(&mut self, is_save: bool) {
        if self.chooser.is_some() {
            return;
        }
        let what = if is_save { "save" } else { "open" };
        let mut command = Command::new("/bin/files");
        command.args(["--choose", what]).stdout(Stdio::piped());
        let near = self.path.as_deref().map(|path| match is_save {
            true => path.to_path_buf(),
            false => path.parent().unwrap_or(Path::new("/")).to_path_buf(),
        });
        command.args(near);
        match command.spawn() {
            Ok(child) => self.chooser = Some((child, is_save)),
            Err(error) => self.note = Some((format!("files: {error}"), true)),
        }
    }

    fn chosen(&mut self) {
        let Some((mut child, is_save)) = self.chooser.take() else {
            return;
        };
        let mut bytes = Vec::new();
        let output = child.stdout.take();
        let result = output.map_or(Ok(0), |mut it| it.read_to_end(&mut bytes));
        let is_done = child.wait().is_ok_and(|status| status.success());
        if result.is_err() || !is_done || bytes.is_empty() {
            self.then = None;
            return;
        }
        let path =
            PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(bytes));
        if !is_save {
            self.open(path);
            return;
        }
        let colors = language(&path);
        self.path = Some(path);
        self.document.borrow_mut().set_colors(colors);
        self.save();
    }

    /// Does something that would lose what was changed, or asks first.
    fn leave(&mut self, then: Then) {
        match self.is_changed() {
            true => self.bar = Some(Bar::Lost(then)),
            false => self.go_on(then),
        }
    }

    fn go_on(&mut self, then: Then) {
        self.bar = None;
        match then {
            Then::Close => self.is_over = true,
            Then::New => {
                self.path = None;
                self.stamp = None;
                self.breaks = Breaks::default();
                self.put("");
            }
            Then::Open => self.choose(false),
        }
    }

    fn is_changed(&self) -> bool {
        let document = self.document.borrow();
        // An empty text without a name is nothing.
        document.is_changed() && (self.path.is_some() || document.lines() != [""])
    }

    /// Notices that somebody else has written the file.
    fn look(&mut self) {
        let Some(path) = &self.path else {
            return;
        };
        let now = Stamp::of(path);
        if now == self.stamp || self.bar == Some(Bar::Changed) {
            return;
        }
        if now.is_none() {
            // What is here is all that is left.
            self.stamp = None;
            self.document.borrow_mut().set_unsaved();
            self.note = Some((tr!("The file is no longer there").into(), true));
        } else if self.is_changed() {
            self.bar = Some(Bar::Changed);
        } else {
            self.reload();
        }
    }

    /// Reads the file again. That can be undone like everything else.
    fn reload(&mut self) {
        let Some(path) = &self.path else {
            return;
        };
        match read(path) {
            Ok((text, breaks, stamp)) => {
                self.stamp = Some(stamp);
                self.breaks = breaks;
                let mut document = self.document.borrow_mut();
                document.renew(&text);
                document.set_saved();
                self.bar = None;
                self.note = Some((
                    tr!("The file has changed, and was read again").into(),
                    false,
                ));
            }
            Err(problem) => {
                // It says so only once.
                self.stamp = Stamp::of(path);
                self.note = Some((problem, true));
            }
        }
    }

    fn find(&mut self, is_forward: bool, stays: bool) {
        let mut document = self.document.borrow_mut();
        document.find(is_forward, stays);
        self.count = document.count();
    }

    fn close_bar(&mut self) {
        self.bar = None;
        self.then = None;
        self.document.borrow_mut().set_wanted("");
    }

    fn title(&self) -> String {
        let name = self.path.as_ref().and_then(|path| path.file_name());
        let name = name.map_or(tr!("New text").into(), |it| it.to_string_lossy());
        match self.is_changed() {
            true => format!("• {name}"),
            false => name.into(),
        }
    }

    fn buttons(&self) -> Element<Message> {
        let document = self.document.borrow();
        let path = self.path.as_ref().map(|it| it.to_string_lossy());
        row([
            icon_button("plus", Message::New),
            icon_button("folder-open", Message::Open),
            icon_button("save", Message::Save).off(!self.is_changed()),
            space().size(8, 1),
            icon_button("undo-2", Message::Undo).off(!document.can_undo()),
            icon_button("redo-2", Message::Redo).off(!document.can_redo()),
            text(path.unwrap_or_default())
                .text_size(12.0)
                .paint(Paint::Dim)
                .along(Align::Middle)
                .wide(),
            icon_button("search", Message::Find),
        ])
        .gap(2)
        .wide()
        .padding(4, 8)
        .across(Align::Middle)
    }

    fn bar(&self, bar: &Bar) -> Element<Message> {
        let small = |it: Element<Message>| it.padding(4, 10);
        let label = |it: &str| text(it).wide().wrapped();
        let parts: Vec<Element<Message>> = match bar {
            Bar::Find => {
                let document = self.document.borrow();
                let count = match (self.count, document.wanted()) {
                    (_, "") => String::new(),
                    ((0, _), _) => tr!("Nothing").into(),
                    ((count, Some(at)), _) => format!("{at} of {count}"),
                    ((count, None), _) => count.to_string(),
                };
                vec![
                    field(document.wanted(), tr!("Find"), Message::Wanted)
                        .submit(Message::Next(true))
                        .focused()
                        .wide(),
                    text(count)
                        .text_size(12.0)
                        .paint(Paint::Dim)
                        .width(Length::Fixed(60)),
                    icon_button("chevron-up", Message::Next(false)),
                    icon_button("chevron-down", Message::Next(true)),
                    field(&*self.with, tr!("Replace with"), Message::With)
                        .submit(Message::Replace)
                        .wide(),
                    small(button(tr!("Replace"), Message::Replace)),
                    small(button(tr!("All"), Message::ReplaceAll)),
                    icon_button("x", Message::CloseBar),
                ]
            }
            Bar::Line(number) => vec![
                field(&**number, tr!("Number of the line"), Message::Line)
                    .submit(Message::GoToLine)
                    .focused()
                    .wide(),
                small(main_button(tr!("Go"), Message::GoToLine)),
                icon_button("x", Message::CloseBar),
            ],
            Bar::Changed => vec![
                label(tr!(
                    "Another program has changed this file, and you have, too."
                )),
                small(button(tr!("Keep mine"), Message::Keep)),
                small(main_button(tr!("Read it again"), Message::Reload)),
            ],
            Bar::Lost(_) => vec![
                label(tr!("There are changes that are not saved.")),
                small(button(tr!("Cancel"), Message::CloseBar)),
                small(button(tr!("Throw them away"), Message::Discard)),
                small(main_button(tr!("Save"), Message::SaveFirst)),
            ],
        };
        // Another name for each kind, so that the keyboard goes to the first field.
        let name = match bar {
            Bar::Find => "find",
            Bar::Line(_) => "line",
            Bar::Changed => "changed",
            Bar::Lost(_) => "lost",
        };
        row(parts)
            .gap(8)
            .wide()
            .padding(6, 10)
            .across(Align::Middle)
            .fill(Paint::Raised)
            .name(name)
    }

    fn foot(&self) -> Element<Message> {
        let document = self.document.borrow();
        let small = |it: String| text(it).text_size(12.0).paint(Paint::Dim);
        let note = match &self.note {
            Some((note, true)) => small(note.clone()).paint(Paint::Danger),
            Some((note, false)) => small(note.clone()),
            None => small(String::new()),
        };
        let place = tr!(
            "Line {}, column {}",
            document.cursor().line + 1,
            document.column()
        );
        let place = small(place).on_click(Message::AskLine);
        let breaks = match self.breaks {
            Breaks::Unix => String::new(),
            Breaks::Windows => "CRLF".into(),
        };
        row([note.wide(), small(breaks), place])
            .gap(16)
            .wide()
            .padding(4, 12)
    }
}

impl Program for Editor {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let mut parts = vec![self.buttons(), line()];
        if let Some(bar) = &self.bar {
            parts.extend([self.bar(bar), line()]);
        }
        let text = editor(&self.document, Message::Edited).name("text");
        // Without a bar, whoever types writes here.
        let text = if self.bar.is_none() {
            text.focused()
        } else {
            text
        };
        parts.extend([text.fill(Paint::Field), line(), self.foot()]);
        column(parts).fill_all()
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Edited => {
                self.note = None;
                if self.bar == Some(Bar::Find) {
                    self.count = self.document.borrow().count();
                }
            }
            Message::New => self.leave(Then::New),
            Message::Open => self.leave(Then::Open),
            Message::Save => self.save(),
            Message::SaveAs => self.choose(true),
            Message::Undo => drop(self.document.borrow_mut().undo()),
            Message::Redo => drop(self.document.borrow_mut().redo()),
            Message::Find => {
                let mut document = self.document.borrow_mut();
                let marked = document.marked_text();
                if !marked.is_empty() && !marked.contains('\n') {
                    document.set_wanted(&marked);
                }
                self.count = document.count();
                self.bar = Some(Bar::Find);
            }
            Message::Wanted(wanted) => {
                self.document.borrow_mut().set_wanted(&wanted);
                self.find(true, true);
            }
            Message::With(with) => self.with = with,
            Message::Next(is_forward) => self.find(is_forward, false),
            Message::Replace => {
                self.document.borrow_mut().replace_next(&self.with);
                self.count = self.document.borrow().count();
            }
            Message::ReplaceAll => {
                let count = self.document.borrow_mut().replace_all(&self.with);
                self.count = self.document.borrow().count();
                self.note = Some((tr!("Replaced {}", count), false));
            }
            Message::AskLine => self.bar = Some(Bar::Line(String::new())),
            Message::Line(number) => {
                let digits = number.chars().filter(char::is_ascii_digit);
                self.bar = Some(Bar::Line(digits.collect()));
            }
            Message::GoToLine => {
                if let Some(Bar::Line(number)) = &self.bar
                    && let Ok(number) = number.parse::<usize>()
                {
                    let place = ristux_toolkit::document::Place::new(number.saturating_sub(1), 0);
                    self.document.borrow_mut().go(place, false);
                }
                self.close_bar();
            }
            Message::CloseBar => self.close_bar(),
            Message::Chosen => self.chosen(),
            Message::Look => self.look(),
            Message::Reload => self.reload(),
            Message::Keep => {
                self.stamp = self.path.as_deref().and_then(Stamp::of);
                self.bar = None;
            }
            Message::Close => self.leave(Then::Close),
            Message::SaveFirst => {
                if let Some(Bar::Lost(then)) = self.bar {
                    self.then = Some(then);
                    self.save();
                }
            }
            Message::Discard => {
                if let Some(Bar::Lost(then)) = self.bar {
                    self.go_on(then);
                }
            }
        }
        window.set_title(&self.title());
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        const F3: u16 = 61;
        if key.code == keys::ESCAPE && self.bar.is_some() {
            return Some(Message::CloseBar);
        }
        if key.code == F3 {
            return Some(Message::Next(!key.held.shift));
        }
        if !key.held.ctrl || key.held.alt {
            return None;
        }
        Some(match key.sign.to_ascii_lowercase() {
            's' if key.held.shift => Message::SaveAs,
            's' => Message::Save,
            'o' => Message::Open,
            'n' => Message::New,
            'f' | 'h' => Message::Find,
            'g' => Message::AskLine,
            'w' | 'q' => Message::Close,
            _ => return None,
        })
    }

    fn close(&self) -> Option<Message> {
        Some(Message::Close)
    }

    fn focus(&self, has_focus: bool) -> Option<Message> {
        has_focus.then_some(Message::Look)
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let output = self.chooser.iter().filter_map(|it| it.0.stdout.as_ref());
        output.map(|it| (it.as_fd(), Message::Chosen)).collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        self.path.as_ref().map(|_| (LOOK, Message::Look))
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

fn main() {
    let path = env::args_os().nth(1).map(PathBuf::from);
    let path = path.map(|path| std::path::absolute(&path).unwrap_or(path));
    let editor = Editor::new(path);
    let title = editor.title();
    let result = run(editor, |desktop| {
        Window::new(&Options {
            title: &title,
            name: "editor",
            size: (pixels(desktop, 860), pixels(desktop, 600)),
            smallest: (pixels(desktop, 420), pixels(desktop, 260)),
        })
    });
    if let Err(error) = result {
        complain("editor", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> PathBuf {
        let name = format!("editor-{name}-{}", std::process::id());
        let path = env::temp_dir().join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn files_are_replaced_and_keep_what_they_are() {
        let directory = directory("write");
        let (path, link, second) = (
            directory.join("a.sh"),
            directory.join("link"),
            directory.join("second"),
        );
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, PermissionsExt::from_mode(0o750)).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let stamp = write(&link, b"new\n").unwrap();
        assert_eq!(Stamp::of(&path), Some(stamp));
        assert_eq!(fs::read(&path).unwrap(), b"new\n");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o750);
        // Both names stay the same file.
        fs::hard_link(&path, &second).unwrap();
        write(&path, b"both").unwrap();
        assert_eq!(fs::read(&second).unwrap(), b"both");
        // What must not be written stays, and nothing is left over.
        fs::remove_file(&second).unwrap();
        fs::set_permissions(&path, PermissionsExt::from_mode(0o440)).unwrap();
        assert!(write(&path, b"no").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"both");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn changes_of_others_are_noticed() {
        let directory = directory("look");
        let path = directory.join("a.txt");
        fs::write(&path, "one\r\ntwo\r\n").unwrap();
        let mut editor = Editor::new(Some(path.clone()));
        assert_eq!(editor.document.borrow().text(), "one\ntwo\n");
        assert!(!editor.is_changed());
        // Without changes here, the new one is taken.
        fs::write(&path, "one\nthree\nfour").unwrap();
        editor.look();
        assert_eq!(editor.document.borrow().text(), "one\nthree\nfour");
        assert!(!editor.is_changed() && editor.bar.is_none());
        // Otherwise the user decides.
        editor.document.borrow_mut().insert("mine ");
        fs::write(&path, "theirs, and longer").unwrap();
        editor.look();
        assert_eq!(editor.bar, Some(Bar::Changed));
        editor.leave(Then::Close);
        assert!(!editor.is_over && editor.bar == Some(Bar::Lost(Then::Close)));
        editor.then = Some(Then::Close);
        editor.save();
        assert!(editor.is_over);
        assert_eq!(fs::read(&path).unwrap(), b"mine one\nthree\nfour");
        // A file that is gone comes back when it is saved.
        fs::remove_file(&path).unwrap();
        editor.look();
        assert!(editor.is_changed());
        editor.save();
        assert!(path.exists() && !editor.is_changed());
        // What is no text stays as it is.
        fs::write(&path, b"a\0b").unwrap();
        editor.look();
        assert!(editor.note.as_ref().is_some_and(|(_, is_bad)| *is_bad));
        assert_eq!(editor.document.borrow().text(), "mine one\nthree\nfour");
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn languages_come_from_names() {
        for (name, is_known) in [("a.rs", true), ("Makefile", true), ("a.txt", false)] {
            assert_eq!(language(Path::new(name)).is_some(), is_known, "{name}");
        }
    }
}
