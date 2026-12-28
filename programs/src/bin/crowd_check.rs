//! Checks what happens when several threads change the same files and directories at once, and when
//! a disk gets full.

use std::{
    collections::BTreeSet,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    },
    path::Path,
    process::{Command, ExitCode},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const THREADS: usize = 4;
const TIMES: usize = 150;
const MIB: u64 = 1 << 20;

#[derive(Default)]
struct Check {
    place: String,
    passed: usize,
    failed: usize,
}

impl Check {
    fn that(&mut self, name: &str, is_right: bool) {
        self.passed += usize::from(is_right);
        self.failed += usize::from(!is_right);
        if !is_right {
            println!("FAILED: {}: {name}", self.place);
        }
    }

    fn is<T: std::fmt::Debug + PartialEq>(&mut self, name: &str, found: T, expected: T) {
        let is_right = found == expected;
        self.that(
            &format!("{name}: {found:?} instead of {expected:?}"),
            is_right,
        );
    }
}

/// Runs something on several threads, and returns how often it was successful.
fn count(f: impl Fn(usize, usize) -> io::Result<()> + Sync) -> usize {
    let done = AtomicUsize::new(0);
    thread::scope(|scope| {
        for number in 0..THREADS {
            let (f, done) = (&f, &done);
            scope.spawn(move || {
                for time in 0..TIMES {
                    done.fetch_add(f(number, time).is_ok().into(), Ordering::Relaxed);
                }
            });
        }
    });
    done.into_inner()
}

fn names(place: &Path) -> BTreeSet<String> {
    let entries = fs::read_dir(place).unwrap();
    let name = |entry: io::Result<fs::DirEntry>| entry.unwrap().file_name().into_string().unwrap();
    entries.map(name).collect()
}

/// One directory, in which everybody makes, moves, and removes names.
fn directory(check: &mut Check, top: &Path) {
    let place = top.join("directory");
    fs::create_dir(&place).unwrap();
    let new = |name: String| File::create_new(place.join(name)).map(drop);
    let expected: BTreeSet<_> = (0..TIMES).map(|time| format!("same-{time}")).collect();
    let won = count(|_, time| new(format!("same-{time}")));
    check.is("only one makes a file", won, TIMES);
    check.that("all are there", names(&place) == expected);
    let won = count(|_, time| fs::remove_file(place.join(format!("same-{time}"))));
    check.is("only one removes it", won, TIMES);
    check.is("none is left", names(&place).len(), 0);

    let all = THREADS * TIMES;
    let made = count(|number, time| new(format!("own-{number}-{time}")));
    check.is(
        "everybody makes own ones",
        (made, names(&place).len()),
        (all, all),
    );
    let moved = count(|number, time| {
        let [from, to] = ["own", "new"].map(|name| place.join(format!("{name}-{number}-{time}")));
        fs::rename(from, to)
    });
    check.is("and moves them", moved, all);
    let is_new = |name: &String| name.starts_with("new-");
    check.is(
        "to new names",
        names(&place).iter().filter(|name| is_new(name)).count(),
        all,
    );
    let won = count(|_, time| fs::rename(place.join(format!("new-0-{time}")), place.join("one")));
    check.is("only one moves a file", won, TIMES);
    let left = names(&place).len();
    check.is("which replaces the others", left, all - TIMES + 1);
    fs::remove_dir_all(&place).unwrap();

    // What is in a directory must not be lost with it.
    fs::create_dir(&place).unwrap();
    let inner = place.join("inner");
    let is_lost = AtomicBool::new(false);
    count(|number, _| {
        if number % 2 == 0 {
            let _ = fs::create_dir(&inner);
            return fs::remove_dir(&inner);
        }
        let file = inner.join(format!("file-{number}"));
        File::create_new(&file)?;
        if fs::remove_file(&file).is_err() {
            is_lost.store(true, Ordering::Relaxed);
        }
        Ok(())
    });
    check.that("no directory goes with a file in it", !is_lost.into_inner());
    fs::remove_dir_all(&place).unwrap();
    check.is(
        "the links of the one above",
        fs::metadata(top).unwrap().nlink(),
        2,
    );
}

