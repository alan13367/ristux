//! The side that has the files: it makes the list, and sends what the other side asks for.

use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use crate::{
    Session,
    files::{Entry, FORMAT, LINK, List, device_of, is_unsafe, join, path},
    filter::{Filter, Side},
    log::{Progress, add, item, log},
    options::Options,
    report,
    sums::{Blocks, Md5, Piece, Search, Shape},
    tokens::Writer,
    wire::{DELETE_STATS, DONE, In, Listener, Out, SharedOut, locked, tag, wrong},
};

/// Puts files into the list.
struct Walk<'a> {
    options: &'a Options,
    list: List,
    roots: Vec<Vec<u8>>,
    filter: Filter,
    /// Files with several names, and where the first one is.
    links: HashMap<(u64, u64), usize>,
    /// The volume of the current argument.
    volume: u64,
    /// Directories above those that were asked for.
    above: Vec<Vec<u8>>,
}

/// Takes `.` and double slashes out of a path, and `..` as far as it can.
fn clean(name: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in name.split(|byte| *byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." if parts.last().is_some_and(|last| last != b"..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        b".".to_vec()
    } else {
        parts.join(&b'/')
    }
}

pub fn sum_of(file: &[u8]) -> io::Result<[u8; 16]> {
    let mut file = File::open(path(file))?;
    let mut data = vec![0; 256 << 10];
    let mut sum = Md5::new();
    loop {
        match file.read(&mut data)? {
            0 => return Ok(sum.end()),
            count => sum.add(&data[..count]),
        }
    }
}

