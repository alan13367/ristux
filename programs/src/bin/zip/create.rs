//! `zip`, which makes and changes archives.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, BufRead, BufWriter, IsTerminal, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

use flate2::{Compression, write::DeflateEncoder};
use ristux_programs::{describe, glob};

use crate::format::{self, Archive, Broken, DEFLATED, Entry, STORED};

const HELP: &str = "\
Usage: zip [OPTION]... ARCHIVE [FILE]... [-x NAME...] [-i NAME...]
Put files into an archive, or replace them there. ARCHIVE gets .zip at its end if it has no
ending. `-` as ARCHIVE is the standard output, and as FILE the standard input.

  -r, --recurse-paths   also what is in directories
  -R                    files in all directories below this one that fit the patterns FILE
  -x, --exclude NAME... not these ones, as patterns such as '*.o' or 'target/*'
  -i, --include NAME... only these ones
  -@, --names-stdin     read the names from the standard input
  -u, --update          only files that are newer than in the archive, or new
  -f, --freshen         only files that are newer than in the archive
  -FS, --filesync       the same, and delete what is not there any more
  -d, --delete          delete the names FILE from the archive
  -m, --move            delete the files afterwards
  -j, --junk-paths      without their directories
  -D, --no-dir-entries  no entries for directories
  -y, --symlinks        keep links as links, instead of what they lead to
  -0 ... -9             from only putting together to the smallest
  -n, --suffixes LIST   do not pack files that end with one of these, such as .jpg:.png
  -l, -ll               turn the line ends of texts into those of Windows, or back
  -X, --no-extra        without owners and exact times
  -o, --latest-time     the archive gets the time of the newest file in it
  -z, --archive-comment read a comment for the archive
  -O, --out ARCHIVE     write the result there, and leave the old one as it is
  -b, --temp-path DIR   (has no effect)
  -T, --test            test the archive before it takes the place of the old one
  -q, --quiet           say nothing
  -v, --verbose         say more
";

/// Files that are packed already.
const PACKED: &str = ".Z:.zip:.zoo:.arc:.lzh:.arj";

type Failure = (u8, String);

const NOTHING: u8 = 12;

/// Long names, and those with two letters, with the letter that stands for them.
const NAMES: [(&str, char); 36] = [
    ("recurse-paths", 'r'),
    ("recurse-patterns", 'R'),
    ("exclude", 'x'),
    ("include", 'i'),
    ("names-stdin", '@'),
    ("update", 'u'),
    ("freshen", 'f'),
    ("filesync", 'S'),
    ("FS", 'S'),
    ("delete", 'd'),
    ("move", 'm'),
    ("junk-paths", 'j'),
    ("no-dir-entries", 'D'),
    ("symlinks", 'y'),
    ("suffixes", 'n'),
    ("to-crlf", 'l'),
    ("from-crlf", 'L'),
    ("ll", 'L'),
    ("no-extra", 'X'),
    ("strip-extra", 'X'),
    ("latest-time", 'o'),
    ("archive-comment", 'z'),
    ("output-file", 'O'),
    ("out", 'O'),
    ("temp-path", 'b'),
    ("test", 'T'),
    ("quiet", 'q'),
    ("verbose", 'v'),
    ("grow", 'g'),
    ("encrypt", 'e'),
    ("password", 'P'),
    ("compression-method", 'Z'),
    ("fix", 'F'),
    ("show-files", 's'),
    ("sf", 's'),
    ("help", 'h'),
];

#[derive(Default)]
struct Options {
    letters: HashMap<char, Vec<u8>>,
    level: Option<u32>,
    excluded: Vec<Vec<u8>>,
    included: Vec<Vec<u8>>,
    names: Vec<Vec<u8>>,
}

impl Options {
    fn has(&self, letter: char) -> bool {
        self.letters.contains_key(&letter)
    }

