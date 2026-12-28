//! Does many things with volumes as the kernel does them, compares them with what should be there, and
//! cuts the power. The checker of `fsck` then looks at them, which has code of its own.
//!
//! The numbers are always the same ones, so that a failure can be repeated. `ROUNDS=20` does so many
//! times as much, with other numbers.

use std::{
    cell::Cell,
    collections::BTreeMap,
    fmt,
    ops::{Deref, DerefMut},
    sync::{
        Arc, Mutex, MutexGuard, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use super::{
    Disk,
    check::check,
    make::{Wanted, make},
};
use ristux_ext2::{Content, Error, Host, Kind, Lock, New, PAGE, Page, Purpose, Result, Volume};

/// Counts up from a number in a way that looks random.
#[derive(Clone)]
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }

    fn below(&mut self, end: usize) -> usize {
        self.next() as usize % end
    }

    fn one_in(&mut self, count: usize) -> bool {
        self.below(count) == 0
    }
}

thread_local! {
    /// Whether this thread may use the whole volume, and how much of it the thread has filled.
    static IS_OWNER: Cell<bool> = const { Cell::new(true) };
    static SPACE: Cell<i64> = const { Cell::new(0) };
}

/// The tests here, as a system that uses volumes.
struct Tests;

impl Host for Tests {
    type Disk = Memory;
    type Page = Sheet;
    type Lock<T: Send> = Guard<T>;

    fn now() -> u64 {
        1_798_231_522_000_000_000
    }

    fn say(_: fmt::Arguments) {}

    fn wake_saver() {}

    fn thread() -> usize {
        thread() as usize
    }

    fn note_dead() {}

    fn may_use_reserve() -> bool {
        IS_OWNER.get()
    }

    fn count_space(bytes: i64) {
        SPACE.set(SPACE.get() + bytes);
    }
}

/// A mutex that notices when a thread takes it twice, which would stop the kernel for ever.
struct Guard<T> {
    mutex: Mutex<T>,
    /// The number of the thread that has it.
    owner: AtomicU64,
}

struct Held<'a, T>(MutexGuard<'a, T>, &'a AtomicU64);

fn thread() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static NUMBER: Cell<u64> = Cell::new(NEXT.fetch_add(1, Ordering::Relaxed));
    }
    NUMBER.get()
}

impl<T> Lock<T> for Guard<T> {
    fn new(value: T) -> Self {
        Self {
            mutex: Mutex::new(value),
            owner: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> impl DerefMut<Target = T> {
        assert_ne!(
            self.owner.load(Ordering::Relaxed),
            thread(),
            "a lock is taken twice"
        );
        let held = self.mutex.lock().expect("nobody has panicked");
        self.owner.store(thread(), Ordering::Relaxed);
        Held(held, &self.owner)
    }

    fn get_mut(&mut self) -> &mut T {
        self.mutex.get_mut().unwrap()
    }
}

impl<T> Deref for Held<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for Held<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        self.1.store(0, Ordering::Relaxed);
    }
}

struct Sheet(Box<[u8; PAGE]>);

impl Page for Sheet {
    fn new() -> Option<Self> {
        Some(Self(Box::new([0xa5; PAGE])))
    }

    fn bytes(&self) -> &[u8; PAGE] {
        &self.0
    }

    fn bytes_mut(&mut self) -> &mut [u8; PAGE] {
        &mut self.0
    }
}

struct Bytes {
    now: Vec<u8>,
    /// What is on the disk for good, and what was written after that.
    safe: Vec<u8>,
    writes: Vec<(usize, Vec<u8>)>,
    /// After how many more writes the power fails, and what is left then.
    cut_in: Option<(usize, Random)>,
    wreck: Option<Vec<u8>>,
}

struct Memory(Mutex<Bytes>);

impl Memory {
    fn new(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Bytes {
            now: bytes.clone(),
            safe: bytes,
            writes: Vec::new(),
            cut_in: None,
            wreck: None,
        })))
    }

    fn bytes(&self) -> MutexGuard<'_, Bytes> {
        self.0.lock().unwrap()
    }
}

impl Bytes {
    /// Of what was written since the last flush, any part can be there.
    fn cut(&self, random: &mut Random) -> Vec<u8> {
        let mut left = self.safe.clone();
        for (place, input) in &self.writes {
            for (index, sector) in input.chunks(512).enumerate() {
                if !random.one_in(3) {
                    left[place + index * 512..][..sector.len()].copy_from_slice(sector);
                }
            }
        }
        left
    }
}

impl ristux_ext2::Disk for Memory {
    fn read(&self, sector: u64, output: &mut [u8]) -> Result<()> {
        let start = sector as usize * 512;
        let bytes = self.bytes();
        let there = bytes.now.get(start..start + output.len());
        output.copy_from_slice(there.ok_or(Error::Disk)?);
        Ok(())
    }

