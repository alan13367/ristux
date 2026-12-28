//! `disk-usage [DIRECTORY]`: what takes the room below a directory.

use std::{
    env,
    ffi::OsString,
    fs,
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::Duration,
};

use ristux_language::tr;
use ristux_shell::{
    choosing::{Chooser, What},
    complain,
    parts::{bar, dim, fullness, nothing, problem, size},
    start,
    status::Time,
    work,
};
use ristux_toolkit::{
    Align, Element, Length, Program, button, column, icon, icon_button, keys, list, pixels, row,
    run, text,
    theme::Paint,
    title,
    window::{Key, Options, Window},
};

/// Of one directory. The others are counted together.
const MOST_ENTRIES: usize = 500;

#[derive(Clone, Debug)]
enum Message {
    Enter(usize),
    Up,
    Choose(usize),
    Show,
    Throw,
    Again,
    Directory,
    Chosen,
    Done,
    Tick,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Node {
    name: OsString,
    bytes: u64,
    /// How many files there are, with those in directories below.
    files: u64,
    is_directory: bool,
    /// The largest ones first.
    entries: Vec<Node>,
}

/// What another thread tells while it counts.
#[derive(Default)]
struct Progress {
    files: AtomicU64,
    bytes: AtomicU64,
    stop: AtomicBool,
}

/// Counts a directory, but not what is mounted below it.
fn count(path: &Path, disk: u64, progress: &Progress) -> Node {
    let mut node = Node {
        name: path.file_name().unwrap_or(path.as_os_str()).to_owned(),
        is_directory: true,
        ..Node::default()
    };
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        if progress.stop.load(Ordering::Relaxed) {
            break;
        }
        // Of links, only their own size counts.
        let Ok(about) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let new = if about.is_dir() {
            if about.dev() != disk {
                continue;
            }
            count(&entry.path(), disk, progress)
        } else {
            let bytes = about.blocks() * 512;
            progress.files.fetch_add(1, Ordering::Relaxed);
            progress.bytes.fetch_add(bytes, Ordering::Relaxed);
            Node { name: entry.file_name(), bytes, files: 1, ..Node::default() }
        };
        node.bytes += new.bytes;
        node.files += new.files;
        node.entries.push(new);
    }
    node.entries.sort_by(|one, two| two.bytes.cmp(&one.bytes).then(one.name.cmp(&two.name)));
    if node.entries.len() > MOST_ENTRIES {
        node.entries.truncate(MOST_ENTRIES);
        node.entries.shrink_to_fit();
    }
    node
}

struct Usage {
    directory: PathBuf,
    all: Node,
    /// The places of the directories that lead to the one that is shown.
    way: Vec<usize>,
    chosen: Option<usize>,
    progress: Arc<Progress>,
    /// While a thread counts.
    result: Option<(Receiver<Node>, UnixStream)>,
    chooser: Option<Chooser>,
    problem: Option<String>,
}

impl Usage {
    fn new(directory: PathBuf) -> Self {
        let mut usage = Self {
            directory,
            all: Node::default(),
            way: Vec::new(),
            chosen: None,
            progress: Arc::default(),
            result: None,
            chooser: None,
            problem: None,
        };
        usage.start();
        usage
    }

    fn start(&mut self) {
        self.progress.stop.store(true, Ordering::Relaxed);
        (self.progress, self.way, self.chosen) = (Arc::default(), Vec::new(), None);
        (self.all, self.result, self.problem) = (Node::default(), None, None);
        let disk = match fs::metadata(&self.directory) {
            Ok(about) => about.dev(),
            Err(error) => {
                self.problem = Some(format!("{}: {error}", self.directory.display()));
                return;
            }
        };
        let Ok((end, mut bell)) = UnixStream::pair() else {
            return;
        };
        let (sender, receiver) = channel();
        let (directory, progress) = (self.directory.clone(), Arc::clone(&self.progress));
        self.result = Some((receiver, end));
        thread::spawn(move || {
            let _ = sender.send(count(&directory, disk, &progress));
            let _ = bell.write_all(b".");
        });
    }

    fn shown(&self) -> &Node {
        self.way.iter().fold(&self.all, |node, at| &node.entries[*at])
    }