impl Walk<'_> {
    /// What a path is, and where it leads to if it is a link that stays one.
    fn look(
        &self,
        file: &[u8],
        name: &[u8],
        follows_dirs: bool,
    ) -> io::Result<(Metadata, Vec<u8>)> {
        if self.options.copy_links {
            return Ok((fs::metadata(path(file))?, Vec::new()));
        }
        let info = fs::symlink_metadata(path(file))?;
        if !info.file_type().is_symlink() {
            return Ok((info, Vec::new()));
        }
        let link = fs::read_link(path(file))?.into_os_string().into_vec();
        if self.options.copy_unsafe_links && is_unsafe(&link, name) {
            if self.options.verbose > 0 {
                let (name, link) = (report::name(name), report::name(&link));
                report::info(format!("copying unsafe symlink \"{name}\" -> \"{link}\"\n"));
            }
            return Ok((fs::metadata(path(file))?, Vec::new()));
        }
        if (self.options.copy_dirlinks || follows_dirs)
            && let Some(target) = fs::metadata(path(file)).ok().filter(Metadata::is_dir)
        {
            return Ok((target, Vec::new()));
        }
        Ok((info, link))
    }

    fn add(
        &mut self,
        root: usize,
        name: &[u8],
        info: &Metadata,
        link: Vec<u8>,
        is_top: bool,
        has_content: bool,
    ) {
        let options = self.options;
        let mut mode = info.mode();
        if mode & FORMAT != LINK {
            mode = options
                .chmod
                .iter()
                .fold(mode, |mode, change| change.apply(mode));
        }
        let mut entry = Entry {
            name: name.to_vec(),
            mode,
            size: info.len(),
            time: info.mtime(),
            nanos: info.mtime_nsec() as u32,
            user: info.uid(),
            group: info.gid(),
            device: device_of(info),
            link,
            is_top,
            has_content,
            is_active: true,
            root,
            ..Entry::default()
        };
        if entry.is_dir() || entry.is_device() || entry.is_special() {
            entry.size = if entry.is_dir() { entry.size } else { 0 };
        } else if options.checksum && entry.is_file() {
            let file = join(&self.roots[root], name);
            match sum_of(&file) {
                Ok(sum) => entry.sum = Some(sum),
                Err(err) => {
                    report::note(report::GENERAL);
                    report::failed("read", &file, &err);
                }
            }
        }
        if options.hard_links && !entry.is_dir() && info.nlink() > 1 {
            let index = self.list.entries.len();
            let first = *self.links.entry((info.dev(), info.ino())).or_insert(index);
            entry.first = Some(first);
        }
        self.list.entries.push(entry);
    }

    /// Adds what is in a directory.
    fn enter(&mut self, root: usize, dir: &[u8], is_deep: bool) {
        let place = join(&self.roots[root], dir);
        let children = match fs::read_dir(path(&place)) {
            Ok(children) => children,
            Err(err) => {
                report::note(report::GENERAL);
                return report::failed("opendir", &place, &err);
            }
        };
        let mut names = Vec::new();
        for child in children {
            match child {
                Ok(child) => names.push(child.file_name().into_vec()),
                Err(err) => {
                    report::note(report::GENERAL);
                    report::failed("readdir", &place, &err);
                    break;
                }
            }
        }
        for child in names {
            let name = if dir == b"." {
                child
            } else {
                join(dir, &child)
            };
            let file = join(&self.roots[root], &name);
            let (info, link) = match self.look(&file, &name, false) {
                Ok(found) => found,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    let is_link = fs::symlink_metadata(path(&file)).is_ok();
                    if is_link {
                        report::note(report::GENERAL);
                        report::warning(&format!(
                            "symlink has no referent: \"{}\"",
                            report::whole(&file)
                        ));
                    } else {
                        report::note(report::VANISHED);
                        report::warning(&format!(
                            "file has vanished: \"{}\"",
                            report::whole(&file)
                        ));
                    }
                    continue;
                }
                Err(err) => {
                    report::note(report::GENERAL);
                    report::failed("readlink_stat", &file, &err);
                    continue;
                }
            };
            let start = &self.roots[root];
            if self
                .filter
                .excludes(&|name| join(start, name), &name, info.is_dir())
            {
                continue;
            }
            let is_elsewhere = self.options.one_volume && info.dev() != self.volume;
            let enters = info.is_dir() && is_deep && !is_elsewhere;
            self.add(root, &name, &info, link, false, enters);
            if enters {
                self.enter(root, &name, true);
            }
        }
    }

    /// Adds the directories above a name that was given with its path.
    fn add_above(&mut self, root: usize, name: &[u8]) {
        for (at, _) in name.iter().enumerate().filter(|(_, byte)| **byte == b'/') {
            let dir = &name[..at];
            if self.above.iter().any(|known| known == dir) {
                continue;
            }
            let file = join(&self.roots[root], dir);
            match fs::metadata(path(&file)) {
                Ok(info) => {
                    self.above.push(dir.to_vec());
                    self.add(root, dir, &info, Vec::new(), false, false);
                }
                Err(err) => {
                    report::note(report::GENERAL);
                    return report::failed("link_stat", &file, &err);
                }
            }
        }
    }

    /// One of the arguments, or a line of `--files-from`.
    fn start(&mut self, base: &[u8], given: &[u8]) -> io::Result<()> {
        let is_open =
            given.is_empty() || given.ends_with(b"/") || given == b"." || given.ends_with(b"/.");
        let is_open = is_open || given == b".." || given.ends_with(b"/..");
        let (root, name) = if self.options.relative {
            // What is before `/./` does not count as part of the name.
            let cut = given.windows(3).position(|part| part == b"/./");
            let (root, name) = match cut {
                Some(at) => (
                    if at == 0 {
                        b"/".to_vec()
                    } else {
                        given[..at].to_vec()
                    },
                    &given[at + 3..],
                ),
                None if given.starts_with(b"/") && base.is_empty() => (b"/".to_vec(), given),
                None => (Vec::new(), given),
            };
            let name = clean(name);
            if name.starts_with(b"..") && (name.len() == 2 || name[2] == b'/') {
                return Err(wrong(format!(
                    "\"{}\" leads out of the tree",
                    report::name(given)
                )));
            }
            let root = if root.starts_with(b"/") && base.is_empty() {
                root
            } else {
                join(base, root.strip_prefix(b"/").unwrap_or(&root))
            };
            (root, name)
        } else if is_open {
            (join(base, given), b".".to_vec())
        } else {
            let (dir, name) = crate::files::split(given);
            (
                if dir == b"." {
                    base.to_vec()
                } else {
                    join(base, dir)
                },
                name.to_vec(),
            )
        };
        let index = self
            .roots
            .iter()
            .position(|own| *own == root)
            .unwrap_or_else(|| {
                self.roots.push(root.clone());
                self.roots.len() - 1
            });
        let file = match join(&root, &name) {
            file if file.is_empty() => b".".to_vec(),
            file => file,
        };
        let (info, link) = match self.look(&file, &name, is_open) {
            Ok(found) => found,
            Err(err) if err.kind() == io::ErrorKind::NotFound && self.options.ignore_missing => {
                if self.options.delete_missing {
                    // Without a kind, it is there to be removed.
                    let entry = Entry {
                        name,
                        is_active: true,
                        root: index,
                        ..Entry::default()
                    };
                    self.list.entries.push(entry);
                }
                return Ok(());
            }
            Err(err) => {
                report::note(report::GENERAL);
                report::failed("link_stat", &file, &err);
                return Ok(());
            }
        };
        if info.is_dir() && !self.options.recursive && !self.options.dirs {
            report::info(format!("skipping directory {}\n", report::name(&name)));
            return Ok(());
        }
        // Rules are about the tree of this argument.
        self.filter = Filter::new(Rc::new(self.options.rules.clone()), Side::Sender);
        if name != b"."
            && self
                .filter
                .excludes(&|name| join(&root, name), &name, info.is_dir())
        {
            return Ok(());
        }
        if self.options.relative && !self.options.no_implied_dirs {
            self.add_above(index, &name);
        }
        self.volume = info.dev();
        let enters = info.is_dir() && (self.options.recursive || is_open);
        self.add(index, &name, &info, link, true, enters);
        if enters {
            self.enter(index, &name, self.options.recursive);
        }
        Ok(())
    }
}

