//! Shows directories as trees.

use std::{
    collections::HashSet,
    fs::{self, Metadata},
    io::{self, BufWriter, IsTerminal, Write},
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
};

use ristux_programs::{
    args::Known,
    dates,
    glob::{self, matches},
    path,
    processes::Names,
};

use crate::{Outcome, options, shown};

const HELP: &str = "\
Usage: tree [OPTION]... [DIRECTORY]...
Show what is in each DIRECTORY (this one by default), and in those inside.

  -a            also names that begin with a dot
  -d            only directories
  -L LEVEL      not deeper than LEVEL
  -l            follow links to directories
  -x            stay on one file system
  -f            whole paths
  -P PATTERN    only files that match, also `a|b`
  -I PATTERN    leave out names that match
  --gitignore   leave out what `.gitignore` names
  --ignore-case, --matchdirs, --prune, --filelimit N
  -s, -h, --si  sizes, in bytes or with units
  -p, -u, -g    permissions, owner, and group
  -D            time of the last change; --timefmt FORMAT
  -F            a sign after each name, as in `ls -F`
  -Q            names in quotes
  -r, -t, -U    sort backwards, by time, or not at all; --sort=name|size|mtime
  --dirsfirst   directories before files
  -i            no lines
  -n, -C        without, or with colors
  -J            as JSON
  -o FILE       write to FILE
  --noreport    no numbers at the end
";

