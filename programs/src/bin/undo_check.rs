//! Checks restore points and `undo`: random changes to random directories, also by several threads
//! at once, have to be gone afterwards, and there again after one more `undo`.
//!
//! `undo_check [ROUNDS [SEED]]` does more of them, or the same again.

use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Seek, SeekFrom, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown, symlink},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode},
    thread,
    time::Duration,
};

const RESTORE_POINT: libc::c_long = 4111;
const THREADS: u64 = 4;
const CHANGES: usize = 60;

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % limit
    }

    fn pick<'a, T>(&mut self, list: &'a [T]) -> Option<&'a T> {
        (!list.is_empty()).then(|| &list[self.below(list.len())])
    }

    fn text(&mut self) -> Vec<u8> {
        let length = [0, 5, 300, 5000, 40_000][self.below(5)];
        let seed = self.below(256);
        (0..length).map(|at| (seed + at / 7) as u8).collect()
    }
}

/// Everything about a file that `undo` promises to bring back.
#[derive(Debug, Eq, PartialEq)]
struct Facts {
    mode: u32,
    owner: u32,
    /// The time of a file. Those of directories only count when nothing is done to them again.
    time: i64,
    content: Vec<u8>,
}

fn facts(top: &Path) -> BTreeMap<PathBuf, Facts> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![top.to_path_buf()];
    while let Some(place) = waiting.pop() {
        let data = fs::symlink_metadata(&place).unwrap();
        let content = if data.is_dir() {
            waiting.extend(
                fs::read_dir(&place)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
            b"directory".to_vec()
        } else if data.is_symlink() {
            fs::read_link(&place)
                .unwrap()
                .into_os_string()
                .into_encoded_bytes()
        } else {
            fs::read(&place).unwrap()
        };
        let facts = Facts {
            mode: data.mode(),
            owner: data.uid(),
            time: if data.is_file() { data.mtime_nsec() } else { 0 },
            content,
        };
        found.insert(place.strip_prefix(top).unwrap().to_path_buf(), facts);
    }
    found
}

/// All directories, and all other files.
fn places(top: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut dirs, mut files) = (vec![top.to_path_buf()], Vec::new());
    let mut next = 0;
    while let Some(dir) = dirs.get(next).cloned() {
        next += 1;
        // Other threads remove them meanwhile.
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let list = if is_dir { &mut dirs } else { &mut files };
            list.push(entry.path());
        }
    }
    (dirs, files)
}

/// One change. It can fail, because others can be faster.
fn change(top: &Path, outside: &Path, random: &mut Random) -> io::Result<()> {
    let (dirs, files) = places(top);
    let dir = random.pick(&dirs).unwrap();
    let new = dir.join(format!("{}", random.below(12)));
    let old = random.pick(&files).unwrap_or(&new);
    let is_link = fs::symlink_metadata(old).is_ok_and(|data| data.is_symlink());
    match random.below(18) {
        0 | 1 => fs::write(&new, random.text()),
        2 if !is_link => fs::write(old, random.text()),
        3 if !is_link => {
            let mut file = OpenOptions::new().append(true).open(old)?;
            file.write_all(b"appended")
        }
        4 if !is_link => {
            let mut file = OpenOptions::new().write(true).open(old)?;
            file.seek(SeekFrom::Start(random.below(3000) as u64))?;
            file.write_all(&random.text())
        }
        5 if !is_link => OpenOptions::new()
            .write(true)
            .open(old)?
            .set_len(random.below(6000) as u64),
        6 | 7 => fs::remove_file(old),
        8 | 9 => fs::rename(old, &new),
        10 => fs::create_dir(&new),
        11 => fs::remove_dir_all(dirs.get(1 + random.below(12)).unwrap_or(&new)),
        12 if dir != top => fs::rename(dir, random.pick(&dirs).unwrap().join("moved")),
        13 => fs::hard_link(old, &new),
        14 if !is_link => fs::set_permissions(
            old,
            Permissions::from_mode([0o600, 0o644, 0o755, 0o400][random.below(4)]),
        ),
        15 => symlink("somewhere", &new),
        16 => {
            // Out of the directory, changed there, and back in.
            let place = outside.join(format!("{}", random.0));
            fs::rename(old, &place)?;
            if !is_link {
                fs::write(&place, b"outside")?;
            }
            fs::rename(place, &new)
        }
        17 if !is_link => {
            let id = [0, 1000][random.below(2)];
            chown(old, Some(id), Some(id))
        }
        _ => fs::set_permissions(dir, Permissions::from_mode(0o700 | random.below(64) as u32)),
    }
}

