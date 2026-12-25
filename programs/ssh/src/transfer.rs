//! Copies files and whole directories, for `scp` and `sftp`.

use std::{
    fs::{self, DirBuilder, File, FileTimes, Permissions},
    io::{self, IsTerminal, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use ristux_programs::{dates, describe, terminal};

use crate::sftp::{Attributes, Client, flags, join};

/// Links can lead around in circles.
const DEEPEST: usize = 64;

/// A time as `ls -l` shows it.
pub fn short_time(time: i64) -> String {
    const HALF_A_YEAR: i64 = 15_778_476;
    let is_recent = (0..HALF_A_YEAR).contains(&(dates::now() - time));
    let format: &[u8] = if is_recent {
        b"%b %e %H:%M"
    } else {
        b"%b %e  %Y"
    };
    String::from_utf8_lossy(&dates::format(format, time, &dates::parts(time, false))).into_owned()
}

/// Text of others, without anything that a terminal would obey.
pub fn harmless(text: &str) -> String {
    text.chars()
        .map(|letter| if letter.is_control() { '?' } else { letter })
        .collect()
}

fn size_text(size: f64) -> String {
    let mut size = size;
    let mut units = ["B", "KB", "MB", "GB", "TB"].iter();
    let mut unit = units.next().unwrap_or(&"");
    while size >= 1000.0
        && let Some(next) = units.next()
    {
        size /= 1024.0;
        unit = next;
    }
    if *unit == "B" {
        format!("{size:.0}B")
    } else {
        format!("{size:.1}{unit}")
    }
}

/// The line that shows how far it is.
struct Meter {
    name: String,
    size: u64,
    start: Instant,
    last: Option<Instant>,
    is_shown: bool,
}

impl Meter {
    fn new(name: &str, size: u64, is_shown: bool) -> Self {
        Self {
            name: harmless(name),
            size,
            start: Instant::now(),
            last: None,
            is_shown,
        }
    }

    fn show(&mut self, done: u64, is_last: bool) {
        let is_soon = self
            .last
            .is_some_and(|last| last.elapsed() < Duration::from_millis(200));
        if !self.is_shown || (is_soon && !is_last) {
            return;
        }
        self.last = Some(Instant::now());
        let time = self.start.elapsed().as_secs_f64();
        let speed = done as f64 / time.max(0.001);
        let percent = if self.size == 0 {
            100
        } else {
            (done.min(self.size) * 100) / self.size
        };
        let time = time as u64;
        let end = format!(
            "{percent:>3}% {:>7} {:>9}/s {:02}:{:02}",
            size_text(done as f64),
            size_text(speed),
            time / 60,
            time % 60
        );
        let width = terminal::width().saturating_sub(end.len() + 2).max(8);
        let name: String = self.name.chars().take(width).collect();
        let mut output = io::stdout();
        let _ = write!(
            output,
            "\r{name:<width$} {end}{}",
            if is_last { "\n" } else { "" }
        );
        let _ = output.flush();
    }
}

/// How files are copied, and whether something went wrong.
pub struct Copier {
    /// How the program is called in messages.
    pub program: &'static str,
    pub is_recursive: bool,
    /// Whether the copy gets the times and rights of the file.
    pub keeps: bool,
    pub shows: bool,
    pub has_failed: bool,
}

impl Copier {
    pub fn new(program: &'static str) -> Self {
        Self {
            program,
            is_recursive: false,
            keeps: false,
            shows: io::stdout().is_terminal(),
            has_failed: false,
        }
    }

    pub fn complain(&mut self, name: &str, err: &io::Error) {
        self.has_failed = true;
        eprintln!("{}: {}: {}", self.program, harmless(name), describe(err));
    }

    fn complain_about(&mut self, name: &str, why: &str) {
        self.has_failed = true;
        eprintln!("{}: {}: {why}", self.program, harmless(name));
    }

    /// Copies from there to here. Only a lost connection is an error.
    pub fn get(&mut self, sftp: &mut Client, from: &str, to: &Path) -> io::Result<()> {
        self.get_deep(sftp, from, to, 0)
    }

    fn get_deep(
        &mut self,
        sftp: &mut Client,
        from: &str,
        to: &Path,
        depth: usize,
    ) -> io::Result<()> {
        let info = match sftp.stat(from, true) {
            Ok(info) => info,
            Err(err) => return self.go_on(from, err),
        };
        if info.is_directory() {
            if !self.is_recursive {
                self.complain_about(from, "not a regular file");
                return Ok(());
            }
            if depth > DEEPEST {
                self.complain_about(from, "Maximum directory depth exceeded");
                return Ok(());
            }
            let mode = info.mode.unwrap_or(0o777) & 0o777;
            // The owner must be able to write until everything is there.
            if let Err(err) = DirBuilder::new().mode(mode | 0o700).create(to)
                && !to.is_dir()
            {
                self.complain(&to.to_string_lossy(), &err);
                return Ok(());
            }
            let entries = match sftp.list(from) {
                Ok(entries) => entries,
                Err(err) => return self.go_on(from, err),
            };
            for entry in entries {
                self.get_deep(
                    sftp,
                    &join(from, &entry.name),
                    &to.join(&entry.name),
                    depth + 1,
                )?;
            }
            if self.keeps {
                self.keep(to, &info);
            }
            return Ok(());
        }
        if !info.is_file() && info.mode.is_some() {
            self.complain_about(from, "not a regular file");
            return Ok(());
        }
        let handle = match sftp.open(from, flags::READ, None) {
            Ok(handle) => handle,
            Err(err) => return self.go_on(from, err),
        };
        let mode = info.mode.unwrap_or(0o666) & 0o777;
        // What was there stays until the copy is written over it, as with OpenSSH.
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(mode | 0o200)
            .open(to);
        let file = match file {
            Ok(file) => file,
            Err(err) => {
                self.complain(&to.to_string_lossy(), &err);
                return sftp.close(handle);
            }
        };
        let size = info.size.unwrap_or(0);
        let mut meter = Meter::new(crate::sftp::last_part(from), size, self.shows);
        let result = sftp.read_into(&handle, &file, size, |done| meter.show(done, false));
        let result = result.and_then(|done| {
            meter.show(done, true);
            if file.metadata()?.is_file() {
                file.set_len(done)
            } else {
                Ok(())
            }
        });
        if let Err(err) = result {
            self.go_on(from, err)?;
        }
        if self.keeps {
            self.keep(to, &info);
        }
        match sftp.close(handle) {
            Err(err) => self.go_on(from, err),
            Ok(()) => Ok(()),
        }
    }

    /// Goes on after an error about one file, unless there is no connection any more.
    fn go_on(&mut self, name: &str, err: io::Error) -> io::Result<()> {
        use io::ErrorKind::{BrokenPipe, InvalidData, UnexpectedEof};
        if [BrokenPipe, InvalidData, UnexpectedEof].contains(&err.kind()) {
            return Err(err);
        }
        self.complain(name, &err);
        Ok(())
    }

    fn keep(&mut self, path: &Path, info: &Attributes) {
        let change = || {
            if let Some((read, changed)) = info.times {
                let time =
                    |seconds: u32| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.into());
                let times = FileTimes::new()
                    .set_accessed(time(read))
                    .set_modified(time(changed));
                File::open(path)?.set_times(times)?;
            }
            if let Some(mode) = info.mode {
                fs::set_permissions(path, Permissions::from_mode(mode & 0o777))?;
            }
            Ok(())
        };
        if let Err(err) = change() {
            self.complain(&path.to_string_lossy(), &err);
        }
    }

    /// Copies from here to there.
    pub fn put(&mut self, sftp: &mut Client, from: &Path, to: &str) -> io::Result<()> {
        self.put_deep(sftp, from, to, 0)
    }

    fn put_deep(
        &mut self,
        sftp: &mut Client,
        from: &Path,
        to: &str,
        depth: usize,
    ) -> io::Result<()> {
        let shown = from.to_string_lossy().into_owned();
        let info = match fs::metadata(from) {
            Ok(info) => info,
            Err(err) => {
                self.complain(&shown, &err);
                return Ok(());
            }
        };
        let own = Attributes::of(&info);
        let mode = own.mode.unwrap_or(0) & 0o777;
        // Neither the size nor the owner is told, and the times only if they are wanted.
        let kept = Attributes {
            mode: Some(mode),
            times: own.times,
            ..Attributes::default()
        };
        if info.is_dir() {
            if !self.is_recursive {
                self.complain_about(&shown, "not a regular file");
                return Ok(());
            }
            if depth > DEEPEST {
                self.complain_about(&shown, "Maximum directory depth exceeded");
                return Ok(());
            }
            if let Err(err) = sftp.make_directory(to, mode | 0o700)
                && !sftp.stat(to, true).is_ok_and(|info| info.is_directory())
            {
                return self.go_on(to, err);
            }
            let entries = match fs::read_dir(from) {
                Ok(entries) => entries,
                Err(err) => {
                    self.complain(&shown, &err);
                    return Ok(());
                }
            };
            let mut names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
            names.sort();
            for name in names {
                self.put_deep(
                    sftp,
                    &from.join(&name),
                    &join(to, &name.to_string_lossy()),
                    depth + 1,
                )?;
            }
            if self.keeps
                && let Err(err) = sftp.change(to, &kept)
            {
                return self.go_on(to, err);
            }
            return Ok(());
        }
        if !info.is_file() {
            self.complain_about(&shown, "not a regular file");
            return Ok(());
        }
        let file = match File::open(from) {
            Ok(file) => file,
            Err(err) => {
                self.complain(&shown, &err);
                return Ok(());
            }
        };
        let wanted = flags::WRITE | flags::CREATE | flags::TRUNCATE;
        let handle = match sftp.open(to, wanted, Some(mode)) {
            Ok(handle) => handle,
            Err(err) => return self.go_on(to, err),
        };
        let name = from
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut meter = Meter::new(&name, info.len(), self.shows);
        match sftp.write_from(&handle, &file, |done| meter.show(done, false)) {
            Ok(done) => meter.show(done, true),
            Err(err) => self.go_on(to, err)?,
        }
        if let Err(err) = sftp.close(handle) {
            self.go_on(to, err)?;
        }
        if self.keeps
            && let Err(err) = sftp.change(to, &kept)
        {
            return self.go_on(to, err);
        }
        Ok(())
    }
}
