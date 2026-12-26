//! `/etc/passwd`, `/etc/group`, and `/etc/shadow`, and how they are changed.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt, chown},
    },
    path::Path,
};

use ristux_programs::describe;

pub type Failure = (u8, String);

/// A file whose lines have fields with colons between them. Lines that make no sense stay as they
/// are.
pub struct Table {
    path: &'static str,
    pub lines: Vec<Vec<String>>,
    old: String,
}

impl Table {
    fn read(path: &'static str) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        // Other letters than those of Unicode would get lost.
        let old = String::from_utf8(bytes).map_err(|_| io::Error::other("it is not in UTF-8"))?;
        let lines = old.lines().filter(|it| !it.is_empty());
        let lines = lines
            .map(|it| it.split(':').map(str::to_owned).collect())
            .collect();
        Ok(Self { path, lines, old })
    }

    pub fn find(&self, name: &str) -> Option<&Vec<String>> {
        self.lines.iter().find(|it| it[0] == name && it.len() > 2)
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut Vec<String>> {
        self.lines
            .iter_mut()
            .find(|it| it[0] == name && it.len() > 2)
    }

    pub fn with_id(&self, id: u32) -> Option<&Vec<String>> {
        self.lines.iter().find(|it| id_of(it) == Some(id))
    }

    pub fn remove(&mut self, name: &str) {
        self.lines.retain(|it| it[0] != name);
    }

    fn text(&self) -> String {
        self.lines.iter().map(|it| it.join(":") + "\n").collect()
    }

    /// Puts a new file in the place of the old one, so that nobody ever sees half of it.
    fn save(&mut self, group: u32, mode: u32) -> io::Result<()> {
        let text = self.text();
        if text == self.old {
            return Ok(());
        }
        let new = format!("{}.new", self.path);
        match fs::remove_file(&new) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        let mut options = OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        chown(&new, Some(0), Some(group))?;
        file.write_all(text.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&new, self.path)?;
        self.old = text;
        Ok(())
    }
}

/// The third field of users and groups.
pub fn id_of(line: &[String]) -> Option<u32> {
    line.get(2)?.parse().ok()
}

pub struct Files {
    /// NAME:x:UID:GID:COMMENT:HOME:SHELL
    pub users: Table,
    /// NAME:x:GID:MEMBERS
    pub groups: Table,
    /// NAME:HASH:CHANGED:MIN:MAX:WARN:INACTIVE:EXPIRES:
    pub secrets: Table,
    /// Nobody else changes the files at the same time.
    _lock: Option<File>,
}

fn is_root() -> bool {
    // SAFETY: this only asks for a number.
    unsafe { libc::geteuid() == 0 }
}

impl Files {
    /// Reads the files to change them.
    pub fn open(program: &str) -> Result<Self, Failure> {
        if !is_root() {
            let hint = "cannot lock /etc/passwd; try again later.";
            return Err((1, format!("Permission denied.\n{program}: {hint}")));
        }
        let mut options = OpenOptions::new();
        let lock = options.write(true).create(true).truncate(false).mode(0o600);
        let lock = lock.open("/etc/.pwd.lock").and_then(|file| {
            // SAFETY: the number belongs to an open file.
            match unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } {
                0 => Ok(file),
                _ => Err(io::Error::last_os_error()),
            }
        });
        let lock =
            lock.map_err(|err| (1, format!("cannot lock /etc/passwd: {}", describe(&err))))?;
        let read =
            |path| Table::read(path).map_err(|err| (1, format!("{path}: {}", describe(&err))));
        Ok(Self {
            users: read("/etc/passwd")?,
            groups: read("/etc/group")?,
            secrets: read("/etc/shadow")?,
            _lock: Some(lock),
        })
    }

    pub fn save(&mut self) -> Result<(), Failure> {
        let shadow = self
            .groups
            .find("shadow")
            .and_then(|it| id_of(it))
            .unwrap_or(0);
        // Whoever is new gets a password last, and whoever goes loses it first. A user without a
        // line in `shadow` cannot log in.
        let secrets = self.secrets.save(shadow, 0o640);
        let groups = secrets.and_then(|()| self.groups.save(0, 0o644));
        let users = groups.and_then(|()| self.users.save(0, 0o644));
        users.map_err(|err| {
            (
                1,
                format!("failure while writing changes: {}", describe(&err)),
            )
        })
    }

    /// The number of a group that is given by its name or its number.
    pub fn group_id(&self, text: &str) -> Option<u32> {
        let line = self
            .groups
            .find(text)
            .or_else(|| self.groups.with_id(text.parse().ok()?));
        line.and_then(|it| id_of(it))
    }

