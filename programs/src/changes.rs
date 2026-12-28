//! What is different between an old and a new version of a directory, for programs that show or undo it.

use std::{
    env,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

use crate::describe;

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Added,
    Modified,
    Deleted,
    /// A directory with what is in it. What is different there follows.
    Moved,
}

impl Kind {
    pub fn letter(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Modified => 'M',
            Self::Deleted => 'D',
            Self::Moved => 'R',
        }
    }
}

pub fn failed(place: &Path) -> impl Fn(io::Error) -> String {
    let place = place.display().to_string();
    move |err| format!("{place}: {}", describe(&err))
}

pub fn nanos(seconds: i64, nanos: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanos)
}

/// Nothing if there is no such file.
pub fn look(place: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(place) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => Ok(None),
        result => result.map(Some).map_err(failed(place)),
    }
}

/// Programs often write the same again.
pub fn is_equal(
    (old, old_data): (&Path, &Metadata),
    (new, new_data): (&Path, &Metadata),
) -> Result<bool> {
    let is_alike = |a: &Metadata, b: &Metadata| (a.mode(), a.len()) == (b.mode(), b.len());
    if !is_alike(old_data, new_data) {
        return Ok(false);
    }
    if old_data.is_symlink() {
        let read = |place: &Path| fs::read_link(place).map_err(failed(place));
        return Ok(read(old)? == read(new)?);
    }
    if !old_data.is_file() {
        return Ok(true);
    }
    let open = |place: &Path| File::open(place).map_err(failed(place));
    let (mut old_file, mut new_file) = (open(old)?, open(new)?);
    let (mut a, mut b) = (vec![0; 65536], vec![0; 65536]);
    loop {
        let count = old_file.read(&mut a).map_err(failed(old))?;
        if count == 0 {
            return Ok(true);
        }
        match new_file.read_exact(&mut b[..count]) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            result => result.map_err(failed(new))?,
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
    }
}

/// How a user would name something from the working directory.
pub fn shown(place: &Path) -> PathBuf {
    let here = env::current_dir().unwrap_or_default();
    match place.strip_prefix(here) {
        Ok(short) if !short.as_os_str().is_empty() => short.to_path_buf(),
        _ => place.to_path_buf(),
    }
}

/// One line for a change. The names are as `shown` gives them.
pub fn line(kind: Kind, (old, new): (&Path, &Path), is_dir: bool) -> String {
    let end = if is_dir { "/" } else { "" };
    let place = match kind {
        Kind::Added | Kind::Modified => new.display().to_string(),
        Kind::Deleted => old.display().to_string(),
        Kind::Moved => format!("{}/ -> {}", old.display(), new.display()),
    };
    format!("{} {place}{end}", kind.letter())
}

/// Prints how the contents of a file have changed. Returns false if they have not.
pub fn show_difference(
    (old_name, new_name): (&Path, &Path),
    (old, new): (Option<&Path>, Option<&Path>),
) -> Result<bool> {
    let label = |side: &str, name: &Path| {
        let name = name.strip_prefix("/").unwrap_or(name);
        format!("--label={side}/{}", name.display())
    };
    let none = Path::new("/dev/null");
    let mut command = Command::new("diff");
    command.arg("-u").arg(label("a", old_name));
    command.arg(label("b", new_name)).arg("--");
    let status = command.arg(old.unwrap_or(none)).arg(new.unwrap_or(none));
    let status = status.status();
    let status = status.map_err(|err| format!("diff: {}", describe(&err)))?;
    match status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err("diff has failed".into()),
    }
}
