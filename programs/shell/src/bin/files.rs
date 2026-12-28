//! `files [DIRECTORY]`: shows what is in directories, and copies, moves, and deletes it.
//!
//! With `--choose open`, `--choose save`, or `--choose directory`, the user only chooses something
//! for another program, which gets its path from the standard output. `--many` allows several files,
//! with a zero between their paths, and `--title=TITLE` says what they are for. Without a choice the
//! status is 1.

use ristux_language::tr;
use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Instant, UNIX_EPOCH},
};

use ristux_shell::{
    applications::{self, Application},
    complain, kinds, start,
    status::{Time, month_name, short},
    work::{self, Problem, Work},
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, field, icon, icon_button, keys, layers, line,
    list, main_button, row, run,
    settings::Watcher,
    space, text,
    theme::Paint,
    title,
    window::{Held, Key, Options, Selection, Window},
};
use ristux_volumes::{Volume, Watch};

const ROW: i32 = 34;
/// How long letters belong together that look for a name.
const SEARCH: std::time::Duration = std::time::Duration::from_millis(900);

#[derive(Clone, Debug)]
struct Entry {
    name: OsString,
    is_directory: bool,
    is_link: bool,
    size: u64,
    modified: i64,
    icon: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Order {
    Name,
    Size,
    Time,
}

#[derive(Clone, Debug)]
enum Message {
    Go(PathBuf),
    Back,
    Forward,
    Up,
    Reload,
    ShowHidden,
    Sort(Order),
    /// The mouse on a row, with the number of the click.
    Press(usize, Held, u32),
    PressNothing,
    /// The button was let go on a row, and nothing was pulled.
    Release(usize),
    Pull(usize),
    /// Files go to this directory, and stay where they were or not.
    Drop(PathBuf, Vec<PathBuf>, bool),
    Menu(Option<usize>, (i32, i32)),
    CloseMenu,
    /// The keyboard goes some rows on, and marks what is between.
    Move(i32, bool),
    Find(char),
    MarkAll,
    Open,
    Terminal,
    /// Makes an archive of what is marked.
    Archive,
    /// Shows what takes the room here.
    Usage,
    Take(bool),
    Paste,
    CopyPath,
    Work(Work),
    AskToDelete,
    Rename,
    NewDirectory,
    Name(String),
    HasName,
    /// The name of the file that is chosen for another program, and whether that is it.
    ChosenName(String),
    Choose,
    Escape,
    /// The thread has said something.
    News,
    /// Something in the directory has changed.
    Changed,
    Stop,
    /// Sticks came, went, or were opened.
    Sticks,
    /// Opens the stick with this name.
    OpenStick(String),
    /// Makes it possible to pull out the disk with this name.
    Eject(String),
}

/// Where a click at the side leads.
struct Place {
    icon: &'static str,
    label: String,
    /// Nothing for a stick that is not open.
    path: Option<PathBuf>,
    stick: Option<Volume>,
}

/// What the thread says.
enum News {
    /// The service has opened a stick at this place, or has not.
    Opened(Result<PathBuf, String>),
    /// A stick can be pulled out, or not.
    Ejected(String, Result<(), String>),
    Total(u64),
    Done(u64),
    Problem(Problem),
    End,
}

/// Work that is going on.
struct Busy {
    label: &'static str,
    done: u64,
    total: u64,
    stop: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Choice {
    Open,
    /// One or several files.
    OpenMany,
    Save,
    Directory,
}

/// What another program wants to know.
struct Chooser {
    choice: Choice,
    name: String,
}

/// A question that has to be answered first.
enum Question {
    Delete(Vec<PathBuf>),
    /// Whether another program may write over a file.
    Replace(PathBuf),
    /// Another name for something, or a new directory.
    Name(Option<PathBuf>, String),
}

struct Files {
    directory: PathBuf,
    entries: Vec<Entry>,
    marked: BTreeSet<usize>,
    /// Where the keyboard is, and where marking has started.
    cursor: usize,
    anchor: usize,
    /// It was marked already when the button was pressed on it. The others only lose their marks
    /// when nothing is pulled away.
    pressed: Option<usize>,
    shows_hidden: bool,
    order: (Order, bool),
    before: Vec<PathBuf>,
    after: Vec<PathBuf>,
    /// What was copied, or cut out.
    taken: Option<(Vec<PathBuf>, bool)>,
    menu: Option<(i32, i32)>,
    question: Option<Question>,
    problem: Option<String>,
    busy: Option<Busy>,
    news: (Sender<News>, Receiver<News>),
    /// One byte for each piece of news, so that the window can wait for it.
    bell: (UnixStream, UnixStream),
    watcher: Option<Watcher>,
    search: (String, Instant),
    programs: Vec<Application>,
    places: Vec<Place>,
    /// What the service for sticks says, if it runs.
    watch: Option<Watch>,
    sticks: Vec<Volume>,
    now: Time,
    chooser: Option<Chooser>,
}

fn size_text(size: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = size as f64;
    let mut unit = 0;
    while size >= 999.5 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    match unit {
        0 => format!("{size:.0} B"),
        _ if size < 9.95 => format!("{size:.1} {}", UNITS[unit]),
        _ => format!("{size:.0} {}", UNITS[unit]),
    }
}

fn time_text(modified: i64, now: &Time) -> String {
    let time = Time::at(modified);
    let month = short(month_name(time.month));
    match () {
        _ if (time.year, time.month, time.day) == (now.year, now.month, now.day) => {
            format!("{:02}:{:02}", time.hour, time.minute)
        }
        _ if time.year == now.year => {
            format!("{} {month} {:02}:{:02}", time.day, time.hour, time.minute)
        }
        _ => format!("{} {month} {}", time.day, time.year),
    }
}

fn read_directory(directory: &Path, shows_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let shown = name.to_string_lossy();
        if !shows_hidden && shown.starts_with('.') {
            continue;
        }
        let Ok(own) = entry.metadata() else {
            continue;
        };
        let is_link = own.is_symlink();
        // What a link points to counts, if that is there.
        let about = fs::metadata(entry.path()).unwrap_or(own);
        let is_directory = about.is_dir();
        let kind = kinds::by_name(&shown);
        let icon = match kind {
            _ if is_directory => "folder",
            None if about.permissions().mode() & 0o111 != 0 => "app-window",
            kind => kinds::icon(kind),
        };
        let modified = about.modified().ok();
        let modified = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        entries.push(Entry {
            is_directory,
            is_link,
            size: about.len(),
            modified: modified.map_or(0, |time| time.as_secs() as i64),
            icon,
            name,
        });
    }
    Ok(entries)
}

fn sort(entries: &mut [Entry], (order, is_backwards): (Order, bool)) {
    entries.sort_by_cached_key(|entry| {
        let name = entry.name.to_string_lossy();
        (
            name.trim_start_matches('.').to_lowercase(),
            entry.name.clone(),
        )
    });
    match order {
        Order::Name => {}
        Order::Size => entries.sort_by_key(|entry| entry.size),
        Order::Time => entries.sort_by_key(|entry| entry.modified),
    }
    if is_backwards {
        entries.reverse();
    }
    entries.sort_by_key(|entry| !entry.is_directory);
}

/// The places at the side: those of the user, and all disks.
fn find_places(sticks: &[Volume]) -> Vec<Place> {
    let mut places = Vec::new();
    let place = |icon, label: String, path: PathBuf| Place {
        icon,
        label,
        path: Some(path),
        stick: None,
    };
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        places.push(place("house", tr!("Home").into(), home.clone()));
        let own = [
            ("app-window", "Desktop", tr!("Desktop")),
            ("file-text", "Documents", tr!("Documents")),
            ("download", "Downloads", tr!("Downloads")),
            ("image", "Pictures", tr!("Pictures")),
            ("file-code", "Projects", tr!("Projects")),
        ];
        for (icon, name, label) in own {
            let path = home.join(name);
            if path.is_dir() {
                places.push(place(icon, label.into(), path));
            }
        }
    }
    places.push(place("hard-drive", tr!("System").into(), "/".into()));
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    for mount in mounts.lines() {
        let mut words = mount.split(' ');
        if let (Some(device), Some(path)) = (words.next(), words.next())
            && device.starts_with("/dev/")
            && !matches!(path, "/" | "/boot" | "/boot/efi")
        {
            let path = PathBuf::from(path.replace("\\040", " "));
            let is_stick = |stick: &Volume| stick.place.as_ref() == Some(&path);
            if !sticks.iter().any(is_stick) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                places.push(place("usb", name.into_owned(), path.clone()));
            }
        }
    }
    places.extend(sticks.iter().map(|stick| Place {
        icon: "usb",
        label: stick.title.clone(),
        path: stick.place.clone(),
        stick: Some(stick.clone()),
    }));
    if let Some(trash) = work::trash() {
        places.push(place("trash-2", tr!("Trash").into(), trash.join("files")));
    }
    places
}

