//! Copying, moving, and deleting files, in a thread of its own.

use ristux_language::tr;
use std::{
    ffi::{OsStr, OsString},
    fmt::Write as _,
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, symlink},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::status::Time;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Work {
    Copy,
    Move,
    /// Into the trash of the user.
    Throw,
    /// For ever.
    Delete,
}

/// What goes wrong, and with which file.
pub type Problem = (PathBuf, io::Error);

/// A name that nothing in the directory has yet, such as `name (2).txt`.
pub fn free_name(directory: &Path, name: &OsStr) -> PathBuf {
    let path = directory.join(name);
    if fs::symlink_metadata(&path).is_err() {
        return path;
    }
    let bytes = name.as_bytes();
    // A point at the start is not the start of an ending.
    let point = bytes.iter().rposition(|byte| *byte == b'.');
    let end = point.filter(|at| *at > 0).unwrap_or(bytes.len());
    let paths = (2..).map(|number| {
        let mut name = OsString::from(OsStr::from_bytes(&bytes[..end]));
        name.push(format!(" ({number})"));
        name.push(OsStr::from_bytes(&bytes[end..]));
        directory.join(name)
    });
    let is_free = |path: &PathBuf| fs::symlink_metadata(path).is_err();
    paths.into_iter().find(is_free).unwrap_or(path)
}

/// How many bytes there are to copy.
pub fn size(path: &Path) -> u64 {
    let Ok(about) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !about.is_dir() {
        return about.len();
    }
    let entries = fs::read_dir(path).into_iter().flatten().flatten();
    entries.map(|entry| size(&entry.path())).sum()
}

/// Copies a file or a directory with all that is in it, to a path that is free. Hears of every
/// part that is done.
pub fn copy(
    from: &Path,
    to: &Path,
    stop: &AtomicBool,
    done: &mut dyn FnMut(u64),
) -> Result<(), Problem> {
    let problem = |error| (from.to_path_buf(), error);
    if stop.load(Ordering::Relaxed) {
        return Err(problem(io::ErrorKind::Interrupted.into()));
    }
    let about = fs::symlink_metadata(from).map_err(problem)?;
    let kind = about.file_type();
    if kind.is_symlink() {
        let target = fs::read_link(from).map_err(problem)?;
        return symlink(target, to).map_err(|error| (to.into(), error));
    }
    if kind.is_dir() {
        fs::create_dir(to).map_err(|error| (to.into(), error))?;
        for entry in fs::read_dir(from).map_err(problem)? {
            let entry = entry.map_err(problem)?;
            copy(&entry.path(), &to.join(entry.file_name()), stop, done)?;
        }
        // Not before, because it may not be allowed to write into it.
        let _ = fs::set_permissions(to, about.permissions());
        return Ok(());
    }
    if !kind.is_file() {
        return Err(problem(io::Error::other(tr!("this is not a usual file"))));
    }
    copy_content(from, to, stop, done)?;
    fs::set_permissions(to, about.permissions()).map_err(|error| (to.into(), error))
}

fn copy_content(
    from: &Path,
    to: &Path,
    stop: &AtomicBool,
    done: &mut dyn FnMut(u64),
) -> Result<(), Problem> {
    use std::io::{Read, Write};
    let read = |error| (from.to_path_buf(), error);
    let write = |error| (to.to_path_buf(), error);
    let mut source = fs::File::open(from).map_err(read)?;
    let mut target = fs::File::create_new(to).map_err(write)?;
    let mut bytes = vec![0; 256 * 1024];
    loop {
        if stop.load(Ordering::Relaxed) {
            // A half of a file helps nobody.
            let _ = fs::remove_file(to);
            return Err(read(io::ErrorKind::Interrupted.into()));
        }
        let len = source.read(&mut bytes).map_err(read)?;
        if len == 0 {
            return Ok(());
        }
        if let Err(error) = target.write_all(&bytes[..len]) {
            let _ = fs::remove_file(to);
            return Err(write(error));
        }
        done(len as u64);
    }
}

pub fn delete(path: &Path) -> Result<(), Problem> {
    let problem = |error| (path.to_path_buf(), error);
    let about = fs::symlink_metadata(path).map_err(problem)?;
    let result = match about.is_dir() {
        true => fs::remove_dir_all(path),
        false => fs::remove_file(path),
    };
    result.map_err(problem)
}

/// Gives a file another path, also on another disk.
pub fn move_to(
    from: &Path,
    to: &Path,
    stop: &AtomicBool,
    done: &mut dyn FnMut(u64),
) -> Result<(), Problem> {
    match fs::rename(from, to) {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            copy(from, to, stop, done)?;
            delete(from)
        }
        result => result.map_err(|error| (from.into(), error)),
    }
}

/// Where the trash of the user is, as all desktops have it.
pub fn trash() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let data = set("XDG_DATA_HOME").map(PathBuf::from);
    let data = data.or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/share")))?;
    Some(data.join("Trash"))
}

