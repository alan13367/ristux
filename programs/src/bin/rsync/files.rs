//! The list of files, which both sides have in the same order, and what is done with files.

use std::{
    cmp::Ordering,
    collections::HashMap,
    ffi::{CString, OsStr},
    fs::{self, Metadata},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

use ristux_programs::accounts::Account;

use crate::{
    options::Options,
    report,
    wire::{In, Out, wrong},
};

pub const FORMAT: u32 = libc::S_IFMT as u32;
pub const DIR: u32 = libc::S_IFDIR as u32;
pub const FILE: u32 = libc::S_IFREG as u32;
pub const LINK: u32 = libc::S_IFLNK as u32;
const BLOCK: u32 = libc::S_IFBLK as u32;
const CHARACTER: u32 = libc::S_IFCHR as u32;

/// What a program allows for new files.
pub fn mask() -> u32 {
    // SAFETY: These calls only change the mask of this process, and change it back.
    unsafe {
        let mask = libc::umask(0o22);
        libc::umask(mask);
        mask as u32
    }
}

#[derive(Clone, Debug, Default)]
pub struct Entry {
    /// In the tree. The tree itself is `.`.
    pub name: Vec<u8>,
    pub mode: u32,
    pub size: u64,
    pub time: i64,
    pub nanos: u32,
    pub user: u32,
    pub group: u32,
    pub device: (u32, u32),
    pub link: Vec<u8>,
    pub sum: Option<[u8; 16]>,
    /// Another name of the same file, as its place in the list. The first one names itself.
    pub first: Option<usize>,
    /// Whether it was named itself, and is not only in something.
    pub is_top: bool,
    /// Whether everything in this directory is in the list, too.
    pub has_content: bool,
    /// Whether it counts. Places in the list stay the same.
    pub is_active: bool,
    /// Where the tree of this file is, on the side of the sender.
    pub root: usize,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.mode & FORMAT == DIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & FORMAT == FILE
    }

    pub fn is_link(&self) -> bool {
        self.mode & FORMAT == LINK
    }

    pub fn is_device(&self) -> bool {
        [BLOCK, CHARACTER].contains(&(self.mode & FORMAT))
    }

    pub fn is_special(&self) -> bool {
        !(self.is_dir() || self.is_file() || self.is_link() || self.is_device())
    }

    /// The order of the list: in each directory, files come before directories.
    pub fn order(&self, other: &Self) -> Ordering {
        let (mut one, mut two) = (Parts::of(self), Parts::of(other));
        loop {
            match (one.next(), two.next()) {
                (None, None) => return Ordering::Equal,
                (None, _) => return Ordering::Less,
                (_, None) => return Ordering::Greater,
                (Some(first), Some(second)) => {
                    let order = first.1.cmp(&second.1).then_with(|| {
                        // A directory counts as if it had a slash at the end.
                        let end = |part: (&[u8], bool)| if part.1 { &b"/"[..] } else { b"" };
                        let one = first.0.iter().chain(end(first));
                        one.cmp(second.0.iter().chain(end(second)))
                    });
                    if order != Ordering::Equal {
                        return order;
                    }
                }
            }
        }
    }
}

/// The parts of a name, and whether each is a directory.
struct Parts<'a> {
    rest: Option<&'a [u8]>,
    is_dir: bool,
}

impl<'a> Parts<'a> {
    fn of(entry: &'a Entry) -> Self {
        Self {
            rest: Some(&entry.name),
            is_dir: entry.is_dir(),
        }
    }

    fn next(&mut self) -> Option<(&'a [u8], bool)> {
        let rest = self.rest?;
        if let Some(at) = rest.iter().position(|byte| *byte == b'/') {
            self.rest = Some(&rest[at + 1..]);
            return Some((&rest[..at], true));
        }
        self.rest = None;
        // The tree itself comes first.
        if rest == b"." && self.is_dir {
            return Some((b"", false));
        }
        Some((rest, self.is_dir))
    }
}

/// What is in a line of the list, besides the numbers that are the same as before.
mod mark {
    pub const TOP: u16 = 1;
    pub const SAME_MODE: u16 = 2;
    pub const MORE: u16 = 4;
    pub const SAME_USER: u16 = 8;
    pub const SAME_GROUP: u16 = 0x10;
    pub const SAME_START: u16 = 0x20;
    pub const LONG_NAME: u16 = 0x40;
    pub const SAME_TIME: u16 = 0x80;
    /// For devices, and for directories whose content is not there.
    pub const SAME_MAJOR: u16 = 0x100;
    pub const NO_CONTENT: u16 = 0x100;
    pub const HAS_NAMES: u16 = 0x200;
    pub const USER_NAME: u16 = 0x400;
    pub const GROUP_NAME: u16 = 0x800;
    pub const FIRST_NAME: u16 = 0x1000;
    pub const HAD_ERRORS: u16 = 0x1000;
    pub const NANOS: u16 = 0x2000;
}

