//! Puts files into archives, and takes them out again.

mod create;
mod extract;
mod header;

use std::{
    collections::HashMap,
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::fd::AsFd,
    process::{Child, Command, ExitCode, Stdio},
};

use header::{Entry, Kind};
use ristux_programs::{
    args::{self, Known},
    dates, describe, end_with_reader,
    glob::{self, matches},
    pack::{self, Format, Original, Packer},
    path,
    regex::{self, Regex},
};

const HELP: &str = "\
Usage: tar -c|-r|-t|-u|-x [OPTION]... [FILE]...
Put files into an archive, or take them out. The dash before the first letters
can be left out.

  tar -czf archive.tar.gz dir     pack a directory
  tar -tvf archive.tar.gz         show what is in an archive
  tar -xf archive.tar.gz -C dir   unpack into another directory

What to do:
  -c, --create              make an archive
  -r, --append              add files to the end of an archive
  -t, --list                show what is in an archive
  -u, --update              add only files that are newer than those in it
  -x, --extract, --get      take files out

The archive:
  -f, --file=FILE           `-`, the usual, is the standard input or output
  -z, --gzip                packed with gzip
  -j, --bzip2               packed with bzip2
  -J, --xz                  packed with xz
      --zstd                packed with zstd, only for reading
  -a, --auto-compress       packed as the name of the archive says
  -I, --use-compress-program=COMMAND  packed with COMMAND
                            When reading, the format is always found out.

Which files:
  -C, --directory=DIR       go to DIR for all that follows
  -T, --files-from=FILE     take the names from FILE
      --null                they end with a zero byte
      --exclude=PATTERN     leave out files that match
  -X, --exclude-from=FILE   leave out files that match a pattern in FILE
      --exclude-vcs         leave out .git and its relatives
      --no-recursion        do not go into directories
  -h, --dereference         take what symbolic links lead to
  -P, --absolute-names      keep / at the start of names, and `..`
      --strip-components=N  take N directories away from the names
      --transform=EXPRESSION  change names in the way of `s/a/b/` in `sed`
      --wildcards           names can be patterns when taking files out
      --remove-files        remove files that were put into the archive

What is kept:
      --owner=NAME[:ID]     the owner of all files
      --group=NAME[:ID]     the group of all files
      --numeric-owner       numbers in place of the names of users and groups
      --mtime=DATE          the time of all files: @SECONDS or YYYY-MM-DD HH:MM:SS
      --mode=MODE           the permissions of all files, in octal digits
  -p, --same-permissions    do not apply the umask (the default for root)
      --no-same-permissions apply it
      --same-owner          keep owners (the default for root)
  -o, --no-same-owner       files belong to who takes them out
  -m, --touch               do not keep times

Files that exist are replaced, but:
  -k, --keep-old-files      complain about files that exist
      --skip-old-files      leave files as they are
      --keep-newer-files    leave files that are newer

Output:
  -v, --verbose             show the files; twice for more
  -O, --to-stdout           write the contents to the standard output
      --totals              say how much was written
      --full-time           show times with seconds
";