impl Files {
    fn new(directory: PathBuf) -> io::Result<Self> {
        let bell = UnixStream::pair()?;
        bell.0.set_nonblocking(true)?;
        let mut files = Self {
            directory: PathBuf::new(),
            entries: Vec::new(),
            marked: BTreeSet::new(),
            cursor: 0,
            anchor: 0,
            pressed: None,
            shows_hidden: false,
            order: (Order::Name, false),
            before: Vec::new(),
            after: Vec::new(),
            taken: None,
            menu: None,
            question: None,
            problem: None,
            busy: None,
            news: channel(),
            bell,
            watcher: None,
            search: (String::new(), Instant::now()),
            programs: applications::with_hidden(),
            places: find_places(&[]),
            watch: Watch::new().ok(),
            sticks: Vec::new(),
            now: Time::now(),
            chooser: None,
        };
        if !files.show(directory) {
            files.show("/".into());
        }
        Ok(files)
    }

    /// Goes to a directory. If that does not work, everything stays as it is.
    fn show(&mut self, directory: PathBuf) -> bool {
        let is_trash = work::trash().is_some_and(|trash| trash.join("files") == directory);
        if is_trash {
            let _ = fs::create_dir_all(&directory);
        }
        match read_directory(&directory, self.shows_hidden) {
            Ok(entries) => {
                // Whoever goes up sees where that was.
                let child = self.directory.strip_prefix(&directory).ok();
                let child = child.and_then(|rest| Some(rest.iter().next()?.to_os_string()));
                self.watcher = Watcher::directory(&directory).ok();
                self.directory = directory;
                self.entries = entries;
                self.now = Time::now();
                self.problem = None;
                sort(&mut self.entries, self.order);
                self.marked.clear();
                self.cursor = 0;
                let place = self
                    .entries
                    .iter()
                    .position(|it| Some(&it.name) == child.as_ref());
                if let Some(place) = place {
                    self.mark_only(place);
                }
                self.anchor = self.cursor;
                true
            }
            Err(error) => {
                self.problem = Some(format!("{}: {error}", directory.display()));
                false
            }
        }
    }

    fn go(&mut self, directory: PathBuf) {
        let last = self.directory.clone();
        if directory != last && self.show(directory) {
            self.before.push(last);
            self.after.clear();
        }
    }

    /// Reads the directory again. What is marked stays marked.
    fn reload(&mut self) {
        let name = |at: usize| self.entries.get(at).map(|entry| entry.name.clone());
        let marked: BTreeSet<OsString> = self.marked.iter().filter_map(|at| name(*at)).collect();
        let cursor = name(self.cursor);
        match read_directory(&self.directory, self.shows_hidden) {
            Ok(entries) => self.entries = entries,
            // The directory itself is gone.
            Err(_) => {
                let mut parents = self.directory.ancestors();
                let parent = parents.find(|path| path.is_dir()).unwrap_or(Path::new("/"));
                self.show(parent.to_path_buf());
                return;
            }
        }
        sort(&mut self.entries, self.order);
        self.now = Time::now();
        let entries = || self.entries.iter().enumerate();
        self.marked = entries()
            .filter(|(_, entry)| marked.contains(&entry.name))
            .map(|(at, _)| at)
            .collect();
        let place = entries().find(|(_, entry)| Some(&entry.name) == cursor.as_ref());
        let last = self.entries.len().saturating_sub(1);
        self.cursor = place.map_or(self.cursor.min(last), |(at, _)| at);
        self.anchor = self.anchor.min(last);
    }

    fn mark_only(&mut self, at: usize) {
        self.marked = BTreeSet::from([at]);
        (self.cursor, self.anchor) = (at, at);
    }

    fn mark_to(&mut self, at: usize) {
        self.cursor = at;
        self.marked = (self.anchor.min(at)..=self.anchor.max(at)).collect();
    }

    fn path(&self, at: usize) -> Option<PathBuf> {
        Some(self.directory.join(&self.entries.get(at)?.name))
    }

    fn launch(&mut self, words: Vec<String>) {
        if let Err(error) = start::start(&words, None) {
            self.problem = Some(error.to_string());
        }
    }