    fn write(&self, sector: u64, input: &[u8]) -> Result<()> {
        assert_eq!(input.len() % 512, 0);
        let start = sector as usize * 512;
        let mut bytes = self.bytes();
        let there = bytes.now.get_mut(start..start + input.len());
        there.ok_or(Error::Disk)?.copy_from_slice(input);
        bytes.writes.push((start, input.to_vec()));
        match bytes.cut_in.take() {
            Some((0, mut random)) => bytes.wreck = Some(bytes.cut(&mut random)),
            Some((count, random)) => bytes.cut_in = Some((count - 1, random)),
            None => {}
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        let bytes = &mut *self.bytes();
        for (place, input) in bytes.writes.drain(..) {
            bytes.safe[place..place + input.len()].copy_from_slice(&input);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Thing {
    Directory,
    /// Several names can be the same file.
    File(usize),
    Link(String),
}

/// What should be there. The first directory has the empty path.
#[derive(Clone, Default)]
struct Model {
    names: BTreeMap<String, Thing>,
    files: BTreeMap<usize, Vec<u8>>,
    next: usize,
}

impl Model {
    fn paths(&self, is_wanted: impl Fn(&Thing) -> bool) -> Vec<String> {
        let names = self.names.iter().filter(|(_, thing)| is_wanted(thing));
        names.map(|(path, _)| path.clone()).collect()
    }

    fn has_inside(&self, path: &str) -> bool {
        let start = format!("{path}/");
        self.names.keys().any(|other| other.starts_with(&start))
    }

    /// Forgets files that have no name.
    fn clean(&mut self, open: &[(u64, usize)]) {
        let names = &self.names;
        self.files.retain(|id, _| {
            names.values().any(|thing| *thing == Thing::File(*id))
                || open.iter().any(|(_, other)| other == id)
        });
    }
}

type Mounted = Volume<Tests>;

fn mount(bytes: Vec<u8>) -> (Arc<Memory>, Mounted) {
    let disk = Memory::new(bytes);
    let sectors = disk.bytes().now.len() as u64 / 512;
    let volume =
        Volume::mount(disk.clone(), 0, sectors, Purpose::default()).expect("the volume opens");
    (disk, volume)
}

fn with_file<T>(bytes: &[u8], f: impl FnOnce(&Disk) -> T) -> (Vec<u8>, T) {
    use std::io::{Read, Seek, Write};
    let mut file = tempfile().expect("a file");
    file.write_all(bytes).unwrap();
    let disk = Disk::new(file.try_clone().unwrap()).unwrap();
    let result = f(&disk);
    let mut after = Vec::new();
    file.rewind().unwrap();
    file.read_to_end(&mut after).unwrap();
    (after, result)
}

/// A file without a name.
fn tempfile() -> std::io::Result<std::fs::File> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("ristux-ext2-{}-{number}", std::process::id()));
    let mut options = std::fs::File::options();
    let file = options
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(path)?;
    Ok(file)
}

fn new_volume(len: usize, block: usize, has_journal: bool) -> Vec<u8> {
    let wanted = Wanted {
        block: Some(block),
        bytes_per_inode: Some(2048),
        has_journal,
        ..Wanted::default()
    };
    // Old contents must never show up.
    let (bytes, made) = with_file(&vec![0xe7; len], |disk| make(disk, &wanted).map(|_| ()));
    made.expect("a new volume");
    bytes
}

fn assert_sound(bytes: &[u8], when: &str) {
    let (_, report) = with_file(bytes, |disk| check(disk, false));
    let report = report.unwrap_or_else(|_| panic!("no volume {when}"));
    assert!(report.problems.is_empty(), "{when}: {:#?}", report.problems);
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn find(volume: &Mounted, path: &str) -> u64 {
    let names = path.split('/').filter(|name| !name.is_empty());
    names.fold(volume.root(), |ino, name| {
        let found = volume.lookup(ino, name).unwrap();
        found.unwrap_or_else(|| panic!("no {name} of {path}"))
    })
}

fn contents(volume: &Mounted, ino: u64) -> Vec<u8> {
    let size = volume.info(ino).unwrap().size as usize;
    let mut all = vec![0x5a; size + 100];
    let mut len = 0;
    loop {
        match volume.read(ino, len as u64, &mut all[len..]).unwrap() {
            0 => break,
            count => len += count,
        }
    }
    assert_eq!(len, size);
    all.truncate(len);
    all
}

/// Everything on a volume, with the numbers of files.
fn collect(volume: &Mounted) -> BTreeMap<String, (Kind, u64)> {
    let mut all = BTreeMap::new();
    let mut left = vec![(String::new(), volume.root())];
    while let Some((path, directory)) = left.pop() {
        for entry in volume.list(directory).unwrap() {
            if path.is_empty() && entry.name == "lost+found" {
                continue;
            }
            let path = match path.as_str() {
                "" => entry.name.clone(),
                _ => format!("{path}/{}", entry.name),
            };
            assert_eq!(
                volume.lookup(directory, &entry.name).unwrap(),
                Some(entry.ino),
                "{path}"
            );
            assert_eq!(volume.info(entry.ino).unwrap().kind, entry.kind, "{path}");
            if entry.kind == Kind::Directory {
                assert_eq!(volume.lookup(entry.ino, "..").unwrap(), Some(directory));
                left.push((path.clone(), entry.ino));
            }
            assert!(
                all.insert(path, (entry.kind, entry.ino)).is_none(),
                "a name twice"
            );
        }
    }
    all
}

/// Compares names and sizes, and the contents of files with `is_right`.
fn compare(
    volume: &Mounted,
    model: &Model,
    is_right: impl Fn(usize, &[u8]) -> bool,
) -> std::result::Result<(), String> {
    let found = collect(volume);
    if !found.keys().eq(model.names.keys()) {
        let missing = model.names.keys().filter(|path| !found.contains_key(*path));
        let missing: Vec<_> = missing.take(5).collect();
        return Err(format!(
            "{} names instead of {}, without {missing:?}",
            found.len(),
            model.names.len()
        ));
    }
    let mut numbers = BTreeMap::new();
    for (path, (kind, ino)) in &found {
        let is_same = match (&model.names[path], kind) {
            (Thing::Directory, Kind::Directory) => true,
            (Thing::Link(target), Kind::Symlink) => {
                volume.read_link(*ino) == Ok(target.clone().into_bytes())
            }
            (Thing::File(id), Kind::File) => {
                let links = model
                    .names
                    .values()
                    .filter(|thing| **thing == Thing::File(*id))
                    .count();
                let info = volume.info(*ino).unwrap();
                let (wanted, found) = (&model.files[id], contents(volume, *ino));
                let known = *numbers.entry(*id).or_insert(*ino);
                if (known, info.links as usize, found.len()) != (*ino, links, wanted.len()) {
                    return Err(format!(
                        "{path} is file {ino} with {} links and {} bytes, not {known} with {links} and {}",
                        info.links,
                        found.len(),
                        wanted.len()
                    ));
                }
                if !is_right(*id, &found) {
                    let differs = |at: &usize| wanted[*at] != found[*at];
                    let count = (0..wanted.len()).filter(differs).count();
                    let first = (0..wanted.len()).find(differs).unwrap_or(0);
                    let bytes = &found[first..found.len().min(first + 16)];
                    return Err(format!(
                        "{path} ({ino}) differs in {count} of {} bytes from {first}: {bytes:x?}",
                        wanted.len()
                    ));
                }
                true
            }
            _ => false,
        };
        if !is_same {
            return Err(format!("{path} is not what it should be"));
        }
    }
    Ok(())
}

fn assert_same(volume: &Mounted, model: &Model, when: &str) {
    let result = compare(volume, model, |id, found| model.files[&id] == found);
    assert_eq!(result, Ok(()), "{when}");
}

/// Frees the space of files that nobody can use any more, or only a part of it.
fn bury(volume: &Mounted, steps: usize) {
    for _ in 0..steps {
        let Some(ino) = volume.next_dead() else {
            return;
        };
        while !volume.bury(ino).unwrap() {
            volume.prepare().unwrap();
        }
    }
}

/// Saves what has changed. `empties` also puts everything from the journal in its place.
fn save(volume: &mut Mounted, empties: bool) {
    volume.prepare().unwrap();
    if let Some(work) = volume.begin_saving().unwrap() {
        let result = work.run();
        drop(volume.finish_saving(work, result));
    }
    if empties && let Some(work) = volume.begin_emptying() {
        let result = work.run();
        drop(volume.finish_saving(work, result));
    }
}

fn name(random: &mut Random) -> String {
    let number = random.below(900);
    match random.below(4) {
        0 => format!("{number}"),
        1 => format!("{number}{}", "-long".repeat(number % 48)),
        2 => format!("ñandú {number} 日本語"),
        _ => format!("x{number}.tar.gz"),
    }
}

struct Session {
    volume: Mounted,
    model: Model,
    /// Files that are open, and which ones of the model they are.
    open: Vec<(u64, usize)>,
    /// What was in files at some time since this was emptied.
    versions: Vec<(usize, Vec<u8>)>,
}

impl Session {
    fn new(volume: Mounted, model: Model) -> Self {
        let (open, versions) = (Vec::new(), Vec::new());
        Self {
            volume,
            model,
            open,
            versions,
        }
    }

    fn pick(&self, random: &mut Random, is_wanted: impl Fn(&Thing) -> bool) -> Option<String> {
        let paths = self.model.paths(is_wanted);
        (!paths.is_empty()).then(|| paths[random.below(paths.len())].clone())
    }

    /// A directory, which most of the time is the same one, so that it gets large.
    fn directory(&self, random: &mut Random) -> String {
        if self.model.names.get("large") == Some(&Thing::Directory) && !random.one_in(4) {
            return "large".into();
        }
        let directory = self.pick(random, |thing| *thing == Thing::Directory);
        directory
            .filter(|path| path.len() < 600)
            .unwrap_or_default()
    }

    fn new_path(&self, random: &mut Random) -> String {
        match self.directory(random).as_str() {
            "" => name(random),
            directory => format!("{directory}/{}", name(random)),
        }
    }

    fn create(&mut self, random: &mut Random) {
        let path = self.new_path(random);
        let target = "somewhere/else/".repeat(1 + random.below(8));
        let (thing, content) = match random.below(12) {
            0 => (Thing::Directory, Content::Directory),
            1 => (Thing::Link(target.clone()), Content::Symlink(&target)),
            _ => (Thing::File(self.model.next), Content::File),
        };
        let (directory, name) = split(&path);
        let directory = find(&self.volume, directory);
        let new = New {
            content,
            owner: 1000,
            group: 100,
            mode: 0o644,
        };
        let result = self.volume.create(directory, name, &new);
        if self.model.names.contains_key(&path) {
            assert_eq!(result, Err(Error::Exists));
        } else if result.is_ok() {
            if let Thing::File(id) = thing {
                self.model.files.insert(id, Vec::new());
                self.model.next += 1;
            }
            self.model.names.insert(path, thing);
        } else {
            assert_eq!(result, Err(Error::NoSpace));
        }
    }

    fn change_contents(&mut self, random: &mut Random) {
        let file = match self.open.is_empty() || random.one_in(2) {
            true => self
                .pick(random, |thing| matches!(thing, Thing::File(_)))
                .map(|path| {
                    let Thing::File(id) = self.model.names[&path] else {
                        unreachable!()
                    };
                    (find(&self.volume, &path), id)
                }),
            false => Some(self.open[random.below(self.open.len())]),
        };
        let Some((ino, id)) = file else {
            return;
        };
        let model = self.model.files.get_mut(&id).expect("a file of the model");
        let len = model.len();
        match random.below(10) {
            0 => {
                let size = random.below(len * 3 / 2 + 5000);
                let result = self.volume.set_size(ino, size as u64);
                match result {
                    Ok(()) => model.resize(size, 0),
                    Err(err) => assert_eq!(err, Error::NoSpace),
                }
            }
            1 if len > 0 => {
                let start = random.below(len);
                let end = start + random.below(len - start) + 1;
                let mut at = start as u64;
                while at < end as u64 {
                    at = self.volume.punch(ino, at, end as u64).unwrap();
                }
                model[start..end].fill(0);
            }
            2 => {
                let end = (len + random.below(20_000)) as u64;
                let mut at = len as u64;
                while at < end {
                    match self.volume.allocate(ino, at, end) {
                        Ok(next) => at = next,
                        Err(err) => {
                            assert_eq!(err, Error::NoSpace);
                            break;
                        }
                    }
                    model.resize(at as usize, 0);
                }
            }
            _ => {
                let offset = match random.below(4) {
                    0 => random.below(len + 1),
                    1 => len + random.below(300_000),
                    _ => len,
                };
                let most = if random.one_in(20) { 400_000 } else { 6000 };
                let input: Vec<u8> = (0..1 + random.below(most))
                    .map(|_| random.next() as u8)
                    .collect();
                match self.volume.write(ino, offset as u64, &input) {
                    Ok(count) => {
                        model.resize(len.max(offset + count), 0);
                        model[offset..offset + count].copy_from_slice(&input[..count]);
                    }
                    Err(err) => assert_eq!(err, Error::NoSpace),
                }
            }
        }
        self.versions.push((id, model.clone()));
    }

    fn remove(&mut self, random: &mut Random) {
        let Some(path) = self.pick(random, |_| true) else {
            return;
        };
        let (directory, name) = split(&path);
        let directory = find(&self.volume, directory);
        if self.model.names[&path] != Thing::Directory {
            assert_eq!(
                self.volume.remove_directory(directory, name),
                Err(Error::NotDirectory)
            );
            assert_eq!(self.volume.unlink(directory, name), Ok(()));
            self.model.names.remove(&path);
        } else {
            assert_eq!(self.volume.unlink(directory, name), Err(Error::IsDirectory));
            let result = self.volume.remove_directory(directory, name);
            match self.model.has_inside(&path) {
                true => assert_eq!(result, Err(Error::NotEmpty)),
                false => {
                    assert_eq!(result, Ok(()));
                    self.model.names.remove(&path);
                }
            }
        }
        assert_eq!(
            self.volume.lookup(directory, name).unwrap().is_some(),
            self.model.names.contains_key(&path)
        );
    }

    fn link(&mut self, random: &mut Random) {
        let Some(path) = self.pick(random, |thing| matches!(thing, Thing::File(_))) else {
            return;
        };
        let new = self.new_path(random);
        let ino = find(&self.volume, &path);
        let (directory, name) = split(&new);
        let directory = find(&self.volume, directory);
        let result = self.volume.link(directory, name, ino);
        if self.model.names.contains_key(&new) {
            assert_eq!(result, Err(Error::Exists));
        } else if result.is_ok() {
            self.model
                .names
                .insert(new, self.model.names[&path].clone());
        } else {
            assert_eq!(result, Err(Error::NoSpace));
        }
    }

    fn rename(&mut self, random: &mut Random) {
        let Some(old) = self.pick(random, |_| true) else {
            return;
        };
        let new = match random.one_in(3) {
            true => self.pick(random, |_| true).unwrap_or_default(),
            false => self.new_path(random),
        };
        // The layer above notices these.
        if new == old || new.starts_with(&format!("{old}/")) || old.starts_with(&format!("{new}/"))
        {
            return;
        }
        let (moved, there) = (
            self.model.names[&old].clone(),
            self.model.names.get(&new).cloned(),
        );
        let is_directory = moved == Thing::Directory;
        let ((from, old_name), (to, new_name)) = (split(&old), split(&new));
        let (from, to) = (find(&self.volume, from), find(&self.volume, to));
        let result = self.volume.rename(from, old_name, to, new_name);
        match &there {
            Some(there) if *there == moved && !is_directory => {
                // Two names of the same file, which both stay.
                if matches!(moved, Thing::File(_)) {
                    assert_eq!(result, Ok(()));
                    return;
                }
            }
            Some(Thing::Directory) if !is_directory => {
                return assert_eq!(result, Err(Error::IsDirectory));
            }
            Some(there) if is_directory && *there != Thing::Directory => {
                return assert_eq!(result, Err(Error::NotDirectory));
            }
            Some(Thing::Directory) if self.model.has_inside(&new) => {
                return assert_eq!(result, Err(Error::NotEmpty));
            }
            _ => {}
        }
        if result == Err(Error::NoSpace) {
            return;
        }
        assert_eq!(result, Ok(()), "{old} to {new}");
        let start = format!("{old}/");
        let inside: Vec<String> = self
            .model
            .names
            .keys()
            .filter(|path| path.starts_with(&start))
            .cloned()
            .collect();
        for path in inside {
            let thing = self.model.names.remove(&path).unwrap();
            self.model
                .names
                .insert(format!("{new}/{}", &path[start.len()..]), thing);
        }
        self.model.names.remove(&old);
        self.model.names.insert(new, moved);
    }

    /// Opens or closes a file. One that is open stays after its last name is gone.
    fn open_or_close(&mut self, random: &mut Random) {
        if self.open.len() > 5 || !self.open.is_empty() && random.one_in(2) {
            let (ino, id) = self.open.swap_remove(random.below(self.open.len()));
            assert!(
                contents(&self.volume, ino) == self.model.files[&id],
                "an open file"
            );
            self.volume.release(ino).unwrap();
        } else if let Some(path) = self.pick(random, |thing| matches!(thing, Thing::File(_)))
            && let Thing::File(id) = self.model.names[&path]
        {
            let ino = find(&self.volume, &path);
            assert!(self.volume.retain(ino));
            self.open.push((ino, id));
        }
    }

    fn step(&mut self, random: &mut Random) {
        self.volume.prepare().unwrap();
        match random.below(24) {
            0..9 => self.create(random),
            9..15 => self.change_contents(random),
            15..18 => self.remove(random),
            18..20 => self.rename(random),
            20 => self.link(random),
            _ => self.open_or_close(random),
        }
        self.model.clean(&self.open);
        // Changes can be saved, or the power can fail, before their space is free.
        if !random.one_in(4) {
            bury(&self.volume, 10);
        }
    }

    fn close_all(&mut self) {
        for (ino, _) in std::mem::take(&mut self.open) {
            self.volume.release(ino).unwrap();
        }
        bury(&self.volume, usize::MAX);
        self.model.clean(&[]);
    }

    fn add_large_directory(&mut self) {
        let root = self.volume.root();
        let new = New {
            content: Content::Directory,
            owner: 0,
            group: 0,
            mode: 0o755,
        };
        self.volume.prepare().unwrap();
        self.volume.create(root, "large", &new).unwrap();
        self.model.names.insert("large".into(), Thing::Directory);
    }
}

fn rounds() -> u64 {
    let wanted = std::env::var("ROUNDS").ok();
    wanted.map_or(1, |text| text.parse().expect("ROUNDS is a number"))
}

/// Runs a test with several numbers to begin with, some at the same time.
fn with_numbers(count: u64, test: impl Fn(&mut Random) + Sync) {
    let next = Mutex::new(1..=count * rounds());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(number) = { next.lock().unwrap().next() } {
                    println!("number {number}");
                    test(&mut Random(number.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
                }
            });
        }
    });
}

