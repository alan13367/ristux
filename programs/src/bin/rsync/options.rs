//! The options, those of the user and those that another `rsync` gives to this one.

use crate::filter::{Rules, read_list};

pub const HELP: &str = "\
Usage: rsync [OPTION]... SRC [SRC]... DEST
  or   rsync [OPTION]... SRC [SRC]... [USER@]HOST:DEST
  or   rsync [OPTION]... [USER@]HOST:SRC [DEST]
  or   rsync [OPTION]... rsync://HOST[:PORT]/SRC [DEST]
Copy files here, or from and to another computer, and send only what has changed. A slash at
the end of SRC means the files in the directory, instead of the directory itself.

What is copied
  -a, --archive             the same as -rlptgoD
  -r, --recursive           directories with everything in them
  -d, --dirs                directories without what is in them
  -R, --relative            with the whole path that was given; --no-implied-dirs
  -l, --links               links as links
  -L, --copy-links          the files that links lead to
      --copy-unsafe-links   that only for links that lead out of the tree
      --safe-links          no links that lead out of the tree
  -k, --copy-dirlinks       directories for links that lead to them
  -K, --keep-dirlinks       a link to a directory at the other side counts as one
  -H, --hard-links          files with several names stay one file
  -p, --perms               permissions; -E, --executability only whether they can run
      --chmod=CHANGES       other permissions, such as D755,F644
  -o, --owner  -g, --group  --chown=USER:GROUP  --numeric-ids
  -t, --times               times; -O not of directories, -J not of links
  -D                        devices and special files: --devices --specials
  -S, --sparse              zeros take no room
  -x, --one-file-system     no other volumes
  -m, --prune-empty-dirs    no directories without files
Which files
  -u, --update              not those that are newer at the other side
  -c, --checksum            compare what is in files instead of time and size
  -I, --ignore-times        all of them
      --size-only           only those with another size
      --existing            no new ones
      --ignore-existing     only new ones
      --max-size=SIZE  --min-size=SIZE  --modify-window=SECONDS
      --exclude=PATTERN  --include=PATTERN  -f, --filter=RULE
      --exclude-from=FILE  --include-from=FILE  -F  -C, --cvs-exclude
      --files-from=FILE     copy what this list names; -0, --from0 with zeros between
      --delete              remove what SRC does not have
      --delete-before  --delete-during  --delete-delay  --delete-after
      --delete-excluded     also what is excluded
      --max-delete=NUMBER  --force  --ignore-errors
      --remove-source-files
      --compare-dest=DIR  --copy-dest=DIR  --link-dest=DIR
How
  -n, --dry-run             only say what would happen
  -b, --backup              keep the old ones; --backup-dir=DIR --suffix=TEXT
  -W, --whole-file          without looking for parts that are there; --no-whole-file
      --inplace  --append  --append-verify  -T, --temp-dir=DIR  --mkpath
      --partial  --partial-dir=DIR  --delay-updates
  -z, --compress            --compress-level=NUMBER
  -e, --rsh=COMMAND         instead of ssh; --rsync-path=PROGRAM
      --bwlimit=RATE        --timeout=SECONDS  -B, --block-size=SIZE
What it says
  -v, --verbose  -q, --quiet  -i, --itemize-changes  -h, --human-readable
      --progress  -P        how far it is; -P also keeps parts of files
      --info=progress2      how far all of it is
      --stats  --list-only  --out-format=FORMAT  --log-file=FILE
";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Delete {
    #[default]
    No,
    Before,
    During,
    /// Found during the transfer, or not: they go at the end.
    After,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Basis {
    Compare,
    Copy,
    Link,
}