const LONGEST_NAME: usize = 4096;

#[derive(Default)]
pub struct List {
    pub entries: Vec<Entry>,
    /// The names of users and groups at the other side.
    users: HashMap<u32, Vec<u8>>,
    groups: HashMap<u32, Vec<u8>>,
}

fn number(value: i32) -> io::Result<u32> {
    u32::try_from(value).map_err(|_| wrong("a negative number in the list of files"))
}

impl List {
    pub fn send(&self, out: &mut Out, options: &Options) -> io::Result<()> {
        let blank = Entry::default();
        let mut last = &blank;
        let mut major = 0;
        for (index, entry) in self.entries.iter().enumerate() {
            let mut marks = 0;
            if entry.is_dir() {
                if entry.is_top {
                    marks |= mark::TOP;
                }
                if !entry.has_content {
                    marks |= mark::NO_CONTENT;
                }
            }
            let sends_device = options.devices && entry.is_device();
            for (is_same, mark) in [
                (entry.mode == last.mode, mark::SAME_MODE),
                (!options.owner || entry.user == last.user, mark::SAME_USER),
                (
                    !options.group || entry.group == last.group,
                    mark::SAME_GROUP,
                ),
                (entry.time == last.time, mark::SAME_TIME),
                (sends_device && entry.device.0 == major, mark::SAME_MAJOR),
                (entry.nanos != 0, mark::NANOS),
                (entry.first.is_some(), mark::HAS_NAMES),
                (entry.first == Some(index), mark::FIRST_NAME),
            ] {
                if is_same {
                    marks |= mark;
                }
            }
            let same = entry.name.iter().zip(&last.name).take(255);
            let same = same.take_while(|(one, other)| one == other).count();
            let rest = &entry.name[same..];
            if same > 0 {
                marks |= mark::SAME_START;
            }
            if rest.len() > 255 {
                marks |= mark::LONG_NAME;
            }
            // Zero would be the end of the list.
            if marks == 0 && !entry.is_dir() {
                marks |= mark::TOP;
            }
            if marks & 0xff00 != 0 || marks == 0 {
                out.short(marks | mark::MORE)?;
            } else {
                out.byte(marks as u8)?;
            }
            if same > 0 {
                out.byte(same as u8)?;
            }
            match marks & mark::LONG_NAME {
                0 => out.byte(rest.len() as u8)?,
                _ => out.number(rest.len() as i32)?,
            }
            out.put(rest)?;
            if sends_device {
                major = entry.device.0;
            }
            if let Some(first) = entry.first.filter(|first| *first != index) {
                out.number(first as i32)?;
                last = entry;
                continue;
            }
            out.long(entry.size as i64, 3)?;
            if marks & mark::SAME_TIME == 0 {
                out.long(entry.time, 4)?;
            }
            if marks & mark::NANOS != 0 {
                out.number(entry.nanos as i32)?;
            }
            if marks & mark::SAME_MODE == 0 {
                out.int(entry.mode as i32)?;
            }
            if marks & mark::SAME_USER == 0 {
                out.number(entry.user as i32)?;
            }
            if marks & mark::SAME_GROUP == 0 {
                out.number(entry.group as i32)?;
            }
            if sends_device {
                if marks & mark::SAME_MAJOR == 0 {
                    out.number(entry.device.0 as i32)?;
                }
                out.number(entry.device.1 as i32)?;
            }
            if options.links && entry.is_link() {
                out.number(entry.link.len() as i32)?;
                out.put(&entry.link)?;
            }
            if options.checksum && entry.is_file() {
                out.put(&entry.sum.unwrap_or_default())?;
            }
            last = entry;
        }
        let errors = if options.ignore_errors {
            0
        } else {
            report::list_errors()
        };
        if errors != 0 {
            out.short(mark::MORE | mark::HAD_ERRORS)?;
            out.number(errors)?;
        } else {
            out.byte(0)?;
        }
        if !options.numeric_ids {
            self.send_names(out, options)?;
        }
        out.flush()
    }