/// Without power cuts, everything is there after each mount, with and without a journal.
#[test]
fn everything_stays() {
    with_numbers(16, |random| {
        let block = [1024, 2048, 4096][random.below(3)];
        let has_journal = random.one_in(2);
        let mut bytes = new_volume((10 + random.below(8)) << 20, block, has_journal);
        let mut model = Model::default();
        for round in 0..4 {
            let (disk, volume) = mount(bytes);
            assert_same(&volume, &model, "after a mount");
            let mut session = Session::new(volume, model);
            if round == 0 {
                session.add_large_directory();
            }
            for _ in 0..600 {
                session.step(random);
                if random.one_in(60) {
                    save(&mut session.volume, random.one_in(3));
                }
            }
            assert_same(&session.volume, &session.model, "in use");
            session.close_all();
            session.volume.prepare().unwrap();
            session.volume.sync(true).unwrap();
            model = session.model;
            drop(session.volume);
            bytes = std::mem::take(&mut disk.bytes().now);
            assert_sound(&bytes, "after a round");
        }
    });
}

/// With a journal, a volume is always as it was after one of the last two times that it was saved.
#[test]
fn power_cuts() {
    with_numbers(40, |random| {
        let block = [1024, 4096][random.below(2)];
        let mut bytes = new_volume((10 + random.below(6)) << 20, block, true);
        let mut model = Model::default();
        for round in 0..4 {
            let (disk, volume) = mount(bytes);
            let mut session = Session::new(volume, model);
            if round == 0 {
                session.add_large_directory();
            }
            save(&mut session.volume, false);
            for _ in 0..random.below(4) {
                (0..random.below(200)).for_each(|_| session.step(random));
                save(&mut session.volume, random.one_in(3));
            }
            let mut old = session.model.clone();
            session.versions.clear();
            (0..1 + random.below(200)).for_each(|_| session.step(random));
            let mut new = session.model.clone();
            disk.bytes().cut_in = Some((random.below(40), random.clone()));
            save(&mut session.volume, random.one_in(2));
            let wreck = {
                let bytes = disk.bytes();
                bytes.wreck.clone().unwrap_or_else(|| bytes.cut(random))
            };

            let (disk, mut volume) = mount(wreck);
            // Nobody has these files open any more.
            old.clean(&[]);
            new.clean(&[]);
            let is_new = compare(&volume, &new, |id, found| new.files[&id] == found);
            // Contents go to their places before the names, so some of them can be newer.
            let is_old = compare(&volume, &old, |id, found| {
                let versions = session.versions.iter().filter(|(other, _)| *other == id);
                let versions: Vec<_> = versions
                    .map(|(_, bytes)| bytes)
                    .chain([&old.files[&id]])
                    .collect();
                let is_known =
                    |(at, byte)| versions.iter().any(|bytes| bytes.get(at) == Some(byte));
                found.iter().enumerate().all(is_known)
            });
            assert!(
                is_new.is_ok() || is_old.is_ok(),
                "neither {is_new:?} nor {is_old:?}"
            );
            model = if is_new.is_ok() { new } else { old };
            // What is there now counts from here on.
            for (path, (kind, ino)) in collect(&volume) {
                if let (Thing::File(id), Kind::File) = (&model.names[&path], kind) {
                    model.files.insert(*id, contents(&volume, ino));
                }
            }
            volume.prepare().unwrap();
            volume.sync(true).unwrap();
            drop(volume);
            bytes = std::mem::take(&mut disk.bytes().now);
            assert_sound(&bytes, "after a power cut");
        }
    });
}