const KNOWN: Known = Known {
    short: "AcdrtuxC:f:zjJaI:T:X:hPkmpovOwSb:B",
    long: &[
        ("create", 'c'),
        ("append", 'r'),
        ("list", 't'),
        ("update", 'u'),
        ("extract", 'x'),
        ("get", 'x'),
        ("file=", 'f'),
        ("gzip", 'z'),
        ("gunzip", 'z'),
        ("ungzip", 'z'),
        ("bzip2", 'j'),
        ("xz", 'J'),
        ("zstd", '\u{1}'),
        ("auto-compress", 'a'),
        ("use-compress-program=", 'I'),
        ("directory=", 'C'),
        ("files-from=", 'T'),
        ("null", '\u{2}'),
        ("exclude=", '\u{3}'),
        ("exclude-from=", 'X'),
        ("exclude-vcs", '\u{4}'),
        ("no-recursion", '\u{5}'),
        ("recursion", '\u{6}'),
        ("dereference", 'h'),
        ("absolute-names", 'P'),
        ("strip-components=", '\u{7}'),
        ("transform=", '\u{8}'),
        ("xform=", '\u{8}'),
        ("wildcards", '\u{9}'),
        ("no-wildcards", '\u{a}'),
        ("remove-files", '\u{b}'),
        ("owner=", '\u{c}'),
        ("group=", '\u{d}'),
        ("numeric-owner", '\u{e}'),
        ("mtime=", '\u{f}'),
        ("mode=", '\u{10}'),
        ("same-permissions", 'p'),
        ("preserve-permissions", 'p'),
        ("no-same-permissions", '\u{11}'),
        ("same-owner", '\u{12}'),
        ("no-same-owner", 'o'),
        ("touch", 'm'),
        ("keep-old-files", 'k'),
        ("skip-old-files", '\u{13}'),
        ("keep-newer-files", '\u{14}'),
        ("verbose", 'v'),
        ("to-stdout", 'O'),
        ("totals", '\u{15}'),
        ("full-time", '\u{16}'),
        ("help", '\u{17}'),
        ("version", '\u{18}'),
        ("overwrite", '\u{19}'),
        ("unlink-first", '\u{19}'),
        ("no-overwrite-dir", '\u{19}'),
        ("sort=", '\u{1a}'),
        ("format=", '\u{1a}'),
        ("blocking-factor=", '\u{1a}'),
        ("warning=", '\u{1a}'),
        ("checkpoint=?", '\u{1a}'),
        ("checkpoint-action=", '\u{1a}'),
        ("hard-dereference", '\u{19}'),
        ("sparse", 'S'),
        ("anchored", '\u{19}'),
        ("no-anchored", '\u{19}'),
        ("one-file-system", '\u{19}'),
        ("force-local", '\u{19}'),
        ("ignore-failed-read", '\u{19}'),
        ("no-xattrs", '\u{19}'),
        ("no-acls", '\u{19}'),
        ("no-selinux", '\u{19}'),
        ("one-top-level=?", '\u{1b}'),
    ],
    stops_early: false,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Create,
    Append,
    List,
    Update,
    Extract,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Existing {
    #[default]
    Replace,
    Complain,
    Skip,
    KeepNewer,
}

/// What an argument asks for, in the order in which they were given.
pub enum Item {
    Directory(Vec<u8>),
    File(Vec<u8>),
}

#[derive(Default)]
pub struct Options {
    pub excluded: Vec<Vec<u8>>,
    pub follows_links: bool,
    pub keeps_absolute: bool,
    pub stays_out: bool,
    pub strip: usize,
    pub transforms: Vec<Transform>,
    pub has_patterns: bool,
    pub removes: bool,
    pub owner: Option<(Vec<u8>, Option<u32>)>,
    pub group: Option<(Vec<u8>, Option<u32>)>,
    pub is_numeric: bool,
    pub time: Option<i64>,
    pub mode: Option<u32>,
    pub keeps_permissions: bool,
    pub keeps_owner: bool,
    pub touches: bool,
    pub existing: Existing,
    pub verbose: u32,
    pub to_output: bool,
    pub has_totals: bool,
    pub has_seconds: bool,
    /// The directory that everything goes to when taking files out.
    pub top: Option<Vec<u8>>,
}

/// A change of names, such as `s/a/b/`.
pub struct Transform {
    regex: Regex,
    replacement: Vec<u8>,
    is_global: bool,
}

pub struct Program {
    pub options: Options,
    pub is_fine: bool,
    /// Whether the user has been told about names that lose their start.
    has_told: Vec<Vec<u8>>,
    /// The width of owner and size in lists, which grows when it has to.
    width: usize,
    /// Where names go that are shown.
    pub shows_on_error: bool,
    users: HashMap<u32, Vec<u8>>,
    groups: HashMap<u32, Vec<u8>>,
}

pub type Result<T = (), E = String> = std::result::Result<T, E>;

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => {
            eprintln!("tar: Exiting with failure status due to previous errors");
            ExitCode::from(2)
        }
        Err(message) => {
            let _ = io::stdout().flush();
            eprintln!("tar: {message}");
            ExitCode::from(2)
        }
    }
}