/// One file, which everybody changes.
fn file(check: &mut Check, top: &Path) {
    let place = top.join("file");
    let add = |text: &str| {
        let mut file = OpenOptions::new().append(true).create(true).open(&place)?;
        file.write_all(text.as_bytes())
    };
    let line = |number: usize, time: usize| format!("{number} {time} {}\n", "x".repeat(time));
    count(|number, time| add(&line(number, time)));
    let text = fs::read_to_string(&place).unwrap();
    let found: BTreeSet<_> = text.split_inclusive('\n').map(str::to_owned).collect();
    let all = (0..THREADS).flat_map(|number| (0..TIMES).map(move |time| line(number, time)));
    check.that("no line is lost or mixed", found == all.collect());
    check.is(
        "and none is there twice",
        text.lines().count(),
        THREADS * TIMES,
    );

    let links =
        count(|number, time| fs::hard_link(&place, top.join(format!("link-{number}-{time}"))));
    let found = fs::metadata(&place).unwrap().nlink() as usize;
    check.is(
        "links are counted",
        (links, found),
        (THREADS * TIMES, THREADS * TIMES + 1),
    );
    count(|number, time| fs::remove_file(top.join(format!("link-{number}-{time}"))));
    check.is(
        "also when they go",
        fs::metadata(&place).unwrap().nlink(),
        1,
    );

    // Programs save files by moving a new one over the old one.
    let is_whole = |text: &[u8]| text.len() == 20_000 && text.iter().all(|byte| *byte == text[0]);
    let save = |number: usize| {
        let new = top.join(format!("saved-{number}"));
        fs::write(&new, vec![b'a' + number as u8; 20_000])?;
        fs::rename(new, &place)
    };
    save(0).unwrap();
    let broken = AtomicUsize::new(0);
    count(|number, _| {
        if number % 2 == 0 {
            return save(number);
        }
        let problem = match fs::read(&place) {
            Ok(text) if is_whole(&text) => return Ok(()),
            Ok(text) => format!("{} bytes", text.len()),
            Err(err) => err.to_string(),
        };
        // Once is enough to see what it is.
        if broken.fetch_add(1, Ordering::Relaxed) == 0 {
            println!("a reader got: {problem}");
        }
        Ok(())
    });
    check.is("readers see the old or the new one", broken.into_inner(), 0);
    fs::remove_file(&place).unwrap();

    // Each has a part of its own.
    let parts = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&place);
    let mut parts = parts.unwrap();
    count(|number, time| {
        use std::os::unix::fs::FileExt;
        let at = (time * THREADS + number) * 3000;
        parts.write_all_at(&[number as u8 + 1; 3000], at as u64)
    });
    let mut text = Vec::new();
    parts.read_to_end(&mut text).unwrap();
    let is_right = |(index, part): (usize, &[u8])| {
        part.iter()
            .all(|byte| usize::from(*byte) == index % THREADS + 1)
    };
    check.is("the length", text.len(), THREADS * TIMES * 3000);
    check.that(
        "every part is right",
        text.chunks(3000).enumerate().all(is_right),
    );
    fs::remove_file(&place).unwrap();
}

/// The free bytes of a volume, and those that not only root may use.
fn free(place: &Path) -> (u64, u64) {
    let place = CString::new(place.as_os_str().as_bytes()).unwrap();
    // SAFETY: the path ends with a zero, and all fields can be zero.
    let data = unsafe {
        let mut data: libc::statvfs = std::mem::zeroed();
        assert_eq!(libc::statvfs(place.as_ptr(), &mut data), 0);
        data
    };
    let bytes = |blocks| blocks as u64 * data.f_frsize as u64;
    (bytes(data.f_bfree), bytes(data.f_bavail))
}

fn reserve(file: &File, start: u64, len: u64) -> io::Result<()> {
    // SAFETY: this has only numbers.
    match unsafe { libc::fallocate(file.as_raw_fd(), 0, start as i64, len as i64) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `crowd_check fill DIRECTORY`: takes all space that there is for a user.
fn fill(place: &Path) -> io::Result<()> {
    let file = File::create(place.join("filling"))?;
    let (mut len, mut piece) = (0, 256 * MIB);
    while piece >= 4096 {
        match reserve(&file, len, piece) {
            Ok(()) => len += piece,
            Err(err) if err.kind() == ErrorKind::StorageFull => piece /= 2,
            Err(err) => return Err(err),
        }
    }
    let more = File::create(place.join("more")).and_then(|mut file| file.write_all(&[1; 9000]));
    match more {
        Err(err) if err.kind() == ErrorKind::StorageFull => Ok(()),
        _ => Err(io::Error::other("a user can write to a full disk")),
    }
}

/// The last part of a disk is for root, and a large file goes without stopping others.
fn full_disk(check: &mut Check, top: &Path) {
    // Both saves what earlier checks have deleted.
    // SAFETY: this has no arguments.
    unsafe { libc::sync() };
    let (all, before) = free(top);
    check.that("some space is only for root", all >= before + 8 * MIB);
    let place = top.join("user");
    fs::create_dir(&place).unwrap();
    std::os::unix::fs::chown(&place, Some(1), Some(1)).unwrap();
    // The directories above it are closed to others, so the user cannot go there alone.
    std::env::set_current_dir(&place).unwrap();
    let mut user = Command::new(std::env::current_exe().unwrap());
    let status = user.args(["fill", "."]).uid(1).gid(1).status().unwrap();
    std::env::set_current_dir("/").unwrap();
    check.is("a user fills the disk", status.code(), Some(0));
    let (all, left) = free(top);
    check.that("nothing is left for users", left < MIB && all >= 8 * MIB);
    let more = fs::write(top.join("root"), vec![1; MIB as usize]);
    check.that("root can go on", more.is_ok());
    fs::remove_file(top.join("root")).unwrap();

    // Others can work while its blocks become free.
    let start = Instant::now();
    fs::remove_file(place.join("filling")).unwrap();
    let mut made = 0;
    while free(top).1 + 4 * MIB < before && start.elapsed() < Duration::from_secs(20) {
        let name = top.join(format!("meanwhile-{made}"));
        fs::write(&name, b"text").unwrap();
        fs::remove_file(name).unwrap();
        made += 1;
    }
    check.that("the space comes back", free(top).1 + 4 * MIB >= before);
    fs::remove_dir_all(&place).unwrap();
}

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    if let [command, place] = words.as_slice()
        && command == "fill"
    {
        return match fill(Path::new(place)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                println!("crowd_check: {err}");
                ExitCode::FAILURE
            }
        };
    }
    let mut check = Check::default();
    for home in ["/root", "/tmp"] {
        let top = Path::new(home).join(format!("crowd-{}", std::process::id()));
        home.clone_into(&mut check.place);
        fs::create_dir(&top).unwrap();
        directory(&mut check, &top);
        file(&mut check, &top);
        // Memory has no space for root.
        if home == "/root" {
            full_disk(&mut check, &top);
        }
        fs::remove_dir_all(&top).unwrap();
    }
    println!(
        "crowd_check: {} passed, {} failed",
        check.passed, check.failed
    );
    ExitCode::from(u8::from(check.failed > 0))
}