    fn path(&self) -> PathBuf {
        let mut path = self.directory.clone();
        let mut node = &self.all;
        for at in &self.way {
            node = &node.entries[*at];
            path.push(&node.name);
        }
        path
    }

    fn throw(&mut self) {
        let Some(at) = self.chosen else {
            return;
        };
        let path = self.path().join(&self.shown().entries[at].name);
        let Some(trash) = work::trash() else {
            return;
        };
        if let Err((path, error)) = work::throw(&path, &trash, &Time::now()) {
            self.problem = Some(format!("{}: {error}", path.display()));
            return;
        }
        // It is only somewhere else until the trash is emptied, but not here any more.
        let mut node = &mut self.all;
        let (bytes, files) = {
            let gone = &self.way.iter().fold(&*node, |node, at| &node.entries[*at]).entries[at];
            (gone.bytes, gone.files)
        };
        for next in self.way.iter().map(Some).chain([None]) {
            node.bytes = node.bytes.saturating_sub(bytes);
            node.files = node.files.saturating_sub(files);
            match next {
                Some(next) => node = &mut node.entries[*next],
                None => break,
            }
        }
        node.entries.remove(at);
        self.chosen = None;
    }

    /// How much of the whole disk is used.
    fn disk(&self) -> Option<(u64, u64)> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(self.directory.as_os_str().as_bytes()).ok()?;
        // SAFETY: zeros are valid for all its fields, and the call fills them.
        let about = unsafe {
            let mut about: libc::statvfs = std::mem::zeroed();
            (libc::statvfs(path.as_ptr(), &raw mut about) == 0).then_some(about)?
        };
        let block = about.f_frsize as u64;
        let (all, free) = (about.f_blocks as u64 * block, about.f_bfree as u64 * block);
        Some((all.saturating_sub(free), all))
    }
}

impl Program for Usage {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        const HEIGHT: i32 = 40;
        let path = self.path();
        let up = icon_button("arrow-up", Message::Up).label(tr!("Up"));
        let names = [title(path.to_string_lossy()), dim(match &self.result {
            Some(_) => tr!(
                "{} files, {}",
                self.progress.files.load(Ordering::Relaxed),
                size(self.progress.bytes.load(Ordering::Relaxed))
            ),
            None => tr!("{} files, {}", self.shown().files, size(self.shown().bytes)),
        })];
        let bar_above = row([
            up.off(self.way.is_empty()),
            column(names).gap(1).wide(),
            icon_button("refresh-cw", Message::Again).label(tr!("Count again")),
            button(tr!("Choose…"), Message::Directory),
        ]);
        let mut parts = vec![bar_above.gap(10).wide()];
        parts.extend(self.problem.iter().map(|it| problem(&**it)));
        if self.result.is_some() {
            parts.push(nothing("folder", tr!("Counting…"), ""));
        } else if self.shown().entries.is_empty() {
            parts.push(nothing("folder", tr!("Nothing here"), ""));
        } else {
            let entries: Vec<Node> = self.shown().entries.iter().map(|it| Node {
                entries: Vec::new(),
                ..it.clone()
            }).collect();
            let (all, chosen) = (self.shown().bytes.max(1), self.chosen);
            parts.push(list(entries.len(), HEIGHT, chosen, move |at| {
                let entry = &entries[at];
                let share = entry.bytes as f32 / all as f32;
                let sign = if entry.is_directory { "folder" } else { "file" };
                let line = row([
                    icon(sign, 18).paint(Paint::Dim),
                    text(entry.name.to_string_lossy()).wide(),
                    bar(share, 150, Paint::Accent),
                    text(size(entry.bytes)).width(Length::Fixed(76)).along(Align::End),
                ])
                .gap(12)
                .wide()
                .height(Length::Fixed(HEIGHT))
                .padding(0, 12)
                .radius(8)
                .on_press(move |_, clicks| match clicks {
                    2 => Message::Enter(at),
                    _ => Message::Choose(at),
                });
                if chosen == Some(at) { line.fill(Paint::Chosen) } else { line }
            }));
        }
        let is_off = self.chosen.is_none();
        let mut below = Vec::new();
        if let Some((used, all)) = self.disk() {
            let words = tr!("The disk: {} of {} used", size(used), size(all));
            below.push(fullness(used as f32 / all.max(1) as f32, 90));
            below.push(dim(words).wide());
        }
        below.push(button(tr!("Show files"), Message::Show));
        below.push(button(tr!("Move to the trash"), Message::Throw).off(is_off));
        parts.push(row(below).gap(10).wide());
        column(parts).gap(12).fill_all().padding(14, 14)
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        let count = self.shown().entries.len();
        match key.code {
            keys::DOWN => {
                let next = self.chosen.map_or(0, |at| at + 1);
                (next < count).then_some(Message::Choose(next))
            }
            keys::UP => self.chosen?.checked_sub(1).map(Message::Choose),
            keys::ENTER | keys::KEYPAD_ENTER | keys::RIGHT => self.chosen.map(Message::Enter),
            keys::BACKSPACE | keys::LEFT => Some(Message::Up),
            keys::DELETE => Some(Message::Throw),
            _ => None,
        }
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let result = self.result.iter().map(|(_, bell)| (bell.as_fd(), Message::Done));
        let chooser = self.chooser.iter().filter_map(Chooser::file);
        result.chain(chooser.map(|it| (it, Message::Chosen))).collect()
    }

    fn timer(&self) -> Option<(Duration, Message)> {
        self.result.is_some().then_some((Duration::from_millis(300), Message::Tick))
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Enter(at) => {
                if self.shown().entries.get(at).is_some_and(|it| it.is_directory) {
                    self.way.push(at);
                    self.chosen = None;
                }
            }
            Message::Up => self.chosen = self.way.pop(),
            Message::Choose(at) => self.chosen = Some(at),
            Message::Show => {
                let path = self.path().to_string_lossy().into_owned();
                if let Err(error) = start::start(&["/bin/files".into(), path], None) {
                    self.problem = Some(error.to_string());
                }
            }
            Message::Throw => self.throw(),
            Message::Again => self.start(),
            Message::Directory => {
                let title = tr!("Which directory?");
                match Chooser::new(What::Directory, title, Some(&self.directory)) {
                    Ok(chooser) => self.chooser = Some(chooser),
                    Err(error) => self.problem = Some(error.to_string()),
                }
            }
            Message::Chosen => {
                let chosen = self.chooser.take().map(Chooser::finish).unwrap_or_default();
                if let Some(directory) = chosen.into_iter().next() {
                    self.directory = directory;
                    self.start();
                }
            }
            Message::Done => {
                if let Some((receiver, mut bell)) = self.result.take() {
                    let _ = bell.read(&mut [0]);
                    self.all = receiver.recv().unwrap_or_default();
                }
            }
            Message::Tick => {}
        }
    }
}