/// Volumes come from strangers. Whatever is on them, they may only give errors.
#[test]
fn damaged_volumes() {
    with_numbers(60, |random| {
        let mut bytes = new_volume(2 << 20, 1024, false);
        {
            let (disk, volume) = mount(bytes);
            let mut session = Session::new(volume, Model::default());
            session.add_large_directory();
            (0..300).for_each(|_| session.step(random));
            session.close_all();
            session.volume.sync(true).unwrap();
            drop(session.volume);
            bytes = std::mem::take(&mut disk.bytes().now);
        }
        for _ in 0..12 {
            let mut bytes = bytes.clone();
            for _ in 0..1 + random.below(30) {
                // Most of what matters is at the start.
                let end = if random.one_in(3) {
                    bytes.len()
                } else {
                    400 << 10
                };
                let at = 1024 + random.below(end - 1024);
                bytes[at] = [0, 1, 0x7f, 0xff, random.next() as u8][random.below(5)];
            }
            let sectors = bytes.len() as u64 / 512;
            let Ok(mut volume) = Mounted::mount(Memory::new(bytes), 0, sectors, Purpose::default())
            else {
                continue;
            };
            let mut left = vec![volume.root()];
            let mut seen = Vec::new();
            while let Some(directory) = left.pop() {
                if seen.contains(&directory) || seen.len() > 200 {
                    continue;
                }
                seen.push(directory);
                for entry in volume.list(directory).unwrap_or_default() {
                    let _ = volume.lookup(directory, &entry.name);
                    let _ = volume.read_link(entry.ino);
                    let mut buffer = vec![0; 5000];
                    let size = volume.info(entry.ino).map_or(0, |info| info.size);
                    for offset in [0, 9000, size / 2, size.saturating_sub(100)] {
                        let _ = volume.read(entry.ino, offset, &mut buffer);
                    }
                    if entry.kind == Kind::Directory {
                        left.push(entry.ino);
                    }
                }
                for name in ["a", "b", "x1.tar.gz"] {
                    let new = New {
                        content: Content::File,
                        owner: 0,
                        group: 0,
                        mode: 0o644,
                    };
                    let _ = volume.prepare();
                    if let Ok(ino) = volume.create(directory, name, &new) {
                        let _ = volume.write(ino, 70_000, &[7; 9000]);
                    }
                    let _ = volume.unlink(directory, name);
                    while let Some(ino) = volume.next_dead() {
                        while volume.bury(ino) == Ok(false) {}
                    }
                }
            }
            let _ = volume.sync(true);
        }
    });
}