pub struct Tree {
    pub list: List,
    roots: Vec<Vec<u8>>,
}

impl Tree {
    fn file(&self, index: usize) -> Vec<u8> {
        let entry = &self.list.entries[index];
        join(&self.roots[entry.root], &entry.name)
    }
}

/// Makes the list of what is in `sources`, or of `names` in the only source.
fn walk(options: &Options, sources: &[Vec<u8>], names: Option<Vec<Vec<u8>>>) -> io::Result<Tree> {
    let mut walk = Walk {
        options,
        list: List::default(),
        roots: Vec::new(),
        filter: Filter::new(Rc::new(options.rules.clone()), Side::Sender),
        links: HashMap::new(),
        volume: 0,
        above: Vec::new(),
    };
    match names {
        Some(names) => {
            let base = sources.first().map_or(&b"."[..], |base| base);
            for name in names {
                walk.start(base, name.strip_prefix(b"/").unwrap_or(&name))?;
            }
        }
        None => {
            for source in sources {
                walk.start(b"", source)?;
            }
        }
    }
    Ok(Tree {
        list: walk.list,
        roots: walk.roots,
    })
}

/// Removes files that the other side has now, for `--remove-source-files`.
struct Remover {
    tree: Arc<Tree>,
    is_on: bool,
}