    fn send_names(&self, out: &mut Out, options: &Options) -> io::Result<()> {
        let mut send = |mut ids: Vec<u32>, name: &dyn Fn(u32) -> Option<String>| {
            ids.sort_unstable();
            ids.dedup();
            for id in ids.into_iter().filter(|id| *id != 0) {
                if let Some(name) = name(id).filter(|name| name.len() < 256) {
                    out.number(id as i32)?;
                    out.byte(name.len() as u8)?;
                    out.put(name.as_bytes())?;
                }
            }
            out.number(0)
        };
        if options.owner {
            let ids = self.entries.iter().map(|entry| entry.user).collect();
            send(ids, &|id| Account::by_id(id).map(|account| account.name))?;
        }
        if options.group {
            let ids = self.entries.iter().map(|entry| entry.group).collect();
            send(ids, &group_name)?;
        }
        Ok(())
    }

    pub fn receive(input: &mut In, options: &Options) -> io::Result<Self> {
        let mut list = Self::default();
        let mut last = Entry::default();
        let mut major = 0;
        loop {
            let mut marks = u16::from(input.byte()?);
            if marks == 0 {
                break;
            }
            if marks & mark::MORE != 0 {
                marks |= u16::from(input.byte()?) << 8;
            }
            if marks == mark::MORE | mark::HAD_ERRORS {
                let errors = input.number()?;
                if !options.ignore_errors {
                    report::note(errors as u8 & (report::GENERAL | report::VANISHED));
                }
                break;
            }
            let has = |mark: u16| marks & mark != 0;
            let same = if has(mark::SAME_START) {
                input.byte()?.into()
            } else {
                0
            };
            let len = match has(mark::LONG_NAME) {
                true => number(input.number()?)? as usize,
                false => input.byte()?.into(),
            };
            if same > last.name.len() || same + len > LONGEST_NAME {
                return Err(wrong("a name in the list of files makes no sense"));
            }
            let mut name = last.name[..same].to_vec();
            name.extend(input.exact(len)?);
            check_name(&name)?;
            if has(mark::HAS_NAMES) && !has(mark::FIRST_NAME) {
                let first = number(input.number()?)? as usize;
                let known = list
                    .entries
                    .get(first)
                    .filter(|known| known.first == Some(first));
                let mut entry = known
                    .ok_or_else(|| wrong("a hard link to nothing"))?
                    .clone();
                entry.name = name;
                last = entry.clone();
                list.entries.push(entry);
                continue;
            }
            let mut entry = Entry {
                name,
                is_active: true,
                is_top: has(mark::TOP),
                size: input.long(3)? as u64,
                ..last.clone()
            };
            if entry.size > i64::MAX as u64 {
                return Err(wrong("a size in the list of files makes no sense"));
            }
            if !has(mark::SAME_TIME) {
                entry.time = input.long(4)?;
            }
            entry.nanos = if has(mark::NANOS) {
                number(input.number()?)?.min(999_999_999)
            } else {
                0
            };
            if !has(mark::SAME_MODE) {
                entry.mode = input.int()? as u32;
            }
            if options.owner && !has(mark::SAME_USER) {
                entry.user = input.number()? as u32;
                if has(mark::USER_NAME) {
                    let len = input.byte()?.into();
                    list.users.insert(entry.user, input.exact(len)?);
                }
            }
            if options.group && !has(mark::SAME_GROUP) {
                entry.group = input.number()? as u32;
                if has(mark::GROUP_NAME) {
                    let len = input.byte()?.into();
                    list.groups.insert(entry.group, input.exact(len)?);
                }
            }
            entry.device = (0, 0);
            if options.devices && entry.is_device() {
                if !has(mark::SAME_MAJOR) {
                    major = number(input.number()?)?;
                }
                entry.device = (major, number(input.number()?)?);
            }
            entry.link = Vec::new();
            if options.links && entry.is_link() {
                let len = number(input.number()?)? as usize;
                if len > LONGEST_NAME {
                    return Err(wrong("a link in the list of files is too long"));
                }
                entry.link = input.exact(len)?;
            }
            entry.sum = None;
            if options.checksum && entry.is_file() {
                entry.sum = input.exact(16)?.try_into().ok();
            }
            entry.has_content = entry.is_dir() && !has(mark::NO_CONTENT);
            entry.first = has(mark::FIRST_NAME).then_some(list.entries.len());
            last = entry.clone();
            list.entries.push(entry);
        }
        if !options.numeric_ids {
            for (is_on, names) in [
                (options.owner, &mut list.users),
                (options.group, &mut list.groups),
            ] {
                if !is_on {
                    continue;
                }
                loop {
                    let id = input.number()?;
                    if id == 0 {
                        break;
                    }
                    let len = input.byte()?.into();
                    names.insert(id as u32, input.exact(len)?);
                }
            }
        }
        Ok(list)
    }

