//! `archives FILE`: shows what is in an archive, and unpacks it. `archives --create FILE...` makes
//! one of files. `tar` and `unzip` do the work.

use std::{
    collections::BTreeMap,
    env,
    os::fd::{AsFd, BorrowedFd},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use ristux_language::tr;
use ristux_shell::{
    asking::{Answer, Asking, End},
    choosing::{Chooser, What},
    complain,
    errand::{Change, Step},
    parts::{choices, dim, group, nothing, problem, setting, size},
    start, work,
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, field, icon, icon_button, keys, list,
    main_button, pixels, row, run, space, text,
    theme::Paint,
    title,
    window::{Key, Options, Window},
};

#[derive(Clone, Debug)]
enum Message {
    Enter(String),
    Up,
    Choose(String),
    Unpack,
    /// Only what is chosen.
    UnpackChosen,
    Chosen,
    Read,
    Show,
    Name(String),
    Ending(&'static str),
    Create,
    Answer(Answer),
}

/// The formats for new archives.
const ENDINGS: [&str; 3] = [".zip", ".tar.gz", ".tar.zst"];

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Entry {
    size: u64,
    time: String,
    is_directory: bool,
}

/// All paths in an archive, without slashes around them.
type Entries = BTreeMap<String, Entry>;

fn is_zip(path: &Path) -> bool {
    let name = path.to_string_lossy().to_lowercase();
    [".zip", ".jar", ".apk", ".docx", ".xlsx", ".pptx", ".odt", ".epub"]
        .iter()
        .any(|ending| name.ends_with(ending))
}

/// The name without the ending of an archive.
fn stem(name: &str) -> &str {
    let small = name.to_lowercase();
    let endings = [
        ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".tbz2", ".tzst", ".tar",
        ".zip",
    ];
    let ending = endings.iter().find(|ending| small.ends_with(**ending));
    let end = ending.map_or(name.len(), |ending| name.len() - ending.len());
    match name.get(..end) {
        Some("") | None => name,
        Some(name) => name,
    }
}

/// Splits so many words off, and leaves the rest as it is.
fn words(line: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let mut rest = line.trim_start();
    let mut found = Vec::new();
    for at in 0..count {
        let (word, more) = rest.split_once(' ')?;
        found.push(word);
        // A name can begin with a space.
        rest = if at + 1 < count { more.trim_start() } else { more };
    }
    Some((found, rest))
}

/// Reads what `tar -tvf` or `unzip -l` prints.
fn parse(text: &str, is_zip: bool) -> Entries {
    let mut entries = Entries::new();
    for line in text.lines() {
        let (size, time, name, is_directory) = if is_zip {
            let Some((found, name)) = words(line, 3) else {
                continue;
            };
            let Ok(size) = found[0].parse::<u64>() else {
                continue;
            };
            let name = name.trim_start_matches(' ');
            // The last line has the sum, which has no date.
            if !found[1].contains('-') {
                continue;
            }
            (size, format!("{} {}", found[1], found[2]), name, name.ends_with('/'))
        } else {
            let Some((found, name)) = words(line, 5) else {
                continue;
            };
            let kind = found[0].chars().next().unwrap_or('-');
            let name = match kind {
                'l' => name.split(" -> ").next().unwrap_or(name),
                'h' => name.split(" link to ").next().unwrap_or(name),
                _ => name,
            };
            let size = found[2].parse().unwrap_or(0);
            (size, format!("{} {}", found[3], found[4]), name, kind == 'd')
        };
        let path = name.trim_start_matches("./").trim_matches('/');
        if path.is_empty() {
            continue;
        }
        // Not all archives have their directories.
        for (at, _) in path.match_indices('/') {
            let above = entries.entry(path[..at].to_owned()).or_default();
            above.is_directory = true;
        }
        entries.insert(path.to_owned(), Entry { size, time, is_directory });
    }
    // A directory is as large as what is in it.
    let files: Vec<(String, u64)> = entries
        .iter()
        .filter(|(_, entry)| !entry.is_directory)
        .map(|(path, entry)| (path.clone(), entry.size))
        .collect();
    for (path, size) in files {
        for (at, _) in path.match_indices('/') {
            if let Some(above) = entries.get_mut(&path[..at]) {
                above.size += size;
            }
        }
    }
    entries
}

/// What is directly in a directory: first the directories, and then the files.
fn inside(entries: &Entries, directory: &str) -> Vec<(String, Entry)> {
    let mut found: Vec<(String, Entry)> = entries
        .iter()
        .filter(|(path, _)| match directory {
            "" => !path.contains('/'),
            _ => path
                .strip_prefix(directory)
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|rest| !rest.contains('/')),
        })
        .map(|(path, entry)| (path.clone(), entry.clone()))
        .collect();
    found.sort_by_key(|(path, entry)| (!entry.is_directory, path.to_lowercase()));
    found
}

/// Some letters mean something in the patterns of `unzip`.
fn plain(name: &str) -> String {
    let mut result = String::new();
    for letter in name.chars() {
        if matches!(letter, '*' | '?' | '[' | ']' | '\\') {
            result.push('\\');
        }
        result.push(letter);
    }
    result
}

fn unpack(archive: &Path, only: Option<(&str, bool)>, target: &Path) -> Change {
    let (archive_text, target) = (archive.to_string_lossy(), target.to_string_lossy());
    let mut words = vec!["mkdir", "-p", "--", &target];
    let first = Step { words: words.drain(..).map(String::from).collect(), input: String::new() };
    let mut words: Vec<String> = match is_zip(archive) {
        true => ["unzip", "-o", &archive_text].map(String::from).into(),
        false => ["tar", "-xvf", &archive_text, "-C", &target].map(String::from).into(),
    };
    if let Some((path, is_directory)) = only {
        match is_zip(archive) {
            true if is_directory => words.push(format!("{}/*", plain(path))),
            true => words.push(plain(path)),
            false => words.extend(["--".into(), path.to_owned()]),
        }
    }
    if is_zip(archive) {
        words.extend(["-d".into(), target.to_string()]);
    }
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let steps = [first, Step { words, input: String::new() }];
    Change::new(tr!("Unpack {}", name), steps).own()
}

fn create(files: &[PathBuf], target: &Path) -> Change {
    // The names in the archive begin where all the files are.
    let directory = files[0].parent().unwrap_or(Path::new("/")).to_string_lossy().into_owned();
    let names = files.iter().filter_map(|path| path.file_name());
    let names: Vec<String> = names.map(|name| format!("./{}", name.to_string_lossy())).collect();
    let target_text = target.to_string_lossy().into_owned();
    let mut words: Vec<String>;
    if is_zip(target) {
        // `zip` has no option for a directory.
        let script = r#"cd -- "$1" && shift && exec zip -r -- "$@""#;
        words = ["sh", "-c", script, "zip", &directory, &target_text].map(String::from).into();
    } else {
        words = ["tar", "-cavf", &target_text, "-C", &directory, "--"].map(String::from).into();
    }
    words.extend(names);
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    Change::new(tr!("Make {}", name), [Step { words, input: String::new() }]).own()
}

enum Task {
    Look {
        archive: PathBuf,
        entries: Entries,
        directory: String,
        chosen: Option<String>,
    },
    Create {
        files: Vec<PathBuf>,
        name: String,
        ending: &'static str,
    },
}

struct Archives {
    task: Task,
    /// Lists the archive.
    reader: Option<Child>,
    asking: Asking,
    chooser: Option<Chooser>,
    /// Where something was unpacked to, or the archive that was made.
    result: Option<PathBuf>,
    problem: Option<String>,
}

impl Archives {
    fn new(archive: PathBuf) -> Self {
        let (program, words) = match is_zip(&archive) {
            true => ("/bin/unzip", ["-l"]),
            false => ("/bin/tar", ["-tvf"]),
        };
        let mut command = Command::new(program);
        let command = command.args(words).arg(&archive).stdin(Stdio::null());
        let child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let (reader, problem) = match child {
            Ok(child) => (Some(child), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let entries = Entries::new();
        Self {
            task: Task::Look { archive, entries, directory: String::new(), chosen: None },
            reader,
            asking: Asking::default(),
            chooser: None,
            result: None,
            problem,
        }
    }

    fn create(files: Vec<PathBuf>) -> Self {
        let name = match &files[..] {
            [one] => one.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            _ => tr!("Archive").into(),
        };
        Self {
            task: Task::Create { files, name, ending: ENDINGS[0] },
            reader: None,
            asking: Asking::default(),
            chooser: None,
            result: None,
            problem: None,
        }
    }

    fn read(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        let output = match reader.wait_with_output() {
            Ok(output) => output,
            Err(error) => {
                self.problem = Some(error.to_string());
                return;
            }
        };
        let Task::Look { archive, entries, .. } = &mut self.task else {
            return;
        };
        *entries = parse(&String::from_utf8_lossy(&output.stdout), is_zip(archive));
        if !output.status.success() {
            self.problem = Some(String::from_utf8_lossy(&output.stderr).trim().into());
        }
    }

    fn unpack(&mut self, target: &Path) {
        let Task::Look { archive, entries, chosen, .. } = &self.task else {
            return;
        };
        let only = chosen.as_ref().and_then(|path| {
            Some((&**path, entries.get(path)?.is_directory))
        });
        self.asking.ask(unpack(archive, only, target));
        self.result = Some(target.into());
    }

    /// Everything goes into a new directory beside the archive.
    fn unpack_all(&mut self) {
        let Task::Look { archive, chosen, .. } = &mut self.task else {
            return;
        };
        *chosen = None;
        let name = archive.file_name().unwrap_or_default().to_string_lossy();
        let directory = archive.parent().unwrap_or(Path::new("/"));
        let target = work::free_name(directory, stem(&name).as_ref());
        self.unpack(&target);
    }

    fn list(&self) -> Element<Message> {
        const HEIGHT: i32 = 36;
        let Task::Look { archive, entries, directory, chosen } = &self.task else {
            return space();
        };
        let name = archive.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let files = entries.values().filter(|entry| !entry.is_directory);
        let (count, bytes) = files.fold((0, 0), |all, it| (all.0 + 1, all.1 + it.size));
        let place = if directory.is_empty() { String::new() } else { format!(" · {directory}") };
        let names = column([
            title(name),
            dim(format!("{}{place}", tr!("{} files, {}", count, size(bytes)))),
        ]);
        let up = icon_button("arrow-up", Message::Up).label(tr!("Up")).off(directory.is_empty());
        let mut parts = vec![row([up, names.gap(1).wide()]).gap(10).wide()];
        parts.extend(self.problem.iter().map(|it| problem(&**it)));
        if self.reader.is_some() {
            parts.push(nothing("archive", tr!("Reading…"), ""));
        } else if entries.is_empty() {
            parts.push(nothing("archive", tr!("Nothing here"), ""));
        } else {
            let found = inside(entries, directory);
            let at = found.iter().position(|(path, _)| Some(path) == chosen.as_ref());
            let chosen = chosen.clone();
            parts.push(list(found.len(), HEIGHT, at, move |at| {
                let (path, entry) = &found[at];
                let name = path.rsplit('/').next().unwrap_or(path);
                let sign = if entry.is_directory { "folder" } else { "file" };
                let (one, two) = (path.clone(), path.clone());
                let line = row([
                    icon(sign, 18).paint(Paint::Dim),
                    text(name).wide(),
                    text(size(entry.size)).width(Length::Fixed(80)).along(Align::End),
                    dim(&*entry.time).width(Length::Fixed(120)),
                ])
                .gap(12)
                .wide()
                .height(Length::Fixed(HEIGHT))
                .padding(0, 12)
                .radius(8)
                .on_press(move |_, clicks| match clicks {
                    2 => Message::Enter(one.clone()),
                    _ => Message::Choose(two.clone()),
                });
                if Some(path) == chosen.as_ref() { line.fill(Paint::Chosen) } else { line }
            }));
        }
        let is_off = entries.is_empty();
        let Task::Look { chosen, .. } = &self.task else {
            return space();
        };
        let below = [
            self.done().wide(),
            button(tr!("Unpack the chosen…"), Message::UnpackChosen).off(chosen.is_none()),
            main_button(tr!("Unpack all"), Message::Unpack).off(is_off),
        ];
        parts.push(row(below).gap(8).wide());
        column(parts).gap(12).fill_all().padding(14, 14)
    }

    /// What has worked, and how to get there.
    fn done(&self) -> Element<Message> {
        match &self.result {
            Some(path) if !self.asking.is_open() => {
                let sign = icon("circle-check", 18).paint(Paint::Accent);
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let show = button(tr!("Show files"), Message::Show);
                row([sign, dim(name).wide(), show]).gap(8)
            }
            _ => space(),
        }
    }

    fn form(&self) -> Element<Message> {
        let Task::Create { files, name, ending } = &self.task else {
            return space();
        };
        let typed = field(&**name, "", Message::Name).submit(Message::Create).focused();
        let endings = ENDINGS.map(|it| (it, it == *ending, Message::Ending(it)));
        let comment = match *ending {
            ".zip" => tr!("Every system can open it"),
            ".tar.gz" => tr!("Keeps permissions and links"),
            _ => tr!("Small and fast, for newer systems"),
        };
        let mut parts = vec![title(tr!("{} files or directories", files.len()))];
        parts.extend(self.problem.iter().map(|it| problem(&**it)));
        parts.push(group([
            setting(tr!("Name"), "", typed.width(Length::Fixed(240))),
            setting(tr!("Kind"), comment, choices(endings)),
        ]));
        parts.push(space().height(Length::Fill));
        let is_off = name.trim().is_empty() || name.contains('/');
        let make = main_button(tr!("Make the archive"), Message::Create).off(is_off);
        parts.push(row([self.done().wide(), make]).gap(8).wide());
        column(parts).gap(14).fill_all().padding(18, 18)
    }
}

impl Program for Archives {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let content = match self.task {
            Task::Look { .. } => self.list(),
            Task::Create { .. } => self.form(),
        };
        self.asking.over(content, Message::Answer)
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Message> {
        if let Some(answer) = self.asking.key(key, is_typing) {
            return Some(Message::Answer(answer));
        }
        let Task::Look { entries, directory, chosen, .. } = &self.task else {
            return None;
        };
        let found = inside(entries, directory);
        let at = found.iter().position(|(path, _)| Some(path) == chosen.as_ref());
        let next = match key.code {
            keys::DOWN => at.map_or(0, |at| at + 1),
            keys::UP => at?.checked_sub(1)?,
            keys::BACKSPACE | keys::LEFT => return Some(Message::Up),
            keys::ENTER | keys::KEYPAD_ENTER | keys::RIGHT => {
                return chosen.clone().map(Message::Enter);
            }
            _ => return None,
        };
        found.get(next).map(|(path, _)| Message::Choose(path.clone()))
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let reader = self.reader.iter().filter_map(|it| it.stdout.as_ref());
        let asking = self.asking.file().into_iter();
        let chooser = self.chooser.iter().filter_map(Chooser::file);
        asking
            .map(|it| (it, Message::Answer(Answer::News)))
            .chain(reader.map(|it| (it.as_fd(), Message::Read)))
            .chain(chooser.map(|it| (it, Message::Chosen)))
            .collect()
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Enter(path) => {
                let Task::Look { entries, directory, chosen, .. } = &mut self.task else {
                    return;
                };
                if entries.get(&path).is_some_and(|entry| entry.is_directory) {
                    (*directory, *chosen) = (path, None);
                } else {
                    *chosen = Some(path);
                    self.open_file();
                }
            }
            Message::Up => {
                if let Task::Look { directory, chosen, .. } = &mut self.task
                    && !directory.is_empty()
                {
                    let above = directory.rsplit_once('/').map_or("", |(above, _)| above);
                    let above = above.to_owned();
                    *chosen = Some(std::mem::replace(directory, above));
                }
            }
            Message::Choose(path) => {
                if let Task::Look { chosen, .. } = &mut self.task {
                    *chosen = Some(path);
                }
            }
            Message::Unpack => self.unpack_all(),
            Message::UnpackChosen => {
                let Task::Look { archive, .. } = &self.task else {
                    return;
                };
                match Chooser::new(What::Directory, tr!("Where to?"), archive.parent()) {
                    Ok(chooser) => self.chooser = Some(chooser),
                    Err(error) => self.problem = Some(error.to_string()),
                }
            }
            Message::Chosen => {
                let chosen = self.chooser.take().map(Chooser::finish).unwrap_or_default();
                if let Some(target) = chosen.first() {
                    self.unpack(target);
                }
            }
            Message::Read => self.read(),
            Message::Show => {
                let Some(path) = &self.result else {
                    return;
                };
                let directory = if path.is_dir() { Some(&**path) } else { path.parent() };
                let directory = directory.unwrap_or(path).to_string_lossy().into_owned();
                if let Err(error) = start::start(&["/bin/files".into(), directory], None) {
                    self.problem = Some(error.to_string());
                }
            }
            Message::Name(typed) => {
                if let Task::Create { name, .. } = &mut self.task {
                    *name = typed;
                }
            }
            Message::Ending(chosen) => {
                if let Task::Create { ending, .. } = &mut self.task {
                    *ending = chosen;
                }
            }
            Message::Create => {
                let Task::Create { files, name, ending } = &self.task else {
                    return;
                };
                let name = format!("{}{ending}", name.trim());
                let directory = files[0].parent().unwrap_or(Path::new("/"));
                let target = work::free_name(directory, name.as_ref());
                self.asking.ask(create(files, &target));
                self.result = Some(target);
            }
            Message::Answer(answer) => {
                if let Some(End::Refused(text)) = self.asking.update(answer) {
                    (self.problem, self.result) = (Some(text), None);
                }
            }
        }
    }
}

impl Archives {
    /// Unpacks one file to a place that is forgotten with the next start, and opens it.
    fn open_file(&mut self) {
        let Task::Look { archive, chosen: Some(path), .. } = &self.task else {
            return;
        };
        let directory = env::temp_dir().join(format!("archives-{}", std::process::id()));
        let change = unpack(archive, Some((path, false)), &directory);
        // It is one file, and somebody waits for it.
        let result = change.run(None, &mut |_| {});
        let target = directory.join(path);
        let result = result.and_then(|()| {
            let programs = ristux_shell::applications::all();
            start::open(&programs, &target).map_err(|error| error.to_string())
        });
        self.problem = result.err();
    }
}

fn main() {
    let mut words = env::args_os().skip(1).peekable();
    let creates = words.next_if(|word| word == "--create").is_some();
    let current = env::current_dir().unwrap_or_default();
    let files: Vec<PathBuf> = words.map(|word| current.join(word)).collect();
    let is_right = !files.is_empty() && (creates || files.len() == 1);
    if !is_right {
        eprintln!("usage: archives FILE\n       archives --create FILE...");
        std::process::exit(2);
    }
    let size = if creates { (560, 300) } else { (720, 560) };
    let archives = match creates {
        true => Archives::create(files),
        false => Archives::new(files[0].clone()),
    };
    let result = run(archives, |desktop| {
        Window::new(&Options {
            title: tr!("Archives"),
            name: "archives",
            size: (pixels(desktop, size.0), pixels(desktop, size.1)),
            smallest: (pixels(desktop, 480), pixels(desktop, 280)),
        })
    });
    if let Err(error) = result {
        complain("archives", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_read() {
        let tar = "drwxr-xr-x root/root         0 2026-12-28 10:24 at/\n\
                   -rw-r--r-- root/root      3000 2026-12-28 10:24 at/a b/ñ  x.txt\n\
                   lrwxrwxrwx root/root         0 2026-12-28 10:24 at/l -> x\n";
        let entries = parse(tar, false);
        let names: Vec<&str> = entries.keys().map(|path| &**path).collect();
        assert_eq!(names, ["at", "at/a b", "at/a b/ñ  x.txt", "at/l"]);
        assert!(entries["at/a b"].is_directory && !entries["at/l"].is_directory);
        assert_eq!((entries["at"].size, entries["at/a b"].size), (3000, 3000));
        let inside: Vec<String> = inside(&entries, "at").into_iter().map(|it| it.0).collect();
        assert_eq!(inside, ["at/a b", "at/l"]);

        let zip = "Archive:  at.zip\n  Length      Date    Time    Name\n--------- ----\n\
                   \x20       0  2026-12-28 10:24   at/\n        7  2026-12-28 10:24   at/x y\n\
                   ---------                     -------\n        3                     3 files\n";
        let entries = parse(zip, true);
        assert_eq!(entries.len(), 2);
        assert_eq!((entries["at/x y"].size, &*entries["at/x y"].time), (7, "2026-12-28 10:24"));
    }

    #[test]
    fn commands_are_made() {
        let change = unpack(Path::new("/h/a.tar.gz"), None, Path::new("/h/a"));
        assert_eq!(change.commands(), "mkdir -p -- /h/a\ntar -xvf /h/a.tar.gz -C /h/a");
        let change = unpack(Path::new("/h/a.zip"), Some(("x[1]", true)), Path::new("/t"));
        assert_eq!(change.steps[1].words[3..], ["x\\[1\\]/*", "-d", "/t"]);
        let files = [PathBuf::from("/h/-n"), PathBuf::from("/h/b")];
        let change = create(&files, Path::new("/h/c.tar.gz"));
        assert_eq!(change.commands(), "tar -cavf /h/c.tar.gz -C /h -- ./-n ./b");
        for (name, short) in [("a.tar.gz", "a"), ("B.ZIP", "B"), ("x", "x"), (".zip", ".zip")] {
            assert_eq!(stem(name), short);
        }
    }
}