/// One part of `--chmod`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModeChange {
    /// Only for directories, or only for the others.
    pub for_dirs: Option<bool>,
    pub clear: u32,
    pub set: u32,
    /// `X` counts if something can run already.
    pub set_if_runs: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub is_server: bool,
    /// Whether this side has the files. The client finds it out from the arguments.
    pub is_sender: bool,
    pub verbose: u8,
    pub is_quiet: bool,
    pub checksum: bool,
    pub recursive: bool,
    pub dirs: bool,
    pub relative: bool,
    pub no_implied_dirs: bool,
    pub links: bool,
    pub copy_links: bool,
    pub copy_unsafe_links: bool,
    pub safe_links: bool,
    pub copy_dirlinks: bool,
    pub keep_dirlinks: bool,
    pub hard_links: bool,
    pub perms: bool,
    pub executability: bool,
    pub owner: bool,
    pub group: bool,
    pub devices: bool,
    pub specials: bool,
    pub times: bool,
    pub omit_dir_times: bool,
    pub omit_link_times: bool,
    pub sparse: bool,
    pub is_dry: bool,
    pub whole_file: Option<bool>,
    pub one_volume: bool,
    pub shell: Option<String>,
    pub path_there: Option<String>,
    pub existing: bool,
    pub ignore_existing: bool,
    pub remove_source: bool,
    pub delete: Delete,
    pub delete_excluded: bool,
    pub ignore_errors: bool,
    pub force: bool,
    pub max_delete: Option<u64>,
    pub max_size: Option<u64>,
    pub min_size: Option<u64>,
    pub partial: bool,
    pub partial_dir: Option<Vec<u8>>,
    pub delay_updates: bool,
    pub prune_empty: bool,
    pub numeric_ids: bool,
    /// Which users and groups become which ones.
    pub user_map: Vec<(String, String)>,
    pub group_map: Vec<(String, String)>,
    pub chmod: Vec<ModeChange>,
    pub ignore_times: bool,
    pub size_only: bool,
    pub modify_window: i64,
    pub temp_dir: Option<Vec<u8>>,
    pub basis: Option<Basis>,
    pub basis_dirs: Vec<Vec<u8>>,
    pub compress: bool,
    /// Whether data that the other side had does not count for the compression.
    pub compress_apart: bool,
    pub compress_level: Option<u32>,
    pub rules: Rules,
    pub is_cvs: bool,
    pub files_from: Option<Vec<u8>>,
    pub from0: bool,
    pub backup: bool,
    pub backup_dir: Option<Vec<u8>>,
    pub suffix: Option<Vec<u8>>,
    pub update: bool,
    pub inplace: bool,
    pub append: bool,
    pub append_verify: bool,
    pub block: Option<u32>,
    pub human: u8,
    pub itemize: u8,
    pub format: Option<String>,
    pub log_file: Option<Vec<u8>>,
    pub log_format: Option<String>,
    pub stats: bool,
    pub progress: bool,
    pub total_progress: bool,
    pub shows_names: Option<bool>,
    pub shows_deletions: Option<bool>,
    pub list_only: bool,
    pub limit: Option<u64>,
    pub timeout: Option<u64>,
    pub port: Option<u16>,
    pub password_file: Option<Vec<u8>>,
    pub mkpath: bool,
    pub ignore_missing: bool,
    pub delete_missing: bool,
    pub secluded: bool,
    pub old_args: bool,
    /// Options that go to the other side as they are.
    pub remote: Vec<Vec<u8>>,
    pub shows_help: bool,
    pub shows_version: bool,
    /// What the client can do, as letters after `-e.`.
    pub abilities: String,
    pub paths: Vec<Vec<u8>>,
}

/// Short options and their long names.
const SHORT: &[(char, &str)] = &[
    ('v', "verbose"),
    ('q', "quiet"),
    ('c', "checksum"),
    ('a', "archive"),
    ('r', "recursive"),
    ('R', "relative"),
    ('b', "backup"),
    ('u', "update"),
    ('d', "dirs"),
    ('l', "links"),
    ('L', "copy-links"),
    ('k', "copy-dirlinks"),
    ('K', "keep-dirlinks"),
    ('H', "hard-links"),
    ('p', "perms"),
    ('E', "executability"),
    ('o', "owner"),
    ('g', "group"),
    ('D', "D"),
    ('t', "times"),
    ('O', "omit-dir-times"),
    ('J', "omit-link-times"),
    ('S', "sparse"),
    ('n', "dry-run"),
    ('W', "whole-file"),
    ('x', "one-file-system"),
    ('B', "block-size"),
    ('e', "rsh"),
    ('I', "ignore-times"),
    ('T', "temp-dir"),
    ('z', "compress"),
    ('C', "cvs-exclude"),
    ('f', "filter"),
    ('F', "F"),
    ('0', "from0"),
    ('s', "secluded-args"),
    ('8', "8-bit-output"),
    ('h', "human-readable"),
    ('P', "P"),
    ('i', "itemize-changes"),
    ('m', "prune-empty-dirs"),
    ('M', "remote-option"),
    ('V', "version"),
    ('A', "acls"),
    ('X', "xattrs"),
    ('U', "atimes"),
    ('N', "crtimes"),
    ('y', "fuzzy"),
    ('@', "modify-window"),
    ('4', "ipv4"),
    ('6', "ipv6"),
];

const WITH_VALUE: &[&str] = &[
    "info",
    "debug",
    "stderr",
    "backup-dir",
    "suffix",
    "chmod",
    "block-size",
    "rsh",
    "rsync-path",
    "max-delete",
    "max-size",
    "min-size",
    "max-alloc",
    "partial-dir",
    "usermap",
    "groupmap",
    "chown",
    "timeout",
    "contimeout",
    "modify-window",
    "temp-dir",
    "compare-dest",
    "copy-dest",
    "link-dest",
    "compress-choice",
    "zc",
    "compress-level",
    "zl",
    "skip-compress",
    "filter",
    "exclude",
    "exclude-from",
    "include",
    "include-from",
    "files-from",
    "address",
    "port",
    "sockopts",
    "outbuf",
    "remote-option",
    "out-format",
    "log-format",
    "log-file",
    "log-file-format",
    "password-file",
    "bwlimit",
    "checksum-choice",
    "cc",
    "checksum-seed",
    "protocol",
    "iconv",
    "compress-threads",
    "zt",
];