/// What a link leads to, which is too long for the inode.
const TARGET: &str = "../0123456789/0123456789/0123456789/0123456789/0123456789/0123456789";

/// Nobody has these open, so they can go at any time, but nothing else may show up in them.
fn look_at_changing(volume: &Mounted, common: u64) {
    for number in 0..4 {
        if let Some(ino) = volume.lookup(common, &format!("link-{number}")).unwrap() {
            let target = volume.read_link(ino);
            let is_whole = |text: &Vec<u8>| *text == TARGET.as_bytes();
            assert!(target == Err(Error::Stale) || target.as_ref().is_ok_and(is_whole));
        }
        if let Some(ino) = volume.lookup(common, &format!("dir-{number}")).unwrap() {
            match volume.list(ino) {
                Ok(entries) => assert!(entries.iter().all(|entry| entry.name == "file")),
                Err(err) => assert_eq!(err, Error::Stale),
            }
        }
    }
}

/// What one thread does in a directory of its own, and in one that all share.
fn work(
    volume: &RwLock<Mounted>,
    shared: &Mutex<()>,
    number: usize,
    random: &mut Random,
) -> BTreeMap<String, Vec<u8>> {
    let new = |content| New {
        content,
        owner: 0,
        group: 0,
        mode: 0o755,
    };
    let (own, common) = {
        let volume = volume.read().unwrap();
        (
            find(&volume, &format!("own{number}")),
            find(&volume, "common"),
        )
    };
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for round in 0..700 {
        // The kernel shares the volume in the same way, and also has a lock for each file.
        let volume = volume.read().unwrap();
        volume.prepare().unwrap();
        let old = (!files.is_empty())
            .then(|| files.keys().nth(random.below(files.len())).unwrap().clone());
        look_at_changing(&volume, common);
        match (random.below(11), old) {
            // Others look at these while they go.
            (10, _) => {
                let _shared = shared.lock().unwrap();
                let (dir, link) = (format!("dir-{number}"), format!("link-{number}"));
                let inner = volume
                    .create(common, &dir, &new(Content::Directory))
                    .unwrap();
                volume.create(inner, "file", &new(Content::File)).unwrap();
                volume
                    .create(common, &link, &new(Content::Symlink(TARGET)))
                    .unwrap();
                volume.unlink(inner, "file").unwrap();
                volume.remove_directory(common, &dir).unwrap();
                volume.unlink(common, &link).unwrap();
            }
            (0..3, _) | (_, None) => {
                let name = format!("{number}-{round}");
                let ino = volume.create(own, &name, &new(Content::File)).unwrap();
                assert!(volume.retain(ino));
                let bytes = vec![random.next() as u8; 1 + random.below(30_000)];
                assert_eq!(volume.write(ino, 0, &bytes), Ok(bytes.len()));
                volume.release(ino).unwrap();
                files.insert(name, bytes);
            }
            (3..5, Some(name)) => {
                let ino = find(&volume, &format!("own{number}/{name}"));
                let bytes = files.get_mut(&name).unwrap();
                let more = vec![random.next() as u8; 1 + random.below(300)];
                assert_eq!(volume.write(ino, bytes.len() as u64, &more), Ok(more.len()));
                bytes.extend(more);
            }
            (5, Some(name)) => {
                let new = format!("{name}+");
                volume.rename(own, &name, own, &new).unwrap();
                files.insert(new, files[&name].clone());
                files.remove(&name);
            }
            (6, Some(name)) => {
                let ino = find(&volume, &format!("own{number}/{name}"));
                volume.set_size(ino, 0).unwrap();
                files.insert(name, Vec::new());
            }
            (7, Some(name)) => {
                // What another thread sees in the common directory is always a whole file.
                let _shared = shared.lock().unwrap();
                let ino = find(&volume, &format!("own{number}/{name}"));
                volume.link(common, &name, ino).unwrap();
                for entry in volume.list(common).unwrap() {
                    assert_eq!(volume.lookup(common, &entry.name), Ok(Some(entry.ino)));
                    assert!(volume.info(entry.ino).unwrap().links > 1);
                }
                volume.unlink(common, &name).unwrap();
            }
            (_, Some(name)) => {
                let ino = find(&volume, &format!("own{number}/{name}"));
                assert!(contents(&volume, ino) == files[&name], "{name}");
                volume.unlink(own, &name).unwrap();
                assert_eq!(volume.lookup(own, &name), Ok(None));
                files.remove(&name);
            }
        }
        bury(&volume, 2);
    }
    // Each thread has to do this for what it has deleted itself.
    bury(&volume.read().unwrap(), usize::MAX);
    files
}

