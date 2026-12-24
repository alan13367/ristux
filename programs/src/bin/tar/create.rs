//! Puts files into an archive.

use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    fs::{self, File, Metadata},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::OsStringExt,
        fs::{FileTypeExt, MetadataExt},
    },
    path::PathBuf,
};

use ristux_programs::{describe, pack, path};

use crate::{
    Item, Program, Result, fatal,
    header::{self, BLOCK, Entry, Kind, Reader},
};

/// Archives are filled up to a multiple of this, as tapes needed it. Others expect it.
const RECORD: u64 = 10240;

pub fn user_id(name: &[u8]) -> Option<u32> {
    let name = CString::new(name).ok()?;
    // SAFETY: The name ends with a zero byte, and only this thread uses the result.
    unsafe { libc::getpwnam(name.as_ptr()).as_ref() }.map(|user| user.pw_uid)
}

pub fn group_id(name: &[u8]) -> Option<u32> {
    let name = CString::new(name).ok()?;
    // SAFETY: The name ends with a zero byte, and only this thread uses the result.
    unsafe { libc::getgrnam(name.as_ptr()).as_ref() }.map(|group| group.gr_gid)
}

pub fn user_name(id: u32) -> Vec<u8> {
    // SAFETY: Only this thread uses the result, whose name ends with a zero byte.
    let user = unsafe { libc::getpwuid(id).as_ref() };
    user.map_or_else(Vec::new, |user| {
        unsafe { CStr::from_ptr(user.pw_name) }.to_bytes().to_vec()
    })
}

pub fn group_name(id: u32) -> Vec<u8> {
    // SAFETY: Only this thread uses the result, whose name ends with a zero byte.
    let group = unsafe { libc::getgrgid(id).as_ref() };
    group.map_or_else(Vec::new, |group| {
        unsafe { CStr::from_ptr(group.gr_name) }.to_bytes().to_vec()
    })
}

struct Writer<W: Write> {
    out: BufWriter<W>,
    written: u64,
    /// The archive itself, which cannot be in it.
    own: Option<Metadata>,
    /// The names of files that have several.
    links: HashMap<(u64, u64), Vec<u8>>,
    /// If set, files that are not newer than here are left out.
    known: Option<HashMap<Vec<u8>, i64>>,
    /// What has to be removed at the end, directories after what was in them.
    done: Vec<(PathBuf, bool)>,
}

impl Program {
    /// Writes an archive. `known` has the times of files that are in it already.
    pub fn create<W: Write>(
        &mut self,
        out: W,
        own: Option<Metadata>,
        items: &[Item],
        known: Option<(u64, HashMap<Vec<u8>, i64>)>,
    ) -> Result<W> {
        let (start, known) = known.map_or((0, None), |(start, known)| (start, Some(known)));
        let mut writer = Writer {
            out: BufWriter::with_capacity(1 << 16, out),
            written: start,
            own,
            links: HashMap::new(),
            known,
            done: Vec::new(),
        };
        let mut directory = PathBuf::new();
        for item in items {
            match item {
                Item::Directory(name) => {
                    directory.push(path(name));
                    if let Err(err) = fs::read_dir(&directory) {
                        return Err(fatal(format!(
                            "{}: Cannot open: {}",
                            String::from_utf8_lossy(name),
                            describe(&err)
                        )));
                    }
                }
                Item::File(name) => {
                    self.add(&mut writer, &directory, name, true)?;
                }
            }
        }
        let fail = |err: io::Error| fatal(format!("Cannot write: {}", describe(&err)));
        let end = (writer.written + 2 * BLOCK as u64).next_multiple_of(RECORD);
        io::copy(
            &mut io::repeat(0).take(end - writer.written),
            &mut writer.out,
        )
        .map_err(fail)?;
        if self.options.has_totals {
            eprintln!("Total bytes written: {}", end - start);
        }
        for (name, is_directory) in writer.done.iter().rev() {
            let result = if *is_directory {
                fs::remove_dir(name)
            } else {
                fs::remove_file(name)
            };
            if let Err(err) = result {
                self.complain(&format!(
                    "{}: Cannot unlink: {}",
                    name.display(),
                    describe(&err)
                ));
            }
        }
        writer
            .out
            .into_inner()
            .map_err(|err| fail(err.into_error()))
    }

