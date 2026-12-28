//! Does many things with volumes as the kernel does them, compares them with what should be there, and
//! cuts the power. The checker of `fsck` then looks at them, which has code of its own.
//!
//! The numbers are always the same ones, so that a failure can be repeated. `ROUNDS=20` does so many
//! times as much, with other numbers.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    fmt,
    ops::DerefMut,
    sync::{Arc, Mutex},
};

use ristux_ext2::{Content, Error, Host, Kind, Lock, New, PAGE, Page, Result, Volume};
use super::{
    Disk,
    check::check,
    make::{Wanted, make},
};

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
}

struct Guard<T>(Mutex<T>);

impl<T> Lock<T> for Guard<T> {
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    fn lock(&self) -> impl DerefMut<Target = T> {
        // Taking one twice would stop the kernel for ever.
        self.0.try_lock().expect("the lock is free")
    }

    fn get_mut(&mut self) -> &mut T {
        self.0.get_mut().unwrap()
    }
}

struct Sheet(Box<[u8; PAGE]>);

impl Page for Sheet {
    fn new() -> Option<Self> {
        Some(Self(Box::new([0xa5; PAGE])))
    }

    fn read(&self, start: usize, output: &mut [u8]) {
        output.copy_from_slice(&self.0[start..start + output.len()]);
    }

    fn write(&mut self, start: usize, input: &[u8]) {
        self.0[start..start + input.len()].copy_from_slice(input);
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

struct Memory(RefCell<Bytes>);

impl Memory {
    fn new(bytes: Vec<u8>) -> Arc<Self> {
        Arc::new(Self(RefCell::new(Bytes {
            now: bytes.clone(),
            safe: bytes,
            writes: Vec::new(),
            cut_in: None,
            wreck: None,
        })))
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
        let bytes = self.0.borrow();
        let there = bytes.now.get(start..start + output.len());
        output.copy_from_slice(there.ok_or(Error::Disk)?);
        Ok(())
    }

    fn write(&self, sector: u64, input: &[u8]) -> Result<()> {
        assert_eq!(input.len() % 512, 0);
        let start = sector as usize * 512;
        let mut bytes = self.0.borrow_mut();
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
        let bytes = &mut *self.0.borrow_mut();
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
            names.values().any(|thing| *thing == Thing::File(*id)) || open.iter().any(|(_, other)| other == id)
        });
    }
}

type Mounted = Volume<Tests>;

fn mount(bytes: Vec<u8>) -> (Arc<Memory>, Mounted) {
    let disk = Memory::new(bytes);
    let sectors = disk.0.borrow().now.len() as u64 / 512;
    let volume = Volume::mount(disk.clone(), 0, sectors, false).expect("the volume opens");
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
    let file = options.read(true).write(true).create_new(true).open(&path)?;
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
            assert_eq!(volume.lookup(directory, &entry.name).unwrap(), Some(entry.ino), "{path}");
            assert_eq!(volume.info(entry.ino).unwrap().kind, entry.kind, "{path}");
            if entry.kind == Kind::Directory {
                assert_eq!(volume.lookup(entry.ino, "..").unwrap(), Some(directory));
                left.push((path.clone(), entry.ino));
            }
            assert!(all.insert(path, (entry.kind, entry.ino)).is_none(), "a name twice");
        }
    }
    all
}