fn undo(args: &[&str], dir: &Path) -> (bool, String) {
    let output = Command::new("undo")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

struct Check {
    passed: usize,
    failed: usize,
}

impl Check {
    fn that(&mut self, what: &str, is_right: bool) {
        match is_right {
            true => self.passed += 1,
            false => {
                self.failed += 1;
                println!("FAILED: {what}");
            }
        }
    }

    fn same(&mut self, what: &str, now: &BTreeMap<PathBuf, Facts>, old: &BTreeMap<PathBuf, Facts>) {
        self.that(what, now == old);
        let different = old.keys().chain(now.keys());
        let mut different = different.filter(|path| now.get(*path) != old.get(*path));
        if let Some(path) = different.next() {
            let text = |facts: Option<&Facts>| match facts {
                None => "nothing".into(),
                Some(facts) => format!(
                    "{:o} of {} at {} with {} bytes",
                    facts.mode,
                    facts.owner,
                    facts.time,
                    facts.content.len()
                ),
            };
            let (now, old) = (text(now.get(path)), text(old.get(path)));
            println!("  {}: {now}, was {old}", path.display());
        }
    }
}

/// Ends the restore point that belongs to a program.
fn end(owner: &mut Child, top: &Path) {
    owner.kill().unwrap();
    owner.wait().unwrap();
    while undo(&["list"], top).1.contains("(active)") {
        thread::sleep(Duration::from_millis(5));
    }
}

/// Random changes, and back, and again.
#[expect(
    clippy::zombie_processes,
    reason = "`end` waits, before or after `undo`"
)]
fn round(check: &mut Check, home: &Path, seed: u64) {
    let place = home.join(format!("undo-check-{}", std::process::id()));
    let _ = fs::remove_dir_all(&place);
    let (top, outside) = (place.join("project"), place.join("outside"));
    fs::create_dir_all(&top).unwrap();
    fs::create_dir(&outside).unwrap();
    let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    for _ in 0..CHANGES {
        let _ = change(&top, &outside, &mut random);
    }
    let before = facts(&top);
    // The restore point ends with this one.
    let mut owner = Command::new("sleep").arg("1000").spawn().unwrap();
    let (is_fine, text) = undo(&["start", &format!("--with={}", owner.id())], &top);
    check.that(&format!("round {seed}: start: {text}"), is_fine);
    // In every other round, all at the same time.
    let threads = if seed.is_multiple_of(2) { THREADS } else { 1 };
    thread::scope(|scope| {
        for thread in 0..threads {
            let (top, outside) = (&top, &outside);
            let seed = random.0.wrapping_add(thread * 0x1234_5679) | 1;
            scope.spawn(move || {
                let mut random = Random(seed);
                for _ in 0..CHANGES {
                    let _ = change(top, outside, &mut random);
                }
            });
        }
    });
    let after = facts(&top);
    let ends_first = seed % 4 < 2;
    if ends_first {
        end(&mut owner, &top);
    }
    for (what, wanted) in [
        ("undone", &before),
        ("again", &after),
        ("and back", &before),
    ] {
        let (is_fine, text) = undo(&["--yes"], &top);
        check.that(&format!("round {seed}: {what}: {text}"), is_fine);
        check.same(&format!("round {seed}: {what}"), &facts(&top), wanted);
        if check.failed > 0 {
            println!("  look at {}", top.display());
            break;
        }
    }
    if !ends_first {
        end(&mut owner, &top);
    }
    if check.failed > 0 {
        return;
    }
    let left = fs::read_dir(&top).unwrap().flatten();
    let left = left.filter(|entry| entry.file_name().to_string_lossy().starts_with('.'));
    check.that(
        &format!("round {seed}: nothing is left over"),
        left.count() == 0,
    );
    fs::remove_dir_all(&place).unwrap();
}

fn restore_point(top: &Path, store: &Path) -> io::Result<i64> {
    let (top, store) = (File::open(top)?, File::open(store)?);
    // SAFETY: Both descriptors are open during the call.
    let fd = unsafe {
        libc::syscall(
            RESTORE_POINT as _,
            top.as_raw_fd(),
            store.as_raw_fd(),
            libc::O_CLOEXEC,
        )
    };
    match fd {
        fd if fd < 0 => Err(io::Error::last_os_error()),
        fd => Ok(fd as i64),
    }
}

