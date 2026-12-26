//! The side that gets the files. One thread compares the list with what is here, removes and makes
//! things, and asks for contents. The other one writes the contents that come.

mod compare;
mod write;

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, Metadata},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

use crate::{
    Session,
    files::{
        DIR, Entry, FORMAT, LINK, List, device_of, is_unsafe, join, make_node, path, set_mode,
        set_owner, set_time, split,
    },
    filter::{Filter, Side},
    log::{Progress, add, deleted, item, log},
    options::{Basis, Delete, Options},
    report,
    sender::{Item, OWN_FILE, sum_of, write_deletions},
    sums::{Md5, Rolling, Shape},
    tokens::{Reader, Token},
    wire::{DONE, In, SharedOut, locked, tag, wrong},
};

const PARTIAL_FILE: u8 = 0x81;

/// What the thread that writes tells the other one.
enum News {
    /// The file did not come right. It has to come again.
    Again(usize),
    /// A part is over.
    Part,
}

/// What was asked for a file.
struct Asked {
    basis: Option<Vec<u8>>,
    kind: u8,
}

/// The file that is written now, for the case that somebody ends this program.
struct Open {
    temporary: Vec<u8>,
    /// Where it stays if it is not finished.
    keep: Option<Vec<u8>>,
}

static OPEN: Mutex<Option<Open>> = Mutex::new(None);

/// Keeps or removes a file that is not finished.
pub fn give_up() {
    if let Some(open) = locked(&OPEN).take() {
        let is_kept = open.keep.is_some_and(|keep| {
            let has_dir = fs::create_dir_all(path(split(&keep).0)).is_ok();
            has_dir && fs::rename(path(&open.temporary), path(&keep)).is_ok()
        });
        if !is_kept {
            let _ = fs::remove_file(path(&open.temporary));
        }
    }
}

struct Receiver<'a> {
    options: &'a Options,
    list: &'a List,
    session: &'a Session,
    out: SharedOut,
    /// The directory for all of it, or the path of the only file.
    dest: Vec<u8>,
    is_single: bool,
    /// Whether the directory was only made now.
    is_new: bool,
    whole_file: bool,
    is_root: bool,
    groups: Vec<u32>,
    mask: u32,
    asked: Mutex<HashMap<usize, Asked>>,
    /// Files that get their names at the end.
    delayed: Mutex<Vec<(usize, Vec<u8>)>>,
    skipped_deletions: AtomicU64,
}

fn status(file: &[u8]) -> Option<Metadata> {
    fs::symlink_metadata(path(file)).ok()
}

/// A name that nothing has, in the same directory or in the one for temporary files.
fn temporary(dir: &[u8], name: &[u8]) -> Vec<u8> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    const LETTERS: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let mut number =
        time.map_or(0, |time| time.as_nanos() as u64) ^ u64::from(std::process::id()) << 40;
    number = number
        .wrapping_add(COUNT.fetch_add(1, Ordering::Relaxed))
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let end: Vec<u8> = (0..6)
        .map(|step| LETTERS[(number >> (8 + step * 8)) as usize % 62])
        .collect();
    let name = &name[..name.len().min(240)];
    join(dir, &[b".", name, b".", &end[..]].concat())
}

/// Moves a file, also to another volume.
fn move_file(from: &[u8], to: &[u8]) -> io::Result<()> {
    match fs::rename(path(from), path(to)) {
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            let info = fs::symlink_metadata(path(from))?;
            let (dir, name) = split(to);
            let near = temporary(dir, name);
            let result =
                copy_file(from, &near, &info).and_then(|()| fs::rename(path(&near), path(to)));
            if result.is_err() {
                let _ = fs::remove_file(path(&near));
            }
            result?;
            fs::remove_file(path(from))
        }
        result => result,
    }
}

/// Copies a file with everything that belongs to it, as far as this user can.
fn copy_file(from: &[u8], to: &[u8], info: &Metadata) -> io::Result<()> {
    if info.file_type().is_symlink() {
        return std::os::unix::fs::symlink(fs::read_link(path(from))?, path(to));
    }
    let mut source = File::open(path(from))?;
    let mut target = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path(to))?;
    io::copy(&mut source, &mut target)?;
    let _ = set_owner(to, Some(info.uid()), Some(info.gid()));
    set_mode(to, info.mode())?;
    set_time(to, info.mtime(), info.mtime_nsec() as u32)
}