impl Listener for Remover {
    fn hear(&mut self, tag: u8, data: &[u8]) -> io::Result<()> {
        if tag != tag::SUCCESS {
            report::from_other(tag, data);
            return Ok(());
        }
        let index = data.try_into().map(i32::from_le_bytes).ok();
        let index = index.and_then(|index| usize::try_from(index).ok());
        let Some(index) = index.filter(|index| self.is_on && *index < self.tree.list.entries.len())
        else {
            return Ok(());
        };
        let entry = &self.tree.list.entries[index];
        let file = self.tree.file(index);
        let info = fs::symlink_metadata(path(&file));
        let Some(info) = info.ok().filter(|info| !info.is_dir()) else {
            return Ok(());
        };
        if entry.is_file() && (info.len(), info.mtime()) != (entry.size, entry.time) {
            report::error(&format!(
                "Skipping sender remove for changed file: {}",
                report::name(&file)
            ));
        } else if let Err(err) = fs::remove_file(path(&file)) {
            report::failed("sender failed to remove", &file, &err);
        }
        Ok(())
    }
}

/// What the receiver asks for, or says about a file.
#[derive(Debug)]
pub struct Item {
    pub index: usize,
    pub flags: u16,
    pub basis: u8,
    pub name: Option<Vec<u8>>,
}

/// The basis is the old file with the same name.
pub const OWN_FILE: u8 = 0x80;

impl Item {
    /// Reads the next one, or `None` at the end of a part.
    pub fn read(
        input: &mut In,
        count: usize,
        mut on_deletions: impl FnMut([u64; 5]) -> io::Result<()>,
    ) -> io::Result<Option<Self>> {
        let index = loop {
            match input.index()? {
                DONE => return Ok(None),
                DELETE_STATS => {
                    let mut counts = [0; 5];
                    for count in &mut counts {
                        *count = input.number()?.max(0) as u64;
                    }
                    on_deletions(counts)?;
                }
                index => break index,
            }
        };
        let index = usize::try_from(index).ok().filter(|index| *index < count);
        let index = index.ok_or_else(|| wrong("a file that is not in the list"))?;
        let flags = input.short()?;
        Ok(Some(Self {
            index,
            flags,
            basis: if flags & item::HAS_BASIS != 0 {
                input.byte()?
            } else {
                OWN_FILE
            },
            name: if flags & item::HAS_NAME != 0 {
                Some(input.text()?)
            } else {
                None
            },
        }))
    }

    pub fn write(&self, out: &mut Out) -> io::Result<()> {
        out.index(self.index as i32)?;
        out.short(self.flags)?;
        if self.flags & item::HAS_BASIS != 0 {
            out.byte(self.basis)?;
        }
        match &self.name {
            Some(name) if self.flags & item::HAS_NAME != 0 => out.text(name),
            _ => Ok(()),
        }
    }
}

impl Shape {
    pub fn read(input: &mut In) -> io::Result<Self> {
        let shape = Self {
            count: input.int()?,
            block: input.int()?,
            strong: input.int()?,
            last: input.int()?,
        };
        let is_fine = shape.count >= 0
            && (0..=1 << 29).contains(&shape.block)
            && (0..=16).contains(&shape.strong)
            && (0..=shape.block).contains(&shape.last)
            && (shape.count == 0 || shape.block > 0);
        if is_fine {
            Ok(shape)
        } else {
            Err(wrong("the blocks of a file make no sense"))
        }
    }

    pub fn write(&self, out: &mut Out) -> io::Result<()> {
        [self.count, self.block, self.strong, self.last]
            .iter()
            .try_for_each(|value| out.int(*value))
    }
}

pub fn write_deletions(out: &mut Out, counts: [u64; 5]) -> io::Result<()> {
    out.index(DELETE_STATS)?;
    counts
        .iter()
        .try_for_each(|count| out.number(*count as i32))
}

/// Fills a buffer as far as the file goes.
fn fill(file: &mut File, buffer: &mut Vec<u8>, size: usize) -> io::Result<bool> {
    let missing = size.saturating_sub(buffer.len()) as u64;
    let count = file.take(missing).read_to_end(buffer)? as u64;
    Ok(count < missing)
}

struct Sender<'a> {
    options: &'a Options,
    out: SharedOut,
    tree: Arc<Tree>,
    session: &'a Session,
    writer: Writer,
}