/// What the kernel refuses, and what it does without `undo`.
fn rules(check: &mut Check, home: &Path) {
    let place = home.join(format!("undo-rules-{}", std::process::id()));
    let _ = fs::remove_dir_all(&place);
    let [top, store, open, other] = ["top", "store", "open", "other"].map(|name| place.join(name));
    let mut private = fs::DirBuilder::new();
    private.recursive(true).mode(0o700);
    for dir in [&top, &store, &open, &other] {
        private.create(dir).unwrap();
    }
    fs::set_permissions(&open, Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(top.join("dir/deep")).unwrap();
    fs::write(top.join("file"), "old").unwrap();
    fs::write(top.join("dir/inner"), "inner").unwrap();
    let error = |result: io::Result<i64>| result.err().and_then(|err| err.raw_os_error());
    let mut refuses = |what: &str, top: &Path, store: &Path, wanted: i32| {
        let found = error(restore_point(top, store));
        check.that(&format!("{what}: {found:?}"), found == Some(wanted));
    };
    refuses("a store for everybody", &top, &open, libc::EPERM);
    refuses(
        "a directory in its store",
        &store.join("."),
        &store,
        libc::EINVAL,
    );
    refuses("a file", &top.join("file"), &store, libc::ENOTDIR);
    refuses(
        "another volume",
        Path::new("/proc/self"),
        &store,
        libc::EXDEV,
    );
    fs::write(other.join("x"), "x").unwrap();
    refuses("a used store", &top, &other, libc::ENOTEMPTY);
    let sandboxed = Command::new("sandbox")
        .args(["run", "--write=.", "undo", "run", "true"])
        .current_dir(&top)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&sandboxed.stderr).into_owned();
    check.that(
        &format!("not in a sandbox: {text}"),
        text.contains("Operation not permitted") && sandboxed.status.code() == Some(125),
    );

    let fd = restore_point(&top, &store);
    check.that(&format!("a restore point: {fd:?}"), fd.is_ok());
    let Ok(fd) = fd else { return };
    let inside = |path: &str| store.join(path).exists();
    let number = fs::metadata(top.join("file")).unwrap().ino();
    let dir = fs::metadata(top.join("dir")).unwrap().ino();
    let deep = fs::metadata(top.join("dir/deep")).unwrap().ino();
    let _ = File::options().append(true).open(top.join("dir/inner"));
    let _ = fs::read(top.join("file"));
    check.that("reading keeps nothing", !inside(&format!("files/{number}")));
    fs::write(top.join("new"), "new").unwrap();
    fs::write(top.join("new"), "newer").unwrap();
    let kept = fs::read_dir(store.join("files")).unwrap().count();
    check.that("only files that were there", kept == 1);
    fs::write(top.join("file"), "other").unwrap();
    let old = fs::read_to_string(store.join(format!("files/{number}")));
    check.that("the old contents", old.is_ok_and(|text| text == "old"));
    let moved = fs::rename(top.join("dir"), other.join("dir"));
    let moved = moved.err().and_then(|err| err.raw_os_error());
    check.that("no directory moves out", moved == Some(libc::EXDEV));
    let moved = fs::rename(&other, top.join("other"));
    let moved = moved.err().and_then(|err| err.raw_os_error());
    check.that("and none moves in", moved == Some(libc::EXDEV));
    fs::rename(top.join("dir"), top.join("renamed")).unwrap();
    check.that("directories move inside", !inside(&format!("dirs/{dir}")));
    fs::remove_dir(top.join("renamed/deep")).unwrap();
    check.that("one that is gone", inside(&format!("gone/{deep}")));
    check.that("the names above it", inside(&format!("dirs/{dir}")));
    check.that("not ended", !inside("ended"));
    // SAFETY: Nobody else has this descriptor.
    unsafe { libc::close(fd as i32) };
    check.that("ended", inside("ended"));
    fs::remove_file(top.join("renamed/inner")).unwrap();
    fs::write(top.join("later"), "later").unwrap();
    let kept = fs::read_dir(store.join("files")).unwrap().count();
    check.that("nothing is kept later", kept == 2);
    fs::remove_dir_all(&place).unwrap();
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1).map(|arg| arg.parse().unwrap_or(1));
    let (rounds, first) = (args.next().unwrap_or(30), args.next().unwrap_or(1));
    let mut check = Check {
        passed: 0,
        failed: 0,
    };
    let home = PathBuf::from(env::var_os("HOME").unwrap_or_else(|| "/root".into()));
    rules(&mut check, &home);
    rules(&mut check, Path::new("/tmp"));
    for seed in first..first + rounds {
        round(&mut check, &home, seed);
        if check.failed > 0 {
            break;
        }
    }
    println!(
        "undo_check: {} passed, {} failed",
        check.passed, check.failed
    );
    ExitCode::from(u8::from(check.failed > 0))
}
