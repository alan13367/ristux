//! The protocol that `scp` had before it used that of `sftp`. Older clients start `scp -t` or
//! `scp -f` at the other end, so only that end of it is here.

use std::{
    fs::{self, DirBuilder, File, FileTimes, Permissions},
    io::{self, BufRead, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use ristux_programs::describe;

/// Links can lead around in circles.
const DEEPEST: usize = 64;
/// The longest name with what is before it.
const LONGEST_LINE: u64 = 8192;

const FINE: u8 = 0;
const PROBLEM: u8 = 1;
const END: u8 = 2;

pub struct Settings {
    pub is_recursive: bool,
    /// Whether the copy gets the times and rights of the file.
    pub keeps: bool,
    pub wants_directory: bool,
}

/// One end of a copy. Errors are those of the connection; all others go to the client.
pub struct Copy<R, W> {
    pub input: R,
    pub output: W,
    pub settings: Settings,
    has_failed: bool,
}

#[derive(Clone, Copy)]
struct Times {
    changed: u64,
    read: u64,
}

fn broken(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

/// The name in a message, which must not lead anywhere else.
fn plain_name(name: &str) -> io::Result<&str> {
    match name {
        "" | "." | ".." => Err(broken("unexpected filename")),
        name if name.contains('/') => Err(broken("unexpected filename")),
        name => Ok(name),
    }
}

impl<R: BufRead, W: Write> Copy<R, W> {
    pub fn new(input: R, output: W, settings: Settings) -> Self {
        Self {
            input,
            output,
            settings,
            has_failed: false,
        }
    }

    fn say(&mut self, text: &[u8]) -> io::Result<()> {
        self.output.write_all(text)?;
        self.output.flush()
    }

    fn complain(&mut self, path: &Path, why: &str) -> io::Result<()> {
        self.has_failed = true;
        let name = crate::transfer::harmless(&path.to_string_lossy());
        self.say(&[&[PROBLEM], format!("scp: {name}: {why}\n").as_bytes()].concat())
    }

    /// The next line without its end, or nothing if there is no more.
    fn line(&mut self) -> io::Result<Option<String>> {
        let mut line = Vec::new();
        (&mut self.input)
            .take(LONGEST_LINE)
            .read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(None);
        }
        if line.pop() != Some(b'\n') {
            return Err(broken("lost connection"));
        }
        String::from_utf8(line)
            .map(Some)
            .map_err(|_| broken("a name is not UTF-8"))
    }

    /// Whether the other end could do what it was told.
    fn is_fine(&mut self) -> io::Result<bool> {
        let mut answer = [0];
        self.input.read_exact(&mut answer)?;
        if answer[0] == FINE {
            return Ok(true);
        }
        // The other end shows the message to its user itself.
        let text = self.line()?.unwrap_or_default();
        self.has_failed = true;
        match answer[0] {
            PROBLEM => Ok(false),
            END => Err(broken(&text)),
            _ => Err(broken("protocol error")),
        }
    }

    /// `scp -f`: gives these files away. The result is whether all went well.
    pub fn give(mut self, paths: &[PathBuf]) -> io::Result<bool> {
        self.is_fine()?;
        for path in paths {
            self.give_one(path, 0)?;
        }
        Ok(!self.has_failed)
    }

    fn give_one(&mut self, path: &Path, depth: usize) -> io::Result<()> {
        let opened = File::open(path).and_then(|file| Ok((file.metadata()?, file)));
        let (info, file) = match opened {
            Ok(opened) => opened,
            Err(err) => return self.complain(path, &describe(&err)),
        };
        if !(info.is_file() || info.is_dir() && self.settings.is_recursive) {
            return self.complain(path, "not a regular file");
        }
        if depth > DEEPEST {
            return self.complain(path, "Maximum directory depth exceeded");
        }
        let real = path.file_name().map(ToOwned::to_owned);
        let real = real.or_else(|| Some(fs::canonicalize(path).ok()?.file_name()?.to_owned()));
        let name = real.unwrap_or_else(|| "root".into());
        let Some(name) = name.to_str().filter(|name| !name.contains('\n')) else {
            return self.complain(path, "this name cannot be sent");
        };
        if self.settings.keeps {
            let times = format!("T{} 0 {} 0\n", info.mtime().max(0), info.atime().max(0));
            self.say(times.as_bytes())?;
            if !self.is_fine()? {
                return Ok(());
            }
        }
        let mode = info.mode() & 0o7777;
        if info.is_dir() {
            self.say(format!("D{mode:04o} 0 {name}\n").as_bytes())?;
            if !self.is_fine()? {
                return Ok(());
            }
            match fs::read_dir(path) {
                Ok(entries) => {
                    let mut names: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
                    names.sort();
                    for path in names {
                        self.give_one(&path, depth + 1)?;
                    }
                }
                Err(err) => self.complain(path, &describe(&err))?,
            }
            self.say(b"E\n")?;
            self.is_fine()?;
            return Ok(());
        }
        let size = info.len();
        self.say(format!("C{mode:04o} {size} {name}\n").as_bytes())?;
        if !self.is_fine()? {
            return Ok(());
        }
        let result = io::copy(&mut (&file).take(size), &mut self.output);
        match result {
            Ok(done) if done == size => self.say(&[FINE])?,
            // The size was a promise, so something has to fill it up.
            Ok(done) => {
                io::copy(&mut io::repeat(0).take(size - done), &mut self.output)?;
                self.complain(path, "the file has become shorter")?;
            }
            Err(err) => return Err(err),
        }
        self.is_fine()?;
        Ok(())
    }

    /// `scp -t`: takes what comes. The result is whether all went well.
    pub fn take(mut self, target: &Path) -> io::Result<bool> {
        if self.settings.wants_directory && !target.is_dir() {
            self.complain(target, "Not a directory")?;
            return Ok(false);
        }
        self.say(&[FINE])?;
        self.take_all(target, 0)?;
        Ok(!self.has_failed)
    }

    /// Everything for one directory, or for a name that does not exist yet.
    fn take_all(&mut self, target: &Path, depth: usize) -> io::Result<()> {
        let is_directory = target.is_dir();
        let mut times = None;
        while let Some(line) = self.line()? {
            let Some(kind) = line.chars().next() else {
                return Err(broken("unexpected <newline>"));
            };
            let rest = &line[kind.len_utf8()..];
            match kind {
                // Problems of the other end
                '\u{1}' => self.has_failed = true,
                '\u{2}' => {
                    self.has_failed = true;
                    return Ok(());
                }
                'E' if depth > 0 => {
                    self.say(&[FINE])?;
                    return Ok(());
                }
                'T' => {
                    let numbers: Vec<u64> = rest
                        .split(' ')
                        .filter_map(|word| word.parse().ok())
                        .collect();
                    let [changed, _, read, _] = numbers[..] else {
                        return Err(broken("the times are not delimited"));
                    };
                    times = Some(Times { changed, read });
                    self.say(&[FINE])?;
                }
                'C' | 'D' => {
                    let mut words = rest.splitn(3, ' ');
                    let mode = words
                        .next()
                        .and_then(|mode| u32::from_str_radix(mode, 8).ok());
                    let size = words.next().and_then(|size| size.parse().ok());
                    let (Some(mode), Some(size), Some(name)) = (mode, size, words.next()) else {
                        return Err(broken("expected control record"));
                    };
                    let name = plain_name(name)?;
                    let path = match is_directory {
                        true => target.join(name),
                        false => target.to_owned(),
                    };
                    let times = times.take();
                    if kind == 'C' {
                        self.take_file(&path, mode & 0o777, size, times)?;
                    } else if !self.settings.is_recursive || depth > DEEPEST {
                        return Err(broken("received directory without -r"));
                    } else {
                        self.take_directory(&path, mode & 0o777, times, depth)?;
                    }
                }
                _ => return Err(broken("expected control record")),
            }
        }
        // Only the end of a directory may end one.
        match depth {
            0 => Ok(()),
            _ => Err(broken("lost connection")),
        }
    }

    fn take_directory(
        &mut self,
        path: &Path,
        mode: u32,
        times: Option<Times>,
        depth: usize,
    ) -> io::Result<()> {
        // The owner must be able to write until everything is there.
        if let Err(err) = DirBuilder::new().mode(mode | 0o700).create(path)
            && !path.is_dir()
        {
            // The other end leaves the directory out then.
            return self.complain(path, &describe(&err));
        }
        self.say(&[FINE])?;
        self.take_all(path, depth + 1)?;
        self.keep(path, mode, times)
    }

    fn take_file(
        &mut self,
        path: &Path,
        mode: u32,
        size: u64,
        times: Option<Times>,
    ) -> io::Result<()> {
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(mode | 0o200)
            .open(path);
        let file = match file {
            Ok(file) => file,
            Err(err) => return self.complain(path, &describe(&err)),
        };
        self.say(&[FINE])?;
        let mut problem = None;
        let mut left = size;
        while left > 0 {
            let data = self.input.fill_buf()?;
            if data.is_empty() {
                return Err(broken("lost connection"));
            }
            let part = data.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            if problem.is_none() {
                problem = (&file).write_all(&data[..part]).err();
            }
            self.input.consume(part);
            left -= part as u64;
        }
        if problem.is_none() && file.metadata()?.is_file() {
            problem = file.set_len(size).err();
        }
        let is_whole = self.is_fine()?;
        if let Some(err) = problem {
            return self.complain(path, &describe(&err));
        }
        if !is_whole {
            return self.say(&[FINE]);
        }
        let failed = self.has_failed;
        self.keep(path, mode, times)?;
        // An answer was given if that did not work.
        match self.has_failed == failed {
            true => self.say(&[FINE]),
            false => Ok(()),
        }
    }

    fn keep(&mut self, path: &Path, mode: u32, times: Option<Times>) -> io::Result<()> {
        let change = || {
            if let Some(times) = times {
                let time = |seconds| {
                    SystemTime::UNIX_EPOCH
                        .checked_add(Duration::from_secs(seconds))
                        .ok_or(io::ErrorKind::InvalidInput)
                };
                let new = FileTimes::new()
                    .set_accessed(time(times.read)?)
                    .set_modified(time(times.changed)?);
                File::open(path)?.set_times(new)?;
            }
            if self.settings.keeps {
                fs::set_permissions(path, Permissions::from_mode(mode))?;
            }
            Ok::<_, io::Error>(())
        };
        match change() {
            Ok(()) => Ok(()),
            Err(err) => self.complain(path, &describe(&err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: fn() -> Settings = || Settings {
        is_recursive: true,
        keeps: true,
        wants_directory: false,
    };

    #[test]
    fn a_tree_arrives_as_it_was_sent() {
        let place = std::env::temp_dir().join(format!("old-copy-{}", std::process::id()));
        fs::create_dir_all(place.join("from/deep")).unwrap();
        fs::create_dir(place.join("to")).unwrap();
        fs::write(place.join("from/a b"), "some text").unwrap();
        fs::write(place.join("from/deep/empty"), "").unwrap();
        fs::set_permissions(place.join("from/a b"), Permissions::from_mode(0o640)).unwrap();

        // Everything is fine, for the first answer and two for each of the parts and times.
        let mut sent = Vec::new();
        let copy = Copy::new(&[0; 100][..], &mut sent, ALL());
        assert!(copy.give(&[place.join("from")]).unwrap());
        let mut answers = Vec::new();
        let copy = Copy::new(&sent[..], &mut answers, ALL());
        assert!(copy.take(&place.join("to")).unwrap());
        assert!(answers.iter().all(|answer| *answer == FINE));

        let copied = place.join("to/from/a b");
        assert_eq!(fs::read(&copied).unwrap(), b"some text");
        let modes = fs::metadata(&copied).unwrap().mode() & 0o777;
        assert_eq!(modes, 0o640);
        assert_eq!(fs::read(place.join("to/from/deep/empty")).unwrap(), b"");
        fs::remove_dir_all(&place).unwrap();
    }

    #[test]
    fn names_that_lead_elsewhere_are_refused() {
        for name in ["../x", "..", ".", "", "/etc/x"] {
            let line = format!("C0644 0 {name}\n\0");
            let copy = Copy::new(line.as_bytes(), io::sink(), ALL());
            assert!(copy.take(&std::env::temp_dir()).is_err(), "{name}");
        }
    }
}