/// Puts something into a trash, with a note about where it was.
pub fn throw(path: &Path, trash: &Path, time: &Time) -> Result<(), Problem> {
    let problem = |error| (path.to_path_buf(), error);
    let (files, notes) = (trash.join("files"), trash.join("info"));
    fs::create_dir_all(&files).map_err(problem)?;
    fs::create_dir_all(&notes).map_err(problem)?;
    let name = path
        .file_name()
        .ok_or_else(|| problem(io::ErrorKind::InvalidInput.into()))?;
    let target = free_name(&files, name);
    let mut note = target.file_name().unwrap_or(name).to_os_string();
    note.push(".trashinfo");
    let note = notes.join(note);
    let mut place = String::new();
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'/' | b'-' | b'_' | b'.' | b'~' => place.push(char::from(*byte)),
            _ if byte.is_ascii_alphanumeric() => place.push(char::from(*byte)),
            _ => _ = write!(place, "%{byte:02X}"),
        }
    }
    let text = format!(
        "[Trash Info]\nPath={place}\nDeletionDate={:04}-{:02}-{:02}T{:02}:{:02}:{:02}\n",
        time.year,
        time.month + 1,
        time.day,
        time.hour,
        time.minute,
        time.second
    );
    fs::write(&note, text).map_err(problem)?;
    let never = AtomicBool::new(false);
    let result = move_to(path, &target, &never, &mut |_| {});
    if result.is_err() {
        let _ = fs::remove_file(note);
    }
    result
}

/// A directory cannot go into itself.
pub fn is_within(path: &Path, directory: &Path) -> bool {
    let number = |path: &Path| fs::metadata(path).ok().map(|it| (it.dev(), it.ino()));
    let wanted = number(directory);
    wanted.is_some() && path.ancestors().any(|it| number(it) == wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Place(PathBuf);

    impl Place {
        fn new(name: &str) -> Self {
            let name = format!("ristux-work-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn names_stay_free() {
        let place = Place::new("names");
        let free = |name: &str| {
            let path = free_name(&place.0, OsStr::new(name));
            path.file_name().unwrap().to_str().unwrap().to_string()
        };
        assert_eq!(free("a.txt"), "a.txt");
        for name in ["a.txt", "a (2).txt", ".rc", "plain"] {
            fs::write(place.0.join(name), "").unwrap();
        }
        assert_eq!(free("a.txt"), "a (3).txt");
        assert_eq!(
            (free(".rc"), free("plain")),
            (".rc (2)".into(), "plain (2)".into())
        );
    }

    #[test]
    fn whole_directories_are_copied_and_moved() {
        let place = Place::new("copy");
        let one = place.0.join("one");
        fs::create_dir_all(one.join("in/deep")).unwrap();
        fs::write(one.join("in/file"), "hello").unwrap();
        symlink("in/file", one.join("link")).unwrap();
        let never = AtomicBool::new(false);
        let mut count = 0;
        let two = place.0.join("two");
        copy(&one, &two, &never, &mut |len| count += len).unwrap();
        assert_eq!(count, 5);
        assert_eq!(fs::read_to_string(two.join("link")).unwrap(), "hello");
        assert!(two.join("in/deep").is_dir());
        assert!(is_within(&one.join("in/deep"), &one) && !is_within(&two, &one));
        // It never writes over anything.
        let (path, _) = copy(&one, &two, &never, &mut |_| {}).unwrap_err();
        assert_eq!(path, two);
        move_to(&two, &place.0.join("three"), &never, &mut |_| {}).unwrap();
        assert!(!two.exists() && place.0.join("three/in/file").exists());
        let stopped = AtomicBool::new(true);
        assert!(copy(&one, &two, &stopped, &mut |_| {}).is_err());
        delete(&one).unwrap();
        assert!(!one.exists() && delete(&one).is_err());
    }

    #[test]
    fn the_trash_knows_where_things_were() {
        let place = Place::new("trash");
        let trash = place.0.join("Trash");
        let time = Time {
            year: 2026,
            month: 11,
            day: 5,
            ..Time::default()
        };
        for text in ["first", "second"] {
            let path = place.0.join("a ñ.txt");
            fs::write(&path, text).unwrap();
            throw(&path, &trash, &time).unwrap();
            assert!(!path.exists());
        }
        let second = fs::read_to_string(trash.join("files/a ñ (2).txt")).unwrap();
        assert_eq!(second, "second");
        let note = fs::read_to_string(trash.join("info/a ñ (2).txt.trashinfo")).unwrap();
        assert!(
            note.contains("/a%20%C3%B1.txt\nDeletionDate=2026-12-05T00:00:00\n"),
            "{note}"
        );
        assert!(throw(&place.0.join("nothing"), &trash, &time).is_err());
        assert_eq!(fs::read_dir(trash.join("info")).unwrap().count(), 2);
    }
}