/// Several threads change a volume at the same time while another one saves it. At the end,
/// everything is there, and also the counts of what is free are right. If the power fails at some
/// moment, nothing is damaged.
#[test]
fn several_threads() {
    with_numbers(4, |random| {
        let block = [1024, 4096][random.below(2)];
        let (disk, mut volume) = mount(new_volume(48 << 20, block, true));
        volume.prepare().unwrap();
        for name in ["common", "own0", "own1", "own2", "own3"] {
            let new = New {
                content: Content::Directory,
                owner: 0,
                group: 0,
                mode: 0o755,
            };
            volume.create(volume.root(), name, &new).unwrap();
        }
        save(&mut volume, true);
        disk.bytes().cut_in = Some((random.below(2000), random.clone()));
        let volume = RwLock::new(volume);
        let (shared, has_ended) = (Mutex::new(()), Mutex::new(false));
        let mut randoms: Vec<_> = (0..4).map(|_| Random(random.next() | 1)).collect();
        let files: Vec<_> = std::thread::scope(|scope| {
            let threads = randoms.iter_mut().enumerate().map(|(number, random)| {
                let (volume, shared) = (&volume, &shared);
                scope.spawn(move || work(volume, shared, number, random))
            });
            let threads: Vec<_> = threads.collect();
            let saver = scope.spawn(|| {
                while !*has_ended.lock().unwrap() {
                    let Some(work) = volume.write().unwrap().begin_saving().unwrap() else {
                        std::thread::yield_now();
                        continue;
                    };
                    let result = work.run();
                    let unused = volume.write().unwrap().finish_saving(work, result);
                    drop(unused);
                }
            });
            let results: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
            // Also after a failure.
            *has_ended.lock().unwrap() = true;
            saver.join().unwrap();
            results.into_iter().map(|result| result.unwrap()).collect()
        });
        let mut volume = volume.into_inner().unwrap();
        assert!(!volume.is_damaged());
        bury(&volume, usize::MAX);
        volume.prepare().unwrap();
        volume.sync(true).unwrap();
        drop(volume);
        let bytes = std::mem::take(&mut disk.bytes().now);
        assert_sound(&bytes, "after several threads");
        if let Some(wreck) = disk.bytes().wreck.take() {
            let (disk, mut volume) = mount(wreck);
            volume.sync(true).unwrap();
            assert_sound(&disk.bytes().now, "after a power cut with several threads");
        }
        let (_, volume) = mount(bytes);
        assert_eq!(volume.list(find(&volume, "common")).unwrap().len(), 0);
        for (number, files) in files.iter().enumerate() {
            let directory = find(&volume, &format!("own{number}"));
            assert_eq!(volume.list(directory).unwrap().len(), files.len());
            for (name, wanted) in files {
                let ino = volume.lookup(directory, name).unwrap().expect("a file");
                assert!(contents(&volume, ino) == *wanted, "{name}");
            }
        }
    });
}