    fn parse(args: Vec<Vec<u8>>) -> Result<Self, Failure> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        // After `-x` and `-i`, all names up to the next option belong to it.
        let mut list = None;
        let mut only_names = false;
        while let Some(arg) = args.next() {
            let letters = arg
                .strip_prefix(b"-")
                .filter(|it| !it.is_empty() && !only_names);
            let Some(letters) = letters else {
                match list {
                    Some(_) if arg == b"@" => list = None,
                    Some('x') => options.excluded.push(arg),
                    Some(_) => options.included.push(arg),
                    None => options.names.push(arg),
                }
                continue;
            };
            list = None;
            if letters == b"-" {
                only_names = true;
                continue;
            }
            let text = String::from_utf8_lossy(letters).into_owned();
            let long = text.strip_prefix('-');
            let (word, joined) = match long.and_then(|it| it.split_once('=')) {
                Some((name, value)) => (Some(name), Some(value.to_owned())),
                None => (long.or(Some(&text)), None),
            };
            let named = NAMES.iter().filter(|(name, _)| {
                Some(*name) == word
                    || (long.is_some() && word.is_some_and(|it| name.starts_with(it)))
            });
            let named = named.map(|it| it.1).next();
            if long.is_some() && named.is_none() {
                return Err((
                    16,
                    format!(
                        "Invalid command arguments (long option '{}' not supported)",
                        long.unwrap_or(&text)
                    ),
                ));
            }
            let all: Vec<char> = named.map_or_else(|| text.chars().collect(), |it| vec![it]);
            let mut rest = &all[..];
            let mut joined = joined;
            while let Some((letter, after)) = rest.split_first() {
                rest = after;
                match letter {
                    '0'..='9' => options.level = letter.to_digit(10),
                    'x' | 'i' => {
                        let mut value: String = rest.iter().collect();
                        value.extend(joined.take());
                        rest = &[];
                        match value.is_empty() {
                            true => list = Some(*letter),
                            false if *letter == 'x' => options.excluded.push(value.into_bytes()),
                            false => options.included.push(value.into_bytes()),
                        }
                        options.letters.insert(*letter, Vec::new());
                    }
                    'b' | 'n' | 'O' | 'P' | 't' | 'Z' => {
                        let mut value: String = rest.iter().collect();
                        value.extend(joined.take());
                        rest = &[];
                        let value = match value.is_empty() {
                            true => args.next(),
                            false => Some(value.into_bytes()),
                        };
                        let text = format!(
                            "Invalid command arguments (option '{letter}' requires a value)"
                        );
                        options.letters.insert(*letter, value.ok_or((16, text))?);
                    }
                    letter if "rR@ufSdmjDylLXozTqvghs".contains(*letter) => {
                        options.letters.insert(*letter, Vec::new());
                    }
                    'c' | 'F' | 'A' | 'J' | 'e' | 'k' | 'w' => {
                        let text = match letter {
                            'e' => {
                                "zip can only do an encryption that is easy to break. Encrypt the archive itself"
                            }
                            _ => "this option does not exist here",
                        };
                        return Err((16, format!("Invalid command arguments ({letter}: {text})")));
                    }
                    _ => {
                        let text = format!("short option '{letter}' not supported");
                        return Err((16, format!("Invalid command arguments ({text})")));
                    }
                }
            }
        }
        if options.has('P') {
            let text =
                "zip can only do an encryption that is easy to break. Encrypt the archive itself";
            return Err((16, format!("Invalid command arguments (P: {text})")));
        }
        Ok(options)
    }
}

pub fn zip(args: Vec<Vec<u8>>) -> u8 {
    let is_piped = !io::stdout().is_terminal() && !io::stdin().is_terminal();
    let mut args = args;
    if args.is_empty() {
        if !is_piped {
            print!("{HELP}");
            return 0;
        }
        args = vec![b"-".to_vec(), b"-".to_vec()];
    }
    let is_archive = args.iter().any(|it| it == b"-");
    let result = Options::parse(args).and_then(|options| match options.has('h') {
        true => {
            print!("{HELP}");
            Ok(0)
        }
        false => Job::new(options)?.run(),
    });
    match result {
        Ok(status) => status,
        Err((status, message)) => {
            if !message.is_empty() {
                match is_archive {
                    true => eprintln!("\nzip error: {message}"),
                    false => println!("\nzip error: {message}"),
                }
            }
            status
        }
    }
}