    fn marked_paths(&self) -> Vec<PathBuf> {
        self.marked.iter().filter_map(|at| self.path(*at)).collect()
    }

    fn open(&mut self) {
        let paths = self.marked_paths();
        if let [path] = paths.as_slice()
            && path.is_dir()
        {
            self.go(path.clone());
            return;
        }
        if self.chooser.is_some() {
            self.choose();
            return;
        }
        for path in paths {
            let result = match path.is_dir() {
                true => start::start(
                    &["/bin/files".into(), path.to_string_lossy().into_owned()],
                    None,
                ),
                false => start::open(&self.programs, &path),
            };
            if let Err(error) = result {
                self.problem = Some(format!("{}: {error}", path.display()));
            }
        }
    }

    /// The files of the list that the other program would get, if there are several.
    fn several(&self) -> Vec<PathBuf> {
        let is_many = self.chooser.as_ref().map(|it| it.choice) == Some(Choice::OpenMany);
        let paths = if is_many && self.marked.len() > 1 {
            self.marked_paths()
        } else {
            Vec::new()
        };
        paths.into_iter().filter(|path| !path.is_dir()).collect()
    }

    /// Whether there is something to answer.
    fn has_choice(&self) -> bool {
        let chooser = self.chooser.as_ref();
        chooser.is_some_and(|it| it.choice == Choice::Directory || !it.name.trim().is_empty())
            || !self.several().is_empty()
    }

    /// Answers the program that asked, unless the user has to be asked first.
    fn choose(&mut self) {
        let several = self.several();
        let marked = self.marked_paths();
        let Some(chooser) = &mut self.chooser else {
            return;
        };
        let is_save = chooser.choice == Choice::Save;
        if chooser.choice == Choice::Directory {
            // The one that is marked, or that of the window.
            match marked.as_slice() {
                [path] if path.is_dir() => answer(&[path.clone()]),
                _ => answer(&[self.directory.clone()]),
            }
        }
        if !several.is_empty() {
            answer(&several);
        }
        let name = chooser.name.trim();
        if name.is_empty() {
            return;
        }
        // A whole path can be typed, too.
        let path = self.directory.join(name);
        if path.is_dir() {
            chooser.name.clear();
            self.go(path);
        } else if is_save && path.exists() {
            self.question = Some(Question::Replace(path));
        } else if is_save || path.exists() {
            answer(&[path]);
        } else {
            self.problem = Some(tr!("There is no `{}` here", name));
        }
    }

    /// The name of the marked file goes into the field.
    fn follow_mark(&mut self) {
        let marked = match self.marked.iter().next() {
            Some(at) if self.marked.len() == 1 => self.entries.get(*at),
            _ => None,
        };
        let name = marked
            .filter(|it| !it.is_directory)
            .map(|it| it.name.clone());
        if let (Some(chooser), Some(name)) = (&mut self.chooser, name) {
            chooser.name = name.to_string_lossy().into_owned();
        }
    }

    /// Lets a thread do something with files. There is only one at a time.
    fn start(&mut self, work: Work, paths: Vec<PathBuf>, target: PathBuf) {
        if paths.is_empty() {
            return;
        }
        if self.busy.is_some() {
            self.problem = Some(tr!("Something else is still going on").into());
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let label = match work {
            Work::Copy => tr!("Copying"),
            Work::Move => tr!("Moving"),
            Work::Throw => tr!("Moving to the trash"),
            Work::Delete => tr!("Deleting"),
        };
        let Ok(bell) = self.bell.1.try_clone() else {
            return;
        };
        let counts = matches!(work, Work::Copy | Work::Move);
        self.problem = None;
        self.busy = Some(Busy {
            label,
            done: 0,
            total: 0,
            stop: Arc::clone(&stop),
        });
        let news = self.news.0.clone();
        let time = Time::now();
        thread::spawn(move || {
            let tell = |new: News| {
                let _ = news.send(new);
                let _ = io::Write::write_all(&mut &bell, b".");
            };
            if counts {
                tell(News::Total(paths.iter().map(|path| work::size(path)).sum()));
            }
            let mut done = 0;
            let mut told = Instant::now();
            let mut count = |len: u64| {
                done += len;
                if told.elapsed().as_millis() > 50 {
                    told = Instant::now();
                    tell(News::Done(done));
                }
            };
            for path in paths {
                let result = act(work, &path, &target, &time, &stop, &mut count);
                if let Err((path, error)) = result {
                    if error.kind() == io::ErrorKind::Interrupted {
                        break;
                    }
                    tell(News::Problem((path, error)));
                }
            }
            tell(News::End);
        });
    }

    /// The service has news about sticks.
    fn look_at_sticks(&mut self) {
        match self.watch.as_mut().map(Watch::news) {
            Some(Ok(Some(sticks))) => {
                self.sticks = sticks;
                self.places = find_places(&self.sticks);
                if !self.directory.is_dir() {
                    self.reload();
                }
            }
            // The service has ended.
            Some(Err(_)) => {
                self.watch = None;
                self.sticks.clear();
                self.places = find_places(&[]);
            }
            _ => {}
        }
    }

    /// Asks the service for something, which can take a while.
    fn ask(&self, work: impl FnOnce() -> News + Send + 'static) {
        let Ok(bell) = self.bell.1.try_clone() else {
            return;
        };
        let news = self.news.0.clone();
        thread::spawn(move || {
            let _ = news.send(work());
            let _ = io::Write::write_all(&mut &bell, b".");
        });
    }

    fn open_stick(&mut self, name: String) {
        self.problem = None;
        self.ask(move || {
            let result = ristux_volumes::ask("mount", &name);
            let result = result.unwrap_or_else(|error| Err(error.to_string()));
            News::Opened(result.map(PathBuf::from))
        });
    }

    fn eject(&mut self, disk: String) {
        let sticks = || self.sticks.iter().filter(|stick| stick.disk == disk);
        let titles: Vec<&str> = sticks().map(|stick| &*stick.title).collect();
        let title = titles.join(" and ");
        let is_here = |place: &PathBuf| self.directory.starts_with(place);
        let is_here = sticks().any(|stick| stick.place.as_ref().is_some_and(is_here));
        // What this window shows would be in use.
        if is_here && !self.leave() {
            return;
        }
        self.problem = Some(tr!("Saving everything on {}…", title));
        self.ask(move || {
            let result = ristux_volumes::ask("eject", &disk);
            let result = result.unwrap_or_else(|error| Err(error.to_string()));
            News::Ejected(title, result.map(|_| ()))
        });
    }

    /// Goes home.
    fn leave(&mut self) -> bool {
        let home = env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from);
        self.show(home) || self.show("/".into())
    }