/// They change nothing here, or only what cannot be seen.
const HARMLESS: &[&str] = &[
    "inc-recursive",
    "i-r",
    "8-bit-output",
    "blocking-io",
    "trust-sender",
    "open-noatime",
    "super",
    "preallocate",
    "max-alloc",
    "stderr",
    "msgs2stderr",
    "debug",
    "motd",
    "skip-compress",
    "outbuf",
    "contimeout",
    "ipv4",
    "ipv6",
    "sockopts",
    "compress-threads",
    "zt",
    "fuzzy",
    "address",
    "protocol",
    "checksum-seed",
];

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}

/// A size such as `10M`, `1.5g`, or `100kb`. Without a letter, `unit` counts.
fn size(name: &str, value: &[u8], unit: f64) -> Result<u64, String> {
    let shown = text(value);
    let bad = || format!("--{name} value is invalid: {shown}");
    let (body, change) = match shown.strip_suffix("+1").or(shown.strip_suffix("-1")) {
        Some(body) => (body, if shown.ends_with("+1") { 1i64 } else { -1 }),
        None => (&*shown, 0),
    };
    let end = body
        .find(|letter: char| !letter.is_ascii_digit() && letter != '.')
        .unwrap_or(body.len());
    let number: f64 = body[..end].parse().map_err(|_| bad())?;
    let mut letters = body[end..].chars();
    let power = match letters.next().map(|letter| letter.to_ascii_lowercase()) {
        None => None,
        Some('b') => Some(0),
        Some(letter) => Some("bkmgtp".find(letter).ok_or_else(bad)? as i32),
    };
    let base = match letters.as_str().to_ascii_lowercase().as_str() {
        "" | "ib" => 1024f64,
        "b" => 1000.0,
        _ => return Err(bad()),
    };
    let factor = power.map_or(unit, |power| base.powi(power));
    Ok(((number * factor) as u64).saturating_add_signed(change))
}

fn count(name: &str, value: &[u8]) -> Result<i64, String> {
    let value = text(value);
    value
        .parse()
        .map_err(|_| format!("--{name}={value}: invalid numeric value"))
}

fn modes(value: &str) -> Result<Vec<ModeChange>, String> {
    let bad = || format!("Invalid argument passed to --chmod ({value})");
    let mut changes = Vec::new();
    for part in value.split(',') {
        let (for_dirs, part) = match part.as_bytes().first() {
            Some(b'D') => (Some(true), &part[1..]),
            Some(b'F') => (Some(false), &part[1..]),
            _ => (None, part),
        };
        if part.starts_with(|letter: char| letter.is_digit(8)) {
            let set = u32::from_str_radix(part, 8)
                .ok()
                .filter(|mode| *mode <= 0o7777);
            changes.push(ModeChange {
                for_dirs,
                clear: 0o7777,
                set: set.ok_or_else(bad)?,
                set_if_runs: 0,
            });
            continue;
        }
        let at = part.find(['+', '-', '=']).ok_or_else(bad)?;
        let mut who = 0;
        for letter in part[..at].chars() {
            who |= match letter {
                'u' => 0o4700,
                'g' => 0o2070,
                'o' => 0o1007,
                'a' => 0o7777,
                _ => return Err(bad()),
            };
        }
        // Without anybody, the mask of this process counts.
        let who = if at == 0 {
            0o7777 & !crate::files::mask()
        } else {
            who
        };
        let (mut bits, mut if_runs) = (0, 0);
        for letter in part[at + 1..].chars() {
            bits |= match letter {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                's' => 0o6000,
                't' => 0o1000,
                'X' => {
                    if_runs = 0o111 & who;
                    0
                }
                _ => return Err(bad()),
            };
        }
        let bits = bits & who;
        let (clear, set, set_if_runs) = match part.as_bytes()[at] {
            b'+' => (0, bits, if_runs),
            b'-' => (bits | if_runs, 0, 0),
            _ => (who & 0o777, bits, if_runs),
        };
        changes.push(ModeChange {
            for_dirs,
            clear,
            set,
            set_if_runs,
        });
    }
    Ok(changes)
}

impl ModeChange {
    pub fn apply(&self, mode: u32) -> u32 {
        let is_dir = mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32;
        if self.for_dirs.is_some_and(|for_dirs| for_dirs != is_dir) {
            return mode;
        }
        let runs = is_dir || mode & 0o111 != 0;
        mode & !self.clear | self.set | if runs { self.set_if_runs } else { 0 }
    }
}