/// A file that goes into the archive.
struct Source {
    /// Nothing for the standard input.
    place: Option<PathBuf>,
    data: Option<Metadata>,
}

struct Job {
    options: Options,
    /// Nothing for the standard output.
    target: Option<PathBuf>,
    /// As it is shown.
    shown: String,
    old: Option<(File, Archive)>,
    sources: Vec<(Vec<u8>, Source)>,
    known: HashSet<Vec<u8>>,
    status: u8,
}

fn matches(name: &[u8], patterns: &[Vec<u8>]) -> bool {
    let fits = |pattern: &Vec<u8>| glob::matches(pattern, name, glob::Options::default());
    patterns.iter().any(fits)
}

impl Job {
    fn new(mut options: Options) -> Result<Self, Failure> {
        if options.names.is_empty() {
            return Err((16, "Invalid command arguments (no archive name)".into()));
        }
        let name = options.names.remove(0);
        let mut target = (name != b"-").then(|| PathBuf::from(OsStr::from_bytes(&name)));
        if let Some(place) = &mut target
            && !place
                .file_name()
                .unwrap_or_default()
                .as_bytes()
                .contains(&b'.')
        {
            place.as_mut_os_string().push(".zip");
        }
        let shown = target
            .as_ref()
            .map_or("-".into(), |it| it.display().to_string());
        let old = match target.as_ref().filter(|it| it.exists()) {
            Some(place) => {
                let result = File::open(place).map_err(Broken::from);
                let result = result.and_then(|file| Archive::read(&file).map(|it| (file, it)));
                Some(result.map_err(|broken| match broken {
                    Broken::NotOne => (3, format!("Zip file structure invalid ({shown})")),
                    Broken::Error(err) => (18, format!("{shown}: {}", describe(&err))),
                })?)
            }
            None => None,
        };
        Ok(Self {
            options,
            target,
            shown,
            old,
            sources: Vec::new(),
            known: HashSet::new(),
            status: 0,
        })
    }

    fn say(&self, text: &str) {
        if self.options.has('q') {
            return;
        }
        // The standard output can be the archive.
        match self.target {
            Some(_) => {
                print!("{text}");
                let _ = io::stdout().flush();
            }
            None => eprint!("{text}"),
        }
    }

    fn warn(&self, text: &str) {
        match self.target {
            Some(_) => println!("\tzip warning: {text}"),
            None => eprintln!("\tzip warning: {text}"),
        }
    }

    fn nothing(&self) -> Failure {
        (NOTHING, format!("Nothing to do! ({})", self.shown))
    }

    fn is_wanted(&self, name: &[u8]) -> bool {
        (!self.options.has('i') || matches(name, &self.options.included))
            && !matches(name, &self.options.excluded)
    }