    /// Files were pulled to a directory.
    fn drop(&mut self, target: PathBuf, mut paths: Vec<PathBuf>, is_move: bool) {
        if self.question.is_some() {
            return;
        }
        let trash = work::trash().map(|trash| trash.join("files"));
        // A directory does not go into itself, and what is there already stays.
        paths.retain(|path| {
            let is_there = is_move && path.parent() == Some(&target);
            *path != target && !is_there
        });
        let work = match is_move {
            _ if trash == Some(target.clone()) => Work::Throw,
            true => Work::Move,
            false => Work::Copy,
        };
        self.start(work, paths, target);
    }

    /// Takes what the thread says.
    fn hear(&mut self) {
        let mut bytes = [0; 256];
        while matches!(io::Read::read(&mut &self.bell.0, &mut bytes), Ok(1..)) {}
        while let Ok(news) = self.news.1.try_recv() {
            match news {
                News::Opened(Ok(place)) => self.go(place),
                News::Opened(Err(problem)) => self.problem = Some(problem),
                News::Ejected(name, result) => {
                    self.problem = Some(match result {
                        Ok(()) => tr!("{} can be pulled out now", name),
                        Err(problem) => tr!("{} is still needed: {}", name, problem),
                    });
                }
                News::Total(total) => {
                    if let Some(busy) = &mut self.busy {
                        busy.total = total;
                    }
                }
                News::Done(done) => {
                    if let Some(busy) = &mut self.busy {
                        busy.done = done;
                    }
                }
                News::Problem((path, error)) => {
                    self.problem = Some(format!("{}: {error}", path.display()));
                }
                News::End => {
                    self.busy = None;
                    self.reload();
                }
            }
        }
    }

    /// What is thrown away here does not come back.
    fn is_trash(&self) -> bool {
        work::trash().is_some_and(|trash| self.directory.starts_with(trash))
    }

    fn ask_to_delete(&mut self) {
        let paths = self.marked_paths();
        if !paths.is_empty() {
            self.question = Some(Question::Delete(paths));
        }
    }

    fn paste(&mut self) {
        let Some((paths, is_cut)) = self.taken.clone() else {
            return;
        };
        let work = if is_cut { Work::Move } else { Work::Copy };
        if is_cut {
            self.taken = None;
        }
        self.start(work, paths, self.directory.clone());
    }

    /// The user has given a name to something.
    fn has_name(&mut self) {
        let Some(Question::Name(path, name)) = self.question.take() else {
            return;
        };
        let name = name.trim();
        if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
            self.problem = Some(tr!("`{}` cannot be a name", name));
            return;
        }
        let new = self.directory.join(name);
        let result = match path {
            Some(path) if path == new => return,
            // `rename` would replace what is there.
            _ if fs::symlink_metadata(&new).is_ok() => Err(io::ErrorKind::AlreadyExists.into()),
            Some(path) => fs::rename(path, &new),
            None => fs::create_dir(&new),
        };
        self.reload();
        match result {
            Err(error) => self.problem = Some(format!("{name}: {error}")),
            Ok(()) => {
                let place = self.entries.iter().position(|it| it.name == name);
                place.into_iter().for_each(|at| self.mark_only(at));
            }
        }
    }

    fn find(&mut self, letter: char) {
        let (text, last) = &mut self.search;
        if last.elapsed() > SEARCH {
            text.clear();
        }
        *last = Instant::now();
        text.extend(letter.to_lowercase());
        let is_wanted = |entry: &Entry| {
            let name = entry.name.to_string_lossy().to_lowercase();
            name.starts_with(text.as_str())
        };
        // The same letter again goes to the next one, and more letters stay if they fit.
        let from = self.cursor + usize::from(text.chars().count() == 1);
        let count = self.entries.len();
        let places = (0..count).map(|at| (from + at) % count.max(1));
        let place = places.into_iter().find(|at| is_wanted(&self.entries[*at]));
        place.into_iter().for_each(|at| self.mark_only(at));
    }
}

/// What happens with files that are pulled to a directory.
fn dropped_in(directory: PathBuf) -> impl Fn(Vec<PathBuf>, bool) -> Message {
    move |files, is_move| Message::Drop(directory.clone(), files, is_move)
}

fn act(
    work: Work,
    path: &Path,
    target: &Path,
    time: &Time,
    stop: &AtomicBool,
    done: &mut dyn FnMut(u64),
) -> Result<(), Problem> {
    let problem = |text: &str| (path.to_path_buf(), io::Error::other(text));
    match work {
        Work::Delete => work::delete(path),
        Work::Throw => {
            let trash = work::trash().ok_or_else(|| problem(tr!("you have no trash")))?;
            work::throw(path, &trash, time)
        }
        Work::Copy | Work::Move => {
            if work::is_within(target, path) {
                return Err(problem(tr!("a directory cannot go into itself")));
            }
            let name = path
                .file_name()
                .ok_or_else(|| problem(tr!("this has no name")))?;
            if work == Work::Move && path.parent() == Some(target) {
                return Ok(());
            }
            let new = work::free_name(target, name);
            match work {
                Work::Move => work::move_to(path, &new, stop, done),
                _ => work::copy(path, &new, stop, done),
            }
        }
    }
}

impl Files {
    fn bar(&self) -> Element<Message> {
        let mut crumbs = Vec::new();
        let parts: Vec<&Path> = self.directory.ancestors().collect();
        let count = parts.len();
        for (number, path) in parts.into_iter().rev().enumerate() {
            // The start is left out when there is not enough room for all.
            if number > 0 && number + 4 < count {
                continue;
            }
            if number > 0 {
                crumbs.push(icon("chevron-right", 14).paint(Paint::Dim));
            }
            let name = path.file_name().unwrap_or(path.as_os_str());
            let name = text(name.to_string_lossy());
            let last = number + 1 == count;
            let crumb = row([if last {
                name.style(ristux_toolkit::Style::Strong)
            } else {
                name
            }]);
            let crumb = crumb.height(Length::Fixed(28)).padding(0, 7).radius(6);
            crumbs.push(crumb.on_click(Message::Go(path.to_path_buf())));
        }
        let hidden = if self.shows_hidden { "eye" } else { "eye-off" };
        row([
            icon_button("arrow-left", Message::Back).off(self.before.is_empty()),
            icon_button("arrow-right", Message::Forward).off(self.after.is_empty()),
            icon_button("arrow-up", Message::Up).off(self.directory.parent().is_none()),
            row(crumbs)
                .wide()
                .height(Length::Fixed(34))
                .padding(0, 6)
                .radius(8)
                .fill(Paint::Field)
                .border(Paint::Border),
            icon_button("folder-plus", Message::NewDirectory),
            icon_button("terminal", Message::Terminal),
            icon_button(hidden, Message::ShowHidden),
        ])
        .gap(4)
        .wide()
        .padding(8, 10)
    }