    /// Puts the list into the order that both sides use, and says which entries count.
    pub fn sort(&mut self) {
        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        order.sort_by(|one, other| self.entries[*one].order(&self.entries[*other]));
        let mut places = vec![0; order.len()];
        for (place, old) in order.iter().enumerate() {
            places[*old] = place;
        }
        let mut old: Vec<Option<Entry>> = std::mem::take(&mut self.entries)
            .into_iter()
            .map(Some)
            .collect();
        self.entries = order
            .iter()
            .filter_map(|index| old[*index].take())
            .collect();
        // Of several names for a file, the first one in the new order gets the content.
        let mut leaders: HashMap<usize, usize> = HashMap::new();
        for place in 0..self.entries.len() {
            if let Some(first) = self.entries[place].first {
                let leader = *leaders.entry(places[first]).or_insert(place);
                self.entries[place].first = Some(leader);
            }
        }
    }

    /// Leaves out what is in the list twice. A directory counts more than a file.
    pub fn remove_doubles(&mut self) {
        let mut seen: HashMap<Vec<u8>, usize> = HashMap::new();
        for index in 0..self.entries.len() {
            let name = self.entries[index].name.clone();
            let Some(before) = seen.get(&name).copied() else {
                seen.insert(name, index);
                continue;
            };
            let keeps_new = self.entries[index].is_dir() && !self.entries[before].is_dir();
            let has_content = self.entries[index].has_content || self.entries[before].has_content;
            let (keep, drop) = if keeps_new {
                (index, before)
            } else {
                (before, index)
            };
            self.entries[drop].is_active = false;
            self.entries[keep].has_content = has_content && self.entries[keep].is_dir();
            seen.insert(name, keep);
        }
    }