impl Sender<'_> {
    fn send(&mut self, item: &Item, blocks: &Blocks, appends: bool) -> io::Result<()> {
        let file_path = self.tree.file(item.index);
        let entry = &self.tree.list.entries[item.index];
        let mut file = match File::open(path(&file_path)) {
            Ok(file) => file,
            Err(err) => {
                if err.kind() == io::ErrorKind::NotFound {
                    report::note(report::VANISHED);
                    report::warning(&format!(
                        "file has vanished: \"{}\"",
                        report::name(&file_path)
                    ));
                } else {
                    report::note(report::GENERAL);
                    report::failed("send_files failed to open", &file_path, &err);
                }
                return locked(&self.out).message(tag::NO_SEND, &(item.index as i32).to_le_bytes());
            }
        };
        // Others can say something in between, so the lock is not held for all of the file.
        let mut out = locked(&self.out);
        item.write(&mut out)?;
        blocks.shape.write(&mut out)?;
        drop(out);
        let size = file.metadata()?.len();
        let mut progress = Progress::new(item.index);
        // Nothing can happen to a whole file inside of this process.
        let has_sum = !self.session.is_local || blocks.shape.count > 0;
        let mut sum = Md5::new();
        let mut buffer = Vec::new();
        let mut base = 0;
        let portion = (256 << 10).max(blocks.shape.block as usize * 4);
        let old = if appends { blocks.shape.total() } else { 0 };
        while base < old {
            // The other side has this, and only wants to know whether it is the same.
            let part = (old - base).min(portion as u64) as usize;
            let is_end = fill(&mut file, &mut buffer, part)?;
            if self.options.append_verify {
                sum.add(&buffer);
            }
            base += buffer.len() as u64;
            buffer.clear();
            if is_end {
                break;
            }
        }
        let in_place = self.options.inplace && item.basis == OWN_FILE;
        let mut search =
            (!blocks.sums.is_empty()).then(|| Search::new(blocks, self.session.seed, in_place));
        let (mut literal, mut matched) = (0, 0);
        loop {
            let is_last = match fill(&mut file, &mut buffer, portion) {
                Ok(is_last) => is_last,
                Err(err) => {
                    // The sum will not fit then, which is right.
                    report::note(report::GENERAL);
                    report::failed("read errors mapping", &file_path, &err);
                    sum.add(b"!");
                    true
                }
            };
            let mut out = locked(&self.out);
            let done = match &mut search {
                Some(search) => {
                    let writer = &mut self.writer;
                    search.look(&buffer, base, is_last, |piece| match piece {
                        Piece::Data(from, to) => {
                            literal += (to - from) as u64;
                            writer.data(&mut out, &buffer[from..to])
                        }
                        Piece::Block(index) => {
                            matched += blocks.shape.len_of(index) as u64;
                            writer.block(&mut out, index)
                        }
                    })?
                }
                None => {
                    literal += buffer.len() as u64;
                    self.writer.data(&mut out, &buffer)?;
                    buffer.len()
                }
            };
            drop(out);
            if has_sum {
                sum.add(&buffer[..done]);
            }
            base += done as u64;
            buffer.drain(..done);
            if !self.session.is_local {
                log().progress(base.min(size), size, &mut progress);
            }
            if is_last {
                break;
            }
        }
        let mut out = locked(&self.out);
        self.writer.end(&mut out)?;
        out.put(&sum.end())?;
        drop(out);
        if !self.session.is_local {
            let stats = &log().stats;
            add(&stats.literal, literal);
            add(&stats.matched, matched);
            add(&stats.transferred, 1);
            add(&stats.transferred_size, entry.size);
        }
        Ok(())
    }

    fn note(&self, item: &Item) {
        if !self.session.is_local {
            let entry = &self.tree.list.entries[item.index];
            log().item(
                entry,
                &self.tree.roots[entry.root],
                item.flags,
                item.name.as_deref(),
            );
        }
    }

    fn answer(&mut self, input: &mut In) -> io::Result<()> {
        let count = self.tree.list.entries.len();
        let out = self.out.clone();
        let is_server = self.session.is_server;
        let note = |counts: [u64; 5]| {
            for (own, count) in log().stats.deleted.iter().zip(counts) {
                own.store(count, std::sync::atomic::Ordering::Relaxed);
            }
            if is_server {
                write_deletions(&mut locked(&out), counts)
            } else {
                Ok(())
            }
        };
        let mut part = 0;
        loop {
            let Some(item) = Item::read(input, count, note)? else {
                part += 1;
                locked(&self.out).index(DONE)?;
                if part > 2 {
                    break;
                }
                continue;
            };
            let entry = &self.tree.list.entries[item.index];
            if item.flags & item::TRANSFER == 0 || self.options.is_dry {
                self.note(&item);
                item.write(&mut locked(&self.out))?;
                continue;
            }
            if !entry.is_file() || !entry.is_active {
                return Err(wrong(
                    "the other side asked for something that is not a file",
                ));
            }
            let mut blocks = Blocks {
                shape: Shape::read(input)?,
                sums: Vec::new(),
            };
            // A second try does not trust what is there.
            let appends = self.options.append && part == 0;
            if !appends {
                for _ in 0..blocks.shape.count {
                    let sum = input.int()? as u32;
                    let mut strong = [0; 16];
                    let len = blocks.shape.strong as usize;
                    strong[..len].copy_from_slice(&input.exact(len)?);
                    blocks.sums.push((sum, strong));
                }
            }
            let shows_first = self.options.progress && !is_server;
            if shows_first {
                self.note(&item);
            }
            self.send(&item, &blocks, appends)?;
            if !shows_first {
                self.note(&item);
            }
        }
        if is_server {
            let mut out = locked(&self.out);
            let stats = &log().stats;
            let numbers = [input.count, out.count, crate::log::get(&stats.size), 0, 0];
            numbers
                .iter()
                .try_for_each(|number| out.long(*number as i64, 3))?;
        }
        // Both sides say that they are done.
        if Item::read(input, count, note)?.is_none() {
            let mut out = locked(&self.out);
            out.index(DONE)?;
            out.flush()?;
            drop(out);
            if Item::read(input, count, note)?.is_none() {
                if !self.session.is_local {
                    log()
                        .stats
                        .received
                        .store(input.count, std::sync::atomic::Ordering::Relaxed);
                }
                return Ok(());
            }
        }
        Err(wrong("something came after the end"))
    }
}