/// The parts of `--usermap` and `--groupmap`.
fn id_map(name: &str, value: &str) -> Result<Vec<(String, String)>, String> {
    let parts = value.split(',').map(|part| part.split_once(':'));
    let parts = parts.map(|part| part.map(|(from, to)| (from.to_owned(), to.to_owned())));
    let map: Option<Vec<_>> = parts.collect();
    map.ok_or_else(|| format!("--{name}={value}: an entry needs a colon"))
}

impl Options {
    pub fn parse(words: &[Vec<u8>]) -> Result<Self, String> {
        let mut options = Self::default();
        // `-h` alone asks for help, and otherwise it is about numbers.
        if let [word] = words
            && word == b"-h"
        {
            options.shows_help = true;
            return Ok(options);
        }
        let mut words = words.iter();
        while let Some(word) = words.next() {
            if word == b"--" {
                options.paths.extend(words.by_ref().cloned());
                break;
            }
            if let Some(long) = word.strip_prefix(b"--") {
                let at = long.iter().position(|byte| *byte == b'=');
                let name = text(&long[..at.unwrap_or(long.len())]);
                let mut value = at.map(|at| long[at + 1..].to_vec());
                if value.is_none() && WITH_VALUE.contains(&&*name) {
                    let next = words.next();
                    value = Some(
                        next.ok_or_else(|| format!("--{name}: missing argument"))?
                            .clone(),
                    );
                }
                options.set(&name, value.as_deref())?;
            } else if let [b'-', rest @ ..] = &word[..]
                && !rest.is_empty()
            {
                let mut at = 0;
                while at < rest.len() {
                    let letter = rest[at] as char;
                    at += 1;
                    let name = SHORT
                        .iter()
                        .find(|(own, _)| *own == letter)
                        .map(|(_, name)| *name);
                    let name = name.ok_or_else(|| format!("-{letter}: unknown option"))?;
                    if options.is_server && letter == 'e' {
                        options.abilities = text(&rest[at..]);
                        break;
                    }
                    if !WITH_VALUE.contains(&name) {
                        options.set(name, None)?;
                        continue;
                    }
                    let value = match &rest[at..] {
                        [] => words
                            .next()
                            .ok_or_else(|| format!("-{letter}: missing argument"))?
                            .clone(),
                        value => value.strip_prefix(b"=").unwrap_or(value).to_vec(),
                    };
                    options.set(name, Some(&value))?;
                    break;
                }
            } else {
                options.paths.push(word.clone());
            }
        }
        options.finish()?;
        Ok(options)
    }

