//! Shows what is in an archive, and takes files out.

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::CString,
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ristux_programs::{
    describe,
    glob::{self, matches},
    path,
};

use crate::{
    Action, Existing, Item, Program, Result,
    create::{group_id, user_id},
    fatal,
    header::{Entry, Error, Kind, Reader},
};

/// The numbers of users or groups, so that nobody reads the list of them for each file.
pub type Ids = HashMap<Vec<u8>, Option<u32>>;

/// A name that was asked for.
struct Wanted {
    name: Vec<u8>,
    directory: PathBuf,
    is_found: bool,
}

/// What has to wait until everything is there.
#[derive(Default)]
struct Later {
    directories: Vec<(PathBuf, Entry)>,
    /// Links that lead out of the directory, which files could follow.
    links: Vec<(PathBuf, Entry)>,
}

fn time_of(seconds: i64) -> SystemTime {
    match u64::try_from(seconds) {
        Ok(seconds) => UNIX_EPOCH + Duration::from_secs(seconds),
        Err(_) => UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs()),
    }
}

fn text_of(path: &Path) -> CString {
    CString::new(path.as_os_str().as_bytes()).unwrap_or_default()
}

impl Program {
    pub fn read(&mut self, input: impl Read, items: &[Item], action: Action) -> Result {
        let mut directory = PathBuf::new();
        let mut wanted = Vec::new();
        for item in items {
            match item {
                Item::Directory(name) => {
                    directory.push(path(name));
                    if action == Action::Extract
                        && let Err(err) = fs::read_dir(&directory)
                    {
                        return Err(fatal(format!(
                            "{}: Cannot open: {}",
                            String::from_utf8_lossy(name),
                            describe(&err)
                        )));
                    }
                }
                Item::File(name) => {
                    let end = name.iter().rposition(|byte| *byte != b'/');
                    let name = name[..end.map_or(name.len(), |end| end + 1)].to_vec();
                    wanted.push(Wanted {
                        name,
                        directory: directory.clone(),
                        is_found: false,
                    });
                }
            }
        }
        let mut reader = Reader::new(input);
        reader.ignores_zeros = self.options.ignores_zeros;
        let mut has_started = self.options.first.is_none();
        let mut later = Later::default();
        let mut is_first = true;
        loop {
            let entry = match reader.next() {
                Ok(Some(entry)) => entry,
                Ok(None) if is_first && reader.place == 0 => {
                    let _ = io::stdout().flush();
                    eprintln!("tar: This does not look like a tar archive");
                    self.is_fine = false;
                    break;
                }
                Ok(None) => break,
                Err(Error::Read(err)) => {
                    return Err(fatal(format!("Cannot read: {}", describe(&err))));
                }
                Err(Error::Cut) => return Err(fatal("Unexpected EOF in archive")),
                Err(Error::Unknown(letter)) => {
                    return Err(fatal(format!("Unknown file type '{letter}'")));
                }
                Err(Error::Broken) => {
                    let _ = io::stdout().flush();
                    eprintln!(
                        "tar: {}",
                        if is_first {
                            "This does not look like a tar archive"
                        } else {
                            "Skipping to next header"
                        }
                    );
                    if is_first {
                        eprintln!("tar: Skipping to next header");
                    }
                    self.is_fine = false;
                    break;
                }
            };
            is_first = false;
            let mut data = Contents {
                reader: &mut reader,
                left: Some(entry.size),
            };
            has_started |= self.options.first.as_ref() == Some(&entry.name);
            let is_new = self.options.newer.is_none_or(|time| entry.time >= time);
            if has_started && is_new {
                self.entry(
                    entry,
                    &mut data,
                    &mut wanted,
                    &directory,
                    action,
                    &mut later,
                )?;
            }
            data.finish()?;
        }
        self.finish_later(later);
        // Whoever writes the archive into a pipe should be able to finish.
        let _ = io::copy(&mut reader.input, &mut io::sink());
        for name in wanted.iter().filter(|wanted| !wanted.is_found) {
            self.complain(&format!(
                "{}: Not found in archive",
                String::from_utf8_lossy(&name.name)
            ));
        }
        Ok(())
    }