    fn add(&mut self, place: &Path, is_inside: bool) {
        let follow = !self.options.has('y');
        let data = match follow {
            true => fs::metadata(place),
            false => fs::symlink_metadata(place),
        };
        let shown = place.display();
        let data = match data {
            Ok(data) => data,
            Err(_) if is_inside => {
                self.warn(&format!("could not open for reading: {shown}"));
                self.status = 18;
                return;
            }
            Err(_) => {
                if !self.options.has('q') {
                    self.warn(&format!("name not matched: {shown}"));
                }
                return;
            }
        };
        let is_own = self.target.as_ref().and_then(|it| fs::metadata(it).ok());
        if is_own.is_some_and(|own| (own.dev(), own.ino()) == (data.dev(), data.ino())) {
            return;
        }
        let mut name = place.as_os_str().as_bytes();
        while let Some(rest) = name.strip_prefix(b"./").or(name.strip_prefix(b"/")) {
            name = rest;
        }
        let mut name = name.to_vec();
        if data.is_dir() {
            while name.ends_with(b"/") {
                name.pop();
            }
            let has_entry = !self.options.has('D') && !self.options.has('j');
            if !name.is_empty() && name != b"." && has_entry {
                name.push(b'/');
                if !self.options.has('R') || matches(&name, &self.options.names) {
                    self.put(
                        name,
                        Source {
                            place: Some(place.into()),
                            data: Some(data),
                        },
                    );
                }
            }
            if !self.options.has('r') && !self.options.has('R') {
                return;
            }
            // As the volume has them, like the original does.
            match fs::read_dir(place) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        self.add(&place.join(entry.file_name()), true);
                    }
                }
                Err(_) => {
                    self.warn(&format!("could not open directory for reading: {shown}"));
                    self.status = 18;
                }
            }
            return;
        }
        if !data.is_file() && !data.is_symlink() {
            // Reading from a pipe or device could take forever.
            self.warn(&format!("{shown} is not a regular file, and is left out"));
            return;
        }
        if self.options.has('j') {
            name = name
                .rsplit(|it| *it == b'/')
                .next()
                .unwrap_or_default()
                .to_vec();
        }
        if self.options.has('R') && !matches(&name, &self.options.names) {
            return;
        }
        self.put(
            name,
            Source {
                place: Some(place.into()),
                data: Some(data),
            },
        );
    }

    fn put(&mut self, name: Vec<u8>, source: Source) {
        if self.is_wanted(&name) && self.known.insert(name.clone()) {
            self.sources.push((name, source));
        }
    }

    fn run(mut self) -> Result<u8, Failure> {
        if self.options.has('d') {
            return self.delete();
        }
        let mut names = self.options.names.clone();
        if self.options.has('@') {
            for line in io::stdin().lock().split(b'\n').map_while(Result::ok) {
                if !line.is_empty() {
                    names.push(line);
                }
            }
        }
        let old_names = || {
            self.old
                .iter()
                .flat_map(|(_, it)| &it.entries)
                .map(|it| it.name.clone())
        };
        if self.options.has('R') {
            names = vec![b".".to_vec()];
        } else if names.is_empty() && (self.options.has('f') || self.options.has('u')) {
            names = old_names().collect();
        }
        let has_names = !names.is_empty();
        for name in names {
            if name == b"-" {
                self.put(
                    name,
                    Source {
                        place: None,
                        data: None,
                    },
                );
                continue;
            }
            self.add(Path::new(OsStr::from_bytes(&name)), false);
        }
        let entries = self
            .old
            .as_ref()
            .map(|(_, it)| it.entries.clone())
            .unwrap_or_default();
        let is_fresh = self.options.has('f');
        if is_fresh || self.options.has('u') || self.options.has('S') {
            let is_sync = self.options.has('S');
            let old: HashMap<&[u8], &Entry> =
                entries.iter().map(|it| (it.name.as_slice(), it)).collect();
            self.sources.retain(|(name, source)| {
                let Some(entry) = old.get(name.as_slice()) else {
                    return !is_fresh;
                };
                let Some(data) = &source.data else {
                    return true;
                };
                // The time in an archive can be exact to two seconds only.
                let (old, new) = (entry.modified(), data.mtime());
                match is_sync {
                    true => old.abs_diff(new) > 1 || (entry.size != data.len() && !data.is_dir()),
                    false => new > old + new % 2,
                }
            });
        }
        let is_comment = self.options.has('z');
        if self.options.has('s') {
            self.say("Would Add/Update:\n");
            for (name, _) in &self.sources {
                self.say(&format!("  {}\n", String::from_utf8_lossy(name)));
            }
            return Ok(0);
        }
        // With `-FS`, only what still exists stays.
        let is_kept = |name: &Vec<u8>| !self.options.has('S') || self.known.contains(name);
        let has_gone = entries.iter().any(|it| !is_kept(&it.name));
        if self.sources.is_empty() && !is_comment && !has_gone && !self.options.has('T') {
            if (is_fresh || self.options.has('u') || self.options.has('S')) && self.old.is_some() {
                return Ok(NOTHING);
            }
            return Err(self.nothing());
        }
        if self.sources.is_empty() && self.options.has('T') && !has_names {
            self.test(self.target.clone().as_deref())?;
            return Ok(0);
        }
        self.write(entries)
    }

    fn delete(self) -> Result<u8, Failure> {
        let Some((_, archive)) = &self.old else {
            return Err((13, format!("Missing or empty zip file ({})", self.shown)));
        };
        let mut kept = Vec::new();
        let mut used = HashSet::new();
        for entry in &archive.entries {
            let pattern = self
                .options
                .names
                .iter()
                .find(|it| matches(&entry.name, std::slice::from_ref(it)));
            match pattern.filter(|_| self.is_wanted(&entry.name)) {
                Some(pattern) => {
                    used.insert(pattern.clone());
                    self.say(&format!("deleting: {}\n", entry.shown_name()));
                }
                None => kept.push(entry.clone()),
            }
        }
        for name in self
            .options
            .names
            .iter()
            .filter(|name| !used.contains(*name))
        {
            self.warn(&format!(
                "name not matched: {}",
                String::from_utf8_lossy(name)
            ));
        }
        if used.is_empty() {
            return Err(self.nothing());
        }
        if kept.is_empty() {
            self.warn("zip file empty");
            if let Some(place) = self.target.as_ref().filter(|_| !self.options.has('O')) {
                let _ = fs::remove_file(place);
            }
            return Ok(0);
        }
        self.write_all(kept, HashMap::new())
    }

    fn write(mut self, entries: Vec<Entry>) -> Result<u8, Failure> {
        let mut sources = std::mem::take(&mut self.sources);
        // Those that are there already keep their place.
        let old: HashSet<&[u8]> = entries.iter().map(|it| it.name.as_slice()).collect();
        let (updated, new): (Vec<_>, Vec<_>) = sources
            .drain(..)
            .partition(|(name, _)| old.contains(name.as_slice()));
        let mut updated: HashMap<Vec<u8>, Source> = updated.into_iter().collect();
        let mut kept = Vec::new();
        for entry in entries.iter() {
            if self.options.has('S') && !self.known.contains(&entry.name) {
                self.say(&format!("deleting: {}\n", entry.shown_name()));
                continue;
            }
            kept.push(entry.clone());
        }
        let mut all: HashMap<Vec<u8>, Source> = updated.drain().collect();
        for (name, source) in new {
            kept.push(Entry {
                name: name.clone(),
                offset: u64::MAX,
                ..Entry::default()
            });
            all.insert(name, source);
        }
        self.write_all(kept, all)
    }

    /// Writes the archive anew: `sources` are the files that are read, and the others come from
    /// the old one.
    fn write_all(
        mut self,
        entries: Vec<Entry>,
        mut sources: HashMap<Vec<u8>, Source>,
    ) -> Result<u8, Failure> {
        let out = self
            .options
            .letters
            .get(&'O')
            .map(|it| PathBuf::from(OsStr::from_bytes(it)));
        let target = out.or(self.target.clone());
        let above = target
            .as_ref()
            .and_then(|it| it.parent())
            .filter(|it| !it.as_os_str().is_empty());
        let above = match &target {
            Some(_) => above.unwrap_or(Path::new(".")).to_owned(),
            None => std::env::temp_dir(),
        };
        let place = above.join(format!("zi{:06}", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&place);
        let file = file.map_err(|err| {
            eprintln!("zip I/O error: {}", describe(&err));
            (15, format!("Could not create output file ({})", self.shown))
        })?;
        let guard = Unfinished(Some(place.clone()));
        let failed = |err: io::Error| (14, format!("{}: {}", self.shown, describe(&err)));
        let mut out = BufWriter::with_capacity(1 << 16, file);
        let mut archive = Archive::default();
        let (mut size, mut packed) = (0, 0);
        let mut moved = Vec::new();
        for mut entry in entries {
            let position = out.stream_position().map_err(failed)?;
            let Some(source) = sources.remove(&entry.name) else {
                let Some((old, _)) = &self.old else {
                    continue;
                };
                let mut data = format::packed(old, &entry).map_err(failed)?;
                entry.offset = position;
                // The sizes are known now, so they can stand before the data.
                entry.flags &= !format::FLAG_SIZES_LATER;
                entry
                    .write_start(&mut out, format::needs_big(&entry))
                    .map_err(failed)?;
                io::copy(&mut data, &mut out).map_err(failed)?;
                size += entry.size;
                packed += entry.packed;
                archive.entries.push(entry);
                continue;
            };
            let is_new = entry.offset == u64::MAX;
            let name = entry.shown_name();
            self.say(&format!(
                "{}: {name}",
                if is_new { "  adding" } else { "updating" }
            ));
            match self.pack(entry.name.clone(), &source, &mut out, position) {
                Ok(new) => {
                    let saved = match new.size > new.packed {
                        true => (1 + 200 * (new.size - new.packed) / new.size) / 2,
                        false => 0,
                    };
                    let what = if new.method == STORED {
                        "stored"
                    } else {
                        "deflated"
                    };
                    match self.options.has('v') {
                        true => self.say(&format!(
                            "\t(in={}) (out={}) ({what} {saved}%)\n",
                            new.size, new.packed
                        )),
                        false => self.say(&format!(" ({what} {saved}%)\n")),
                    }
                    size += new.size;
                    packed += new.packed;
                    archive.entries.push(new);
                    moved.extend(source.place);
                }
                Err(Problem::Input(err)) => {
                    self.say("\n");
                    self.warn(&format!(
                        "could not open for reading: {name} ({})",
                        describe(&err)
                    ));
                    self.status = 18;
                    out.seek(SeekFrom::Start(position))
                        .map_err(|err| (14, describe(&err)))?;
                }
                Err(Problem::Output(err)) => {
                    return Err((14, format!("{}: {}", self.shown, describe(&err))));
                }
            }
        }
        let failed = |err: io::Error| (14, format!("{}: {}", self.shown, describe(&err)));
        if self.options.has('v') && size > 0 {
            let saved = if size > packed {
                (1 + 200 * (size - packed) / size) / 2
            } else {
                0
            };
            self.say(&format!(
                "total bytes={size}, compressed={packed} -> {saved}% savings\n"
            ));
        }
        archive.comment = match &self.old {
            Some((_, old)) => old.comment.clone(),
            None => Vec::new(),
        };
        if self.options.has('z') {
            self.say("enter new zip file comment (end with .):\n");
            let lines = io::stdin().lock().split(b'\n').map_while(Result::ok);
            let lines: Vec<Vec<u8>> = lines.take_while(|line| line != b".").collect();
            archive.comment = lines.join(&b"\r\n"[..]);
            archive.comment.truncate(0xffff);
        }
        let end = out.stream_position().map_err(failed)?;
        archive.write_end(&mut out, end).map_err(failed)?;
        let end = out.stream_position().map_err(failed)?;
        let mut file = out.into_inner().map_err(|err| failed(err.into_error()))?;
        file.set_len(end).map_err(failed)?;
        if self.options.has('T') {
            self.test(Some(&place))?;
        }
        let Some(target) = target else {
            file.rewind().map_err(failed)?;
            io::copy(&mut file, &mut io::stdout().lock()).map_err(failed)?;
            return Ok(self.status);
        };
        if self.options.has('o') {
            let newest = archive
                .entries
                .iter()
                .map(Entry::modified)
                .max()
                .unwrap_or(0);
            let time = std::time::Duration::from_secs(newest.max(0) as u64);
            let _ = file.set_modified(std::time::UNIX_EPOCH + time);
        }
        // The new one gets the rights that the old one had, or those of any new file.
        let mode = match fs::metadata(&target) {
            Ok(old) => old.permissions(),
            Err(_) => {
                // SAFETY: Always works. The second call brings the old value back.
                let mask = unsafe {
                    let mask = libc::umask(0);
                    libc::umask(mask);
                    mask
                };
                fs::Permissions::from_mode(0o666 & !(mask as u32))
            }
        };
        let _ = file.set_permissions(mode);
        fs::rename(&place, &target).map_err(failed)?;
        guard.keep();
        if self.options.has('m') {
            for place in moved.iter().filter(|it| !it.is_dir() || it.is_symlink()) {
                if let Err(err) = fs::remove_file(place) {
                    self.warn(&format!(
                        "could not delete {}: {}",
                        place.display(),
                        describe(&err)
                    ));
                }
            }
            for place in moved.iter().rev() {
                // Only those that are empty now.
                let _ = fs::remove_dir(place);
            }
        }
        Ok(self.status)
    }

    /// Lets `unzip` read all of an archive.
    fn test(&self, place: Option<&Path>) -> Result<(), Failure> {
        let place = place.ok_or((16, "Invalid command arguments (cannot test -)".to_owned()))?;
        let status = Command::new("unzip").arg("-tqq").arg(place).status();
        if !status.is_ok_and(|status| status.success()) {
            self.say(&format!("test of {} FAILED\n", self.shown));
            return Err((8, "Zip file invalid, could not spawn unzip, or wrong unzip (original files unmodified)".into()));
        }
        self.say(&format!("test of {} OK\n", self.shown));
        Ok(())
    }

    fn pack(
        &self,
        name: Vec<u8>,
        source: &Source,
        out: &mut BufWriter<File>,
        position: u64,
    ) -> Result<Entry, Problem> {
        let now = ristux_programs::dates::now();
        let (modified, mode, owners) = match &source.data {
            Some(data) => (data.mtime(), data.mode(), (data.uid(), data.gid())),
            // As on Linux: something that came through a pipe.
            None => (now, 0o010_600, (0, 0)),
        };
        let mut entry = Entry {
            name,
            made_by: 0x031e,
            needed: 10,
            offset: position,
            attributes: mode << 16,
            ..Entry::default()
        };
        entry.set_times(modified, (!self.options.has('X')).then_some(owners));
        if mode & 0o200 == 0 {
            entry.attributes |= 1;
        }
        if entry.name.iter().any(|byte| *byte >= 128) && std::str::from_utf8(&entry.name).is_ok() {
            entry.flags |= 0x800;
        }
        if entry.is_directory() {
            entry.attributes |= 0x10;
            entry.write_start(out, false).map_err(Problem::Output)?;
            return Ok(entry);
        }
        let is_link = source.data.as_ref().is_some_and(Metadata::is_symlink);
        let place = source.place.as_deref();
        let mut input: Box<dyn Read> = match place {
            None => Box::new(io::stdin().lock()),
            Some(place) if is_link => {
                let target = fs::read_link(place).map_err(Problem::Input)?;
                Box::new(io::Cursor::new(target.into_os_string().into_vec()))
            }
            Some(place) => Box::new(File::open(place).map_err(Problem::Input)?),
        };
        let listed = self
            .options
            .letters
            .get(&'n')
            .map(|it| String::from_utf8_lossy(it).into_owned());
        let listed = listed.unwrap_or_else(|| PACKED.into());
        let mut endings = listed.split([':', ',']).filter(|it| !it.is_empty());
        let is_packed = endings.any(|ending| entry.name.ends_with(ending.as_bytes()));
        let level = self.options.level.unwrap_or(6);
        entry.method = if is_packed || is_link || level == 0 {
            STORED
        } else {
            DEFLATED
        };
        // Files can grow meanwhile, so there is some room.
        let expected = source.data.as_ref().map_or(u64::MAX, Metadata::len);
        let is_big = expected >= 0xf000_0000;
        // A place for the start, which is written when everything is known.
        entry.write_start(out, is_big).map_err(Problem::Output)?;
        let start = out.stream_position().map_err(Problem::Output)?;
        let mut crc = flate2::Crc::new();
        let mut look = Kind::default();
        let mut buffer = vec![0; 1 << 16];
        let mut convert = Lines::new(self.options.has('l'), self.options.has('L'));
        // What is so small gets no smaller, but is needed again then.
        let mut first = Vec::new();
        let mut packer = match entry.method {
            DEFLATED => Packer::Deflated(DeflateEncoder::new(&mut *out, Compression::new(level))),
            _ => Packer::Plain(&mut *out),
        };
        loop {
            let len = match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(len) => len,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(Problem::Input(err)),
            };
            let part = convert.change(&buffer[..len]);
            crc.update(&part);
            look.add(&part);
            entry.size += part.len() as u64;
            if entry.size <= buffer.len() as u64 {
                first.extend_from_slice(&part);
            }
            let written = match &mut packer {
                Packer::Deflated(packer) => packer.write_all(&part),
                Packer::Plain(out) => out.write_all(&part),
            };
            written.map_err(Problem::Output)?;
        }
        packer.finish().map_err(Problem::Output)?;
        let end = out.stream_position().map_err(Problem::Output)?;
        entry.packed = end - start;
        entry.crc = crc.sum();
        entry.is_text = look.is_text() && !is_link;
        if entry.method == DEFLATED {
            entry.needed = 20;
            entry.flags |= match level {
                1 | 2 => 4,
                8 | 9 => 2,
                _ => 0,
            };
        }
        if entry.method == DEFLATED
            && entry.packed >= entry.size
            && entry.size == first.len() as u64
        {
            entry.method = STORED;
            entry.needed = 10;
            entry.flags &= !6;
            entry.packed = entry.size;
            out.seek(SeekFrom::Start(start)).map_err(Problem::Output)?;
            out.write_all(&first).map_err(Problem::Output)?;
        }
        let end = start + entry.packed;
        if !is_big && format::needs_big(&entry) {
            return Err(Problem::Input(io::Error::other("the file grew too much")));
        }
        out.seek(SeekFrom::Start(position))
            .map_err(Problem::Output)?;
        entry.write_start(out, is_big).map_err(Problem::Output)?;
        out.seek(SeekFrom::Start(end)).map_err(Problem::Output)?;
        Ok(entry)
    }
}