    /// Whoever sends a list could try to write somewhere else through a link. So everything has to
    /// be in directories that are in the list as such.
    pub fn check_places(&mut self, options: &Options) -> io::Result<()> {
        let active = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.is_active);
        let places: HashMap<Vec<u8>, usize> = active
            .map(|(index, entry)| (entry.name.clone(), index))
            .collect();
        for name in places.keys() {
            for (at, _) in name.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
                let above = places
                    .get(&name[..at])
                    .map(|index| &mut self.entries[*index]);
                match above {
                    Some(entry) if entry.is_dir() => {}
                    // With whole paths, a link on the way becomes the directory that it led to.
                    Some(entry) if entry.is_link() && options.relative => {
                        entry.mode = DIR | 0o755;
                        entry.link = Vec::new();
                    }
                    None if options.relative => {}
                    _ => {
                        let name = report::name(name);
                        return Err(wrong(format!(
                            "\"{name}\" is not in a directory of the list"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Leaves out directories in which nothing is.
    pub fn prune(&mut self) {
        let mut needed: Vec<Vec<u8>> = Vec::new();
        for entry in self
            .entries
            .iter_mut()
            .rev()
            .filter(|entry| entry.is_active)
        {
            let is_needed = !entry.is_dir() || entry.name == b"." || needed.contains(&entry.name);
            if !is_needed {
                entry.is_active = false;
                continue;
            }
            if let Some(at) = entry.name.iter().rposition(|byte| *byte == b'/') {
                let above = entry.name[..at].to_vec();
                if !needed.contains(&above) {
                    needed.push(above);
                }
            }
            needed.retain(|name| *name != entry.name || !entry.is_dir());
        }
    }

    /// Finds the users and groups of this computer that have the same names, or those that the
    /// options say.
    pub fn use_own_ids(&mut self, options: &Options) {
        fn own(
            id: u32,
            names: &HashMap<u32, Vec<u8>>,
            map: &[(String, String)],
            find: impl Fn(&str) -> Option<u32>,
        ) -> u32 {
            let name = names
                .get(&id)
                .and_then(|name| std::str::from_utf8(name).ok());
            for (from, to) in map {
                let is_meant = match from.split_once('-') {
                    _ if from == "*" => true,
                    _ if from.is_empty() => name.is_none(),
                    Some((first, last)) if first.parse::<u32>().is_ok() => {
                        first.parse().is_ok_and(|first| id >= first)
                            && last.parse().is_ok_and(|last| id <= last)
                    }
                    _ if from.parse() == Ok(id) => true,
                    _ => name
                        .is_some_and(|name| crate::filter::fits(from.as_bytes(), name.as_bytes())),
                };
                if is_meant {
                    return find(to).or_else(|| to.parse().ok()).unwrap_or(id);
                }
            }
            name.and_then(find).unwrap_or(id)
        }
        let user = |name: &str| Account::by_name(name).map(|account| account.user);
        let mut users: HashMap<u32, u32> = HashMap::new();
        let mut groups: HashMap<u32, u32> = HashMap::new();
        for entry in &mut self.entries {
            let id = entry.user;
            entry.user = *users
                .entry(id)
                .or_insert_with(|| own(id, &self.users, &options.user_map, user));
            let id = entry.group;
            let find = ristux_programs::accounts::group;
            entry.group = *groups
                .entry(id)
                .or_insert_with(|| own(id, &self.groups, &options.group_map, find));
        }
    }
}

fn group_name(id: u32) -> Option<String> {
    let text = fs::read_to_string("/etc/group").ok()?;
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1)?.parse() == Ok(id)).then(|| name.to_owned())
    })
}

/// A name must stay in the tree.
fn check_name(name: &[u8]) -> io::Result<()> {
    let is_bad = |part: &[u8]| part.is_empty() || part == b"..";
    let mut parts = name.split(|byte| *byte == b'/');
    if name.contains(&0)
        || parts.any(is_bad)
        || name.len() > 1 && name.split(|byte| *byte == b'/').any(|part| part == b".")
    {
        return Err(wrong(format!(
            "the name \"{}\" is not allowed in the list of files",
            report::name(name)
        )));
    }
    Ok(())
}

/// Whether a link leads out of the tree in which it is.
pub fn is_unsafe(link: &[u8], name: &[u8]) -> bool {
    if link.is_empty() || link.starts_with(b"/") {
        return true;
    }
    let mut depth = name.iter().filter(|byte| **byte == b'/').count() as i64;
    let mut has_name = false;
    for part in link.split(|byte| *byte == b'/') {
        match part {
            b"" | b"." => {}
            // Going up after a name could lead anywhere, because that one can be a link.
            b".." if has_name => return true,
            b".." => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            _ => {
                has_name = true;
                depth += 1;
            }
        }
    }
    false
}

// What is done with files

pub fn path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    match (dir, name) {
        (_, b".") => dir.to_vec(),
        (b"" | b".", _) => name.to_vec(),
        (dir, name) if dir.ends_with(b"/") => [dir, name].concat(),
        _ => [dir, b"/", name].concat(),
    }
}

/// The directory of a path, and the name in it.
pub fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|byte| *byte == b'/') {
        Some(0) => (b"/", &path[1..]),
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (b".", path),
    }
}