    fn entry<R: Read>(
        &mut self,
        mut entry: Entry,
        data: &mut Contents<'_, R>,
        wanted: &mut [Wanted],
        directory: &Path,
        action: Action,
        later: &mut Later,
    ) -> Result {
        let mut directory = directory.to_path_buf();
        if !wanted.is_empty() {
            let has_patterns = self.options.has_patterns;
            let name = entry.name.strip_suffix(b"/").unwrap_or(&entry.name);
            let is_wanted = |wanted: &&mut Wanted| {
                // A directory stands for everything in it.
                let mut ends =
                    (0..=name.len()).filter(|end| *end == name.len() || name[*end] == b'/');
                ends.any(|end| match has_patterns {
                    true => matches(&wanted.name, &name[..end], glob::Options::default()),
                    false => name[..end] == wanted.name,
                })
            };
            let Some(found) = wanted.iter_mut().find(is_wanted) else {
                return Ok(());
            };
            found.is_found = true;
            directory.clone_from(&found.directory);
        }
        if self.is_excluded(&entry.name) {
            return Ok(());
        }
        if action == Action::List {
            self.show(&entry, self.options.verbose > 0);
            return Ok(());
        }
        let shown = entry.clone();
        if self.options.strip > 0 {
            let strip = |name: &[u8], count: usize| {
                let mut parts = name.split(|byte| *byte == b'/').skip(count).peekable();
                let rest: Vec<&[u8]> = parts.by_ref().collect();
                rest.join(&b'/')
            };
            entry.name = strip(&entry.name, self.options.strip);
            if entry.name.is_empty() {
                return Ok(());
            }
            if entry.kind == Kind::HardLink {
                entry.target = strip(&entry.target, self.options.strip);
            }
        }
        let is_unsafe = |name: &[u8]| name.split(|byte| *byte == b'/').any(|part| part == b"..");
        entry.name = self.safe_name(&entry.name, "member names");
        if is_unsafe(&shown.name) && !self.options.keeps_absolute {
            let name = String::from_utf8_lossy(&shown.name).into_owned();
            self.complain(&format!("{name}: Member name contains '..'"));
            return Ok(());
        }
        if entry.kind == Kind::HardLink {
            entry.target = self.safe_name(&entry.target, "hard link targets");
        }
        if let Some(top) = self.options.top.clone() {
            let has_top = entry
                .name
                .strip_prefix(top.as_slice())
                .is_some_and(|rest| rest.is_empty() || rest[0] == b'/');
            if !has_top {
                entry.name = [top, entry.name].join(&b'/');
            }
        }
        if action == Action::Compare {
            if self.options.verbose > 0 {
                self.show(&shown, self.options.verbose > 1);
            }
            return self.compare(&entry, &directory.join(path(&entry.name)), data);
        }
        if self.options.verbose > 0 {
            let shown = if self.options.shows_changed {
                entry.clone()
            } else {
                shown
            };
            self.show(&shown, self.options.verbose > 1);
        }
        if self.options.to_output {
            return data.copy(&mut io::stdout().lock());
        }
        let place = directory.join(path(&entry.name));
        let name = String::from_utf8_lossy(&entry.name).into_owned();
        match self.extract(&entry, &place, &directory, data, later) {
            Ok(()) => Ok(()),
            Err(Failure::Archive(message)) => Err(message),
            Err(Failure::File(what, err)) => {
                self.complain(&format!("{name}: {what}: {}", describe(&err)));
                Ok(())
            }
        }
    }