    /// The name of a group that is given in one of both ways.
    pub fn group_name(&self, text: &str) -> Option<String> {
        let line = self
            .groups
            .find(text)
            .or_else(|| self.groups.with_id(text.parse().ok()?));
        line.map(|it| it[0].clone())
    }

    /// A free number: the next one for people, or the last free one for the system.
    pub fn free_id(&self, is_system: bool, wanted: Option<u32>, is_user: bool) -> Option<u32> {
        let has = |id| match is_user {
            true => self.users.with_id(id).is_some(),
            false => self.groups.with_id(id).is_some(),
        };
        if let Some(id) = wanted.filter(|it| !has(*it)) {
            return Some(id);
        }
        if is_system {
            return (100..1000).rev().find(|it| !has(*it));
        }
        let table = if is_user { &self.users } else { &self.groups };
        let people = 1000..60_000;
        let used = table
            .lines
            .iter()
            .filter_map(|it| id_of(it))
            .filter(|it| people.contains(it));
        let next = used.max().map_or(1000, |it| it + 1);
        Some(next)
            .filter(|it| people.contains(it))
            .or_else(|| people.clone().find(|it| !has(*it)))
    }

    pub fn members(line: &[String]) -> Vec<String> {
        let text = line.get(3).map_or("", String::as_str);
        text.split(',')
            .filter(|it| !it.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Puts a user into groups or takes them out, as `change` says for each group.
    pub fn change_groups(&mut self, user: &str, change: impl Fn(&str, bool) -> bool) {
        for line in self.groups.lines.iter_mut().filter(|it| it.len() > 3) {
            let mut members = Self::members(line);
            let is_member = members.iter().any(|it| it == user);
            match (is_member, change(&line[0], is_member)) {
                (true, false) => members.retain(|it| it != user),
                (false, true) => members.push(user.to_owned()),
                _ => continue,
            }
            line[3] = members.join(",");
        }
    }
}

/// Days since 1970.
pub fn today() -> i64 {
    ristux_programs::dates::now() / 86_400
}

/// A day that is given as a number, or as `2030-01-02`. -1 or nothing means none.
pub fn day(text: &str) -> Option<Option<i64>> {
    if text.is_empty() || text == "-1" {
        return Some(None);
    }
    if let Ok(day) = text.parse::<u32>() {
        return Some(Some(day.into()));
    }
    let mut parts = text.split('-').map(|it| it.parse::<i64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    let is_day =
        (1970..10_000).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day);
    if parts.next().is_some() || !is_day {
        return None;
    }
    // Years begin with March here, so that the odd day is the last one.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 1;
    Some(Some(days - 719_468))
}

/// Copies a directory for a new user, with everything in it.
pub fn copy(from: &Path, to: &Path, ids: (u32, u32)) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, &target)?;
            std::os::unix::fs::lchown(&target, Some(ids.0), Some(ids.1))?;
            continue;
        }
        if kind.is_dir() {
            fs::create_dir(&target)?;
            copy(&entry.path(), &target, ids)?;
            fs::set_permissions(&target, entry.metadata()?.permissions())?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        } else {
            continue;
        }
        chown(&target, Some(ids.0), Some(ids.1))?;
    }
    Ok(())
}

/// Gives everything that belonged to the old numbers to the new ones. Links are not followed.
pub fn give(path: &Path, old: (u32, u32), new: (u32, u32)) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let info = fs::symlink_metadata(path)?;
    let user = (info.uid() == old.0).then_some(new.0);
    let group = (info.gid() == old.1).then_some(new.1);
    if user.is_some() || group.is_some() {
        std::os::unix::fs::lchown(path, user, group)?;
        // This takes away the bits that lend rights.
        if !info.is_symlink() && info.mode() & 0o6000 != 0 {
            fs::set_permissions(path, info.permissions())?;
        }
    }
    if info.is_dir() {
        for entry in fs::read_dir(path)? {
            give(&entry?.path(), old, new)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days() {
        assert_eq!(day("1970-01-01"), Some(Some(0)));
        assert_eq!(day("2030-01-02"), Some(Some(21_916)));
        assert_eq!(day("2020-02-29"), Some(Some(18_321)));
        assert_eq!(day("18295"), Some(Some(18_295)));
        assert_eq!([day("-1"), day("")], [Some(None), Some(None)]);
        assert_eq!(
            [day("2030-13-01"), day("soon"), day("2030-1")],
            [None, None, None]
        );
    }
}