enum Packer<'a> {
    Plain(&'a mut BufWriter<File>),
    Deflated(DeflateEncoder<&'a mut BufWriter<File>>),
}

impl Packer<'_> {
    fn finish(self) -> io::Result<()> {
        match self {
            Self::Plain(_) => Ok(()),
            Self::Deflated(packer) => packer.finish().map(|_| ()),
        }
    }
}

enum Problem {
    Input(io::Error),
    Output(io::Error),
}

/// Removes the new archive if it does not get finished.
struct Unfinished(Option<PathBuf>);

impl Unfinished {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(place) = &self.0 {
            let _ = fs::remove_file(place);
        }
    }
}

/// Finds out whether something is text, as `zlib` does it.
#[derive(Default)]
struct Kind {
    has_text: bool,
    has_other: bool,
}

impl Kind {
    fn add(&mut self, part: &[u8]) {
        for byte in part {
            match byte {
                0..=6 | 14..=25 | 28..=31 => self.has_other = true,
                9 | 10 | 13 | 32.. => self.has_text = true,
                _ => {}
            }
        }
    }

    fn is_text(&self) -> bool {
        self.has_text && !self.has_other
    }
}

/// Changes the ends of lines.
struct Lines {
    to_windows: bool,
    to_linux: bool,
}

impl Lines {
    fn new(to_windows: bool, to_linux: bool) -> Self {
        Self {
            to_windows,
            to_linux,
        }
    }

    fn change<'a>(&mut self, part: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        if !self.to_windows && !self.to_linux {
            return part.into();
        }
        // Not for what is no text.
        if part.contains(&0) {
            (self.to_windows, self.to_linux) = (false, false);
            return part.into();
        }
        let mut changed = Vec::with_capacity(part.len());
        for (index, byte) in part.iter().enumerate() {
            if self.to_windows && *byte == b'\n' {
                changed.push(b'\r');
            }
            if !(self.to_linux && *byte == b'\r' && part.get(index + 1) == Some(&b'\n')) {
                changed.push(*byte);
            }
        }
        changed.into()
    }
}