/// Only the owner of a volume can fill the last part, so that others cannot stop the system. All
/// that a thread takes is counted, and comes back when its files are gone.
#[test]
fn reserved_space() {
    IS_OWNER.set(false);
    let mut bytes = new_volume(20 << 20, 4096, true);
    bytes[1024 + 8..1024 + 12].copy_from_slice(&256_u32.to_le_bytes());
    let (_, volume) = mount(bytes);
    let fill = |name: &str| {
        volume.prepare().unwrap();
        let new = New {
            content: Content::File,
            owner: 1000,
            group: 100,
            mode: 0o644,
        };
        let ino = volume.create(volume.root(), name, &new).unwrap();
        let mut at = 0;
        loop {
            match volume.write(ino, at, &[7; 65536]) {
                Ok(count) => at += count as u64,
                Err(err) => break assert_eq!(err, Error::NoSpace),
            }
        }
    };
    let before = volume.stats();
    let reserved = before.blocks_free - before.blocks_available;
    assert!(
        reserved > 200 && reserved < before.blocks / 10,
        "{before:?}"
    );
    fill("a");
    let after = volume.stats();
    assert_eq!(after.blocks_available, 0);
    assert!(
        after.blocks_free <= reserved && after.blocks_free + 20 > reserved,
        "{after:?}"
    );
    IS_OWNER.set(true);
    fill("b");
    assert_eq!(volume.stats().blocks_free, 0);
    assert_eq!(SPACE.get() as u64, before.blocks_free * 4096);
    for name in ["a", "b"] {
        volume.unlink(volume.root(), name).unwrap();
        assert_eq!(volume.lookup(volume.root(), name), Ok(None));
    }
    // Others can only have it once the disk knows.
    bury(&volume, 10);
    assert_eq!(volume.stats().blocks_free, before.blocks_free);
    assert!(volume.has_held_blocks());
    assert_eq!(SPACE.get(), 0);
}