    fn extract<R: Read>(
        &mut self,
        entry: &Entry,
        place: &Path,
        directory: &Path,
        data: &mut Contents<'_, R>,
        later: &mut Later,
    ) -> std::result::Result<(), Failure> {
        let fail = |what: &'static str| move |err: io::Error| Failure::File(what.into(), err);
        // Mostly there is a directory, and nothing with this name in it.
        let new = match entry.kind {
            Kind::File => File::create_new(place).ok(),
            _ => None,
        };
        let old = match &new {
            Some(_) => None,
            None => fs::symlink_metadata(place).ok(),
        };
        if entry.kind == Kind::Directory {
            // A link to a directory may stay, if it does not come from this archive.
            let is_there = fs::metadata(place).is_ok_and(|meta| meta.is_dir());
            if !is_there {
                if old.is_some() {
                    fs::remove_file(place).map_err(fail("Cannot unlink"))?;
                }
                fs::create_dir_all(place).map_err(fail("Cannot mkdir"))?;
            }
            later.directories.push((place.to_path_buf(), entry.clone()));
            return Ok(());
        }
        if let Some(old) = &old {
            match self.options.existing {
                Existing::Complain => {
                    return Err(fail("Cannot open")(io::Error::from_raw_os_error(
                        libc::EEXIST,
                    )));
                }
                Existing::Skip => return Ok(()),
                Existing::KeepNewer if old.mtime() > entry.time => {
                    eprintln!("tar: Current {} is newer or same age", quote(&entry.name));
                    return Ok(());
                }
                _ => {}
            }
            let result = if old.is_dir() {
                fs::remove_dir(place)
            } else {
                fs::remove_file(place)
            };
            result.map_err(fail("Cannot open"))?;
        } else if new.is_none()
            && let Some(parent) = place.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(fail("Cannot open"))?;
        }
        match entry.kind {
            Kind::File => {
                let mut file = match new {
                    Some(file) => file,
                    None => File::create_new(place).map_err(fail("Cannot open"))?,
                };
                data.write(&mut file, "Cannot write")?;
                if !self.options.touches {
                    file.set_modified(time_of(entry.time))
                        .map_err(fail("Cannot utime"))?;
                }
            }
            Kind::HardLink => {
                let target = directory.join(path(&entry.target));
                let what = format!("Cannot hard link to {}", quote(&entry.target));
                return fs::hard_link(target, place).map_err(|err| Failure::File(what, err));
            }
            Kind::Symlink => {
                // Until everything is there, nothing else in the archive can go through it.
                let leads_out = entry.target.starts_with(b"/")
                    || entry
                        .target
                        .split(|byte| *byte == b'/')
                        .any(|part| part == b"..");
                if leads_out && !self.options.keeps_absolute {
                    File::create_new(place).map_err(fail("Cannot open"))?;
                    later.links.push((place.to_path_buf(), entry.clone()));
                    return Ok(());
                }
                self.link(entry, place)?;
                return Ok(());
            }
            Kind::Pipe | Kind::Character | Kind::Block => {
                let kind = match entry.kind {
                    Kind::Pipe => libc::S_IFIFO,
                    Kind::Character => libc::S_IFCHR,
                    _ => libc::S_IFBLK,
                };
                let device = libc::makedev(entry.device.0 as _, entry.device.1 as _);
                // SAFETY: The name ends with a zero byte.
                if unsafe { libc::mknod(text_of(place).as_ptr(), kind | 0o600, device) } != 0 {
                    let what = if entry.kind == Kind::Pipe {
                        "Cannot mkfifo"
                    } else {
                        "Cannot mknod"
                    };
                    return Err(fail(what)(io::Error::last_os_error()));
                }
            }
            Kind::Directory => {}
        }
        self.set_owner(entry, place)
            .map_err(fail("Cannot change ownership"))?;
        self.set_mode(entry, place)
            .map_err(fail("Cannot change mode"))
    }

    fn link(&self, entry: &Entry, place: &Path) -> std::result::Result<(), Failure> {
        let what = format!("Cannot create symlink to {}", quote(&entry.target));
        symlink(path(&entry.target), place).map_err(|err| Failure::File(what, err))?;
        let what = String::from("Cannot change ownership");
        self.set_owner(entry, place)
            .map_err(|err| Failure::File(what, err))?;
        if !self.options.touches {
            let time = libc::timespec {
                tv_sec: entry.time as _,
                tv_nsec: 0,
            };
            // SAFETY: The name ends with a zero byte, and there are two times.
            unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    text_of(place).as_ptr(),
                    [time, time].as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
        }
        Ok(())
    }

    fn set_owner(&self, entry: &Entry, place: &Path) -> io::Result<()> {
        if !self.options.keeps_owner {
            return Ok(());
        }
        // Names count more than numbers, which can mean somebody else here.
        let find = |known: &RefCell<Ids>, name: &[u8], id: u32, find: fn(&[u8]) -> Option<u32>| {
            if self.options.is_numeric || name.is_empty() {
                return id;
            }
            let mut known = known.borrow_mut();
            if let Some(found) = known.get(name) {
                return found.unwrap_or(id);
            }
            let found = find(name);
            known.insert(name.to_vec(), found);
            found.unwrap_or(id)
        };
        let user = find(&self.user_ids, &entry.user, entry.uid, user_id);
        let group = find(&self.group_ids, &entry.group, entry.gid, group_id);
        std::os::unix::fs::lchown(place, Some(user), Some(group))
    }

    /// Tells how a file is different from what the archive says.
    fn compare<R: Read>(
        &mut self,
        entry: &Entry,
        place: &Path,
        data: &mut Contents<'_, R>,
    ) -> Result {
        let name = String::from_utf8_lossy(&entry.name).into_owned();
        let meta = match fs::symlink_metadata(place) {
            Ok(meta) => meta,
            Err(err) => {
                let _ = io::stdout().flush();
                eprintln!("tar: {name}: Warning: Cannot stat: {}", describe(&err));
                self.differs = true;
                return Ok(());
            }
        };
        let mut found = Vec::new();
        let kind = meta.file_type();
        let is_same_kind = match entry.kind {
            Kind::File | Kind::HardLink => kind.is_file(),
            Kind::Directory => kind.is_dir(),
            Kind::Symlink => kind.is_symlink(),
            _ => !kind.is_file() && !kind.is_dir() && !kind.is_symlink(),
        };
        if !is_same_kind {
            found.push("File type differs");
        } else if entry.kind == Kind::Symlink {
            let target = fs::read_link(place).unwrap_or_default();
            if target != path(&entry.target) {
                found.push("Symlink differs");
            }
        } else {
            if meta.mode() & 0o7777 != entry.mode {
                found.push("Mode differs");
            }
            if meta.uid() != entry.uid {
                found.push("Uid differs");
            }
            if meta.gid() != entry.gid {
                found.push("Gid differs");
            }
            if entry.kind == Kind::File {
                if meta.mtime() != entry.time {
                    found.push("Mod time differs");
                }
                if meta.len() != entry.size {
                    found.push("Size differs");
                } else {
                    let mut stored = Vec::new();
                    data.copy(&mut stored)?;
                    if fs::read(place).is_ok_and(|here| here != stored) {
                        found.push("Contents differ");
                    }
                }
            }
        }
        for difference in found {
            println!("{name}: {difference}");
            self.differs = true;
        }
        Ok(())
    }

    fn set_mode(&self, entry: &Entry, place: &Path) -> io::Result<()> {
        let mode = match self.options.keeps_permissions {
            true => entry.mode,
            false => {
                // SAFETY: This only sets a number, and sets it back.
                let mask = unsafe {
                    let mask = libc::umask(0o77);
                    libc::umask(mask);
                    mask
                };
                entry.mode & 0o777 & !(mask as u32)
            }
        };
        fs::set_permissions(place, Permissions::from_mode(mode))
    }

    fn finish_later(&mut self, later: Later) {
        let complain = |program: &mut Self, entry: &Entry, what: &str, err: &io::Error| {
            let name = String::from_utf8_lossy(&entry.name).into_owned();
            program.complain(&format!("{name}: {what}: {}", describe(err)));
        };
        for (place, entry) in &later.links {
            let result =
                fs::remove_file(place).map_err(|err| Failure::File("Cannot unlink".into(), err));
            if let Err(Failure::File(what, err)) = result.and_then(|()| self.link(entry, place)) {
                complain(self, entry, &what, &err);
            }
        }
        // The times of directories change with what is put into them.
        for (place, entry) in later.directories.iter().rev() {
            let result = self
                .set_owner(entry, place)
                .and_then(|()| self.set_mode(entry, place))
                .and_then(|()| match self.options.touches {
                    true => Ok(()),
                    false => File::open(place)?.set_modified(time_of(entry.time)),
                });
            if let Err(err) = result {
                complain(self, entry, "Cannot change mode", &err);
            }
        }
    }
}