/// Compares names and sizes, and the contents of files with `is_right`.
fn compare(volume: &Mounted, model: &Model, is_right: impl Fn(usize, &[u8]) -> bool) -> std::result::Result<(), String> {
    let found = collect(volume);
    if !found.keys().eq(model.names.keys()) {
        let missing = model.names.keys().filter(|path| !found.contains_key(*path));
        let missing: Vec<_> = missing.take(5).collect();
        return Err(format!("{} names instead of {}, without {missing:?}", found.len(), model.names.len()));
    }
    let mut numbers = BTreeMap::new();
    for (path, (kind, ino)) in &found {
        let is_same = match (&model.names[path], kind) {
            (Thing::Directory, Kind::Directory) => true,
            (Thing::Link(target), Kind::Symlink) => volume.read_link(*ino) == Ok(target.clone().into_bytes()),
            (Thing::File(id), Kind::File) => {
                let links = model.names.values().filter(|thing| **thing == Thing::File(*id)).count();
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

/// Saves what has changed. `empties` also puts everything from the journal in its place.
fn save(volume: &mut Mounted, empties: bool) {
    volume.prepare().unwrap();
    if let Some(work) = volume.begin_saving().unwrap() {
        let result = work.run();
        volume.finish_saving(work, result);
    }
    if empties && let Some(work) = volume.begin_emptying() {
        let result = work.run();
        volume.finish_saving(work, result);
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
        Self { volume, model, open, versions }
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
        directory.filter(|path| path.len() < 600).unwrap_or_default()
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
        let new = New { content, owner: 1000, group: 100, mode: 0o644 };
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
            true => self.pick(random, |thing| matches!(thing, Thing::File(_))).map(|path| {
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
                let input: Vec<u8> = (0..1 + random.below(most)).map(|_| random.next() as u8).collect();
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
            assert_eq!(self.volume.remove_directory(directory, name), Err(Error::NotDirectory));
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
        assert_eq!(self.volume.lookup(directory, name).unwrap().is_some(), self.model.names.contains_key(&path));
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
            self.model.names.insert(new, self.model.names[&path].clone());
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
        if new == old || new.starts_with(&format!("{old}/")) || old.starts_with(&format!("{new}/")) {
            return;
        }
        let (moved, there) = (self.model.names[&old].clone(), self.model.names.get(&new).cloned());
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
            Some(Thing::Directory) if !is_directory => return assert_eq!(result, Err(Error::IsDirectory)),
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
        let inside: Vec<String> = self.model.names.keys().filter(|path| path.starts_with(&start)).cloned().collect();
        for path in inside {
            let thing = self.model.names.remove(&path).unwrap();
            self.model.names.insert(format!("{new}/{}", &path[start.len()..]), thing);
        }
        self.model.names.remove(&old);
        self.model.names.insert(new, moved);
    }

    /// Opens or closes a file. One that is open stays after its last name is gone.
    fn open_or_close(&mut self, random: &mut Random) {
        if self.open.len() > 5 || !self.open.is_empty() && random.one_in(2) {
            let (ino, id) = self.open.swap_remove(random.below(self.open.len()));
            assert!(contents(&self.volume, ino) == self.model.files[&id], "an open file");
            self.volume.release(ino).unwrap();
        } else if let Some(path) = self.pick(random, |thing| matches!(thing, Thing::File(_)))
            && let Thing::File(id) = self.model.names[&path]
        {
            let ino = find(&self.volume, &path);
            self.volume.retain(ino);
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
        self.volume.take_deleted();
    }

    fn close_all(&mut self) {
        for (ino, _) in std::mem::take(&mut self.open) {
            self.volume.release(ino).unwrap();
        }
        self.model.clean(&[]);
    }

    fn add_large_directory(&mut self) {
        let root = self.volume.root();
        let new = New { content: Content::Directory, owner: 0, group: 0, mode: 0o755 };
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
            bytes = std::mem::take(&mut disk.0.borrow_mut().now);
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
            disk.0.borrow_mut().cut_in = Some((random.below(40), random.clone()));
            save(&mut session.volume, random.one_in(2));
            let wreck = {
                let bytes = disk.0.borrow();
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
                let versions: Vec<_> = versions.map(|(_, bytes)| bytes).chain([&old.files[&id]]).collect();
                let is_known = |(at, byte)| versions.iter().any(|bytes| bytes.get(at) == Some(byte));
                found.iter().enumerate().all(is_known)
            });
            assert!(is_new.is_ok() || is_old.is_ok(), "neither {is_new:?} nor {is_old:?}");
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
            bytes = std::mem::take(&mut disk.0.borrow_mut().now);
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
            bytes = std::mem::take(&mut disk.0.borrow_mut().now);
        }
        for _ in 0..12 {
            let mut bytes = bytes.clone();
            for _ in 0..1 + random.below(30) {
                // Most of what matters is at the start.
                let end = if random.one_in(3) { bytes.len() } else { 400 << 10 };
                let at = 1024 + random.below(end - 1024);
                bytes[at] = [0, 1, 0x7f, 0xff, random.next() as u8][random.below(5)];
            }
            let sectors = bytes.len() as u64 / 512;
            let Ok(mut volume) = Mounted::mount(Memory::new(bytes), 0, sectors, false) else {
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
                    let new = New { content: Content::File, owner: 0, group: 0, mode: 0o644 };
                    let _ = volume.prepare();
                    if let Ok(ino) = volume.create(directory, name, &new) {
                        let _ = volume.write(ino, 70_000, &[7; 9000]);
                    }
                    let _ = volume.unlink(directory, name);
                }
            }
            let _ = volume.sync(true);
        }
    });
}