/// What is wrong is noticed, stays on the disk until a repair, and a system does not start from it.
#[test]
fn damage_is_remembered() {
    for has_journal in [false, true] {
        let (disk, volume) = mount(new_volume(20 << 20, 1024, has_journal));
        let new = New {
            content: Content::File,
            owner: 0,
            group: 0,
            mode: 0o644,
        };
        for name in ["first", "needle", "last"] {
            volume.create(volume.root(), name, &new).unwrap();
        }
        let mut volume = volume;
        volume.sync(true).unwrap();
        assert!(!volume.is_damaged());
        drop(volume);

        // The length of the entry before the name.
        let mut bytes = std::mem::take(&mut disk.bytes().now);
        let places = bytes.windows(6).enumerate();
        let places = places.filter(|(_, part)| part == b"needle");
        for place in places.map(|(place, _)| place).collect::<Vec<_>>() {
            bytes[place - 4] = 3;
        }
        let (disk, mut volume) = mount(bytes);
        assert!(!volume.is_damaged());
        assert!(volume.lookup(volume.root(), "first").unwrap().is_some());
        assert!(volume.is_damaged());
        // With a journal, this is all that is left after a power cut.
        volume.create(volume.root(), "more", &new).unwrap();
        match has_journal {
            true => save(&mut volume, true),
            false => volume.sync(true).unwrap(),
        }
        drop(volume);

        let bytes = std::mem::take(&mut disk.bytes().now);
        let sectors = bytes.len() as u64 / 512;
        let system = Purpose {
            adds_journal: true,
            refuses_damage: true,
        };
        let refused = Mounted::mount(Memory::new(bytes.clone()), 0, sectors, system);
        assert!(matches!(refused, Err(Error::Damaged)));
        assert!(mount(bytes.clone()).1.is_damaged());
        let (bytes, report) = with_file(&bytes, |disk| check(disk, true));
        let report = report.unwrap_or_else(|_| panic!("no volume"));
        assert!(report.left == 0 && report.problems.len() > 1);
        assert_sound(&bytes, "after the repair");
        let volume = Mounted::mount(Memory::new(bytes), 0, sectors, system);
        assert!(!volume.unwrap_or_else(|_| panic!("no volume")).is_damaged());
    }
}