    fn side(&self) -> Element<Message> {
        let places = self.places.iter().map(|place| {
            let label = text(&*place.label).wide();
            let mut parts = vec![icon(place.icon, 18), label];
            if let Some(Volume {
                disk,
                place: Some(_),
                ..
            }) = &place.stick
            {
                let button = icon_button("arrow-up-from-line", Message::Eject(disk.clone()));
                parts.push(button.size(26, 26).name("eject"));
            }
            let row = row(parts)
                .gap(12)
                .wide()
                .height(Length::Fixed(36))
                .padding(0, 12)
                .radius(8);
            match (&place.path, &place.stick) {
                (Some(path), _) => {
                    let row = row
                        .on_click(Message::Go(path.clone()))
                        .on_files(dropped_in(path.clone()));
                    if *path == self.directory {
                        row.fill(Paint::Chosen)
                    } else {
                        row
                    }
                }
                (_, Some(stick)) => row.on_click(Message::OpenStick(stick.name.clone())),
                _ => row,
            }
        });
        column(places)
            .gap(2)
            .width(Length::Fixed(180))
            .height(Length::Fill)
            .padding(10, 8)
    }

    fn table(&self) -> Element<Message> {
        let head = |name: &str, order| {
            let mut parts = vec![text(name).text_size(12.0).paint(Paint::Dim)];
            if self.order.0 == order {
                let sign = if self.order.1 {
                    "chevron-down"
                } else {
                    "chevron-up"
                };
                parts.push(icon(sign, 12).paint(Paint::Dim));
            }
            row(parts)
                .gap(4)
                .height(Length::Fill)
                .on_click(Message::Sort(order))
        };
        let head = row([
            head(tr!("Name"), Order::Name).wide(),
            head(tr!("Size"), Order::Size)
                .width(Length::Fixed(80))
                .along(Align::End),
            head(tr!("Changed"), Order::Time)
                .width(Length::Fixed(120))
                .along(Align::End),
        ])
        .wide()
        .height(Length::Fixed(28))
        .padding(0, 26);

        let entries: Vec<_> = self
            .entries
            .iter()
            .enumerate()
            .map(|(at, entry)| {
                let is_cut = self.taken.as_ref().is_some_and(|(paths, is_cut)| {
                    *is_cut && self.path(at).is_some_and(|path| paths.contains(&path))
                });
                (entry.clone(), self.marked.contains(&at), is_cut)
            })
            .collect();
        let now = self.now;
        let directory = self.directory.clone();
        let rows = list(entries.len(), ROW, Some(self.cursor), move |at| {
            let (entry, is_marked, is_cut) = &entries[at];
            let paint = if entry.is_directory {
                Paint::Accent
            } else {
                Paint::Dim
            };
            let mut name = vec![
                icon(entry.icon, 18).paint(paint),
                text(entry.name.to_string_lossy()),
            ];
            if entry.is_link {
                name.push(icon("external-link", 12).paint(Paint::Dim));
            }
            let size = match entry.is_directory {
                true => String::new(),
                false => size_text(entry.size),
            };
            let detail = |text_: String, width| {
                text(text_)
                    .text_size(13.0)
                    .paint(Paint::Dim)
                    .along(Align::End)
                    .width(Length::Fixed(width))
            };
            let row = row([
                row(name).gap(10).wide(),
                detail(size, 80),
                detail(time_text(entry.modified, &now), 120),
            ])
            .fill_all()
            .padding(0, 16)
            .radius(7)
            .on_press(move |held, count| Message::Press(at, held, count))
            .on_release(Message::Release(at))
            .on_pull(Message::Pull(at))
            .on_second_click(move |place| Message::Menu(Some(at), place));
            let row = match entry.is_directory {
                true => row.on_files(dropped_in(directory.join(&entry.name))),
                false => row,
            };
            let row = match is_marked {
                true => row.fill(Paint::Chosen),
                false => row,
            };
            // It is still where it was, and can be used.
            if *is_cut { row.border(Paint::Dim) } else { row }
        });
        let empty = self.entries.is_empty().then(|| {
            column([text(tr!("There is nothing here")).paint(Paint::Dim)])
                .centered()
                .fill_all()
        });
        let rows = layers([rows].into_iter().chain(empty)).fill_all();
        let table = column([rows])
            .fill_all()
            .padding(4, 10)
            .quiet()
            .on_press(|_, _| Message::PressNothing)
            .on_files(dropped_in(self.directory.clone()))
            .on_second_click(|place| Message::Menu(None, place));
        column([head, line(), table]).fill_all()
    }

    fn foot(&self) -> Element<Message> {
        let mut parts = Vec::new();
        if let Some(chooser) = &self.chooser {
            let name = field(&*chooser.name, tr!("Name of the file"), Message::ChosenName)
                .submit(Message::Choose)
                .wide();
            let several = self.several().len();
            // To open something, most people use the list.
            let name = match chooser.choice {
                Choice::Save => name.focused(),
                Choice::Directory => text(self.directory.to_string_lossy()).wide(),
                _ if several > 0 => text(tr!("{} files", several)).wide(),
                _ => name,
            };
            let label = match chooser.choice {
                Choice::Save => tr!("Save"),
                Choice::Directory => tr!("Choose"),
                _ => tr!("Open"),
            };
            let problem = self.problem.iter();
            parts.extend(problem.map(|it| text(&**it).text_size(13.0).paint(Paint::Danger)));
            parts.extend([
                name,
                button(tr!("Cancel"), Message::Escape),
                main_button(label, Message::Choose).off(!self.has_choice()),
            ]);
            return row(parts)
                .gap(8)
                .wide()
                .height(Length::Fixed(52))
                .padding(8, 16)
                .across(Align::Middle);
        }
        if let Some(problem) = &self.problem {
            parts.push(icon("triangle-alert", 16).paint(Paint::Danger));
            parts.push(text(&**problem).text_size(13.0).wide());
        } else {
            let sizes = self.marked.iter().filter_map(|at| self.entries.get(*at));
            let files = sizes.filter(|entry| !entry.is_directory);
            let size: u64 = files.map(|entry| entry.size).sum();
            let count = |count: usize| match count {
                1 => tr!("1 item").into(),
                count => tr!("{} items", count),
            };
            let label = match self.marked.len() {
                0 => count(self.entries.len()),
                marked => format!("{} chosen, {}", count(marked), size_text(size)),
            };
            parts.push(text(label).text_size(13.0).paint(Paint::Dim).wide());
        }
        if let Some(busy) = &self.busy {
            let part = match busy.total {
                0 => String::new(),
                total => format!(" {} %", (busy.done * 100 / total).min(100)),
            };
            parts.push(text(format!("{}{part}", busy.label)).text_size(13.0));
            parts.push(icon_button("x", Message::Stop).size(24, 24));
        }
        row(parts)
            .gap(8)
            .wide()
            .height(Length::Fixed(30))
            .padding(0, 16)
    }