/// Sends `sources`, or `names` in the only source.
pub fn run(
    session: &Session,
    mut input: In,
    options: &Options,
    sources: &[Vec<u8>],
    names: Option<Vec<Vec<u8>>>,
) -> io::Result<()> {
    let start = Instant::now();
    let mut tree = walk(options, sources, names)?;
    let out = session.out.clone();
    let before = locked(&out).count;
    tree.list.send(&mut locked(&out), options)?;
    tree.list.sort();
    tree.list.remove_doubles();
    if !session.is_local {
        let stats = &log().stats;
        add(&stats.list_size, locked(&out).count - before);
        add(&stats.list_time, start.elapsed().as_micros() as u64);
        log().count(&tree.list.entries);
    }
    // The other side stops here, too.
    if tree.list.entries.is_empty() && (session.is_server || session.is_local) {
        return Ok(());
    }
    let tree = Arc::new(tree);
    input.listener = Some(Box::new(Remover {
        tree: tree.clone(),
        is_on: options.remove_source,
    }));
    let mut sender = Sender {
        options,
        out,
        tree,
        session,
        writer: Writer::new(options),
    };
    sender.answer(&mut input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        for (path, wanted) in [
            ("a//b/./c/", "a/b/c"),
            ("./", "."),
            ("a/../b", "b"),
            ("../a", "../a"),
            ("/x", "x"),
            ("a/..", "."),
        ] {
            assert_eq!(clean(path.as_bytes()), wanted.as_bytes(), "{path}");
        }
    }
}