impl Receiver<'_> {
    fn path(&self, index: usize) -> Vec<u8> {
        match self.is_single {
            true => self.dest.clone(),
            false => match join(&self.dest, &self.list.entries[index].name) {
                file if file.is_empty() => b".".to_vec(),
                file => file,
            },
        }
    }

    /// A path of an option, which is seen from the directory for everything.
    fn beside(&self, file: &[u8]) -> Vec<u8> {
        match file.starts_with(b"/") {
            true => file.to_vec(),
            false if self.is_single => join(split(&self.dest).0, file),
            false => join(&self.dest, file),
        }
    }

    fn is_same_time(&self, info: &Metadata, entry: &Entry) -> bool {
        match self.options.modify_window {
            0 => info.mtime() == entry.time,
            window @ 1.. => info.mtime().abs_diff(entry.time) <= window as u64,
            _ => (info.mtime(), info.mtime_nsec() as u32) == (entry.time, entry.nanos),
        }
    }

    fn keeps_time(&self, entry: &Entry) -> bool {
        self.options.times
            && !(entry.is_dir() && self.options.omit_dir_times)
            && !(entry.is_link() && self.options.omit_link_times)
    }

    fn sets_group(&self, entry: &Entry) -> bool {
        self.options.group && (self.is_root || self.groups.contains(&entry.group))
    }

    /// The permissions that a file gets.
    fn mode(&self, entry: &Entry, old: Option<&Metadata>) -> u32 {
        if self.options.perms {
            return entry.mode;
        }
        let Some(old) = old else {
            return entry.mode & (FORMAT | 0o777 & !self.mask);
        };
        let mut mode = entry.mode & FORMAT | old.mode() & 0o7777;
        if self.options.executability && entry.is_file() {
            if entry.mode & 0o111 == 0 {
                mode &= !0o111;
            } else if old.mode() & 0o111 == 0 {
                mode |= (mode & 0o444) >> 2;
            }
        }
        mode
    }

    /// What is different from the list, as the letters of `-i` say it.
    fn differences(&self, entry: &Entry, old: Option<&Metadata>, flags: u16) -> u16 {
        let Some(old) = old else {
            return flags | item::NEW;
        };
        let mode = old.mode();
        let is_time = match self.keeps_time(entry) {
            true => !self.is_same_time(old, entry),
            false => flags & (item::TRANSFER | item::LOCAL) != 0 && flags & item::HAS_NAME == 0,
        };
        let is_mode = match () {
            () if entry.is_link() => false,
            () if self.options.perms => (mode ^ entry.mode) & 0o7777 != 0,
            () => self.options.executability && (mode & 0o111 == 0) != (entry.mode & 0o111 == 0),
        };
        let parts = [
            (entry.is_file() && old.len() != entry.size, item::SIZE),
            (is_time, item::TIME),
            (is_mode, item::PERMS),
            (
                self.options.owner && self.is_root && old.uid() != entry.user,
                item::OWNER,
            ),
            (
                self.sets_group(entry) && old.gid() != entry.group,
                item::GROUP,
            ),
        ];
        parts
            .iter()
            .filter(|(is_so, _)| *is_so)
            .fold(flags, |flags, (_, flag)| flags | flag)
    }

    /// Tells the other side what happens with a file, if it is worth it.
    fn note(
        &self,
        index: usize,
        old: Option<&Metadata>,
        flags: u16,
        name: Option<Vec<u8>>,
    ) -> io::Result<()> {
        let flags = self.differences(&self.list.entries[index], old, flags);
        let has_name = name.as_ref().is_some_and(|name| !name.is_empty());
        if flags & !item::DETAILS == 0 && !has_name && !log().shows_all() {
            return Ok(());
        }
        let item = Item {
            index,
            flags,
            basis: OWN_FILE,
            name,
        };
        item.write(&mut locked(&self.out))
    }

    /// Gives a file the owner, time, and permissions of the list.
    fn dress(&self, file: &[u8], entry: &Entry, mode: u32, is_new: bool) {
        if self.options.is_dry {
            return;
        }
        let Some(info) = status(file) else {
            return;
        };
        let user =
            (self.options.owner && self.is_root && info.uid() != entry.user).then_some(entry.user);
        let group = (self.sets_group(entry) && info.gid() != entry.group).then_some(entry.group);
        if (user.is_some() || group.is_some())
            && let Err(err) = set_owner(file, user, group)
        {
            report::failed("chown", file, &err);
        }
        // Whatever is in a directory changes its time, so that comes at the end.
        if self.keeps_time(entry) && !entry.is_dir() && (is_new || !self.is_same_time(&info, entry))
        {
            self.put_time(file, entry);
        }
        if !entry.is_link() {
            let now = if user.is_some() || group.is_some() {
                status(file)
            } else {
                Some(info)
            };
            if now.is_none_or(|now| (now.mode() ^ mode) & 0o7777 != 0)
                && let Err(err) = set_mode(file, mode)
            {
                report::failed("failed to set permissions on", file, &err);
            }
        }
    }

    fn put_time(&self, file: &[u8], entry: &Entry) {
        if let Err(err) = set_time(file, entry.time, entry.nanos) {
            report::failed("failed to set times on", file, &err);
        }
    }

    /// Where the old file goes with `--backup`.
    fn backup_path(&self, file: &[u8]) -> Option<Vec<u8>> {
        if !self.options.backup {
            return None;
        }
        let suffix = self.options.suffix.as_deref().unwrap_or_default();
        let start = [&self.dest[..], b"/"].concat();
        let inside = match self.is_single {
            true => split(file).1,
            false => file.strip_prefix(&start[..]).unwrap_or(file),
        };
        Some(match &self.options.backup_dir {
            Some(dir) => [&join(&self.beside(dir), inside), suffix].concat(),
            None => [file, suffix].concat(),
        })
    }

    /// Moves an old file out of the way, or copies it. Says whether it is there no longer.
    fn back_up(&self, file: &[u8], keeps: bool) -> bool {
        let Some(backup) = self.backup_path(file) else {
            return false;
        };
        let Some(info) = status(file).filter(|info| !info.is_dir()) else {
            return false;
        };
        let _ = fs::create_dir_all(path(split(&backup).0));
        if status(&backup).is_some_and(|info| info.is_dir()) {
            let _ = fs::remove_dir_all(path(&backup));
        }
        let result = if keeps {
            let _ = fs::remove_file(path(&backup));
            copy_file(file, &backup, &info)
        } else {
            move_file(file, &backup)
        };
        if let Err(err) = &result {
            report::failed("backup", file, err);
        }
        result.is_ok() && !keeps
    }

    /// Nothing changes. With `-vv`, people want to know it.
    fn say_same(&self, index: usize, old: &Metadata, flags: u16) -> io::Result<()> {
        let entry = &self.list.entries[index];
        let is_same = self.differences(entry, Some(old), flags) & !item::DETAILS == 0;
        if is_same && self.options.verbose > 1 && !log().has_marks() {
            report::info([&report::shown(&entry.name)[..], b" is uptodate\n"].concat());
        }
        let name = (flags & item::HAS_NAME != 0).then(Vec::new);
        self.note(index, Some(old), flags, name)
    }

    fn say_done(&self, index: usize) -> io::Result<()> {
        if self.options.remove_source && !self.options.is_dry {
            return locked(&self.out).message(tag::SUCCESS, &(index as i32).to_le_bytes());
        }
        Ok(())
    }

    fn partial_path(&self, file: &[u8]) -> Option<Vec<u8>> {
        let dir = self.options.partial_dir.as_ref()?;
        let (above, name) = split(file);
        let dir = if dir.starts_with(b"/") {
            dir.clone()
        } else {
            join(above, dir)
        };
        Some(join(&dir, name))
    }
}

