//! `unzip` and `zipinfo`.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{self, BufRead, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt, symlink},
    },
    path::{Component, Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use ristux_programs::{dates, describe, glob};

use crate::format::{self, Archive, Broken, Entry, FLAG_ENCRYPTED, STORED};

const HELP: &str = "\
Usage: unzip [-Z] [OPTION]... FILE[.zip] [NAME]... [-x NAME...] [-d DIRECTORY]
Unpack an archive, or only the files whose names fit one of the patterns NAME, but not those
after -x. With -Z, or as zipinfo, show what is in it.

  -d DIRECTORY  unpack there
  -l            list the files
  -v            the same with more details
  -t            test whether all is fine
  -p            write the files to the standard output
  -c            the same with their names
  -z            show only the comment
  -f            only files that exist and are older
  -u            the same, and those that do not exist
  -o            replace files without asking
  -n            never replace files
  -j            do not make directories
  -C            the case of NAME does not matter
  -L            names in small letters if they come from old systems (-LL: all)
  -a            turn the line ends of texts into those of Linux (-aa: of all files)
  -K            keep the bits for setuid, setgid, and sticky
  -X            keep the owners
  -D            not the times of directories (-DD: no times at all)
  -P PASSWORD   for encrypted files. Others can see it in the list of processes
  -q            say less (-qq: nothing)

With -Z:
  -1            only the names
  -s, -m, -l    short, with how much was saved, or with sizes in the archive
  -h, -t        also the line before and after the files
  -T            times as numbers
  -z            also the comment
";

/// What went wrong, as `unzip` says it with its exit status.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Trouble {
    None = 0,
    Warning = 1,
    BadData = 2,
    NoArchive = 9,
    NoMatch = 11,
    Unsupported = 81,
    WrongPassword = 82,
}

#[derive(Default)]
struct Options {
    /// How often each letter was given.
    letters: HashMap<char, u8>,
    directory: Option<PathBuf>,
    password: Option<Vec<u8>>,
    is_info: bool,
}

impl Options {
    fn count(&self, letter: char) -> u8 {
        self.letters.get(&letter).copied().unwrap_or(0)
    }

    fn has(&self, letter: char) -> bool {
        self.count(letter) > 0
    }
}

fn fits(name: &[u8], patterns: &[Vec<u8>], ignore_case: bool) -> Option<usize> {
    let options = glob::Options {
        ignore_case,
        ..glob::Options::default()
    };
    patterns
        .iter()
        .position(|pattern| glob::matches(pattern, name, options))
}