    fn menu(&self, place: (i32, i32)) -> Element<Message> {
        let entry = |name, label, keys: &str, message| {
            row([
                icon(name, 16),
                text(label).wide(),
                text(keys).text_size(12.0).paint(Paint::Dim),
            ])
            .gap(10)
            .wide()
            .height(Length::Fixed(32))
            .padding(0, 10)
            .radius(6)
            .on_click(message)
        };
        let has_taken = self.taken.is_some();
        let paste =
            entry("clipboard-paste", tr!("Paste"), "Ctrl+V", Message::Paste).off(!has_taken);
        let parts = match self.marked.is_empty() {
            true => vec![
                paste,
                entry(
                    "folder-plus",
                    tr!("New directory"),
                    "Ctrl+N",
                    Message::NewDirectory,
                ),
                entry(
                    "square-terminal",
                    tr!("Open in a terminal"),
                    "",
                    Message::Terminal,
                ),
                entry("chart-pie", tr!("What takes the room"), "", Message::Usage),
                entry("check", tr!("Choose all"), "Ctrl+A", Message::MarkAll),
            ],
            false => vec![
                entry("external-link", tr!("Open"), "Enter", Message::Open),
                line(),
                entry("copy", tr!("Copy"), "Ctrl+C", Message::Take(false)),
                entry("scissors", tr!("Cut"), "Ctrl+X", Message::Take(true)),
                paste,
                entry("file-text", tr!("Copy the path"), "", Message::CopyPath),
                entry("archive", tr!("Make an archive…"), "", Message::Archive),
                line(),
                entry("pencil", tr!("Rename"), "F2", Message::Rename).off(self.marked.len() > 1),
                entry(
                    "trash-2",
                    tr!("Move to the trash"),
                    "Del",
                    Message::Work(Work::Throw),
                ),
                entry("x", tr!("Delete"), "Shift+Del", Message::AskToDelete),
            ],
        };
        column(parts)
            .gap(1)
            .width(Length::Fixed(240))
            .padding(6, 6)
            .radius(10)
            .fill(Paint::Raised)
            .border(Paint::Border)
            .shadow()
            .at(place)
            .name("menu")
            .quiet()
            .on_second_click(|_| Message::CloseMenu)
    }

    fn question(&self, question: &Question) -> Element<Message> {
        let parts = match question {
            Question::Delete(paths) => {
                let what = match paths.as_slice() {
                    [path] => {
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        tr!("Delete `{}` for ever?", name)
                    }
                    paths => tr!("Delete {} items for ever?", paths.len()),
                };
                let delete = main_button(tr!("Delete"), Message::Work(Work::Delete));
                vec![
                    title(what).wrapped(),
                    text(tr!("They will not be in the trash.")).paint(Paint::Dim),
                    row([
                        button(tr!("Cancel"), Message::Escape),
                        delete.fill(Paint::Danger),
                    ]),
                ]
            }
            Question::Replace(path) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                vec![
                    title(tr!("Write over `{}`?", name)).wrapped(),
                    text(tr!("What is in the file will be gone.")).paint(Paint::Dim),
                    row([
                        button(tr!("Cancel"), Message::Escape),
                        main_button(tr!("Write over it"), Message::Choose),
                    ]),
                ]
            }
            Question::Name(path, name) => {
                let label = if path.is_some() {
                    tr!("Rename")
                } else {
                    tr!("New directory")
                };
                vec![
                    title(label),
                    field(&**name, tr!("Name"), Message::Name)
                        .submit(Message::HasName)
                        .focused(),
                    row([
                        button(tr!("Cancel"), Message::Escape),
                        main_button("OK", Message::HasName),
                    ]),
                ]
            }
        };
        let last = parts.len() - 1;
        let parts = parts.into_iter().enumerate().map(|(number, part)| {
            if number == last {
                part.gap(8).wide().along(Align::End)
            } else {
                part
            }
        });
        column(parts)
            .gap(14)
            .width(Length::Fixed(360))
            .padding(18, 18)
            .radius(12)
            .fill(Paint::Raised)
            .border(Paint::Border)
            .shadow()
            .quiet()
            .on_second_click(|_| Message::CloseMenu)
            .name("question")
    }
}