/// Finds out whether the files go into a directory, or whether there is one with another name.
/// Gives whether it is only one file, and whether the directory is new.
fn enter(options: &Options, dest: &mut Vec<u8>, list: &List) -> Result<(bool, bool), (u8, String)> {
    let count = list.entries.len();
    let ends_open = dest.ends_with(b"/");
    let info = match fs::metadata(path(dest)) {
        Ok(info) if info.is_dir() => return Ok((false, false)),
        Ok(info) => Some(info),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            let name = report::name(dest);
            return Err((
                3,
                format!(
                    "ERROR: cannot stat destination \"{name}\": {}",
                    report::described(&err)
                ),
            ));
        }
    };
    if info.is_some() {
        if count > 1 {
            return Err((
                3,
                "ERROR: destination must be a directory when copying more than 1 file".into(),
            ));
        }
        if list.entries.first().is_some_and(Entry::is_dir) {
            return Err((
                3,
                "ERROR: cannot overwrite non-directory with a directory".into(),
            ));
        }
        return Ok((true, false));
    }
    let above = if ends_open { &b"."[..] } else { split(dest).0 };
    if count == 1
        && !options.mkpath
        && let Err(err) = fs::metadata(path(above))
    {
        let text = format!(
            "change_dir \"{}\" failed: {}",
            report::whole(above),
            report::described(&err)
        );
        return Err((3, text));
    }
    if options.mkpath && !options.is_dry {
        let above = if ends_open { &dest[..] } else { split(dest).0 };
        let _ = fs::create_dir_all(path(above));
    }
    if count < 2 && !ends_open {
        return Ok((true, false));
    }
    while dest.len() > 1 && dest.ends_with(b"/") {
        dest.pop();
    }
    if !options.is_dry
        && let Err(err) = fs::create_dir(path(dest))
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err((
            11,
            format!(
                "mkdir \"{}\" failed: {}",
                report::name(dest),
                report::described(&err)
            ),
        ));
    }
    if options.verbose > 0 || options.progress || options.itemize > 0 || options.format.is_some() {
        report::info(format!("created directory {}\n", report::name(dest)));
    }
    Ok((false, true))
}