    fn add<W: Write>(
        &mut self,
        writer: &mut Writer<W>,
        directory: &PathBuf,
        name: &[u8],
        is_argument: bool,
    ) -> Result {
        if self.is_excluded(name) {
            return Ok(());
        }
        let place = directory.join(path(name));
        let shown = String::from_utf8_lossy(name).into_owned();
        let meta = match self.options.follows_links {
            true => fs::metadata(&place),
            false => fs::symlink_metadata(&place),
        };
        let meta = match meta {
            Ok(meta) => meta,
            // It can go away while its directory is read.
            Err(err) if err.kind() == io::ErrorKind::NotFound && !is_argument => {
                eprintln!("tar: {shown}: File removed before we read it");
                return Ok(());
            }
            Err(err) if self.options.ignores_unreadable => {
                eprintln!("tar: {shown}: Warning: Cannot stat: {}", describe(&err));
                return Ok(());
            }
            Err(err) => {
                self.complain(&format!("{shown}: Cannot stat: {}", describe(&err)));
                return Ok(());
            }
        };
        let is_own =
            |own: &Metadata| own.is_file() && own.dev() == meta.dev() && own.ino() == meta.ino();
        if writer.own.as_ref().is_some_and(is_own) {
            eprintln!("tar: {shown}: archive cannot contain itself; not dumped");
            return Ok(());
        }
        let kind = meta.file_type();
        if kind.is_socket() {
            eprintln!("tar: {shown}: socket ignored");
            return Ok(());
        }
        let mut entry = Entry {
            name: self.safe_name(name, "member names"),
            mode: self
                .options
                .mode
                .iter()
                .flatten()
                .fold(meta.mode() & 0o7777, |mode, change| {
                    change.apply(mode, meta.is_dir())
                }),
            uid: meta.uid(),
            gid: meta.gid(),
            time: self.options.time.unwrap_or(meta.mtime()),
            ..Entry::default()
        };
        if !self.options.is_numeric {
            entry.user = self
                .users
                .entry(entry.uid)
                .or_insert_with(|| user_name(entry.uid))
                .clone();
            entry.group = self
                .groups
                .entry(entry.gid)
                .or_insert_with(|| group_name(entry.gid))
                .clone();
        }
        // A name that nobody has here keeps the number of the file.
        if let Some((name, id)) = &self.options.owner {
            (entry.user, entry.uid) = (name.clone(), id.unwrap_or(entry.uid));
        }
        if let Some((name, id)) = &self.options.group {
            (entry.group, entry.gid) = (name.clone(), id.unwrap_or(entry.gid));
        }
        if self.options.is_numeric {
            entry.user.clear();
            entry.group.clear();
        }
        if meta.is_dir() {
            entry.kind = Kind::Directory;
            if !entry.name.ends_with(b"/") {
                entry.name.push(b'/');
            }
        } else if kind.is_symlink() {
            entry.kind = Kind::Symlink;
            match fs::read_link(&place) {
                Ok(target) => entry.target = target.into_os_string().into_vec(),
                Err(err) => {
                    self.complain(&format!("{shown}: Cannot readlink: {}", describe(&err)));
                    return Ok(());
                }
            }
        } else if kind.is_char_device() || kind.is_block_device() {
            entry.kind = if kind.is_char_device() {
                Kind::Character
            } else {
                Kind::Block
            };
            entry.device = (
                libc::major(meta.rdev() as _) as u32,
                libc::minor(meta.rdev() as _) as u32,
            );
        } else if kind.is_fifo() {
            entry.kind = Kind::Pipe;
        }
        let is_known = |known: &HashMap<Vec<u8>, i64>| {
            known
                .get(&entry.name)
                .is_some_and(|time| *time >= entry.time)
        };
        let is_old = |time: i64| !meta.is_dir() && meta.mtime() < time;
        let is_up_to_date =
            writer.known.as_ref().is_some_and(is_known) || self.options.newer.is_some_and(is_old);
        if !is_up_to_date && !self.write(writer, &mut entry, &meta, &place)? {
            return Ok(());
        }
        if self.options.removes {
            writer.done.push((place.clone(), meta.is_dir()));
        }
        if !meta.is_dir() || self.options.stays_out {
            return Ok(());
        }
        let mut names = Vec::new();
        match fs::read_dir(&place) {
            Ok(entries) => {
                names.extend(entries.flatten().map(|entry| entry.file_name().into_vec()))
            }
            Err(err) => self.complain(&format!("{shown}: Cannot open: {}", describe(&err))),
        }
        names.sort();
        for inner in names {
            let separator: &[u8] = if name.ends_with(b"/") { b"" } else { b"/" };
            self.add(
                writer,
                directory,
                &[name, separator, &inner].concat(),
                false,
            )?;
        }
        Ok(())
    }