fn c_path(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn result(value: libc::c_int) -> io::Result<()> {
    if value < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn set_time(file: &[u8], time: i64, nanos: u32) -> io::Result<()> {
    let file = c_path(file)?;
    let access = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_OMIT as _,
    };
    let change = libc::timespec {
        tv_sec: time as _,
        tv_nsec: nanos as _,
    };
    // SAFETY: The path ends with a zero byte, and there are two times.
    let done = unsafe {
        let times = [access, change];
        libc::utimensat(
            libc::AT_FDCWD,
            file.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    result(done)
}

pub fn set_owner(file: &[u8], user: Option<u32>, group: Option<u32>) -> io::Result<()> {
    std::os::unix::fs::lchown(path(file), user, group)
}

pub fn set_mode(file: &[u8], mode: u32) -> io::Result<()> {
    let file = c_path(file)?;
    // SAFETY: The path ends with a zero byte.
    result(unsafe { libc::chmod(file.as_ptr(), (mode & 0o7777) as _) })
}

pub fn make_node(file: &[u8], mode: u32, device: (u32, u32)) -> io::Result<()> {
    let file = c_path(file)?;
    #[cfg(target_os = "macos")]
    let device = libc::makedev(device.0 as _, device.1 as _);
    #[cfg(not(target_os = "macos"))]
    let device = libc::makedev(device.0, device.1);
    // SAFETY: The path ends with a zero byte.
    result(unsafe { libc::mknod(file.as_ptr(), mode as _, device) })
}

pub fn device_of(info: &Metadata) -> (u32, u32) {
    #[cfg(target_os = "macos")]
    return (
        libc::major(info.rdev() as _) as u32,
        libc::minor(info.rdev() as _) as u32,
    );
    #[cfg(not(target_os = "macos"))]
    (libc::major(info.rdev()), libc::minor(info.rdev()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn entry(name: &str) -> Entry {
        let is_dir = name.ends_with('/');
        Entry {
            name: name.trim_end_matches('/').into(),
            mode: if is_dir { DIR | 0o755 } else { FILE | 0o644 },
            is_active: true,
            has_content: is_dir,
            ..Entry::default()
        }
    }

    #[test]
    fn order() {
        let right = [
            "./", "a", "b.c", "z", "a.b/", "a.b/x", "a/", "a/b", "a/c/", "a/c/d", "ab/", "b/",
            "b/x",
        ];
        let mut list = List {
            entries: right.iter().rev().map(|name| entry(name)).collect(),
            ..List::default()
        };
        // `a` is both here, only to compare.
        list.sort();
        let names: Vec<_> = list
            .entries
            .iter()
            .map(|entry| {
                String::from_utf8_lossy(&entry.name).into_owned()
                    + if entry.is_dir() { "/" } else { "" }
            })
            .collect();
        assert_eq!(names, right);
        list.remove_doubles();
        assert!(!list.entries[1].is_active && list.entries[6].is_active);
    }

    #[test]
    fn lists_come_back() {
        let options = Options::parse(&["-aHc".into(), "x".into()]).unwrap();
        let mut entries = vec![
            entry("./"),
            entry("a"),
            entry("dir/"),
            entry("dir/b"),
            entry("dir/c"),
            entry(&"n".repeat(300)),
            entry("l"),
            entry("dev"),
        ];
        (entries[1].size, entries[1].time, entries[1].nanos) = (1 << 40, -5, 7);
        (entries[3].first, entries[4].first) = (Some(3), Some(3));
        (entries[3].user, entries[3].sum) = (1000, Some([9; 16]));
        (entries[4].user, entries[4].sum) = (1000, Some([9; 16]));
        (entries[6].mode, entries[6].link) = (LINK | 0o777, b"dir/b".to_vec());
        (entries[7].mode, entries[7].device) = (CHARACTER | 0o600, (5, 300));
        entries[2].is_top = true;
        for index in [1, 5] {
            entries[index].sum = Some([1; 16]);
        }
        let list = List {
            entries,
            ..List::default()
        };
        let (one, other) = UnixStream::pair().unwrap();
        list.send(&mut Out::new(one), &options).unwrap();
        let found = List::receive(&mut In::new(other.into()), &options).unwrap();
        assert_eq!(found.entries.len(), list.entries.len());
        for (one, other) in list.entries.iter().zip(&found.entries) {
            let mut other = other.clone();
            other.is_top = one.is_top;
            assert_eq!(format!("{one:?}"), format!("{other:?}"));
        }
    }

    #[test]
    fn names_and_links_stay_in_the_tree() {
        for name in ["/etc/x", "../x", "a/../b", "a//b", "", "a/./b", "a\0"] {
            assert!(check_name(name.as_bytes()).is_err(), "{name}");
        }
        for (link, name, wanted) in [
            ("a", "l", false),
            ("../a", "l", true),
            ("../a", "d/l", false),
            ("../../a", "d/l", true),
            ("/a", "l", true),
            ("a/../../b", "d/l", true),
            ("", "l", true),
        ] {
            assert_eq!(
                is_unsafe(link.as_bytes(), name.as_bytes()),
                wanted,
                "{link}"
            );
        }
        let list = |names: &[&str]| List {
            entries: names.iter().map(|name| entry(name)).collect(),
            ..List::default()
        };
        let options = Options::default();
        assert!(list(&["./", "a/", "a/b"]).check_places(&options).is_ok());
        assert!(list(&["a", "a/b"]).check_places(&options).is_err());
        assert!(list(&["c/b"]).check_places(&options).is_err());
    }

    #[test]
    fn empty_directories_go() {
        let names = ["./", "x", "a/", "a/b/", "c/", "c/d/", "c/d/e", "f/"];
        let mut list = List {
            entries: names.iter().map(|name| entry(name)).collect(),
            ..List::default()
        };
        list.prune();
        let left: Vec<_> = list
            .entries
            .iter()
            .filter(|it| it.is_active)
            .map(|it| String::from_utf8_lossy(&it.name).into_owned())
            .collect();
        assert_eq!(left, [".", "x", "c", "c/d", "c/d/e"]);
    }
}