    fn set(&mut self, name: &str, value: Option<&[u8]>) -> Result<(), String> {
        let (name, is_on) = match name.strip_prefix("no-") {
            Some("implied-dirs") => {
                self.no_implied_dirs = true;
                return Ok(());
            }
            Some(rest) => (rest, false),
            None => (name, true),
        };
        let name = match SHORT
            .iter()
            .find(|(letter, _)| name.len() == 1 && name.starts_with(*letter))
        {
            Some((_, name)) => name,
            None => name,
        };
        let bytes = value.unwrap_or_default();
        let owned = || Some(bytes.to_vec());
        match name {
            "server" => self.is_server = true,
            "sender" => self.is_sender = true,
            "help" => self.shows_help = true,
            "version" => self.shows_version = true,
            "verbose" => self.verbose = if is_on { self.verbose + 1 } else { 0 },
            "quiet" => self.is_quiet = is_on,
            "checksum" => self.checksum = is_on,
            "archive" => {
                for name in [
                    "recursive",
                    "links",
                    "perms",
                    "times",
                    "group",
                    "owner",
                    "D",
                ] {
                    self.set(name, None)?;
                }
            }
            "recursive" => self.recursive = is_on,
            "dirs" | "old-dirs" | "old-d" => self.dirs = is_on,
            "relative" => self.relative = is_on,
            "implied-dirs" => self.no_implied_dirs = false,
            "links" => self.links = is_on,
            "copy-links" => self.copy_links = is_on,
            "copy-unsafe-links" => self.copy_unsafe_links = is_on,
            "safe-links" => self.safe_links = is_on,
            "copy-dirlinks" => self.copy_dirlinks = is_on,
            "keep-dirlinks" => self.keep_dirlinks = is_on,
            "hard-links" => self.hard_links = is_on,
            "perms" => self.perms = is_on,
            "executability" => self.executability = is_on,
            "owner" => self.owner = is_on,
            "group" => self.group = is_on,
            "D" => (self.devices, self.specials) = (is_on, is_on),
            "devices" => self.devices = is_on,
            "specials" => self.specials = is_on,
            "drop-D" => {}
            "times" => self.times = is_on,
            "omit-dir-times" => self.omit_dir_times = is_on,
            "omit-link-times" => self.omit_link_times = is_on,
            "sparse" => self.sparse = is_on,
            "dry-run" => self.is_dry = is_on,
            "whole-file" => self.whole_file = Some(is_on),
            "one-file-system" => self.one_volume = is_on,
            "block-size" => {
                let block = size(name, bytes, 1.0)?;
                if block > crate::sums::LARGEST_BLOCK as u64 {
                    return Err(format!(
                        "--block-size={} is too large (max: 131072)",
                        text(bytes)
                    ));
                }
                self.block = Some(block as u32).filter(|block| *block > 0);
            }
            "rsh" => self.shell = Some(text(bytes)),
            "rsync-path" => self.path_there = Some(text(bytes)),
            "existing" | "ignore-non-existing" => self.existing = is_on,
            "ignore-existing" => self.ignore_existing = is_on,
            "remove-source-files" | "remove-sent-files" => self.remove_source = is_on,
            "delete" | "del" | "delete-during" => {
                // A more exact option before or after this one counts.
                self.delete = match (is_on, self.delete) {
                    (false, _) => Delete::No,
                    (_, Delete::No) => Delete::During,
                    (_, delete) => delete,
                }
            }
            "delete-before" => self.delete = Delete::Before,
            "delete-after" | "delete-delay" => self.delete = Delete::After,
            "delete-excluded" => self.delete_excluded = is_on,
            "ignore-errors" => self.ignore_errors = is_on,
            "force" => self.force = is_on,
            "max-delete" => {
                let count = count(name, bytes)?;
                self.max_delete = u64::try_from(count).ok();
            }
            "max-size" => self.max_size = Some(size(name, bytes, 1.0)?),
            "min-size" => self.min_size = Some(size(name, bytes, 1.0)?),
            "partial" => self.partial = is_on,
            "partial-dir" => (self.partial_dir, self.partial) = (owned(), true),
            "delay-updates" => self.delay_updates = is_on,
            "prune-empty-dirs" => self.prune_empty = is_on,
            "numeric-ids" => self.numeric_ids = is_on,
            "chown" => {
                let value = text(bytes);
                let (user, group) = value.split_once(':').unwrap_or((&value, ""));
                for (name, map, is_on) in [
                    (user, &mut self.user_map, &mut self.owner),
                    (group, &mut self.group_map, &mut self.group),
                ] {
                    if !name.is_empty() {
                        *map = vec![("*".into(), name.to_owned())];
                        *is_on = true;
                    }
                }
            }
            "usermap" => self.user_map = id_map(name, &text(bytes))?,
            "groupmap" => self.group_map = id_map(name, &text(bytes))?,
            "chmod" => self.chmod.extend(modes(&text(bytes))?),
            "ignore-times" => self.ignore_times = is_on,
            "size-only" => self.size_only = is_on,
            "modify-window" => self.modify_window = count(name, bytes)?,
            "temp-dir" => self.temp_dir = owned(),
            "compare-dest" | "copy-dest" | "link-dest" => {
                let basis = match name {
                    "compare-dest" => Basis::Compare,
                    "copy-dest" => Basis::Copy,
                    _ => Basis::Link,
                };
                if self.basis.is_some_and(|own| own != basis) {
                    return Err(
                        "You may not mix --compare-dest, --copy-dest, and --link-dest.".into(),
                    );
                }
                self.basis = Some(basis);
                self.basis_dirs.push(bytes.to_vec());
            }
            "compress" | "old-compress" => self.compress = is_on,
            "new-compress" => (self.compress, self.compress_apart) = (is_on, is_on),
            "compress-choice" | "zc" => match bytes {
                b"none" => self.compress = false,
                b"zlib" | b"auto" => self.compress = true,
                b"zlibx" => (self.compress, self.compress_apart) = (true, true),
                _ => return Err(format!("unknown compress name: {}", text(bytes))),
            },
            "compress-level" | "zl" => {
                let level = count(name, bytes)?;
                self.compress = level != 0;
                self.compress_level = Some(level.clamp(1, 9) as u32);
            }
            "cvs-exclude" => self.is_cvs = is_on,
            "filter" => self.rules.add_filter(bytes)?,
            "F" => {
                let rule: &[u8] = match self
                    .rules
                    .list
                    .iter()
                    .any(|rule| rule.sent() == b": /.rsync-filter")
                {
                    true => b"- .rsync-filter",
                    false => b": /.rsync-filter",
                };
                self.rules.add_filter(rule)?;
            }
            "exclude" => self.rules.add(bytes, false),
            "include" => self.rules.add(bytes, true),
            "exclude-from" | "include-from" => {
                for line in read_list(bytes, self.from0)? {
                    self.rules.add(&line, name == "include-from");
                }
            }
            "files-from" => self.files_from = owned(),
            "from0" => self.from0 = is_on,
            "backup" => self.backup = is_on,
            "backup-dir" => (self.backup_dir, self.backup) = (owned(), true),
            "suffix" => self.suffix = owned(),
            "update" => self.update = is_on,
            "inplace" => self.inplace = is_on,
            // Twice says that the old part counts for the sum.
            "append" if is_on && self.append && self.is_server => self.append_verify = true,
            "append" => (self.append, self.inplace) = (is_on, self.inplace || is_on),
            "append-verify" => {
                (self.append, self.append_verify, self.inplace) =
                    (is_on, is_on, self.inplace || is_on)
            }
            "human-readable" => self.human = if is_on { self.human + 1 } else { 0 },
            "itemize-changes" => self.itemize = if is_on { self.itemize + 1 } else { 0 },
            "out-format" | "log-format" => {
                let format = text(bytes);
                if self.is_server {
                    // Only what the other side wants to know counts.
                    self.itemize = if format.contains("%I") {
                        2
                    } else {
                        format.contains("%i").into()
                    };
                }
                self.format = Some(format);
            }
            "log-file" => self.log_file = owned(),
            "log-file-format" => self.log_format = Some(text(bytes)),
            "stats" => self.stats = is_on,
            "progress" => self.progress = is_on,
            "P" => (self.progress, self.partial) = (is_on, is_on),
            "info" => self.set_info(&text(bytes))?,
            "list-only" => self.list_only = is_on,
            "bwlimit" => self.limit = Some(size(name, bytes, 1024.0)?).filter(|limit| *limit > 0),
            "timeout" => {
                self.timeout = u64::try_from(count(name, bytes)?)
                    .ok()
                    .filter(|time| *time > 0)
            }
            "port" => self.port = u16::try_from(count(name, bytes)?).ok(),
            "password-file" => self.password_file = owned(),
            "mkpath" => self.mkpath = is_on,
            "ignore-missing-args" => self.ignore_missing = is_on,
            "delete-missing-args" => (self.ignore_missing, self.delete_missing) = (is_on, is_on),
            "secluded-args" | "protect-args" => self.secluded = is_on,
            "old-args" => self.old_args = is_on,
            "remote-option" => self.remote.push(bytes.to_vec()),
            // Both sides know MD5.
            "checksum-choice" | "cc" if [&b"md5"[..], b"auto"].contains(&bytes) => {}
            "checksum-choice" | "cc" => {
                return Err(format!("unknown checksum name: {}", text(bytes)));
            }
            "acls" if is_on => return Err("ACLs are not supported on this computer".into()),
            "xattrs" if is_on => {
                return Err("extended attributes are not supported on this computer".into());
            }
            "atimes" if is_on => return Err("--atimes is not supported on this computer".into()),
            "crtimes" if is_on => return Err("--crtimes is not supported on this computer".into()),
            "acls" | "xattrs" | "atimes" | "crtimes" => {}
            _ if HARMLESS.contains(&name) => {}
            _ => {
                let start = if is_on { "" } else { "no-" };
                return Err(format!("--{start}{name}: unknown option"));
            }
        }
        Ok(())
    }