pub fn unzip(args: Vec<Vec<u8>>, mut is_info: bool) -> u8 {
    let mut options = Options::default();
    let (mut archive, mut names, mut excluded) = (None, Vec::new(), Vec::new());
    let mut is_excluding = false;
    let mut args = args.into_iter().peekable();
    if args.peek().is_none() {
        print!("{HELP}");
        return 0;
    }
    while let Some(arg) = args.next() {
        let Some(letters) = arg.strip_prefix(b"-").filter(|it| !it.is_empty()) else {
            match (&archive, is_excluding) {
                (None, _) => archive = Some(arg),
                (_, true) => excluded.push(arg),
                (_, false) => names.push(arg),
            }
            continue;
        };
        if letters == b"-help" || letters == b"hh" || (letters == b"h" && !is_info) {
            print!("{HELP}");
            return 0;
        }
        if letters == b"-version" {
            println!("unzip (ristux) {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        is_excluding = false;
        let mut rest = letters;
        while let Some((letter, after)) = rest.split_first() {
            rest = after;
            match letter {
                b'x' => is_excluding = true,
                b'Z' => is_info = true,
                b'd' | b'P' => {
                    let value = if rest.is_empty() {
                        args.next()
                    } else {
                        Some(rest.to_vec())
                    };
                    rest = &[];
                    let Some(value) = value else {
                        eprintln!(
                            "error:  must give an argument with -{}",
                            char::from(*letter)
                        );
                        return 10;
                    };
                    match letter {
                        b'd' => options.directory = Some(OsStr::from_bytes(&value).into()),
                        _ => options.password = Some(value),
                    }
                }
                letter if letter.is_ascii_alphanumeric() || b":^".contains(letter) => {
                    *options.letters.entry(char::from(*letter)).or_default() += 1;
                }
                _ => {
                    eprint!("{HELP}");
                    return 10;
                }
            }
        }
    }
    options.is_info = is_info;
    let Some(given) = archive else {
        // Only `-v` is allowed alone.
        println!("unzip (ristux) {}", env!("CARGO_PKG_VERSION"));
        return if options.has('v') { 0 } else { 10 };
    };
    let given = String::from_utf8_lossy(&given).into_owned();
    let mut tried = vec![
        given.clone(),
        format!("{given}.zip"),
        format!("{given}.ZIP"),
    ];
    tried.retain(|name| Path::new(name).is_file());
    // The archives themselves can be named by a pattern, too.
    if tried.is_empty() && glob::is_pattern(given.as_bytes(), false) {
        let place = Path::new(&given);
        let above = place.parent().filter(|it| !it.as_os_str().is_empty());
        let entries = fs::read_dir(above.unwrap_or(Path::new(".")))
            .into_iter()
            .flatten()
            .flatten();
        let pattern = place.file_name().unwrap_or_default().as_bytes();
        let mut found: Vec<String> = entries
            .filter(|it| {
                glob::matches(pattern, it.file_name().as_bytes(), glob::Options::default())
            })
            .map(|it| above.map_or(it.file_name().into(), |above| above.join(it.file_name())))
            .map(|it: PathBuf| it.display().to_string())
            .collect();
        found.sort();
        if found.len() > 1 {
            let mut worst = 0;
            for name in &found {
                worst = worst.max(one(name, &options, &names, &excluded) as u8);
                println!();
            }
            eprintln!("{} archives were processed.", found.len());
            return worst;
        }
        tried = found;
    } else {
        tried.truncate(1);
    }
    match tried.first() {
        Some(name) => one(name, &options, &names, &excluded) as u8,
        None => {
            eprintln!("unzip:  cannot find or open {given}, {given}.zip or {given}.ZIP.");
            Trouble::NoArchive as u8
        }
    }
}

fn one(place: &str, options: &Options, names: &[Vec<u8>], excluded: &[Vec<u8>]) -> Trouble {
    let is_quiet = options.has('q') || options.has('p');
    let is_plain_list = options.is_info && (options.has('1') || options.has('2'));
    // Something that was asked for by name comes without the lines around the files.
    let is_bare = options.is_info
        && !options.has('h')
        && (!names.is_empty() || options.has('t') && !"sml".chars().any(|it| options.has(it)));
    if !is_quiet && !is_plain_list && !is_bare {
        println!("Archive:  {place}");
    }
    let result = File::open(place).map_err(Broken::from).and_then(|file| {
        let archive = Archive::read(&file)?;
        Ok((file, archive))
    });
    let (file, archive) = match result {
        Ok(found) => found,
        Err(Broken::NotOne) => {
            eprintln!(
                "  End-of-central-directory signature not found.  Either this file is not\n  \
                 a zipfile, or it constitutes one disk of a multi-part archive.  In the\n  \
                 latter case the central directory and zipfile comment will be found on\n  \
                 the last disk(s) of this archive.\n\
                 unzip:  cannot find zipfile directory in one of {place} or\n        \
                 {place}.zip, and cannot find {place}.ZIP, period."
            );
            return Trouble::NoArchive;
        }
        Err(Broken::Error(err)) => {
            eprintln!("unzip:  cannot read {place}: {}", describe(&err));
            return Trouble::NoArchive;
        }
    };
    let ignore_case = options.has('C');
    let mut used = vec![false; names.len()];
    let mut entries = Vec::new();
    for entry in &archive.entries {
        // Each pattern that fits counts as used.
        let mut is_wanted = names.is_empty();
        for (pattern, used) in names.iter().zip(&mut used) {
            if fits(&entry.name, std::slice::from_ref(pattern), ignore_case).is_some() {
                (is_wanted, *used) = (true, true);
            }
        }
        if is_wanted && fits(&entry.name, excluded, ignore_case).is_none() {
            entries.push(entry);
        }
    }
    let show_comment = || {
        if !archive.comment.is_empty() {
            let _ = io::stdout().write_all(&archive.comment);
            println!();
        }
    };
    let missing = |trouble: Trouble| {
        let mut trouble = trouble;
        for (name, _) in names.iter().zip(&used).filter(|(_, used)| !**used) {
            eprintln!(
                "caution: filename not matched:  {}",
                String::from_utf8_lossy(name)
            );
            trouble = trouble.max(Trouble::NoMatch);
        }
        trouble
    };
    if options.is_info {
        if options.has('z') && !is_plain_list {
            show_comment();
        }
        info(&archive, &entries, options, !is_bare);
        return missing(Trouble::None);
    }
    if options.has('z') {
        show_comment();
        return Trouble::None;
    }
    let is_list = options.has('l') || options.has('v');
    if !is_quiet {
        show_comment();
    }
    if is_list {
        list(&entries, options);
        return match entries.is_empty() && !names.is_empty() {
            true => Trouble::NoMatch,
            false => Trouble::None,
        };
    }
    let mut work = Work {
        file: &file,
        options,
        password: options.password.clone(),
        root: options.directory.clone().unwrap_or_default(),
        answer: None,
        directories: Vec::new(),
        links: Vec::new(),
        trouble: Trouble::None,
    };
    if options.has('t') {
        work.test(&entries, place, names.is_empty() && excluded.is_empty());
    } else {
        work.extract(&entries);
    }
    missing(work.trouble)
}

/// How much was saved, in tenths of a percent.
fn ratio(size: u64, packed: u64) -> i64 {
    if size == 0 {
        return 0;
    }
    let (size, packed) = (i128::from(size), i128::from(packed));
    let part = |saved: i128| (1000 * saved + size / 2) / size;
    match size >= packed {
        true => part(size - packed) as i64,
        false => -part(packed - size) as i64,
    }
}

fn date(entry: &Entry, format: &str) -> String {
    let time = entry.modified();
    let text = dates::format(format.as_bytes(), time, &dates::parts(time, false));
    String::from_utf8_lossy(&text).into_owned()
}

fn method_name(entry: &Entry) -> String {
    match entry.method {
        STORED => "Stored".into(),
        8 => format!(
            "Defl:{}",
            ["N", "X", "F", "S"][usize::from(entry.flags >> 1 & 3)]
        ),
        12 => "BZip2".into(),
        14 => "LZMA".into(),
        other => format!("Unk:{other:03}"),
    }
}

fn files(count: usize) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

fn list(entries: &[&Entry], options: &Options) {
    let is_long = options.has('v');
    let has_lines = options.count('q') < 2;
    if has_lines {
        match is_long {
            true => println!(
                " Length   Method    Size  Cmpr    Date    Time   CRC-32   Name\n\
                 --------  ------  ------- ---- ---------- ----- --------  ----"
            ),
            false => {
                println!("  Length      Date    Time    Name\n---------  ---------- -----   ----")
            }
        }
    }
    let (mut size, mut packed) = (0, 0);
    for entry in entries {
        size += entry.size;
        packed += entry.packed;
        let when = date(entry, "%Y-%m-%d %H:%M");
        let name = entry.shown_name();
        match is_long {
            true => println!(
                "{:8}  {:6} {:8} {:3}% {when} {:08x}  {name}",
                entry.size,
                method_name(entry),
                entry.packed,
                (ratio(entry.size, entry.packed) + 5).div_euclid(10),
                entry.crc
            ),
            false => println!("{:9}  {when}   {name}", entry.size),
        }
    }
    if has_lines {
        let count = files(entries.len());
        match is_long {
            true => println!(
                "--------          -------  ---                            -------\n\
                 {size:8}         {packed:8} {:3}%                            {count}",
                (ratio(size, packed) + 5).div_euclid(10)
            ),
            false => println!(
                "---------                     -------\n{size:9}                     {count}"
            ),
        }
    }
}

fn info(archive: &Archive, entries: &[&Entry], options: &Options, is_whole: bool) {
    if options.has('1') || options.has('2') {
        for entry in entries {
            println!("{}", entry.shown_name());
        }
        return;
    }
    let kind = ['s', 'm', 'l'].into_iter().find(|it| options.has(*it));
    let has = |letter| {
        (is_whole && kind.is_none() && !options.has('h') && !options.has('t'))
            || options.has(letter)
            || (is_whole && kind.is_some())
    };
    if has('h') {
        println!(
            "Zip file size: {} bytes, number of entries: {}",
            archive.size,
            archive.entries.len()
        );
    }
    let has_files = kind.is_some() || (!options.has('h') && !options.has('t'));
    let (mut size, mut packed) = (0, 0);
    for entry in entries {
        size += entry.size;
        packed += entry.packed;
        if !has_files {
            continue;
        }
        let mode = match entry.mode() {
            Some(mode) => mode_text(mode),
            None => {
                let (is_directory, can_write) = (entry.is_directory(), entry.attributes & 1 == 0);
                format!(
                    "{}r{}{}---",
                    if is_directory { 'd' } else { '-' },
                    if can_write { 'w' } else { '-' },
                    if is_directory { 'x' } else { '-' }
                )
            }
        };
        let system = match entry.made_by >> 8 {
            0 => "fat",
            3 => "unx",
            7 => "mac",
            10 => "ntf",
            19 => "osx",
            _ => "???",
        };
        let version = entry.made_by & 0xff;
        let is_encrypted = entry.flags & FLAG_ENCRYPTED != 0;
        let letter = match (entry.is_text, is_encrypted) {
            (true, false) => 't',
            (true, true) => 'T',
            (false, false) => 'b',
            (false, true) => 'B',
        };
        let extra = match (
            !entry.extra.is_empty(),
            entry.flags & format::FLAG_SIZES_LATER != 0,
        ) {
            (true, true) => 'X',
            (true, false) => 'x',
            (false, true) => 'l',
            (false, false) => '-',
        };
        let saved = match kind {
            Some('m') => {
                format!(
                    " {:2}%",
                    (ratio(entry.size, entry.packed) + 5).div_euclid(10)
                )
            }
            Some('l') => format!(" {:8}", entry.packed),
            _ => String::new(),
        };
        let method = match entry.method {
            STORED => "stor".into(),
            8 => format!(
                "def{}",
                ["N", "X", "F", "S"][usize::from(entry.flags >> 1 & 3)]
            ),
            12 => "bzp2".into(),
            14 => "lzma".into(),
            other => format!("u{other:03}"),
        };
        let when = date(
            entry,
            if options.has('T') {
                "%Y%m%d.%H%M%S"
            } else {
                "%y-%b-%d %H:%M"
            },
        );
        println!(
            "{mode:10}  {}.{} {system} {:8} {letter}{extra}{saved} {method} {when} {}",
            version / 10,
            version % 10,
            entry.size,
            entry.shown_name()
        );
    }
    if has('t') {
        let saved = ratio(size, packed);
        println!(
            "{}, {size} bytes uncompressed, {packed} bytes compressed:  {}{}.{}%",
            files(entries.len()),
            if saved < 0 { "-" } else { "" },
            saved.abs() / 10,
            saved.abs() % 10
        );
    }
}

fn mode_text(mode: u32) -> String {
    let kind = match mode & 0o170_000 {
        0o040_000 => 'd',
        0o120_000 => 'l',
        0o020_000 => 'c',
        0o060_000 => 'b',
        0o010_000 => 'p',
        0o140_000 => 's',
        _ => '-',
    };
    let mut text: Vec<char> = "rwxrwxrwx".chars().collect();
    for (index, letter) in text.iter_mut().enumerate() {
        if mode & 0o400 >> index == 0 {
            *letter = '-';
        }
    }
    for (index, bit, letter) in [(2, 0o4000, 's'), (5, 0o2000, 's'), (8, 0o1000, 't')] {
        if mode & bit != 0 {
            text[index] = if text[index] == 'x' {
                letter
            } else {
                letter.to_ascii_uppercase()
            };
        }
    }
    std::iter::once(kind).chain(text).collect()
}

struct Work<'a> {
    file: &'a File,
    options: &'a Options,
    password: Option<Vec<u8>>,
    root: PathBuf,
    /// Whether to replace all files, or none, after somebody said so.
    answer: Option<bool>,
    /// Their rights and times are set at the end, when nothing changes in them any more.
    directories: Vec<(PathBuf, u32, i64)>,
    /// They are made at the end, so that no file gets written through one.
    links: Vec<(PathBuf, Vec<u8>)>,
    trouble: Trouble,
}

enum Failure {
    Data(String),
    Output(io::Error),
}

impl Work<'_> {
    fn is_quiet(&self) -> bool {
        self.options.has('q') || self.options.has('p')
    }

    fn say(&self, text: &str) {
        if !self.is_quiet() {
            print!("{text}");
            let _ = io::stdout().flush();
        }
    }

    fn note(&mut self, trouble: Trouble) {
        self.trouble = self.trouble.max(trouble);
    }

    /// Unpacks an entry into `out`, and compares the checksum.
    fn copy(&self, entry: &Entry, out: &mut dyn Write) -> Result<(), Failure> {
        let bad = |err: io::Error| Failure::Data(describe(&err));
        let mut input =
            format::unpacked(self.file, entry, self.password.as_deref()).map_err(bad)?;
        let is_converted = match self.options.count('a') {
            0 => false,
            1 => entry.is_text,
            _ => true,
        };
        let mut crc = flate2::Crc::new();
        let mut buffer = vec![0; 1 << 16];
        let mut has_return = false;
        loop {
            let len = input.read(&mut buffer).map_err(bad)?;
            if len == 0 {
                break;
            }
            let part = &buffer[..len];
            crc.update(part);
            if !is_converted {
                out.write_all(part).map_err(Failure::Output)?;
                continue;
            }
            let mut text = Vec::with_capacity(len + 1);
            for byte in part {
                if has_return && *byte != b'\n' {
                    text.push(b'\r');
                }
                has_return = *byte == b'\r';
                if !has_return {
                    text.push(*byte);
                }
            }
            out.write_all(&text).map_err(Failure::Output)?;
        }
        if has_return {
            out.write_all(b"\r").map_err(Failure::Output)?;
        }
        if u64::from(crc.amount()) != entry.size & 0xffff_ffff {
            return Err(Failure::Data("the size is wrong".into()));
        }
        if crc.sum() != entry.crc {
            let text = format!("bad CRC {:08x}  (should be {:08x})", crc.sum(), entry.crc);
            return Err(Failure::Data(text));
        }
        Ok(())
    }

    /// Whether the entry can be unpacked, after asking for a password if it needs one.
    fn can_read(&mut self, entry: &Entry) -> bool {
        let name = entry.shown_name();
        if !format::is_known(entry) {
            eprintln!(
                "   skipping: {name:<22}  unsupported compression method {}",
                entry.method
            );
            self.note(Trouble::Unsupported);
            return false;
        }
        if entry.flags & FLAG_ENCRYPTED == 0 {
            return true;
        }
        let fits =
            |password: &[u8]| format::is_password(self.file, entry, password).unwrap_or(false);
        if self.password.as_deref().is_some_and(fits) {
            return true;
        }
        if self.options.password.is_none() {
            for _ in 0..3 {
                let Some(password) = ask_password(&name) else {
                    break;
                };
                if fits(&password) {
                    self.password = Some(password);
                    return true;
                }
                eprintln!("password incorrect--reenter: ");
            }
        }
        eprintln!("   skipping: {name:<22}  incorrect password");
        self.note(Trouble::WrongPassword);
        false
    }

    fn test(&mut self, entries: &[&Entry], place: &str, is_all: bool) {
        let mut bad = 0;
        for entry in entries {
            if !self.can_read(entry) {
                continue;
            }
            let name = entry.shown_name();
            self.say(&format!("    testing: {name:<22}  "));
            match self.copy(entry, &mut io::sink()) {
                Ok(()) => self.say(" OK\n"),
                Err(failure) => {
                    let text = match failure {
                        Failure::Data(text) => text,
                        Failure::Output(err) => describe(&err),
                    };
                    let start = if self.is_quiet() {
                        format!("{name:<22} ")
                    } else {
                        String::new()
                    };
                    println!("{start} {text}");
                    bad += 1;
                    self.note(Trouble::BadData);
                }
            }
        }
        if self.options.count('q') > 1 {
            return;
        }
        match (self.trouble, is_all) {
            (Trouble::None, true) => {
                println!("No errors detected in compressed data of {place}.");
            }
            (Trouble::None, false) => {
                let count = files(entries.len());
                println!("No errors detected in {place} for the {count} tested.");
            }
            _ => println!("At least one error was detected in {place} ({bad} bad)."),
        }
    }

    /// Where an entry goes: never outside of the directory.
    fn place(&mut self, entry: &Entry) -> Option<(PathBuf, PathBuf)> {
        let mut name = entry.shown_name();
        let is_old = matches!(entry.made_by >> 8, 0) && name == name.to_uppercase();
        if self.options.count('L') > 1 || (self.options.has('L') && is_old) {
            name = name.to_lowercase();
        }
        let mut inside = PathBuf::new();
        let mut is_changed = name.starts_with('/');
        for part in Path::new(&name).components() {
            match part {
                Component::Normal(part) => inside.push(part),
                Component::CurDir => {}
                Component::RootDir | Component::ParentDir | Component::Prefix(_) => {
                    is_changed = true;
                }
            }
        }
        if is_changed {
            let what = if name.starts_with('/') {
                "absolute path spec"
            } else {
                "\"../\" component(s)"
            };
            eprintln!("warning:  stripped {what} from {name}");
            self.note(Trouble::Warning);
        }
        if self.options.has('j') {
            inside = inside.file_name()?.into();
        }
        (!inside.as_os_str().is_empty()).then(|| (self.root.join(&inside), inside))
    }

    fn extract(&mut self, entries: &[&Entry]) {
        let is_stdout = self.options.has('p') || self.options.has('c');
        for entry in entries {
            if entry.is_directory() {
                if !is_stdout && !self.options.has('j') {
                    self.directory(entry);
                }
                continue;
            }
            if is_stdout {
                if !self.can_read(entry) {
                    continue;
                }
                let verb = if entry.method == STORED {
                    " extracting"
                } else {
                    "  inflating"
                };
                self.say(&format!("{verb}: {:<22}  \n", entry.shown_name()));
                let result = self.copy(entry, &mut io::stdout().lock());
                if let Err(failure) = result {
                    self.fail(&entry.shown_name(), failure);
                }
                self.say("\n");
                continue;
            }
            self.entry(entry);
        }
        let links = std::mem::take(&mut self.links);
        if !links.is_empty() {
            self.say("finishing deferred symbolic links:\n");
        }
        for (place, target) in links {
            let shown = String::from_utf8_lossy(&target).into_owned();
            self.say(&format!("  {:<22} -> {shown}\n", place.display()));
            let _ = fs::remove_file(&place);
            if let Err(err) = symlink(OsStr::from_bytes(&target), &place) {
                eprintln!(
                    "error:  cannot make {}: {}",
                    place.display(),
                    describe(&err)
                );
                self.note(Trouble::Warning);
            }
        }
        // The innermost ones first, because each change also counts for the one above.
        for (place, mode, time) in std::mem::take(&mut self.directories).into_iter().rev() {
            let _ = fs::set_permissions(&place, Permissions::from_mode(mode));
            if !self.options.has('D') {
                set_time(&place, time);
            }
        }
    }

    fn fail(&mut self, name: &str, failure: Failure) {
        match failure {
            Failure::Data(text) => {
                eprintln!("{name}: {text}");
                self.note(Trouble::BadData);
            }
            Failure::Output(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                std::process::exit(0);
            }
            Failure::Output(err) => {
                eprintln!("{name}:  write error: {}", describe(&err));
                std::process::exit(50);
            }
        }
    }

    fn directory(&mut self, entry: &Entry) {
        let Some((place, _)) = self.place(entry) else {
            return;
        };
        if place.is_dir() {
            return;
        }
        self.say(&format!("   creating: {}/\n", place.display()));
        if let Err(err) = fs::create_dir_all(&place) {
            eprintln!(
                "checkdir error:  cannot create {}: {}",
                place.display(),
                describe(&err)
            );
            self.note(Trouble::Warning);
            return;
        }
        let mode = entry.mode().map_or(0o755, |mode| mode & self.kept_bits());
        self.directories.push((place, mode, entry.modified()));
    }

    fn kept_bits(&self) -> u32 {
        if self.options.has('K') { 0o7777 } else { 0o777 }
    }

    /// Asks whether to replace a file. Returns where the entry goes then.
    fn ask(&mut self, place: PathBuf) -> Option<PathBuf> {
        let Ok(old) = fs::symlink_metadata(&place) else {
            return Some(place);
        };
        if self.options.has('n') || self.answer == Some(false) {
            return None;
        }
        if self.options.has('o') || self.answer == Some(true) {
            return Some(place);
        }
        if old.is_symlink() {
            eprintln!("{} exists and is a symbolic link.", place.display());
        }
        loop {
            eprint!(
                "replace {}? [y]es, [n]o, [A]ll, [N]one, [r]ename: ",
                place.display()
            );
            let mut line = String::new();
            if io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
                eprintln!(" NULL\n(EOF or read error, treating as \"[N]one\" ...)");
                self.answer = Some(false);
                self.note(Trouble::Warning);
                return None;
            }
            match line.trim_start().chars().next() {
                Some('y' | 'Y') => return Some(place),
                Some('n') => return None,
                Some('A') => {
                    self.answer = Some(true);
                    return Some(place);
                }
                Some('N') => {
                    self.answer = Some(false);
                    return None;
                }
                Some('r' | 'R') => {
                    eprint!("new name: ");
                    let mut name = String::new();
                    let _ = io::stdin().lock().read_line(&mut name);
                    let name = name.trim_end_matches('\n');
                    if !name.is_empty() {
                        return self.ask(self.root.join(name));
                    }
                }
                _ => eprintln!("error:  invalid response [{}]", line.trim_end()),
            }
        }
    }

    fn entry(&mut self, entry: &Entry) {
        let Some((place, _)) = self.place(entry) else {
            return;
        };
        let modified = entry.modified();
        let old = fs::metadata(&place).ok();
        let (is_fresh, is_update) = (self.options.has('f'), self.options.has('u'));
        if is_fresh || is_update {
            match &old {
                // Times in archives can be exact to two seconds only.
                Some(old) if modified <= old.mtime() && !place.is_symlink() => return,
                None if is_fresh => return,
                _ => {}
            }
        }
        let Some(place) = self.ask(place) else {
            return;
        };
        if !self.can_read(entry) {
            return;
        }
        if let Some(above) = place.parent().filter(|it| !it.as_os_str().is_empty())
            && let Err(err) = fs::create_dir_all(above)
        {
            eprintln!(
                "checkdir error:  cannot create {}: {}",
                above.display(),
                describe(&err)
            );
            self.note(Trouble::Warning);
            return;
        }
        let shown = place.display().to_string();
        if entry.is_link() {
            let mut target = Vec::new();
            match self.copy(entry, &mut target) {
                Ok(()) => {
                    let text = String::from_utf8_lossy(&target).into_owned();
                    self.say(&format!("    linking: {shown:<22}  -> {text} \n"));
                    self.links.push((place, target));
                }
                Err(failure) => self.fail(&shown, failure),
            }
            return;
        }
        let verb = if entry.method == STORED {
            " extracting"
        } else {
            "  inflating"
        };
        self.say(&format!("{verb}: {shown:<22}  "));
        // A new file instead of the old one, which can be a link or belong to somebody else.
        let _ = fs::remove_file(&place);
        let mut file = match File::create_new(&place) {
            Ok(file) => file,
            Err(err) => {
                self.say("\n");
                eprintln!("error:  cannot create {shown}\n        {}", describe(&err));
                self.note(Trouble::Warning);
                return;
            }
        };
        let result = self.copy(entry, &mut file);
        self.say("\n");
        if let Err(failure) = result {
            self.fail(&shown, failure);
        }
        if self.options.has('X')
            && let Some((user, group)) = entry.owners()
        {
            let _ = std::os::unix::fs::fchown(&file, Some(user), Some(group));
        }
        if let Some(mode) = entry.mode() {
            let _ = file.set_permissions(Permissions::from_mode(mode & self.kept_bits()));
        }
        if self.options.count('D') < 2 {
            set_time(&place, modified);
        }
    }
}