/// The arguments with a dash before the first letters. The values of old letters follow them.
fn with_dash(mut args: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let Some(first) = args
        .first()
        .filter(|first| !first.starts_with(b"-") && !first.is_empty())
    else {
        return args;
    };
    let mut letters = first.clone();
    let mut result = Vec::new();
    let mut rest = args.drain(1..);
    letters.retain(|letter| {
        let takes_value = KNOWN.short.contains(&format!("{}:", char::from(*letter)));
        if takes_value && let Some(value) = rest.next() {
            result.push(vec![b'-', *letter]);
            result.push(value);
        }
        !takes_value
    });
    letters.insert(0, b'-');
    if letters.len() > 1 {
        result.insert(0, letters);
    }
    result.extend(rest);
    result
}

fn hint(message: impl std::fmt::Display) -> String {
    format!("{message}\nTry 'tar --help' or 'tar --usage' for more information.")
}

fn fatal(message: impl std::fmt::Display) -> String {
    format!("{message}\ntar: Error is not recoverable: exiting now")
}

/// The seconds of a date such as `2024-01-02 03:04:05`, or of `@0`.
fn date(text: &str) -> Option<i64> {
    if let Some(seconds) = text.strip_prefix('@') {
        return seconds.parse().ok();
    }
    let is_utc = text.ends_with('Z') || text.ends_with(" UTC");
    let text = text.trim_end_matches('Z').trim_end_matches(" UTC");
    let mut numbers = text
        .split(['-', ' ', 'T', ':'])
        .map(|part| part.parse::<i32>());
    let mut next = |usual: Option<i32>| match numbers.next() {
        Some(number) => number.ok(),
        None => usual,
    };
    let mut parts = dates::parts(0, true);
    parts.tm_year = next(None)? - 1900;
    parts.tm_mon = next(None)? - 1;
    parts.tm_mday = next(None)?;
    parts.tm_hour = next(Some(0))?;
    parts.tm_min = next(Some(0))?;
    parts.tm_sec = next(Some(0))?;
    parts.tm_isdst = -1;
    Some(dates::time(&mut parts, is_utc))
}

fn transform(text: &[u8]) -> Result<Transform> {
    let bad = || hint("Invalid transform expression");
    let [b's', sign, rest @ ..] = text else {
        return Err(bad());
    };
    let mut parts = vec![Vec::new()];
    let mut bytes = rest.iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => {
                let next = bytes.next().ok_or_else(bad)?;
                if next != *sign {
                    parts.last_mut().ok_or_else(bad)?.push(b'\\');
                }
                parts.last_mut().ok_or_else(bad)?.push(next);
            }
            byte if byte == *sign => parts.push(Vec::new()),
            byte => parts.last_mut().ok_or_else(bad)?.push(byte),
        }
    }
    let [pattern, replacement, flags] = parts.as_slice() else {
        return Err(bad());
    };
    let options = regex::Options {
        syntax: if flags.contains(&b'x') {
            regex::Syntax::Extended
        } else {
            regex::Syntax::Basic
        },
        ignore_case: flags.contains(&b'i'),
        ..Default::default()
    };
    Ok(Transform {
        regex: Regex::new(pattern, options)
            .map_err(|err| hint(format!("Invalid transform expression: {err}")))?,
        replacement: replacement.clone(),
        is_global: flags.contains(&b'g'),
    })
}

impl Transform {
    fn apply(&self, name: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        let mut at = 0;
        while let Some(groups) = self.regex.captures_at(name, at) {
            let Some((start, end)) = groups[0] else {
                break;
            };
            result.extend(&name[at..start]);
            let mut bytes = self.replacement.iter().copied();
            let group = |index: usize, result: &mut Vec<u8>| {
                if let Some((start, end)) = groups.get(index).copied().flatten() {
                    result.extend(&name[start..end]);
                }
            };
            while let Some(byte) = bytes.next() {
                match byte {
                    b'&' => group(0, &mut result),
                    b'\\' => match bytes.next() {
                        Some(digit @ b'0'..=b'9') => group(usize::from(digit - b'0'), &mut result),
                        other => result.extend(other),
                    },
                    byte => result.push(byte),
                }
            }
            at = end;
            if start == end {
                result.extend(name.get(at));
                at += 1;
            }
            if !self.is_global || at >= name.len() {
                break;
            }
        }
        result.extend(name.get(at..).unwrap_or_default());
        result
    }
}