fn main() {
    let home = env::var_os("HOME").unwrap_or_else(|| "/".into());
    let directory = PathBuf::from(env::args_os().nth(1).unwrap_or(home));
    let result = run(Usage::new(directory), |desktop| {
        Window::new(&Options {
            title: tr!("Disk usage"),
            name: "disk-usage",
            size: (pixels(desktop, 760), pixels(desktop, 560)),
            smallest: (pixels(desktop, 560), pixels(desktop, 360)),
        })
    });
    if let Err(error) = result {
        complain("disk-usage", &error);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_counted() {
        let place = env::temp_dir().join(format!("ristux-usage-{}", std::process::id()));
        fs::create_dir_all(place.join("a/b")).unwrap();
        fs::write(place.join("a/b/large"), vec![1; 300_000]).unwrap();
        fs::write(place.join("a/small"), "x").unwrap();
        fs::write(place.join("middle"), vec![1; 100_000]).unwrap();
        std::os::unix::fs::symlink("/", place.join("link")).unwrap();
        let disk = fs::metadata(&place).unwrap().dev();
        let progress = Progress::default();
        let all = count(&place, disk, &progress);
        assert_eq!((all.files, progress.files.load(Ordering::Relaxed)), (4, 4));
        let names: Vec<_> = all.entries.iter().map(|it| it.name.to_str().unwrap()).collect();
        assert_eq!(names[..2], ["a", "middle"]);
        assert!(all.bytes >= 400_000 && all.entries[0].bytes >= 300_000);
        assert_eq!(all.bytes, all.entries.iter().map(|it| it.bytes).sum::<u64>());
        progress.stop.store(true, Ordering::Relaxed);
        assert_eq!(count(&place, disk, &progress).files, 0);
        fs::remove_dir_all(place).unwrap();
    }
}