fn set_time(place: &Path, seconds: i64) {
    let distance = Duration::from_secs(seconds.unsigned_abs());
    let time = match seconds < 0 {
        true => UNIX_EPOCH.checked_sub(distance),
        false => UNIX_EPOCH.checked_add(distance),
    };
    if let (Some(time), Ok(file)) = (time, File::open(place)) {
        let _ = file.set_modified(time);
    }
}

/// Reads a password from the terminal, without showing it.
fn ask_password(name: &str) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;

    let terminal = File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let _ = write!(&terminal, "{name} password: ");
    let mut settings = std::mem::MaybeUninit::uninit();
    // SAFETY: The structure is filled if the call works, and only then used.
    let old = unsafe {
        if libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr()) != 0 {
            return None;
        }
        settings.assume_init()
    };
    let mut hidden = old;
    hidden.c_lflag &= !libc::ECHO;
    // SAFETY: The kernel only reads the structures.
    unsafe { libc::tcsetattr(terminal.as_raw_fd(), libc::TCSAFLUSH, &raw const hidden) };
    let mut line = Vec::new();
    let read = io::BufReader::new(&terminal).read_until(b'\n', &mut line);
    // SAFETY: As above.
    unsafe { libc::tcsetattr(terminal.as_raw_fd(), libc::TCSAFLUSH, &raw const old) };
    let _ = writeln!(&terminal);
    let line = line.strip_suffix(b"\n").unwrap_or(&line);
    (read.is_ok() && !line.is_empty()).then(|| line.to_vec())
}