impl Program for Files {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let middle = row([
            self.side(),
            space()
                .width(Length::Fixed(1))
                .height(Length::Fill)
                .fill(Paint::Border),
            self.table(),
        ]);
        let all = column([self.bar(), line(), middle.fill_all(), line(), self.foot()]);
        let mut shown = vec![all.fill_all()];
        let behind = |message: Message| {
            let same = message.clone();
            space()
                .fill_all()
                .quiet()
                .on_press(move |_, _| message.clone())
                .on_second_click(move |_| same.clone())
        };
        if let Some(place) = self.menu {
            shown.extend([behind(Message::CloseMenu), self.menu(place)]);
        }
        if let Some(question) = &self.question {
            let shade = Paint::Own(0x6000_0000);
            shown.extend([
                behind(Message::CloseMenu).fill(shade),
                self.question(question),
            ]);
        }
        layers(shown)
            .fill_all()
            .along(Align::Middle)
            .across(Align::Middle)
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        self.menu = None;
        let marked = self.marked.clone();
        match message {
            Message::ChosenName(name) => {
                self.problem = None;
                if let Some(chooser) = &mut self.chooser {
                    chooser.name = name;
                }
            }
            Message::Choose => match &self.question {
                Some(Question::Replace(path)) => answer(&[path.clone()]),
                _ => self.choose(),
            },
            Message::Go(directory) => self.go(directory),
            Message::Back => {
                let last = self.directory.clone();
                if let Some(directory) = self.before.pop()
                    && self.show(directory)
                {
                    self.after.push(last);
                }
            }
            Message::Forward => {
                let last = self.directory.clone();
                if let Some(directory) = self.after.pop()
                    && self.show(directory)
                {
                    self.before.push(last);
                }
            }
            Message::Up => {
                if let Some(parent) = self.directory.parent() {
                    self.go(parent.to_path_buf());
                }
            }
            Message::Reload => {
                self.places = find_places(&self.sticks);
                self.problem = None;
                self.reload();
            }
            Message::ShowHidden => {
                self.shows_hidden ^= true;
                self.reload();
            }
            Message::Sort(order) => {
                self.order = (order, self.order == (order, false));
                self.reload();
            }
            Message::Press(at, _, 2) => {
                self.mark_only(at);
                self.open();
            }
            Message::Press(at, held, _) if held.ctrl => {
                if !self.marked.remove(&at) {
                    self.marked.insert(at);
                }
                (self.cursor, self.anchor) = (at, at);
            }
            Message::Press(at, held, _) if held.shift => self.mark_to(at),
            Message::Press(at, ..) if self.marked.contains(&at) => self.pressed = Some(at),
            Message::Press(at, ..) => self.mark_only(at),
            Message::Release(at) => {
                if self.pressed.take() == Some(at) {
                    self.mark_only(at);
                }
            }
            Message::Pull(at) => {
                self.pressed = None;
                if !self.marked.contains(&at) {
                    self.mark_only(at);
                }
                window.pull(&self.marked_paths());
            }
            Message::Drop(target, paths, is_move) => self.drop(target, paths, is_move),
            Message::PressNothing => self.marked.clear(),
            Message::Menu(at, place) => {
                match at {
                    Some(at) if !self.marked.contains(&at) => self.mark_only(at),
                    None => self.marked.clear(),
                    _ => {}
                }
                self.menu = Some(place);
            }
            Message::CloseMenu | Message::News | Message::Changed if self.question.is_some() => {
                // An answer is still missing, but the thread goes on.
                if matches!(message, Message::News) {
                    self.hear();
                }
            }
            Message::CloseMenu => {}
            Message::Move(by, keeps) => {
                let last = self.entries.len() as i64 - 1;
                if last >= 0 {
                    // The first key only shows where the keyboard is.
                    let is_first = self.marked.is_empty() && by.abs() == 1;
                    let by = if is_first { 0 } else { i64::from(by) };
                    let at = (self.cursor as i64 + by).clamp(0, last) as usize;
                    if keeps {
                        self.mark_to(at)
                    } else {
                        self.mark_only(at)
                    }
                }
            }
            Message::Find(letter) => self.find(letter),
            Message::MarkAll => self.marked = (0..self.entries.len()).collect(),
            Message::Open => self.open(),
            Message::Terminal => {
                let directory = self.directory.to_string_lossy().into_owned();
                self.launch(vec!["/bin/terminal".into(), "-d".into(), directory]);
            }
            Message::Usage => {
                let directory = self.directory.to_string_lossy().into_owned();
                self.launch(vec!["/bin/disk-usage".into(), directory]);
            }
            Message::Archive => {
                let mut words = vec!["/bin/archives".into(), "--create".into()];
                let paths = self.marked_paths();
                words.extend(paths.iter().map(|path| path.to_string_lossy().into_owned()));
                self.launch(words);
            }
            Message::Take(is_cut) => {
                let paths = self.marked_paths();
                if !paths.is_empty() {
                    self.taken = Some((paths, is_cut));
                }
            }
            Message::Paste => self.paste(),
            Message::CopyPath => {
                let paths = self.marked_paths();
                let paths: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
                window.copy(Selection::Clipboard, &paths.join("\n"));
            }
            Message::Work(Work::Throw) if self.is_trash() => {
                self.ask_to_delete();
            }
            Message::Work(work) => {
                let paths = match self.question.take() {
                    Some(Question::Delete(paths)) => paths,
                    _ => self.marked_paths(),
                };
                self.start(work, paths, PathBuf::new());
            }
            Message::AskToDelete => self.ask_to_delete(),
            Message::Rename => {
                if let [path] = self.marked_paths().as_slice() {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    self.question = Some(Question::Name(Some(path.clone()), name.into()));
                }
            }
            Message::NewDirectory => self.question = Some(Question::Name(None, String::new())),
            Message::Name(new) => {
                if let Some(Question::Name(_, name)) = &mut self.question {
                    *name = new;
                }
            }
            Message::HasName => self.has_name(),
            Message::Escape if self.chooser.is_some() && self.question.is_none() => {
                std::process::exit(1);
            }
            Message::Escape => {
                self.question = None;
                self.problem = None;
            }
            Message::News => self.hear(),
            Message::Changed => {
                self.watcher.iter().for_each(Watcher::clear);
                // While work goes on, this would happen all the time.
                if self.busy.is_none() {
                    self.reload();
                }
            }
            Message::Sticks => self.look_at_sticks(),
            Message::OpenStick(name) => self.open_stick(name),
            Message::Eject(disk) => self.eject(disk),
            Message::Stop => {
                if let Some(busy) = &self.busy {
                    busy.stop.store(true, Ordering::Relaxed);
                }
            }
        }
        if marked != self.marked {
            self.follow_mark();
        }
        if self.chooser.is_some() {
            return;
        }
        let name = self
            .directory
            .file_name()
            .unwrap_or(self.directory.as_os_str());
        window.set_title(&name.to_string_lossy());
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Message> {
        let Held {
            shift, ctrl, alt, ..
        } = key.held;
        if key.code == keys::ESCAPE {
            return Some(Message::Escape);
        }
        if is_typing {
            return None;
        }
        if self.question.is_some() {
            let is_enter = [keys::ENTER, keys::KEYPAD_ENTER].contains(&key.code);
            let is_yes = match self.question {
                Some(Question::Replace(_)) => Message::Choose,
                _ => Message::Work(Work::Delete),
            };
            return is_enter.then_some(is_yes);
        }
        Some(match key.code {
            keys::UP if alt => Message::Up,
            keys::LEFT if alt => Message::Back,
            keys::RIGHT if alt => Message::Forward,
            keys::BACKSPACE => Message::Up,
            keys::UP => Message::Move(-1, shift),
            keys::DOWN => Message::Move(1, shift),
            keys::PAGE_UP => Message::Move(-10, shift),
            keys::PAGE_DOWN => Message::Move(10, shift),
            keys::HOME => Message::Move(i32::MIN + 1, shift),
            keys::END => Message::Move(i32::MAX, shift),
            keys::ENTER | keys::KEYPAD_ENTER => Message::Open,
            keys::DELETE if shift => Message::AskToDelete,
            keys::DELETE => Message::Work(Work::Throw),
            keys::F2 => Message::Rename,
            keys::F5 => Message::Reload,
            _ if ctrl => match key.sign.to_ascii_lowercase() {
                'a' => Message::MarkAll,
                'c' => Message::Take(false),
                'x' => Message::Take(true),
                'v' => Message::Paste,
                'n' => Message::NewDirectory,
                'h' => Message::ShowHidden,
                _ => return None,
            },
            _ if alt || key.held.logo => return None,
            _ => {
                let typed = std::str::from_utf8(key.typed.as_bytes()).ok()?;
                let letter = typed.chars().next()?;
                return (!letter.is_control()).then_some(Message::Find(letter));
            }
        })
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let watch = self.watch.iter();
        let watcher = self.watcher.iter();
        let watcher = watcher.map(|watcher| (watcher.as_fd(), Message::Changed));
        [(self.bell.0.as_fd(), Message::News)]
            .into_iter()
            .chain(watcher)
            .chain(watch.map(|watch| (watch.as_fd(), Message::Sticks)))
            .collect()
    }
}