fn own_groups() -> Vec<u32> {
    let mut groups = vec![0 as libc::gid_t; 1024];
    // SAFETY: There is room for as many as the call is told.
    let count = unsafe { libc::getgroups(groups.len() as _, groups.as_mut_ptr()) };
    groups.truncate(count.max(0) as usize);
    // SAFETY: This only asks for a number.
    groups.push(unsafe { libc::getegid() });
    groups
}

/// Gets the files into `dest`.
pub fn run(
    session: &Session,
    mut input: In,
    options: &Options,
    dest: Option<Vec<u8>>,
) -> Result<(), crate::Failure> {
    let before = input.count;
    let mut list = List::receive(&mut input, options)?;
    list.use_own_ids(options);
    if !session.is_server && !session.is_local {
        for entry in list
            .entries
            .iter_mut()
            .filter(|entry| entry.mode & FORMAT != LINK && entry.mode != 0)
        {
            entry.mode = options
                .chmod
                .iter()
                .fold(entry.mode, |mode, change| change.apply(mode));
        }
    }
    list.sort();
    list.remove_doubles();
    list.check_places(options)?;
    if options.prune_empty {
        list.prune();
    }
    add(&log().stats.list_size, input.count - before);
    log().count(&list.entries);
    // The one that was started by the other side always answers.
    if list.entries.is_empty() && !session.is_server {
        return Ok(());
    }
    if options.list_only {
        for entry in list.entries.iter().filter(|entry| entry.is_active) {
            report::info(crate::log::listed(entry, options.human));
        }
    }
    let mut dest = dest
        .filter(|dest| !dest.is_empty())
        .unwrap_or_else(|| b".".to_vec());
    let (is_single, is_new) = match options.list_only {
        true => (false, false),
        false => enter(options, &mut dest, &list)
            .map_err(|(code, text)| crate::Failure::new(code, text))?,
    };
    let base = Receiver {
        options,
        list: &list,
        session,
        out: session.out.clone(),
        dest,
        is_single,
        is_new,
        whole_file: options
            .whole_file
            .unwrap_or(session.is_local && !options.append),
        // SAFETY: This only asks for a number.
        is_root: unsafe { libc::geteuid() } == 0,
        groups: own_groups(),
        mask: crate::files::mask(),
        asked: Mutex::new(HashMap::new()),
        delayed: Mutex::new(Vec::new()),
        skipped_deletions: AtomicU64::new(0),
    };
    let (sender, news) = mpsc::channel();
    thread::scope(|scope| {
        let writing = scope.spawn(|| {
            let sender = sender;
            let mut writer = write::Writer {
                base: &base,
                reader: Reader::new(options),
                part: 0,
            };
            let result = writer.run(&mut input, &sender);
            (result, input)
        });
        let mut generator = compare::Generator {
            base: &base,
            filter: Filter::new(Rc::new(options.rules.clone()), Side::Receiver),
            names: list
                .entries
                .iter()
                .filter(|entry| entry.is_active)
                .map(|entry| &entry.name[..])
                .collect(),
            skipped: None,
            opened: Vec::new(),
            is_warned: false,
        };
        let result = generator.run(&news);
        let (written, input) = writing
            .join()
            .map_err(|_| io::Error::other("a thread stopped"))?;
        log().stats.received.store(input.count, Ordering::Relaxed);
        // The first reason is the one of the thread that hears from the other side.
        written.and(result).map_err(crate::Failure::from)
    })
}
