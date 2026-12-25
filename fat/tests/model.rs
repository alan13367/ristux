//! Does many things with volumes, compares them with what should be there, and cuts the power.
//!
//! `KEEP=DIRECTORY` leaves the volumes there, for checking them with programs of other systems.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
};

use ristux_fat::{Disk, Error, Kind, PAGE, Page, ROOT, Result, Volume, Wanted, make};

const NOW: u64 = 1_798_231_522_000_000_000;

/// Counts up from a number in a way that looks random.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }

    fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn one_in(&mut self, count: u64) -> bool {
        self.below(count) == 0
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

#[derive(Default)]
struct Bytes {
    /// What is on the disk for good.
    safe: Vec<u8>,
    /// What was written after that.
    writes: Vec<(u64, Vec<u8>)>,
    now: Vec<u8>,
}

struct Memory(RefCell<Bytes>);

impl Memory {
    fn new(len: usize) -> Arc<Self> {
        // Old contents must never show up.
        let bytes = vec![0xe7; len];
        Arc::new(Self(RefCell::new(Bytes {
            safe: bytes.clone(),
            writes: Vec::new(),
            now: bytes,
        })))
    }

    /// The disk after the power was cut: some of what was written since the last flush is there.
    fn cut(&self, random: &mut Random) -> Arc<Self> {
        let bytes = self.0.borrow();
        let mut safe = bytes.safe.clone();
        for (place, input) in &bytes.writes {
            for (index, sector) in input.chunks(512).enumerate() {
                if !random.one_in(3) {
                    let start = *place as usize + index * 512;
                    safe[start..start + sector.len()].copy_from_slice(sector);
                }
            }
        }
        Arc::new(Self(RefCell::new(Bytes {
            safe: safe.clone(),
            writes: Vec::new(),
            now: safe,
        })))
    }

    fn keep(&self, name: &str) {
        if let Some(directory) = std::env::var_os("KEEP") {
            let path = PathBuf::from(directory).join(name);
            std::fs::write(path, &self.0.borrow().now).unwrap();
        }
    }
}

impl Disk for Memory {
    fn len(&self) -> u64 {
        self.0.borrow().now.len() as u64
    }

    fn read(&self, place: u64, output: &mut [u8]) -> Result<()> {
        let bytes = self.0.borrow();
        let end = place as usize + output.len();
        output.copy_from_slice(bytes.now.get(place as usize..end).ok_or(Error::Disk)?);
        Ok(())
    }

    fn write(&self, place: u64, input: &[u8]) -> Result<()> {
        assert_eq!((place % 512, input.len() % 512), (0, 0));
        let mut bytes = self.0.borrow_mut();
        let end = place as usize + input.len();
        let there = bytes.now.get_mut(place as usize..end);
        there.ok_or(Error::Disk)?.copy_from_slice(input);
        bytes.writes.push((place, input.to_vec()));
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        let mut bytes = self.0.borrow_mut();
        let bytes = &mut *bytes;
        for (place, input) in bytes.writes.drain(..) {
            if bytes.safe.is_empty() {
                continue;
            }
            bytes.safe[place as usize..place as usize + input.len()].copy_from_slice(&input);
        }
        Ok(())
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

type Mounted = Volume<Memory, Sheet>;

/// What should be there: the contents of files, and nothing for directories.
type Model = BTreeMap<String, Option<Vec<u8>>>;

fn wanted(kind: Kind, cluster_bytes: Option<u32>) -> Wanted<'static> {
    Wanted {
        kind: Some(kind),
        cluster_bytes,
        label: "STICK",
        serial: 0x1234_abcd,
        sector: 512,
        hidden: 0,
        now: NOW,
        ahead: 3600,
    }
}

fn open(disk: &Arc<Memory>) -> Mounted {
    Volume::open(disk.clone(), false, 3600).unwrap()
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn find(volume: &Mounted, path: &str) -> u64 {
    let names = path.split('/').filter(|name| !name.is_empty());
    names.fold(ROOT, |ino, name| {
        let found = volume.lookup(ino, name).unwrap();
        found.unwrap_or_else(|| panic!("no {name} of {path}"))
    })
}

/// Reads a file in pieces, as the page cache does.
fn contents(volume: &Mounted, ino: u64) -> Vec<u8> {
    let mut all = Vec::new();
    let mut part = vec![0x5a; 40_000];
    loop {
        let count = volume.read(ino, all.len() as u64, &mut part).unwrap();
        if count == 0 {
            assert_eq!(volume.info(ino).unwrap().size, all.len() as u64);
            return all;
        }
        all.extend(&part[..count]);
    }
}

fn collect(volume: &Mounted, ino: u64, path: &str, all: &mut Model) {
    for (name, child, is_directory) in volume.list(ino).unwrap() {
        assert_eq!(volume.lookup(ino, &name).unwrap(), Some(child), "{name}");
        assert_eq!(volume.info(child).unwrap().is_directory, is_directory);
        let path = match path {
            "" => name,
            _ => format!("{path}/{name}"),
        };
        if is_directory {
            assert_eq!(volume.lookup(child, "..").unwrap(), Some(ino));
            collect(volume, child, &path, all);
            all.insert(path, None);
        } else {
            all.insert(path, Some(contents(volume, child)));
        }
    }
}

fn check(volume: &Mounted, model: &Model) {
    let mut all = Model::new();
    collect(volume, ROOT, "", &mut all);
    let names = |model: &Model| model.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&all), names(model));
    for (path, wanted) in model {
        assert!(all[path] == *wanted, "the contents of {path}");
    }
}

fn save(volume: &mut Mounted) {
    volume.prepare().unwrap();
    if let Some(work) = volume.begin_saving().unwrap() {
        let result = work.run();
        volume.finish_saving(work, result);
    }
}

fn name(random: &mut Random) -> String {
    let number = random.below(40);
    match random.below(8) {
        0 => format!("FILE{number}.TXT"),
        1 => format!("small{number}.c"),
        2 => format!("A longer name with number {number}, and more.jpeg"),
        3 => format!("ñandú {number} 日本語 😀"),
        4 => format!(".hidden{number}"),
        5 => format!("{}{number}", "long".repeat(50)),
        6 => format!("no kind {number}"),
        _ => format!("x{number}.tar.gz"),
    }
}

/// Whether two paths are the same for these volumes. No name here differs only in this.
fn exists(model: &Model, path: &str) -> bool {
    let path = path.to_uppercase();
    model.keys().any(|other| other.to_uppercase() == path)
}

fn change(volume: &mut Mounted, model: &mut Model, random: &mut Random, largest: u64) {
    volume.prepare().unwrap();
    let directories: Vec<String> = model
        .iter()
        .filter(|(_, contents)| contents.is_none())
        .map(|(path, _)| path.clone())
        .chain([String::new()])
        .collect();
    let files: Vec<String> = model
        .iter()
        .filter(|(_, contents)| contents.is_some())
        .map(|(path, _)| path.clone())
        .collect();
    let directory = &directories[random.below(directories.len() as u64) as usize];
    let join = |directory: &str, name: String| match directory {
        "" => name,
        _ => format!("{directory}/{name}"),
    };
    let new = join(directory, name(random));
    let parent = find(volume, directory);
    let file = (!files.is_empty()).then(|| files[random.below(files.len() as u64) as usize].clone());
    match (random.below(20), file) {
        (0..5, _) | (_, None) => {
            let result = volume.create(parent, split(&new).1, false, NOW);
            match exists(model, &new) {
                true => assert_eq!(result, Err(Error::Exists)),
                false => match result {
                    Ok(_) => drop(model.insert(new, Some(Vec::new()))),
                    Err(err) => assert_eq!(err, Error::NoSpace),
                },
            }
        }
        (5, _) if directories.len() < 20 && directory.matches('/').count() < 4 => {
            let result = volume.create(parent, split(&new).1, true, NOW);
            match exists(model, &new) {
                true => assert_eq!(result, Err(Error::Exists)),
                false => match result {
                    Ok(_) => drop(model.insert(new, None)),
                    Err(err) => assert_eq!(err, Error::NoSpace),
                },
            }
        }
        (6..12, Some(path)) => {
            let ino = find(volume, &path);
            let contents = model.get_mut(&path).unwrap().as_mut().unwrap();
            let len = contents.len() as u64;
            let offset = match random.below(4) {
                0 => random.below(len + 1),
                1 => len + random.below(20_000),
                _ => len,
            };
            let most = if random.one_in(8) { largest } else { 9000 };
            let len = 1 + random.below(most) as usize;
            let input = random.bytes(len);
            loop {
                let result = volume.write(ino, offset, &input, NOW);
                let count = match result {
                    Ok(count) => count,
                    Err(Error::Gap) => match volume.fill(ino, offset, NOW) {
                        Ok(size) => {
                            contents.resize((size as usize).max(contents.len()), 0);
                            continue;
                        }
                        Err(err) => {
                            assert_eq!(err, Error::NoSpace);
                            break;
                        }
                    },
                    Err(err) => {
                        assert_eq!(err, Error::NoSpace);
                        break;
                    }
                };
                let end = offset as usize + count;
                contents.resize(contents.len().max(end), 0);
                contents[offset as usize..end].copy_from_slice(&input[..count]);
                break;
            }
            let size = volume.info(ino).unwrap().size;
            assert_eq!(size, contents.len() as u64);
        }
        (12, Some(path)) => {
            let ino = find(volume, &path);
            let contents = model.get_mut(&path).unwrap().as_mut().unwrap();
            let size = random.below(contents.len() as u64 * 3 / 2 + 5000);
            let mut result = volume.set_size(ino, size, NOW);
            while result == Err(Error::Gap) {
                result = match volume.fill(ino, size, NOW) {
                    Ok(end) if end < size => Err(Error::Gap),
                    result => result.map(drop),
                };
            }
            match result {
                Ok(()) => contents.resize(size as usize, 0),
                Err(err) => {
                    assert_eq!(err, Error::NoSpace);
                    contents.resize(volume.info(ino).unwrap().size as usize, 0);
                }
            }
        }
        (13..16, Some(path)) => {
            let parent = find(volume, split(&path).0);
            let ino = find(volume, &path);
            let is_open = random.one_in(2);
            if is_open {
                volume.retain(ino);
            }
            volume.unlink(parent, split(&path).1, NOW).unwrap();
            let old = model.remove(&path).unwrap().unwrap();
            if is_open {
                assert!(contents(volume, ino) == old);
                assert!(!volume.info(ino).unwrap().has_name);
                let _ = volume.write(ino, 0, b"nobody sees this", NOW);
                volume.release(ino).unwrap();
            }
            assert_eq!(volume.lookup(parent, split(&path).1), Ok(None));
        }
        (16, _) if !directory.is_empty() => {
            let (above, name) = split(directory);
            let is_empty = !model
                .keys()
                .any(|path| path.starts_with(&format!("{directory}/")));
            let result = volume.remove_directory(find(volume, above), name, NOW);
            match is_empty {
                true => {
                    result.unwrap();
                    model.remove(directory);
                }
                false => assert_eq!(result, Err(Error::NotEmpty)),
            }
        }
        (_, Some(path)) => {
            let moved = match random.one_in(3) && !directories.is_empty() {
                true => directories[random.below(directories.len() as u64) as usize].clone(),
                false => path,
            };
            // Nothing moves into itself.
            if moved.is_empty() || new == moved || new.starts_with(&format!("{moved}/")) {
                return;
            }
            let ino = find(volume, &moved);
            let (from, old_name) = split(&moved);
            let from = find(volume, from);
            let result = volume.rename((from, old_name), (parent, split(&new).1), NOW);
            let target = model.get(&new).cloned();
            let is_directory = model[&moved].is_none();
            let is_full = model
                .keys()
                .any(|path| path.starts_with(&format!("{new}/")));
            match (is_directory, target) {
                (true, Some(Some(_))) => assert_eq!(result, Err(Error::NotDirectory)),
                (false, Some(None)) => assert_eq!(result, Err(Error::IsDirectory)),
                (true, Some(None)) if is_full => assert_eq!(result, Err(Error::NotEmpty)),
                _ if result == Err(Error::NoSpace) => {}
                _ => {
                    result.unwrap();
                    // A file keeps its number.
                    assert_eq!(find(volume, &new), ino);
                    let old = std::mem::take(model);
                    for (path, contents) in old {
                        if path == new {
                            continue;
                        }
                        let rest = path.strip_prefix(&moved);
                        let rest = rest.filter(|it| it.is_empty() || it.starts_with('/'));
                        match rest {
                            Some(rest) => model.insert(format!("{new}{rest}"), contents),
                            None => model.insert(path, contents),
                        };
                    }
                }
            }
        }
    }
}

/// Uses everything on a volume that may be damaged. Only the results do not matter.
fn use_all(volume: &mut Mounted, random: &mut Random) {
    let mut directories = vec![ROOT];
    let mut files = Vec::new();
    let mut part = vec![0; 20_000];
    let mut index = 0;
    while index < directories.len().min(100) {
        for (name, ino, is_directory) in volume.list(directories[index]).unwrap_or_default() {
            let _ = volume.lookup(directories[index], &name);
            let _ = volume.info(ino);
            match is_directory {
                true => directories.push(ino),
                false => files.push((directories[index], name, ino)),
            }
        }
        index += 1;
    }
    for (_, _, ino) in files.iter().take(100) {
        let _ = volume.read(*ino, random.below(100_000), &mut part);
        let _ = volume.read(*ino, random.next(), &mut part);
    }
    for _ in 0..40 {
        volume.prepare().unwrap();
        let directory = directories[random.below(directories.len() as u64) as usize];
        let new = name(random);
        let _ = volume.create(directory, &new, random.one_in(4), NOW);
        if files.is_empty() {
            continue;
        }
        let (parent, name, ino) = files[random.below(files.len() as u64) as usize].clone();
        let _ = match random.below(6) {
            0 => volume.unlink(parent, &name, NOW),
            1 => volume.rename((parent, &name), (directory, &new), NOW),
            2 => volume.set_size(ino, random.below(200_000), NOW),
            3 => volume.remove_directory(directory, &new, NOW),
            4 => volume.fill(ino, random.below(1 << 33), NOW).map(drop),
            _ => volume.write(ino, random.below(100_000), &part, NOW).map(drop),
        };
        if random.one_in(10) {
            let _ = volume.save();
        }
    }
    let _ = volume.save();
}

#[test]
fn damage() {
    std::thread::scope(|scope| {
        for (index, (kind, len, cluster)) in KINDS.into_iter().enumerate() {
            scope.spawn(move || {
                let mut random = Random(0x4711 + index as u64);
                let disk = Memory::new(len);
                make(&*disk, &wanted(kind, cluster)).unwrap();
                let mut volume = open(&disk);
                let mut model = Model::new();
                for _ in 0..200 {
                    change(&mut volume, &mut model, &mut random, 10_000);
                }
                volume.save().unwrap();
                let sound = disk.0.borrow().now.clone();
                // Where something is, but not the contents of files.
                let places: Vec<usize> = (0..sound.len())
                    .step_by(32)
                    .filter(|place| sound[*place..place + 32] != sound[sound.len() - 32..])
                    .collect();
                for round in 0..if len > 50 << 20 { 30 } else { 200 } {
                    let mut bytes = sound.clone();
                    for _ in 0..1 + random.below(20) {
                        let place = match random.one_in(8) {
                            true => random.below(512) as usize,
                            false => places[random.below(places.len() as u64) as usize],
                        };
                        let place = place + random.below(32) as usize;
                        bytes[place.min(len - 1)] = match random.below(3) {
                            0 => 0,
                            1 => 0xff,
                            _ => random.next() as u8,
                        };
                    }
                    let disk = Arc::new(Memory(RefCell::new(Bytes {
                        safe: Vec::new(),
                        writes: Vec::new(),
                        now: bytes,
                    })));
                    let Ok(mut volume) = Volume::open(disk.clone(), false, 0) else {
                        continue;
                    };
                    if random.one_in(2) {
                        use_all(&mut volume, &mut random);
                        continue;
                    }
                    let found = volume.check(true).unwrap();
                    let left = open(&disk).check(false).unwrap();
                    assert_eq!(left.problems, [""; 0], "after {found:?}");
                    if round < 12 {
                        disk.keep(&format!("damaged-{index}-{round}.img"));
                    }
                }
            });
        }
    });
}

const KINDS: [(Kind, usize, Option<u32>); 9] = [
    (Kind::Fat12, 1 << 20, None),
    (Kind::Fat12, 8 << 20, Some(4096)),
    (Kind::Fat16, 5 << 20, Some(1024)),
    (Kind::Fat16, 20 << 20, None),
    (Kind::Fat32, 40 << 20, Some(512)),
    (Kind::Fat32, 280 << 20, Some(4096)),
    (Kind::ExFat, 2 << 20, Some(512)),
    (Kind::ExFat, 8 << 20, None),
    (Kind::ExFat, 70 << 20, Some(32_768)),
];

#[test]
fn many_changes() {
    std::thread::scope(|scope| {
        for (index, (kind, len, cluster)) in KINDS.into_iter().enumerate() {
            scope.spawn(move || {
                let mut random = Random(0x1234_5678 + index as u64);
                let disk = Memory::new(len);
                make(&*disk, &wanted(kind, cluster)).unwrap();
                let mut volume = open(&disk);
                assert_eq!(volume.label().unwrap().as_deref(), Some("STICK"));
                let free = volume.stats().free;
                let mut model = Model::new();
                for step in 0..3000 {
                    change(&mut volume, &mut model, &mut random, len as u64 / 8);
                    if random.one_in(20) {
                        save(&mut volume);
                    }
                    if step % 100 == 0 {
                        check(&volume, &model);
                    }
                    if step % 500 == 499 {
                        assert!(!volume.is_in_use());
                        volume.save().unwrap();
                        volume = open(&disk);
                        assert!(!volume.was_in_use());
                        check(&volume, &model);
                    }
                }
                volume.save().unwrap();
                disk.keep(&format!("changes-{index}.img"));
                let report = open(&disk).check(false).unwrap();
                assert_eq!(report.problems, [""; 0]);
                let stats = volume.stats();
                assert_eq!(report.used, stats.clusters - stats.free);
                // Without files, everything is free again.
                while let Some((path, contents)) = model.pop_last() {
                    volume.prepare().unwrap();
                    let (above, name) = split(&path);
                    let above = find(&volume, above);
                    match contents {
                        Some(_) => volume.unlink(above, name, NOW).unwrap(),
                        None => volume.remove_directory(above, name, NOW).unwrap(),
                    }
                }
                volume.save().unwrap();
                let volume = open(&disk);
                let used = free - volume.stats().free;
                // The first directory keeps its clusters.
                let root = volume.info(ROOT).unwrap().room / volume.stats().cluster_bytes;
                assert_eq!(used, root.saturating_sub(1), "{kind:?}");
            });
        }
    });
}

/// Repairs a volume, after which there is nothing to repair any more.
fn repair(disk: &Arc<Memory>) {
    let found = open(disk).check(false).unwrap();
    let repaired = open(disk).check(true).unwrap();
    assert_eq!(found.problems, repaired.problems);
    let left = open(disk).check(false).unwrap();
    assert_eq!(left.problems, [""; 0], "after {found:?}");
    assert_eq!(left.files + left.directories, found.files + found.directories);
}

/// How often the power is cut for each kind. Volumes that are kept need much room.
fn cuts() -> usize {
    if std::env::var_os("KEEP").is_some() { 6 } else { 100 }
}

#[test]
fn power_cuts() {
    std::thread::scope(|scope| {
        for (index, (kind, len, cluster)) in KINDS.into_iter().enumerate() {
            scope.spawn(move || {
                let mut random = Random(0x9876 + index as u64);
                let mut disk = Memory::new(len.min(40 << 20));
                make(&*disk, &wanted(kind, cluster.filter(|it| *it <= 4096))).unwrap_or_else(|_| {
                    disk = Memory::new(len);
                    make(&*disk, &wanted(kind, cluster)).unwrap();
                });
                for round in 0..cuts() {
                    let mut volume = open(&disk);
                    let mut model = Model::new();
                    collect(&volume, ROOT, "", &mut model);
                    for _ in 0..60 {
                        change(&mut volume, &mut model, &mut random, 100_000);
                    }
                    volume.save().unwrap();
                    let kept = model.clone();
                    // Files that nothing changes after the last saving have to be there.
                    let mut changed = model.clone();
                    for _ in 0..random.below(40) {
                        change(&mut volume, &mut changed, &mut random, 100_000);
                    }
                    volume.prepare().unwrap();
                    if let Some(work) = volume.begin_saving().unwrap() {
                        let result = work.run();
                        // The power can also be cut before anybody knows the result.
                        if random.one_in(2) {
                            volume.finish_saving(work, result);
                            for _ in 0..5 {
                                change(&mut volume, &mut changed, &mut random, 100_000);
                            }
                            volume.prepare().unwrap();
                            if let Some(work) = volume.begin_saving().unwrap() {
                                work.run_partly(random.below(5) as usize).unwrap();
                            }
                        }
                    }
                    disk = disk.cut(&mut random);
                    let volume = open(&disk);
                    disk.keep(&format!("cut-{index}-{round}.img"));
                    let mut found = Model::new();
                    collect(&volume, ROOT, "", &mut found);
                    // Half of the time, somebody repairs it.
                    if random.one_in(2) {
                        repair(&disk);
                        disk.keep(&format!("repaired-{index}-{round}.img"));
                        let mut again = Model::new();
                        collect(&open(&disk), ROOT, "", &mut again);
                        assert!(again == found);
                    }
                    for (path, contents) in &kept {
                        let is_same = changed.get(path) == Some(contents);
                        if is_same {
                            let found = found.get(path);
                            let found = found.unwrap_or_else(|| panic!("{path} is gone"));
                            assert!(found == contents, "the contents of {path}");
                        }
                    }
                }
            });
        }
    });
}