/// Tells another program what was chosen, and ends.
fn answer(paths: &[PathBuf]) -> ! {
    let mut output = io::stdout();
    let paths = paths.iter().map(|it| it.as_os_str().as_encoded_bytes());
    let bytes = &paths.collect::<Vec<_>>().join(&0)[..];
    let result = output.write_all(bytes).and_then(|()| output.flush());
    std::process::exit(i32::from(result.is_err()));
}

fn main() {
    let mut words = env::args_os().skip(1).peekable();
    let mut choice = words.next_if(|it| it == "--choose").map(|_| {
        let what = words.next().unwrap_or_default();
        match what.to_str() {
            Some("save") => Choice::Save,
            Some("directory") => Choice::Directory,
            _ => Choice::Open,
        }
    });
    if words.next_if(|it| it == "--many").is_some() && choice == Some(Choice::Open) {
        choice = Some(Choice::OpenMany);
    }
    let start = "--title=";
    let title = words.next_if(|it| it.to_string_lossy().starts_with(start));
    let title = title.map(|it| it.to_string_lossy()[start.len()..].to_string());
    let home = || env::var_os("HOME").map(PathBuf::from);
    let wanted = words.next().map(PathBuf::from).or_else(home);
    let wanted = wanted.unwrap_or_else(|| "/".into());
    // A file to choose may not be there yet.
    let (directory, name) = match (choice, wanted.parent(), wanted.file_name()) {
        (Some(_), Some(parent), Some(name)) if !wanted.is_dir() => {
            (parent.to_path_buf(), name.to_string_lossy().into_owned())
        }
        _ => (wanted, String::new()),
    };
    // Without links and points, so that the way up is right.
    let directory = fs::canonicalize(&directory).unwrap_or(directory);
    let title = title.as_deref().unwrap_or(match choice {
        None => tr!("Files"),
        Some(Choice::Open) => tr!("Open a file"),
        Some(Choice::OpenMany) => tr!("Open files"),
        Some(Choice::Save) => tr!("Save as"),
        Some(Choice::Directory) => tr!("Choose a directory"),
    });
    let result = Files::new(directory).map_err(Into::into).and_then(|files| {
        let chooser = choice.map(|choice| Chooser { choice, name });
        run(Files { chooser, ..files }, |desktop| {
            let px = |length| ristux_toolkit::pixels(desktop, length);
            Window::new(&Options {
                title,
                name: "files",
                size: (px(860), px(560)),
                smallest: (px(520), px(260)),
            })
        })
    });
    if let Err(error) = result {
        complain("files", &error);
        std::process::exit(1);
    }
    // The window was closed without a choice.
    std::process::exit(i32::from(choice.is_some()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_can_be_read() {
        let texts = [0, 999, 1000, 9_960, 12_345_678, 5_000_000_000_000_000].map(size_text);
        assert_eq!(
            texts,
            ["0 B", "999 B", "1.0 KB", "10 KB", "12 MB", "5000 TB"]
        );
    }

    #[test]
    fn directories_come_first() {
        let entry = |name: &str, is_directory, size| Entry {
            name: name.into(),
            is_directory,
            is_link: false,
            size,
            modified: 0,
            icon: "file",
        };
        let mut entries = vec![
            entry("b", false, 1),
            entry("A", false, 2),
            entry(".c", true, 0),
            entry("d", true, 0),
        ];
        let names = |entries: &[Entry]| -> Vec<String> {
            let names = entries.iter().map(|it| it.name.to_string_lossy());
            names.map(String::from).collect()
        };
        sort(&mut entries, (Order::Name, false));
        assert_eq!(names(&entries), [".c", "d", "A", "b"]);
        sort(&mut entries, (Order::Name, true));
        assert_eq!(names(&entries), ["d", ".c", "b", "A"]);
        sort(&mut entries, (Order::Size, false));
        assert_eq!(names(&entries), [".c", "d", "b", "A"]);
    }

    #[test]
    fn the_thread_works_and_tells() {
        let directory = env::temp_dir().join(format!("ristux-files-{}", std::process::id()));
        let source = directory.join("one");
        fs::create_dir_all(source.join("in")).unwrap();
        fs::write(source.join("in/file"), "x").unwrap();
        let mut files = Files::new(directory.clone()).unwrap();
        assert_eq!(files.entries.len(), 1);
        let run = |files: &mut Files, work, paths| {
            files.start(work, paths, directory.clone());
            for _ in 0..500 {
                if files.busy.is_none() {
                    return;
                }
                files.hear();
                thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("it does not end");
        };
        run(&mut files, Work::Copy, vec![source.clone()]);
        assert_eq!((files.entries.len(), files.problem.take()), (2, None));
        assert!(directory.join("one (2)/in/file").exists());
        files.directory = source.join("in");
        files.taken = Some((vec![source.clone()], false));
        files.paste();
        while files.busy.is_some() {
            files.hear();
        }
        assert!(files.problem.take().unwrap().contains("into itself"));
        files.show(directory.clone());
        run(
            &mut files,
            Work::Delete,
            vec![source, directory.join("one (2)")],
        );
        assert!(files.entries.is_empty());
        let _ = fs::remove_dir(directory);
    }
}