fn run() -> Result<bool> {
    let found = KNOWN.parse_in_order(with_dash(args::all())).map_err(hint)?;
    // SAFETY: This only asks for a number.
    let is_root = unsafe { libc::geteuid() } == 0;
    let mut options = Options {
        keeps_permissions: is_root,
        keeps_owner: is_root,
        ..Options::default()
    };
    let mut action = None;
    let mut file: Option<Vec<u8>> = None;
    let mut format = None;
    let mut by_name = false;
    let mut command: Option<Vec<u8>> = None;
    let mut items = Vec::new();
    let mut separator = b'\n';
    let mut wants_top = false;
    for (letter, value) in found {
        let text = value.clone().unwrap_or_default();
        let shown = String::from_utf8_lossy(&text).into_owned();
        let mut choose = |new: Action| match action.replace(new) {
            Some(old) if old != new => Err(hint(
                "You may not specify more than one '-Acdtrux', '--delete' or  '--test-label' option",
            )),
            _ => Ok(()),
        };
        // An owner is a name, a number, or both.
        let owner = |find: fn(&[u8]) -> Option<u32>| match shown.split_once(':') {
            Some((name, id)) => id
                .parse()
                .ok()
                .map(|id| (name.as_bytes().to_vec(), Some(id))),
            None => match shown.parse() {
                Ok(id) => Some((Vec::new(), Some(id))),
                Err(_) => Some((text.clone(), find(&text))),
            },
        };
        match letter {
            '\0' => items.push(Item::File(text)),
            'c' => choose(Action::Create)?,
            'r' => choose(Action::Append)?,
            't' => choose(Action::List)?,
            'u' => choose(Action::Update)?,
            'x' => choose(Action::Extract)?,
            'A' | 'd' | 'w' => return Err(hint(format!("option -- '{letter}' is not supported"))),
            'f' => file = Some(text),
            'z' => format = Some(Format::Gzip),
            'j' => format = Some(Format::Bzip2),
            'J' => format = Some(Format::Xz),
            '\u{1}' => format = Some(Format::Zstd),
            'a' => by_name = true,
            'I' => command = Some(text),
            'C' => items.push(Item::Directory(text)),
            'T' => {
                let mut list = Vec::new();
                let result = match text.as_slice() {
                    b"-" => io::stdin().lock().read_to_end(&mut list),
                    name => File::open(path(name)).and_then(|mut file| file.read_to_end(&mut list)),
                };
                result.map_err(|err| fatal(format!("{shown}: Cannot open: {}", describe(&err))))?;
                let names = list
                    .split(|byte| *byte == separator)
                    .filter(|name| !name.is_empty());
                items.extend(names.map(|name| Item::File(name.to_vec())));
            }
            '\u{2}' => separator = 0,
            '\u{3}' => options.excluded.push(text),
            'X' => {
                let list = std::fs::read(path(&text))
                    .map_err(|err| fatal(format!("{shown}: Cannot open: {}", describe(&err))))?;
                let patterns = list
                    .split(|byte| *byte == b'\n')
                    .filter(|pattern| !pattern.is_empty());
                options.excluded.extend(patterns.map(<[u8]>::to_vec));
            }
            '\u{4}' => {
                let names = [
                    ".git",
                    ".gitignore",
                    ".gitattributes",
                    ".gitmodules",
                    ".svn",
                    ".hg",
                    ".hgignore",
                    ".hgtags",
                    ".bzr",
                    ".bzrignore",
                    "CVS",
                    ".cvsignore",
                    "_darcs",
                ];
                options
                    .excluded
                    .extend(names.map(|name| name.as_bytes().to_vec()));
            }
            '\u{5}' => options.stays_out = true,
            '\u{6}' => options.stays_out = false,
            'h' => options.follows_links = true,
            'P' => options.keeps_absolute = true,
            '\u{7}' => {
                let number = shown
                    .parse()
                    .map_err(|_| hint(format!("{shown}: Invalid number of elements")))?;
                options.strip = number;
            }
            '\u{8}' => options.transforms.push(transform(&text)?),
            '\u{9}' => options.has_patterns = true,
            '\u{a}' => options.has_patterns = false,
            '\u{b}' => options.removes = true,
            '\u{c}' => {
                let owner = owner(create::user_id)
                    .ok_or_else(|| fatal(format!("{shown}: Invalid owner")))?;
                options.owner = Some(owner);
            }
            '\u{d}' => {
                let group = owner(create::group_id)
                    .ok_or_else(|| fatal(format!("{shown}: Invalid group")))?;
                options.group = Some(group);
            }
            '\u{e}' => options.is_numeric = true,
            '\u{f}' => {
                let time = match std::fs::metadata(path(&text)) {
                    // The time of another file, which has to look like one.
                    Ok(meta) if shown.starts_with(['/', '.']) => {
                        std::os::unix::fs::MetadataExt::mtime(&meta)
                    }
                    _ => date(&shown).ok_or_else(|| hint(format!("Invalid date '{shown}'")))?,
                };
                options.time = Some(time);
            }
            '\u{10}' => {
                let mode = u32::from_str_radix(&shown, 8);
                options.mode = Some(mode.map_err(|_| hint("Invalid mode given on option"))?);
            }
            'p' => options.keeps_permissions = true,
            '\u{11}' => options.keeps_permissions = false,
            '\u{12}' => options.keeps_owner = true,
            'o' => options.keeps_owner = false,
            'm' => options.touches = true,
            'k' => options.existing = Existing::Complain,
            '\u{13}' => options.existing = Existing::Skip,
            '\u{14}' => options.existing = Existing::KeepNewer,
            'v' => options.verbose += 1,
            'O' => options.to_output = true,
            '\u{15}' => options.has_totals = true,
            '\u{16}' => options.has_seconds = true,
            '\u{17}' => {
                print!("{HELP}");
                return Ok(true);
            }
            '\u{18}' => {
                println!("tar (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(true);
            }
            '\u{1b}' => {
                wants_top = true;
                options.top = value;
            }
            _ => {}
        }
    }
    let Some(action) = action else {
        return Err(hint(
            "You must specify one of the '-Acdtrux', '--delete' or '--test-label' options",
        ));
    };
    let file = file.filter(|name| name != b"-");
    let name = file
        .as_deref()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .unwrap_or_default();
    if wants_top && options.top.is_none() {
        let base = name.rsplit('/').next().unwrap_or_default();
        let end = base
            .find(".tar")
            .or_else(|| base.find(".t"))
            .unwrap_or(base.len());
        options.top = Some(base[..end].as_bytes().to_vec());
    }
    if by_name && format.is_none() {
        format = [
            (&[".tar.gz", ".tgz", ".taz"][..], Format::Gzip),
            (&[".tar.bz2", ".tbz", ".tbz2", ".tz2"], Format::Bzip2),
            (&[".tar.xz", ".txz"], Format::Xz),
            (&[".tar.zst", ".tzst"], Format::Zstd),
        ]
        .into_iter()
        .find(|(ends, _)| ends.iter().any(|end| name.ends_with(end)))
        .map(|(_, format)| format);
    }
    let mut program = Program {
        shows_on_error: file.is_none() && action == Action::Create || options.to_output,
        options,
        is_fine: true,
        has_told: Vec::new(),
        width: 19,
        users: HashMap::new(),
        groups: HashMap::new(),
    };
    let cannot = |err: io::Error| fatal(format!("{name}: Cannot open: {}", describe(&err)));
    match action {
        Action::Create => {
            if !items.iter().any(|item| matches!(item, Item::File(_))) {
                return Err(hint("Cowardly refusing to create an empty archive"));
            }
            let mut own = None;
            let out: File = match &file {
                Some(name) => {
                    let file = File::create(path(name)).map_err(cannot)?;
                    own = file.metadata().ok();
                    file
                }
                None if io::stdout().is_terminal() => {
                    return Err(fatal(
                        "Refusing to write archive contents to terminal (missing -f option?)",
                    ));
                }
                None => io::stdout()
                    .as_fd()
                    .try_clone_to_owned()
                    .map_err(cannot)?
                    .into(),
            };
            if let Some(command) = &command {
                let mut child = start(command, false, Stdio::piped(), out.into())?;
                let input = child.stdin.take().ok_or_else(|| fatal("no pipe"))?;
                program.create(input, own, &items, None)?;
                program.end(child)?;
                return Ok(program.is_fine);
            }
            let packer = Packer::new(format, 6, Original::default(), out)
                .map_err(|err| fatal(describe(&err)))?;
            let packer = program.create(packer, own, &items, None)?;
            packer
                .finish()
                .and_then(|mut out| out.flush())
                .map_err(|err| fatal(format!("{name}: Cannot write: {}", describe(&err))))?;
        }
        Action::Append | Action::Update => {
            let Some(file) = &file else {
                return Err(hint("Options '-Aru' are incompatible with '-f -'"));
            };
            if format.is_some() || command.is_some() {
                return Err(hint("Cannot update compressed archives"));
            }
            program.append(file, &items, action == Action::Update)?;
        }
        Action::List | Action::Extract => {
            let input: File = match &file {
                Some(name) => File::open(path(name)).map_err(cannot)?,
                None if io::stdin().is_terminal() => {
                    return Err(fatal(
                        "Refusing to read archive contents from terminal (missing -f option?)",
                    ));
                }
                None => io::stdin()
                    .as_fd()
                    .try_clone_to_owned()
                    .map_err(cannot)?
                    .into(),
            };
            if let Some(command) = &command {
                let mut child = start(command, true, input.into(), Stdio::piped())?;
                let output = child.stdout.take().ok_or_else(|| fatal("no pipe"))?;
                program.read(output, &items, action)?;
                program.end(child)?;
                return Ok(program.is_fine);
            }
            let input = pack::unpack_any(input)
                .map_err(|err| fatal(format!("{name}: Cannot read: {}", describe(&err))))?;
            program.read(input, &items, action)?;
        }
    }
    io::stdout()
        .flush()
        .map_err(|err| fatal(format!("-: Cannot write: {}", describe(&err))))?;
    Ok(program.is_fine)
}

/// Starts a program that packs what it gets, or unpacks an archive.
fn start(command: &[u8], unpacks: bool, input: Stdio, output: Stdio) -> Result<Child> {
    let command = String::from_utf8_lossy(command).into_owned();
    let words: Vec<&str> = command.split_whitespace().collect();
    let Some((name, args)) = words.split_first() else {
        return Err(hint("the name of the program is empty"));
    };
    let mut process = Command::new(name);
    process.args(args).args(unpacks.then_some("-d"));
    let child = process.stdin(input).stdout(output).spawn();
    child.map_err(|err| fatal(format!("{name}: Cannot exec: {}", describe(&err))))
}

impl Program {
    fn end(&mut self, mut child: Child) -> Result {
        let status = child.wait().map_err(|err| fatal(describe(&err)))?;

        match status.code() {
            Some(0) => Ok(()),
            Some(code) => Err(fatal(format!("Child returned status {code}"))),
            None => Err(fatal("Child died")),
        }
    }

    /// Says what went wrong with one file. The others can still be fine.
    pub fn complain(&mut self, message: &str) {
        let _ = io::stdout().flush();
        eprintln!("tar: {message}");
        self.is_fine = false;
    }

    pub fn is_excluded(&self, name: &[u8]) -> bool {
        let name = name.strip_suffix(b"/").unwrap_or(name);
        let options = glob::Options::default();
        // A pattern can match from any directory on, and up to any.
        let starts = (0..name.len()).filter(|at| *at == 0 || name[at - 1] == b'/');
        let mut parts = starts.flat_map(|start| {
            let ends = (start..=name.len()).filter(|end| *end == name.len() || name[*end] == b'/');
            ends.map(move |end| &name[start..end])
        });
        !self.options.excluded.is_empty()
            && parts.any(|part| {
                let mut patterns = self.options.excluded.iter();
                patterns.any(|pattern| {
                    matches(pattern.strip_suffix(b"/").unwrap_or(pattern), part, options)
                })
            })
    }

    /// The name that a file gets, without a start that would lead out of the directory.
    pub fn safe_name(&mut self, name: &[u8], what: &str) -> Vec<u8> {
        let mut name = name.to_vec();
        for transform in &self.options.transforms {
            name = transform.apply(&name);
        }
        if self.options.keeps_absolute {
            return name;
        }
        let mut start = 0;
        let mut at = 0;
        for part in name.split_inclusive(|byte| *byte == b'/') {
            at += part.len();
            if matches!(part, b"../" | b"..") {
                start = at;
            }
        }
        start += name[start..]
            .iter()
            .take_while(|byte| **byte == b'/')
            .count();
        if start > 0 {
            let message = [what.as_bytes(), &name[..start]].concat();
            if !self.has_told.contains(&message) {
                let lost = String::from_utf8_lossy(&name[..start]).into_owned();
                eprintln!("tar: Removing leading `{lost}' from {what}");
                self.has_told.push(message);
            }
            name.drain(..start);
            if name.is_empty() {
                name = b".".to_vec();
            }
        }
        name
    }

    /// Shows a file, with everything about it if that was asked for.
    pub fn show(&mut self, entry: &Entry, is_long: bool) {
        let mut line = Vec::new();
        if is_long {
            let letter = match entry.kind {
                Kind::File => '-',
                Kind::HardLink => 'h',
                Kind::Symlink => 'l',
                Kind::Character => 'c',
                Kind::Block => 'b',
                Kind::Directory => 'd',
                Kind::Pipe => 'p',
            };
            let mut mode = String::from(letter);
            for shift in [6, 3, 0] {
                let special = entry.mode & (0o1000 << (shift / 3)) != 0;
                mode.push(if entry.mode & (4 << shift) != 0 {
                    'r'
                } else {
                    '-'
                });
                mode.push(if entry.mode & (2 << shift) != 0 {
                    'w'
                } else {
                    '-'
                });
                mode.push(match (entry.mode & (1 << shift) != 0, special, shift) {
                    (true, true, 0) => 't',
                    (false, true, 0) => 'T',
                    (true, true, _) => 's',
                    (false, true, _) => 'S',
                    (true, false, _) => 'x',
                    _ => '-',
                });
            }
            let owner = |name: &[u8], id: u32| match name.is_empty() || self.options.is_numeric {
                true => id.to_string(),
                false => String::from_utf8_lossy(name).into_owned(),
            };
            let owners = format!(
                "{}/{}",
                owner(&entry.user, entry.uid),
                owner(&entry.group, entry.gid)
            );
            let size = match entry.kind {
                Kind::Character | Kind::Block => format!("{},{}", entry.device.0, entry.device.1),
                _ => entry.size.to_string(),
            };
            let len = owners.len() + size.len() + 1;
            self.width = self.width.max(len);
            let gap = self.width - len + 1;
            let format = if self.options.has_seconds {
                "%Y-%m-%d %H:%M:%S"
            } else {
                "%Y-%m-%d %H:%M"
            };
            let time = dates::format(
                format.as_bytes(),
                entry.time,
                &dates::parts(entry.time, false),
            );
            line.extend(
                format!(
                    "{mode} {owners}{:gap$}{size} {} ",
                    "",
                    String::from_utf8_lossy(&time)
                )
                .as_bytes(),
            );
        }
        line.extend(escape(&entry.name));
        if is_long {
            let link = match entry.kind {
                Kind::Symlink => " -> ",
                Kind::HardLink => " link to ",
                _ => "",
            };
            if !link.is_empty() {
                line.extend(link.as_bytes());
                line.extend(escape(&entry.target));
            }
        }
        line.push(b'\n');
        // An error shows up at the end, when everything is written.
        let _ = match self.shows_on_error {
            true => io::stderr().write_all(&line),
            false => io::stdout().write_all(&line),
        };
    }
}

/// A name that does not confuse terminals or programs that read lines.
fn escape(name: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(name.len());
    for byte in name {
        match byte {
            b'\n' => text.extend(b"\\n"),
            b'\t' => text.extend(b"\\t"),
            b'\r' => text.extend(b"\\r"),
            b'\\' => text.extend(b"\\\\"),
            0..32 | 127 => text.extend(format!("\\{byte:03o}").as_bytes()),
            _ => text.push(*byte),
        }
    }
    text
}