const KNOWN: Known = Known {
    short: "adL:lxfP:I:shpugDFQrtUinCJo:NqSAcv",
    long: &[
        ("gitignore", '\u{3}'),
        ("ignore-case", '\u{4}'),
        ("matchdirs", '\u{5}'),
        ("prune", '\u{6}'),
        ("filelimit=", '\u{7}'),
        ("si", '\u{8}'),
        ("timefmt=", '\u{9}'),
        ("sort=", '\u{a}'),
        ("dirsfirst", '\u{b}'),
        ("filesfirst", '\u{c}'),
        ("noreport", '\u{d}'),
        ("charset=", '\u{e}'),
        ("du", '\u{f}'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

#[derive(Default)]
struct Tree {
    shows_hidden: bool,
    only_directories: bool,
    level: usize,
    follows: bool,
    file_system: Option<u64>,
    whole_paths: bool,
    wanted: Vec<Vec<u8>>,
    unwanted: Vec<Vec<u8>>,
    uses_gitignore: bool,
    ignores_case: bool,
    matches_directories: bool,
    prunes: bool,
    limit: Option<usize>,
    size: Option<u64>,
    size_in_bytes: bool,
    mode: bool,
    owner: bool,
    group: bool,
    time: Option<String>,
    has_signs: bool,
    has_quotes: bool,
    is_backwards: bool,
    sort: Sort,
    first: Option<bool>,
    has_no_lines: bool,
    has_color: bool,
    is_json: bool,
    has_report: bool,
    users: Option<Names>,
    groups: Option<Names>,
    directories: usize,
    files: usize,
    status: u8,
    /// Directories that are being shown, so that links cannot go around in circles.
    open: HashSet<(u64, u64)>,
}

#[derive(Default, PartialEq)]
enum Sort {
    #[default]
    Name,
    Time,
    Size,
    Not,
}

struct Item {
    name: Vec<u8>,
    place: Vec<u8>,
    info: Option<Metadata>,
    /// Where a link leads.
    target: Option<Vec<u8>>,
    is_directory: bool,
    inside: Option<Result<Vec<Item>, String>>,
}

pub fn run() -> Outcome {
    let Some(found) = options(&KNOWN, "tree", HELP)? else {
        return Ok(0);
    };
    let mut tree = Tree {
        level: usize::MAX,
        has_report: true,
        has_color: io::stdout().is_terminal(),
        ..Tree::default()
    };
    let mut output = None;
    let patterns = |text: &[u8]| -> Vec<Vec<u8>> {
        text.split(|byte| *byte == b'|')
            .map(|part| part.strip_suffix(b"/").unwrap_or(part).to_vec())
            .collect()
    };
    let mut stays = false;
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        let text = shown(&value);
        match letter {
            'a' => tree.shows_hidden = true,
            'd' => tree.only_directories = true,
            'L' => {
                tree.level = text
                    .parse()
                    .ok()
                    .filter(|level| *level > 0)
                    .ok_or((1, String::from("Invalid level, must be greater than 0.")))?;
            }
            'l' => tree.follows = true,
            'x' => stays = true,
            'f' => tree.whole_paths = true,
            'P' => tree.wanted.extend(patterns(&value)),
            'I' => tree.unwanted.extend(patterns(&value)),
            '\u{3}' => tree.uses_gitignore = true,
            '\u{4}' => tree.ignores_case = true,
            '\u{5}' => tree.matches_directories = true,
            '\u{6}' => tree.prunes = true,
            '\u{7}' => tree.limit = text.parse().ok(),
            's' => tree.size_in_bytes = true,
            'h' => tree.size = Some(1024),
            '\u{8}' => tree.size = Some(1000),
            'p' => tree.mode = true,
            'u' => tree.owner = true,
            'g' => tree.group = true,
            'D' => tree.time = tree.time.or(Some(String::new())),
            '\u{9}' => tree.time = Some(text),
            'F' => tree.has_signs = true,
            'Q' => tree.has_quotes = true,
            'r' => tree.is_backwards = true,
            't' => tree.sort = Sort::Time,
            'U' => tree.sort = Sort::Not,
            '\u{a}' => {
                tree.sort = match text.as_str() {
                    "size" => Sort::Size,
                    "mtime" | "ctime" => Sort::Time,
                    "none" => Sort::Not,
                    _ => Sort::Name,
                }
            }
            '\u{b}' => tree.first = Some(true),
            '\u{c}' => tree.first = Some(false),
            'i' => tree.has_no_lines = true,
            'n' => tree.has_color = false,
            'C' => tree.has_color = true,
            'J' => tree.is_json = true,
            'o' => output = Some(value),
            '\u{d}' => tree.has_report = false,
            _ => {}
        }
    }
    if tree.owner {
        tree.users = Some(Names::users());
    }
    if tree.group {
        tree.groups = Some(Names::groups());
    }
    let out: Box<dyn Write> = match output {
        Some(name) => Box::new(fs::File::create(path(&name)).map_err(|_| {
            let name = shown(&name);
            (1, format!("invalid filename '{name}'"))
        })?),
        None => Box::new(io::stdout().lock()),
    };
    let mut out = BufWriter::new(out);
    let mut names = found.rest;
    if names.is_empty() {
        names.push(b".".to_vec());
    }
    for name in &mut names {
        while name.len() > 1 && name.ends_with(b"/") {
            name.pop();
        }
    }
    let status = tree.show_all(&mut out, &names, stays);
    status
        .and_then(|()| out.flush())
        .map_err(|err| (1, ristux_programs::describe(&err)))?;
    Ok(tree.status)
}

fn quote_json(text: &[u8]) -> String {
    let mut quoted = String::from("\"");
    for char in shown(text).chars() {
        match char {
            '"' | '\\' => quoted.extend(['\\', char]),
            '\n' => quoted += "\\n",
            '\t' => quoted += "\\t",
            char if char < ' ' => quoted += &format!("\\u{:04x}", char as u32),
            char => quoted.push(char),
        }
    }
    quoted + "\""
}

fn is_among(patterns: &[Vec<u8>], name: &[u8], ignores_case: bool) -> bool {
    let options = glob::Options {
        ignore_case: ignores_case,
        ..Default::default()
    };
    patterns
        .iter()
        .any(|pattern| matches(pattern, name, options))
}

impl Tree {
    fn show_all(&mut self, out: &mut impl Write, names: &[Vec<u8>], stays: bool) -> io::Result<()> {
        if self.is_json {
            writeln!(out, "[")?;
        }
        let mut has_any = false;
        for (index, name) in names.iter().enumerate() {
            let info = fs::metadata(path(name)).ok();
            let is_directory = info.as_ref().is_some_and(Metadata::is_dir);
            if stays {
                self.file_system = info.as_ref().map(MetadataExt::dev);
            }
            has_any |= is_directory;
            self.files += usize::from(!is_directory && info.is_some());
            let inside = match is_directory {
                true => self.read(name, 1, &mut Vec::new()),
                false => {
                    if info.is_none() {
                        self.status = 2;
                    }
                    Err(String::from("error opening dir"))
                }
            };
            let root = Item {
                name: name.clone(),
                place: name.clone(),
                info,
                target: None,
                is_directory,
                inside: Some(inside),
            };
            if self.is_json {
                if index > 0 {
                    writeln!(out, ",")?;
                }
                self.json(out, &root, 1)?;
                writeln!(out)?;
                continue;
            }
            self.line(out, "", &root)?;
            if let Some(Ok(items)) = &root.inside {
                self.level(out, items, "")?;
            }
        }
        self.directories += usize::from(has_any);
        if self.is_json {
            if self.has_report {
                write!(
                    out,
                    ",\n  {{\"type\":\"report\",\"directories\":{}",
                    self.directories
                )?;
                if !self.only_directories {
                    write!(out, ",\"files\":{}", self.files)?;
                }
                writeln!(out, "}}")?;
            }
            return writeln!(out, "]");
        }
        if self.has_report {
            let plural = |count: usize, one: &str, more: &str| match count {
                1 => format!("1 {one}"),
                count => format!("{count} {more}"),
            };
            write!(
                out,
                "\n{}",
                plural(self.directories, "directory", "directories")
            )?;
            if !self.only_directories {
                write!(out, ", {}", plural(self.files, "file", "files"))?;
            }
            writeln!(out)?;
        }
        Ok(())
    }

    /// What is in a directory, and in those inside.
    fn read(
        &mut self,
        place: &[u8],
        depth: usize,
        ignored: &mut Vec<(Vec<u8>, bool)>,
    ) -> Result<Vec<Item>, String> {
        let failed = |_| String::from("error opening dir");
        let entries = fs::read_dir(path(place)).map_err(failed)?;
        let id = fs::metadata(path(place)).map(|info| (info.dev(), info.ino()));
        let id = id.unwrap_or_default();
        let before = ignored.len();
        if self.uses_gitignore
            && let Ok(text) = fs::read(path(place).join(".gitignore"))
        {
            let lines = text.split(|byte| *byte == b'\n').map(<[u8]>::trim_ascii);
            for line in lines.filter(|line| !line.is_empty() && !line.starts_with(b"#")) {
                let is_exception = line.starts_with(b"!");
                let line = &line[usize::from(is_exception)..];
                let line = line.strip_suffix(b"/").unwrap_or(line);
                let line = line.strip_prefix(b"/").unwrap_or(line);
                ignored.push((line.to_vec(), !is_exception));
            }
        }
        let mut items = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().into_vec();
            if name.starts_with(b".") && !self.shows_hidden {
                continue;
            }
            let options = glob::Options::default();
            let rule = ignored
                .iter()
                .rev()
                .find(|(pattern, _)| matches(pattern, &name, options));
            if is_among(&self.unwanted, &name, self.ignores_case)
                || rule.is_some_and(|(_, is_ignored)| *is_ignored)
            {
                continue;
            }
            let separator: &[u8] = if place.ends_with(b"/") { b"" } else { b"/" };
            let place = [place, separator, &name].concat();
            let own = fs::symlink_metadata(path(&place)).ok();
            let is_link = own.as_ref().is_some_and(Metadata::is_symlink);
            let target = match is_link {
                true => fs::read_link(path(&place)).ok(),
                false => None,
            };
            let real = match is_link {
                true => fs::metadata(path(&place)).ok(),
                false => own.clone(),
            };
            let is_directory = real.as_ref().is_some_and(Metadata::is_dir);
            let is_shown_as_directory = is_directory && (!is_link || self.follows);
            if !is_shown_as_directory
                && (self.only_directories && !is_directory
                    || !self.wanted.is_empty() && !is_among(&self.wanted, &name, self.ignores_case))
            {
                continue;
            }
            items.push(Item {
                name,
                place,
                info: own,
                target: target.map(|target| target.into_os_string().into_vec()),
                is_directory,
                inside: real
                    .filter(|real| {
                        is_directory && (!is_link || self.follows) && {
                            self.file_system.is_none_or(|device| device == real.dev())
                        }
                    })
                    .map(|real| match self.open.contains(&(real.dev(), real.ino())) {
                        true => Err(String::from("recursive, not followed")),
                        false => Ok(Vec::new()),
                    }),
            });
        }
        if let Some(limit) = self.limit.filter(|limit| items.len() > *limit) {
            let _ = limit;
            ignored.truncate(before);
            return Err(format!(
                "{} entries exceeds filelimit, not opening dir",
                items.len()
            ));
        }
        match self.sort {
            Sort::Name => items.sort_by(|a, b| a.name.cmp(&b.name)),
            Sort::Time => items.sort_by_key(|item| {
                let info = item.info.as_ref();
                (
                    info.map(|info| (info.mtime(), info.mtime_nsec())),
                    item.name.clone(),
                )
            }),
            Sort::Size => items.sort_by_key(|item| {
                let size = item.info.as_ref().map_or(0, Metadata::len);
                (std::cmp::Reverse(size), item.name.clone())
            }),
            Sort::Not => {}
        }
        if self.is_backwards {
            items.reverse();
        }
        if let Some(directories) = self.first {
            items.sort_by_key(|item| item.is_directory != directories);
        }
        self.open.insert(id);
        for item in &mut items {
            if !matches!(item.inside, Some(Ok(_))) {
                continue;
            }
            // A directory that was asked for shows all that is in it.
            let is_wanted =
                self.matches_directories && is_among(&self.wanted, &item.name, self.ignores_case);
            let wanted = match is_wanted {
                true => std::mem::take(&mut self.wanted),
                false => Vec::new(),
            };
            item.inside = match depth < self.level {
                true => Some(self.read(&item.place, depth + 1, ignored)),
                false => None,
            };
            if is_wanted {
                self.wanted = wanted;
            }
        }
        self.open.remove(&id);
        ignored.truncate(before);
        if self.prunes {
            items.retain(|item| {
                !item.is_directory || !matches!(&item.inside, Some(Ok(items)) if items.is_empty())
            });
        }
        Ok(items)
    }

    fn level(&mut self, out: &mut impl Write, items: &[Item], start: &str) -> io::Result<()> {
        for (index, item) in items.iter().enumerate() {
            let is_last = index + 1 == items.len();
            match item.is_directory {
                true => self.directories += 1,
                false => self.files += 1,
            }
            let sign = match (self.has_no_lines, is_last) {
                (true, _) => String::new(),
                (_, true) => format!("{start}└── "),
                _ => format!("{start}├── "),
            };
            self.line(out, &sign, item)?;
            if let Some(Ok(inside)) = &item.inside {
                let next = format!("{start}{}", if is_last { "    " } else { "│\u{a0}\u{a0} " });
                self.level(out, inside, &next)?;
            }
        }
        Ok(())
    }

    /// What was asked for about a file, each with its name in JSON.
    fn details(&self, info: &Metadata) -> Vec<(&'static str, String)> {
        let mut parts = Vec::new();
        if self.mode {
            parts.push(("prot", mode_text(info.mode())));
        }
        if let Some(users) = &self.users {
            parts.push(("user", format!("{:<8}", users.name(info.uid()))));
        }
        if let Some(groups) = &self.groups {
            parts.push(("group", format!("{:<8}", groups.name(info.gid()))));
        }
        if let Some(unit) = self.size {
            parts.push(("size", short_size(info.len(), unit)));
        } else if self.size_in_bytes {
            parts.push(("size", format!("{:>11}", info.len())));
        }
        if let Some(format) = &self.time {
            let time = info.mtime();
            let format = match format.is_empty() {
                true => "%b %e %H:%M",
                false => format,
            };
            let text = dates::format(format.as_bytes(), time, &dates::parts(time, false));
            parts.push(("time", shown(&text)));
        }
        parts
    }

    fn line(&self, out: &mut impl Write, start: &str, item: &Item) -> io::Result<()> {
        write!(out, "{start}")?;
        let details = item.info.as_ref().map(|info| self.details(info));
        let details: Vec<String> = details
            .unwrap_or_default()
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        if !details.is_empty() {
            write!(out, "[{}]  ", details.join(" "))?;
        }
        let name = match self.whole_paths {
            true => &item.place,
            false => &item.name,
        };
        let color = match &item.info {
            _ if !self.has_color => "",
            Some(info) if info.is_symlink() => "01;36",
            Some(info) if info.is_dir() => "01;34",
            Some(info) if info.mode() & 0o111 != 0 => "01;32",
            _ => "",
        };
        let write_name = |out: &mut dyn Write, name: &[u8]| match self.has_quotes {
            true => write!(out, "{}", quote_json(name)),
            false => out.write_all(name),
        };
        if color.is_empty() {
            write_name(out, name)?;
        } else {
            write!(out, "\x1b[{color}m")?;
            write_name(out, name)?;
            write!(out, "\x1b[0m")?;
        }
        if let Some(target) = &item.target {
            write!(out, " -> ")?;
            write_name(out, target)?;
        }
        if self.has_signs {
            let info = match item.target.is_some() {
                true => fs::metadata(path(&item.place)).ok(),
                false => item.info.clone(),
            };
            let sign = match info {
                Some(info) if info.is_dir() && !name.ends_with(b"/") => "/",
                Some(info) if info.is_file() && info.mode() & 0o111 != 0 => "*",
                Some(info) if info.mode() & 0o170_000 == 0o010_000 => "|",
                Some(info) if info.mode() & 0o170_000 == 0o140_000 => "=",
                _ => "",
            };
            write!(out, "{sign}")?;
        }
        if let Some(Err(message)) = &item.inside {
            write!(out, "  [{message}]")?;
        }
        writeln!(out)
    }

    fn json(&mut self, out: &mut impl Write, item: &Item, depth: usize) -> io::Result<()> {
        let gap = "  ".repeat(depth);
        let kind = match (&item.target, item.is_directory) {
            (Some(_), _) => "link",
            (None, true) => "directory",
            (None, false) => "file",
        };
        let name = match self.whole_paths {
            true => &item.place,
            false => &item.name,
        };
        write!(
            out,
            "{gap}{{\"type\":\"{kind}\",\"name\":{}",
            quote_json(name)
        )?;
        if let Some(target) = &item.target {
            write!(out, ",\"target\":{}", quote_json(target))?;
        }
        for (key, value) in item
            .info
            .as_ref()
            .map(|info| self.details(info))
            .unwrap_or_default()
        {
            match key {
                "size" if self.size.is_none() => write!(out, ",\"size\":{}", value.trim())?,
                _ => write!(out, ",\"{key}\":{}", quote_json(value.trim().as_bytes()))?,
            }
        }
        match &item.inside {
            Some(Err(message)) => {
                write!(out, ",\"error\":{}", quote_json(message.as_bytes()))?;
            }
            Some(Ok(inside)) if !inside.is_empty() => {
                writeln!(out, ",\"contents\":[")?;
                for (index, item) in inside.iter().enumerate() {
                    match item.is_directory {
                        true => self.directories += 1,
                        false => self.files += 1,
                    }
                    self.json(out, item, depth + 1)?;
                    writeln!(out, "{}", if index + 1 < inside.len() { "," } else { "" })?;
                }
                write!(out, "{gap}]")?;
            }
            _ => {}
        }
        write!(out, "}}")
    }
}

/// Such as `drwxr-xr-x`.
pub fn mode_text(mode: u32) -> String {
    let kind = match mode & 0o170_000 {
        0o040_000 => 'd',
        0o120_000 => 'l',
        0o020_000 => 'c',
        0o060_000 => 'b',
        0o010_000 => 'p',
        0o140_000 => 's',
        _ => '-',
    };
    let mut text = String::from(kind);
    for (shift, special, letter) in [(6, 0o4000, 's'), (3, 0o2000, 's'), (0, 0o1000, 't')] {
        text.push(if mode >> shift & 4 != 0 { 'r' } else { '-' });
        text.push(if mode >> shift & 2 != 0 { 'w' } else { '-' });
        text.push(match (mode & special != 0, mode >> shift & 1 != 0) {
            (true, true) => letter,
            (true, false) => letter.to_ascii_uppercase(),
            (false, true) => 'x',
            (false, false) => '-',
        });
    }
    text
}

/// A size with a unit, four characters wide.
fn short_size(size: u64, unit: u64) -> String {
    if size < unit {
        return format!("{size:>4}");
    }
    let mut value = size as f64;
    let mut units = "KMGTPE".chars();
    let mut letter = 'K';
    while value >= unit as f64 {
        value /= unit as f64;
        letter = units.next().unwrap_or(letter);
    }
    match value < 10.0 {
        true => format!("{value:>3.1}{letter}"),
        false => format!("{value:>3.0}{letter}"),
    }
}