    fn set_info(&mut self, flags: &str) -> Result<(), String> {
        for flag in flags.split(',') {
            let end = flag.find(|letter: char| letter.is_ascii_digit());
            // `progress2` is a level of `progress`.
            let (name, level) = flag.split_at(end.unwrap_or(flag.len()));
            let level = level.parse().unwrap_or(1);
            match name.to_ascii_lowercase().as_str() {
                "progress" => (self.progress, self.total_progress) = (level == 1, level > 1),
                "stats" => self.stats = level > 1,
                "name" => self.shows_names = Some(level > 0),
                "del" => self.shows_deletions = Some(level > 0),
                "none" => (self.shows_names, self.shows_deletions) = (Some(false), Some(false)),
                "all" | "flist" | "copy" | "misc" | "skip" | "symsafe" | "remove" | "backup"
                | "mount" | "nonreg" => {}
                "help" => {
                    return Err(
                        "the flags are progress, progress2, stats2, name, del, and none".into(),
                    );
                }
                _ => return Err(format!("Unknown --info item: \"{}\"", name.to_uppercase())),
            }
        }
        Ok(())
    }

    /// What `-C` means comes after all other rules.
    pub fn add_cvs(&mut self) -> Result<(), String> {
        if self.is_cvs {
            self.rules.add_filter(b":C .cvsignore")?;
            self.rules.add_cvs();
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), String> {
        if !self.is_server {
            self.add_cvs()?;
        }
        if self.files_from.is_some() {
            self.relative = true;
            self.dirs = true;
        }
        if self.delete_excluded && self.delete == Delete::No {
            self.delete = Delete::During;
        }
        if self.delete != Delete::No && !self.recursive && !self.dirs {
            return Err("--delete does not work without --recursive (-r) or --dirs (-d).".into());
        }
        if self.inplace && (self.partial_dir.is_some() || self.delay_updates) {
            let other = if self.delay_updates {
                "--delay-updates"
            } else {
                "--partial-dir"
            };
            return Err(format!("--inplace cannot be used with {other}"));
        }
        if self.append && self.whole_file == Some(true) {
            return Err("--append cannot be used with --whole-file".into());
        }
        if self.delay_updates && self.partial_dir.is_none() {
            self.partial_dir = Some(b".~tmp~".to_vec());
        }
        if self.remove_source && self.list_only {
            return Err("--remove-source-files cannot be used with --list-only".into());
        }
        // The old names in a directory change its time.
        self.omit_dir_times |= self.backup && self.backup_dir.is_none();
        // A directory for copies keeps their names.
        if self.backup && self.suffix.is_none() && self.backup_dir.is_none() {
            self.suffix = Some(b"~".to_vec());
        }
        if self.delete_excluded {
            self.rules.for_sender_only();
        }
        // Nobody wants to copy, or to remove, what lies there for a moment.
        if let Some(dir) = self
            .partial_dir
            .as_ref()
            .filter(|dir| !self.is_server && !dir.starts_with(b"/"))
        {
            let rule = [b"-p ", &dir[..], b"/"].concat();
            self.rules.add_filter(&rule)?;
        }
        if let Some(suffix) = self.suffix.as_ref().filter(|_| self.delete != Delete::No)
            && self.backup
            && self.backup_dir.is_none()
            && !self.delete_excluded
            && !self.is_server
        {
            let rule = [b"P *", &suffix[..]].concat();
            self.rules.add_filter(&rule)?;
        }
        Ok(())
    }

    /// The options for the other side, which is there for `is_sender`.
    pub fn for_server(&self, is_sender: bool) -> Vec<Vec<u8>> {
        let mut words: Vec<Vec<u8>> = vec![b"--server".to_vec()];
        if is_sender {
            words.push(b"--sender".to_vec());
        }
        let mut letters = String::from("-");
        letters.extend((0..self.verbose).map(|_| 'v'));
        let flags = [
            (self.backup, 'b'),
            (self.update, 'u'),
            (self.is_dry, 'n'),
            (self.links, 'l'),
            (self.copy_links, 'L'),
            (self.whole_file == Some(true), 'W'),
            (self.copy_dirlinks && is_sender, 'k'),
            (self.keep_dirlinks && !is_sender, 'K'),
            (self.relative, 'R'),
            (self.prune_empty, 'm'),
            (self.hard_links, 'H'),
            (self.owner, 'o'),
            (self.group, 'g'),
            (self.devices && self.specials, 'D'),
            (self.times, 't'),
            (self.omit_dir_times && !is_sender, 'O'),
            (self.omit_link_times && !is_sender, 'J'),
            (self.perms, 'p'),
            (self.executability && !is_sender, 'E'),
            (self.recursive, 'r'),
            (self.dirs && !self.recursive, 'd'),
            (self.checksum, 'c'),
            (self.ignore_times, 'I'),
            (self.sparse, 'S'),
            (self.one_volume, 'x'),
            (self.secluded, 's'),
            (self.compress && !self.compress_apart, 'z'),
        ];
        letters.extend(
            flags
                .iter()
                .filter(|(is_on, _)| *is_on)
                .map(|(_, letter)| *letter),
        );
        // What this side can do: times of links, a safe end of the list, the right order of sums.
        letters.push_str("e.LfC");
        words.push(letters.into_bytes());
        let mut add = |is_on: bool, word: &str| {
            if is_on {
                words.push(word.as_bytes().to_vec());
            }
        };
        add(self.devices && !self.specials, "--devices");
        add(self.specials && !self.devices, "--specials");
        add(self.compress_apart && self.compress, "--new-compress");
        add(self.whole_file == Some(false), "--no-W");
        add(self.numeric_ids, "--numeric-ids");
        add(self.no_implied_dirs, "--no-implied-dirs");
        add(self.copy_unsafe_links, "--copy-unsafe-links");
        add(self.safe_links, "--safe-links");
        add(self.inplace && !self.append, "--inplace");
        add(self.append, "--append");
        add(self.append_verify, "--append");
        add(self.size_only, "--size-only");
        add(
            self.ignore_missing && !self.delete_missing,
            "--ignore-missing-args",
        );
        add(self.delete_missing, "--delete-missing-args");
        add(self.remove_source, "--remove-source-files");
        add(self.stats && !is_sender, "--stats");
        if let Some(level) = self.compress_level.filter(|_| self.compress) {
            add(true, &format!("--compress-level={level}"));
        }
        if let Some(block) = self.block {
            add(true, &format!("--block-size={block}"));
        }
        if let Some(time) = self.timeout {
            add(true, &format!("--timeout={time}"));
        }
        if let Some(limit) = self.limit {
            add(true, &format!("--bwlimit={}", limit.div_ceil(1024)));
        }
        if is_sender {
            add(self.list_only, "--list-only");
        } else {
            add(self.existing, "--existing");
            add(self.ignore_existing, "--ignore-existing");
            add(self.delete_excluded, "--delete-excluded");
            add(self.delete == Delete::Before, "--delete-before");
            add(
                self.delete == Delete::During && !self.delete_excluded,
                "--delete-during",
            );
            add(self.delete == Delete::After, "--delete-after");
            add(self.ignore_errors, "--ignore-errors");
            add(self.force, "--force");
            add(self.partial && self.partial_dir.is_none(), "--partial");
            add(self.delay_updates, "--delay-updates");
            add(self.mkpath, "--mkpath");
            let format = self.format.as_deref().unwrap_or_default();
            match () {
                () if self.itemize > 1 => add(true, "--log-format=%i%I"),
                () if self.itemize > 0 || format.contains("%i") => add(true, "--log-format=%i"),
                () if !format.is_empty() && self.verbose == 0 => add(true, "--log-format=X"),
                () => {}
            }
            for (name, map) in [("usermap", &self.user_map), ("groupmap", &self.group_map)] {
                let parts: Vec<_> = map
                    .iter()
                    .map(|(from, to)| format!("{from}:{to}"))
                    .collect();
                add(!parts.is_empty(), &format!("--{name}={}", parts.join(",")));
            }
            for (name, size) in [
                ("max-size", self.max_size),
                ("min-size", self.min_size),
                ("max-delete", self.max_delete),
            ] {
                if let Some(size) = size {
                    add(true, &format!("--{name}={size}"));
                }
            }
            if self.modify_window != 0 {
                add(true, &format!("--modify-window={}", self.modify_window));
            }
            let basis = match self.basis {
                Some(Basis::Compare) => "compare-dest",
                Some(Basis::Copy) => "copy-dest",
                _ => "link-dest",
            };
            let paths = [
                ("backup-dir", self.backup_dir.as_ref()),
                (
                    "suffix",
                    self.suffix.as_ref().filter(|suffix| suffix[..] != b"~"[..]),
                ),
                (
                    "partial-dir",
                    self.partial_dir.as_ref().filter(|_| !self.delay_updates),
                ),
                ("temp-dir", self.temp_dir.as_ref()),
            ];
            let dirs = self.basis_dirs.iter().map(|dir| (basis, Some(dir)));
            for (name, path) in paths.into_iter().chain(dirs) {
                if let Some(path) = path {
                    words.push(format!("--{name}").into_bytes());
                    words.push(path.clone());
                }
            }
        }
        words.extend(self.remote.iter().cloned());
        words
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(words: &[&str]) -> Result<Options, String> {
        Options::parse(
            &words
                .iter()
                .map(|word| word.as_bytes().to_vec())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn words() {
        let options = parse(&[
            "-avz",
            "--delete",
            "--no-o",
            "-e",
            "ssh -p 2",
            "--exclude=*.o",
            "a/",
            "h:b",
        ])
        .unwrap();
        assert!(
            options.recursive
                && options.links
                && options.group
                && !options.owner
                && options.compress
        );
        assert_eq!((options.delete, options.verbose), (Delete::During, 1));
        assert_eq!(
            (options.shell.as_deref(), options.paths.len()),
            (Some("ssh -p 2"), 2)
        );
        let options = parse(&[
            "--server",
            "-vlogDtprze.iLsfxCIvu",
            "--delete-before",
            ".",
            "x",
        ])
        .unwrap();
        assert!(options.is_server && options.compress && options.recursive);
        assert_eq!(
            (&*options.abilities, options.delete),
            (".iLsfxCIvu", Delete::Before)
        );
        for bad in [
            &["--what"][..],
            &["-Q"],
            &["--delete", "a", "b"],
            &["-A"],
            &["--chmod=z"],
            &["--max-size=x"],
            &["-e"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse(&["-h"]).unwrap().shows_help);
        assert_eq!(parse(&["-ah"]).unwrap().human, 1);
    }

    #[test]
    fn numbers() {
        for (value, wanted) in [
            ("10", 10),
            ("1K", 1024),
            ("1.5k", 1536),
            ("1kb", 1000),
            ("2MiB", 2 << 20),
            ("1m-1", (1 << 20) - 1),
        ] {
            assert_eq!(size("x", value.as_bytes(), 1.0), Ok(wanted), "{value}");
        }
    }

    #[test]
    fn mode_changes() {
        let change = |text: &str, mode: u32| {
            modes(text)
                .unwrap()
                .iter()
                .fold(mode, |mode, it| it.apply(mode))
        };
        assert_eq!(change("D755,F644", 0o40700), 0o40755);
        assert_eq!(change("D755,F644", 0o100700), 0o100644);
        assert_eq!(change("go-w,a+X", 0o100666), 0o100644);
        assert_eq!(change("a+X", 0o100744), 0o100755);
        assert_eq!(change("u=rwX,go=", 0o40755), 0o40700);
    }
}