fn quote(name: &[u8]) -> String {
    format!("'{}'", String::from_utf8_lossy(name))
}

enum Failure {
    /// The archive cannot be read any further.
    Archive(String),
    /// Only this file is lost.
    File(String, io::Error),
}

/// What is left of the contents of a file in the archive.
struct Contents<'a, R> {
    reader: &'a mut Reader<R>,
    left: Option<u64>,
}

impl<R: Read> Contents<'_, R> {
    fn finish(&mut self) -> Result {
        match self.left.take() {
            Some(size) => self
                .reader
                .copy(size, &mut io::sink())
                .map_err(|err| message(&err)),
            None => Ok(()),
        }
    }

    fn copy(&mut self, out: &mut impl Write) -> Result {
        let size = self.left.take().unwrap_or(0);
        self.reader.copy(size, out).map_err(|err| message(&err))
    }

    /// Writes a file. If that fails, the rest is still read.
    fn write(&mut self, file: &mut File, what: &str) -> std::result::Result<(), Failure> {
        struct Target<'a>(&'a mut File, Option<io::Error>);
        impl Write for Target<'_> {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.1.is_none()
                    && let Err(err) = self.0.write_all(data)
                {
                    self.1 = Some(err);
                }
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut target = Target(file, None);
        let size = self.left.take().unwrap_or(0);
        self.reader
            .copy(size, &mut target)
            .map_err(|err| Failure::Archive(message(&err)))?;
        match target.1 {
            Some(err) => Err(Failure::File(what.into(), err)),
            None => Ok(()),
        }
    }
}

fn message(err: &Error) -> String {
    match err {
        Error::Read(err) => fatal(format!("Cannot read: {}", describe(err))),
        _ => fatal("Unexpected EOF in archive"),
    }
}