    /// Writes one file. Says whether it is in the archive now.
    fn write<W: Write>(
        &mut self,
        writer: &mut Writer<W>,
        entry: &mut Entry,
        meta: &Metadata,
        place: &PathBuf,
    ) -> Result<bool> {
        let fail = |err: io::Error| fatal(format!("Cannot write: {}", describe(&err)));
        let shown = String::from_utf8_lossy(&entry.name).into_owned();
        let mut file = None;
        if !meta.is_dir() && meta.nlink() > 1 {
            let id = (meta.dev(), meta.ino());
            if let Some(first) = writer.links.get(&id) {
                entry.kind = Kind::HardLink;
                entry.target = first.clone();
            } else {
                writer.links.insert(id, entry.name.clone());
            }
        }
        if entry.kind == Kind::File {
            match File::open(place) {
                Ok(opened) => file = Some(opened),
                Err(err) if self.options.ignores_unreadable => {
                    eprintln!("tar: {shown}: Warning: Cannot open: {}", describe(&err));
                    return Ok(false);
                }
                Err(err) => {
                    self.complain(&format!("{shown}: Cannot open: {}", describe(&err)));
                    return Ok(false);
                }
            }
            entry.size = meta.len();
        }
        if self.options.verbose > 0 {
            self.show(entry, self.options.verbose > 1);
        }
        let long = |text: &[u8]| match text.len() {
            0..=100 => 0,
            len => BLOCK as u64 + (len as u64 + 1).next_multiple_of(BLOCK as u64),
        };
        header::write(&mut writer.out, entry).map_err(fail)?;
        writer.written += long(&entry.name) + long(&entry.target) + BLOCK as u64;
        let Some(file) = file else {
            return Ok(true);
        };
        let mut left = entry.size;
        let mut file = file.take(left);
        let mut buffer = vec![0; 1 << 16];
        while left > 0 {
            let len = match file.read(&mut buffer) {
                Ok(0) => {
                    self.complain(&format!(
                        "{shown}: File shrank by {left} bytes; padding with zeros"
                    ));
                    io::copy(&mut io::repeat(0).take(left), &mut writer.out).map_err(fail)?;
                    break;
                }
                Ok(len) => len,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    self.complain(&format!("{shown}: Read error: {}", describe(&err)));
                    io::copy(&mut io::repeat(0).take(left), &mut writer.out).map_err(fail)?;
                    break;
                }
            };
            writer.out.write_all(&buffer[..len]).map_err(fail)?;
            left -= len as u64;
        }
        header::pad(&mut writer.out, entry.size).map_err(fail)?;
        writer.written += entry.size.next_multiple_of(BLOCK as u64);
        Ok(true)
    }

    /// Copies an archive over itself, without some files, or with those of others.
    pub fn rewrite(&mut self, name: &[u8], items: &[Item], joins: bool) -> Result {
        let shown = String::from_utf8_lossy(name).into_owned();
        let read = |name: &[u8]| {
            fs::read(path(name)).map_err(|err| {
                let name = String::from_utf8_lossy(name);
                fatal(format!("{name}: Cannot open: {}", describe(&err)))
            })
        };
        let names: Vec<&[u8]> = items
            .iter()
            .filter_map(|item| match item {
                Item::File(name) => Some(name.strip_suffix(b"/").unwrap_or(name)),
                Item::Directory(_) => None,
            })
            .collect();
        let mut sources = vec![read(name)?];
        if joins {
            for name in &names {
                sources.push(read(name)?);
            }
        }
        let mut result = Vec::new();
        let mut found = vec![false; names.len()];
        for source in &sources {
            if pack::detect(source).is_some() {
                return Err(fatal("Cannot update compressed archives"));
            }
            let mut reader = Reader::new(source.as_slice());
            let mut start = 0;
            loop {
                let entry = match reader.next() {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(_) => return Err(fatal("This does not look like a tar archive")),
                };
                let skipped = reader.copy(entry.size, &mut io::sink());
                skipped.map_err(|_| fatal("Unexpected EOF in archive"))?;
                let end = reader.place as usize;
                let own = entry.name.strip_suffix(b"/").unwrap_or(&entry.name);
                let is_inside = |name: &&[u8]| {
                    own.strip_prefix(*name)
                        .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
                };
                match names.iter().position(|name| is_inside(&name)) {
                    Some(at) if !joins => found[at] = true,
                    _ => result.extend(&source[start..end]),
                }
                start = end;
            }
        }
        if !joins {
            for (name, _) in names.iter().zip(&found).filter(|(_, is_found)| !**is_found) {
                let name = String::from_utf8_lossy(name).into_owned();
                self.complain(&format!("{name}: Not found in archive"));
            }
        }
        let len = (result.len() + 2 * BLOCK).next_multiple_of(RECORD as usize);
        result.resize(len, 0);
        fs::write(path(name), result)
            .map_err(|err| fatal(format!("{shown}: Cannot write: {}", describe(&err))))
    }

    /// Adds files at the end of an archive, or only those that have changed.
    pub fn append(&mut self, name: &[u8], items: &[Item], only_newer: bool) -> Result {
        let shown = String::from_utf8_lossy(name).into_owned();
        let fail = |err: io::Error| fatal(format!("{shown}: Cannot open: {}", describe(&err)));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path(name))
            .map_err(fail)?;
        let mut start = [0; 6];
        let len = file.read(&mut start).map_err(fail)?;
        if pack::detect(&start[..len]).is_some() {
            return Err(fatal("Cannot update compressed archives"));
        }
        file.rewind().map_err(fail)?;
        let mut known = HashMap::new();
        let mut end = 0;
        let mut reader = Reader::new(io::BufReader::new(&mut file));
        loop {
            match reader.next() {
                Ok(Some(entry)) => {
                    let skipped = reader.copy(entry.size, &mut io::sink());
                    skipped.map_err(|_| fatal("Unexpected EOF in archive"))?;
                    end = reader.place;
                    known.insert(entry.name, entry.time);
                }
                Ok(None) => break,
                Err(_) => return Err(fatal("This does not look like a tar archive")),
            }
        }
        drop(reader);
        file.seek(SeekFrom::Start(end)).map_err(fail)?;
        if !only_newer {
            known.clear();
        }
        let own = file.metadata().ok();
        self.create(&mut file, own, items, Some((end, known)))?;
        let end = file.stream_position().map_err(fail)?;
        file.set_len(end).map_err(fail)
    }
}
