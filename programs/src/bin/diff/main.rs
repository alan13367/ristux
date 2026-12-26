//! Shows how files and directories differ.

mod compare;
mod diff3;
mod output;
mod sdiff;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    fs::{self, Metadata},
    io::{self, BufWriter, IsTerminal, Read, Write},
    os::unix::{
        ffi::OsStringExt,
        fs::{FileTypeExt, MetadataExt},
    },
    process::ExitCode,
};

use output::{Format, Printer, Style, Text};
use ristux_programs::{
    args::{self, Known},
    dates, describe, end_with_reader,
    glob::{self, matches},
    path,
    regex::{self, Regex},
};

const HELP: &str = "\
Usage: diff [OPTION]... FILES
Show how two files or directories differ, line by line. `-` is the standard
input. With --from-file or --to-file, one file is compared with several.

Output:
      --normal                  only the lines that differ (the default)
  -u, -U NUM, --unified[=NUM]   with NUM lines around (3), which `patch` prefers
  -c, -C NUM, --context[=NUM]   the same, with both files one after the other
  -y, --side-by-side            in two columns
  -e, --ed                      as commands for `ed`
  -n, --rcs                     in the format of RCS
  -D, --ifdef=NAME              one file with `#ifdef NAME` around differences
      --line-format=FORMAT      write lines like this, also with --old-, --new-,
                                and --unchanged-line-format, such as '%5dn %L'
      --changed-group-format=FORMAT
                                write groups like this, also with --old-group-,
                                --new-group-, and --unchanged-group-format
  -W, --width=NUM               for -y: use NUM columns (130)
      --left-column             for -y: show common lines only on the left
      --suppress-common-lines   for -y: do not show common lines
  -q, --brief                   say only which files differ
  -s, --report-identical-files  say also which files are the same
  -p, --show-c-function         show which function a change is in
  -F, --show-function-line=RE   show the last line that matches RE
  -L, --label LABEL             use LABEL in place of the name of the file
  -t, --expand-tabs             write blanks in place of tabs
  -T, --initial-tab             begin lines with a tab, so that others line up
      --tabsize=NUM             tabs stop every NUM columns (8)
      --suppress-blank-empty    no blanks before empty lines
      --color[=WHEN]            use color: always, never, or auto

Directories:
  -r, --recursive               compare also what is in the directories inside
  -N, --new-file                treat files that are missing as empty
      --unidirectional-new-file the same, only for the first directory
      --no-dereference          compare where symbolic links point to
  -x, --exclude=PATTERN         leave out names that match
  -X, --exclude-from=FILE       leave out names that match a pattern in FILE
  -S, --starting-file=NAME      begin with this name
      --from-file=FILE          compare FILE with all others
      --to-file=FILE            compare all others with FILE

What counts as a difference:
  -i, --ignore-case             a and A are the same
  -E, --ignore-tab-expansion    a tab is the same as the blanks it stands for
  -Z, --ignore-trailing-space   blanks at the end do not count
  -b, --ignore-space-change     the number of blanks does not count
  -w, --ignore-all-space        blanks do not count at all
  -B, --ignore-blank-lines      empty lines do not count
  -I, --ignore-matching-lines=RE  lines that match RE do not count
      --strip-trailing-cr       leave out carriage returns at the end of lines
  -a, --text                    treat all files as text
  -d, --minimal                 look longer for the smallest difference

The exit status is 0 if nothing differs, 1 if something does, and 2 for errors.
";

const KNOWN: Known = Known {
    short: "0::1::2::3::4::5::6::7::8::9::abBcC:dD:eEF:HhiI:L:NnpqrsS:tTuU:vwW:x:X:yZ",
    long: &[
        ("ed", 'e'),
        ("rcs", 'n'),
        ("ifdef=", 'D'),
        ("horizon-lines=", '\u{e}'),
        ("line-format=", '\u{10}'),
        ("old-line-format=", '\u{11}'),
        ("new-line-format=", '\u{12}'),
        ("unchanged-line-format=", '\u{13}'),
        ("old-group-format=", '\u{14}'),
        ("new-group-format=", '\u{15}'),
        ("unchanged-group-format=", '\u{16}'),
        ("changed-group-format=", '\u{17}'),
        ("palette=", '\u{e}'),
        ("normal", '\u{1}'),
        ("unified=?", '\u{2}'),
        ("context=?", '\u{3}'),
        ("side-by-side", 'y'),
        ("sdiff-merge-assist", '\u{1f}'),
        ("width=", 'W'),
        ("left-column", '\u{4}'),
        ("suppress-common-lines", '\u{5}'),
        ("brief", 'q'),
        ("report-identical-files", 's'),
        ("show-c-function", 'p'),
        ("show-function-line=", 'F'),
        ("label=", 'L'),
        ("expand-tabs", 't'),
        ("initial-tab", 'T'),
        ("tabsize=", '\u{6}'),
        ("suppress-blank-empty", '\u{7}'),
        ("color=?", '\u{8}'),
        ("recursive", 'r'),
        ("new-file", 'N'),
        ("unidirectional-new-file", '\u{9}'),
        ("no-dereference", '\u{a}'),
        ("exclude=", 'x'),
        ("exclude-from=", 'X'),
        ("starting-file=", 'S'),
        ("from-file=", '\u{b}'),
        ("to-file=", '\u{c}'),
        ("ignore-case", 'i'),
        ("ignore-tab-expansion", 'E'),
        ("ignore-trailing-space", 'Z'),
        ("ignore-space-change", 'b'),
        ("ignore-all-space", 'w'),
        ("ignore-blank-lines", 'B'),
        ("ignore-matching-lines=", 'I'),
        ("strip-trailing-cr", '\u{d}'),
        ("text", 'a'),
        ("minimal", 'd'),
        ("speed-large-files", '\u{e}'),
        ("help", '\u{f}'),
        ("version", 'v'),
    ],
    stops_early: false,
};

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Blanks {
    Count,
    /// Tabs are the blanks that they stand for.
    Expanded,
    NotAtEnd,
    /// Any number of them is the same as one.
    AsOne,
    Never,
}

struct Program {
    format: Format,
    has_style: bool,
    labels: Vec<Vec<u8>>,
    is_brief: bool,
    says_identical: bool,
    is_recursive: bool,
    /// Whether files that are missing in the first or the second directory are empty.
    missing_is_empty: [bool; 2],
    follows_links: bool,
    excluded: Vec<Vec<u8>>,
    first_name: Option<Vec<u8>>,
    ignores_case: bool,
    blanks: Blanks,
    ignores_empty: bool,
    ignored: Option<Regex>,
    strips_returns: bool,
    is_text: bool,
    is_minimal: bool,
    /// The options as they were given, which are shown before the files of directories.
    options: Vec<u8>,
    out: BufWriter<io::StdoutLock<'static>>,
    status: u8,
}

/// Something to compare.
struct Entry {
    name: Vec<u8>,
    /// Nothing if the file is missing and counts as empty.
    meta: Option<Metadata>,
}

impl Entry {
    fn is_input(&self) -> bool {
        self.name == b"-"
    }

    fn is_directory(&self) -> bool {
        self.meta.as_ref().is_some_and(Metadata::is_dir)
    }
}

fn complain(message: &str) {
    eprintln!("diff: {message}");
}

fn stop(message: &str) -> ExitCode {
    complain(message);
    complain("Try 'diff --help' for more information.");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    end_with_reader();
    let called = std::env::args_os().next().unwrap_or_default();
    match std::path::Path::new(&called)
        .file_name()
        .and_then(|it| it.to_str())
    {
        Some("diff3") => return diff3::main(),
        Some("sdiff") => return sdiff::main(),
        _ => {}
    }
    let given = args::all();
    let found = match KNOWN.parse(given.iter().cloned()) {
        Ok(found) => found,
        Err(message) => return stop(&message),
    };
    let mut program = Program {
        format: Format {
            lines: [b"%L".to_vec(), b"%L".to_vec(), b"%L".to_vec()],
            groups: [None, None, None, None],
            style: Style::Normal,
            width: 130,
            tab_size: 8,
            expands_tabs: false,
            initial_tab: false,
            left_column: false,
            hides_common: false,
            hides_blanks: false,
            is_for_merging: false,
            has_color: false,
            heading: None,
        },
        has_style: false,
        labels: Vec::new(),
        is_brief: false,
        says_identical: false,
        is_recursive: false,
        missing_is_empty: [false; 2],
        follows_links: true,
        excluded: Vec::new(),
        first_name: None,
        ignores_case: false,
        blanks: Blanks::Count,
        ignores_empty: false,
        ignored: None,
        strips_returns: false,
        is_text: false,
        is_minimal: false,
        options: Vec::new(),
        out: BufWriter::with_capacity(1 << 16, io::stdout().lock()),
        status: 0,
    };
    let mut fixed = [None, None];
    let result = program.set_up(found.options, &mut fixed);
    match result {
        Ok(true) => {}
        Ok(false) => return ExitCode::SUCCESS,
        Err(message) => return stop(&message),
    }
    let rest = found.rest;
    let mut files = rest.iter().peekable();
    for arg in given.iter().take_while(|arg| *arg != b"--") {
        if files.next_if_eq(&arg).is_none() {
            program.options.push(b' ');
            program.options.extend(quote(arg).as_bytes());
        }
    }
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = match fixed {
        [Some(_), Some(_)] => return stop("--from-file and --to-file both specified"),
        [Some(from), None] => rest.into_iter().map(|to| (from.clone(), to)).collect(),
        [None, Some(to)] => rest.into_iter().map(|from| (from, to.clone())).collect(),
        [None, None] => {
            let mut rest = rest.into_iter();
            match (rest.next(), rest.next(), rest.next()) {
                (Some(old), Some(new), None) => vec![(old, new)],
                (_, _, Some(extra)) => {
                    let extra = String::from_utf8_lossy(&extra);
                    return stop(&format!("extra operand '{extra}'"));
                }
                (last, ..) => {
                    let last = last.or_else(|| given.last().cloned());
                    let last = last.unwrap_or_else(|| b"diff".to_vec());
                    let last = String::from_utf8_lossy(&last);
                    return stop(&format!("missing operand after '{last}'"));
                }
            }
        }
    };
    for (old, new) in pairs {
        program.compare_arguments(old, new);
    }
    if let Err(err) = program.out.flush() {
        complain(&format!("standard output: {}", describe(&err)));
        return ExitCode::from(2);
    }
    ExitCode::from(program.status)
}

/// An argument as it would be typed.
fn quote(arg: &[u8]) -> String {
    let text = String::from_utf8_lossy(arg);
    let is_plain = |char: char| char.is_alphanumeric() || "-_=./,:+@%^".contains(char);
    match text.chars().all(is_plain) {
        true => text.into_owned(),
        false => format!("'{}'", text.replace('\'', "'\\''")),
    }
}

/// A name as `patch` can read it: in quotes if something in it is not plain.
fn quote_name(name: &[u8]) -> Vec<u8> {
    let is_plain = |byte: &u8| *byte > b' ' && *byte != 127 && !b"\"\\".contains(byte);
    if name.iter().all(is_plain) {
        return name.to_vec();
    }
    let mut text = vec![b'"'];
    for byte in name {
        let letter = match byte {
            b'\n' => 'n',
            b'\t' => 't',
            b'\r' => 'r',
            b'"' => '"',
            b'\\' => '\\',
            0..32 | 127 => {
                text.extend(format!("\\{byte:03o}").as_bytes());
                continue;
            }
            _ => {
                text.push(*byte);
                continue;
            }
        };
        text.extend([b'\\', letter as u8]);
    }
    text.push(b'"');
    text
}

fn kind(meta: &Metadata) -> &'static str {
    let kind = meta.file_type();
    if kind.is_dir() {
        "directory"
    } else if kind.is_symlink() {
        "symbolic link"
    } else if kind.is_fifo() {
        "fifo"
    } else if kind.is_socket() {
        "socket"
    } else if kind.is_char_device() {
        "character special file"
    } else if kind.is_block_device() {
        "block special file"
    } else if meta.len() == 0 {
        "regular empty file"
    } else {
        "regular file"
    }
}

fn join(directory: &[u8], name: &[u8]) -> Vec<u8> {
    match directory.ends_with(b"/") {
        true => [directory, name].concat(),
        false => [directory, b"/", name].concat(),
    }
}

impl Program {
    /// Applies the options. Says whether there is anything left to do.
    fn set_up(
        &mut self,
        options: Vec<(char, Option<Vec<u8>>)>,
        fixed: &mut [Option<Vec<u8>>; 2],
    ) -> Result<bool, String> {
        let regex = |text: &[u8]| {
            let options = regex::Options {
                syntax: regex::Syntax::Basic,
                ..Default::default()
            };
            Regex::new(text, options)
                .map_err(|err| format!("{}: {err}", String::from_utf8_lossy(text)))
        };
        let mut ignored: Vec<Vec<u8>> = Vec::new();
        let mut digits = String::new();
        for (letter, value) in options {
            let text = value.clone().unwrap_or_default();
            let shown = String::from_utf8_lossy(&text).into_owned();
            let number = |what: &str| match value.is_some() {
                true => shown
                    .parse()
                    .map_err(|_| format!("invalid {what} '{shown}'")),
                false => Ok(3),
            };
            match letter {
                '0'..='9' => {
                    digits.push(letter);
                    digits += &shown;
                }
                '\u{1}' => self.choose(Style::Normal)?,
                'u' => self.choose(Style::Unified(3))?,
                'c' => self.choose(Style::Context(3))?,
                'U' | '\u{2}' => self.choose(Style::Unified(number("context length")?))?,
                'C' | '\u{3}' => self.choose(Style::Context(number("context length")?))?,
                'y' => self.choose(Style::SideBySide)?,
                'e' => self.choose(Style::Ed)?,
                'n' => self.choose(Style::Rcs)?,
                'D' => {
                    self.choose(Style::Own)?;
                    let groups = [
                        format!("#ifndef {shown}\n%<#endif /* ! {shown} */\n"),
                        format!("#ifdef {shown}\n%>#endif /* {shown} */\n"),
                        String::from("%="),
                        format!("#ifndef {shown}\n%<#else /* {shown} */\n%>#endif /* {shown} */\n"),
                    ];
                    self.format.groups = groups.map(|group| Some(group.into_bytes()));
                }
                '\u{10}' => {
                    self.choose(Style::Own)?;
                    self.format.lines = [text.clone(), text.clone(), text];
                }
                '\u{11}'..='\u{13}' => {
                    self.choose(Style::Own)?;
                    self.format.lines[letter as usize - 0x11] = text;
                }
                '\u{14}'..='\u{17}' => {
                    self.choose(Style::Own)?;
                    self.format.groups[letter as usize - 0x14] = Some(text);
                }
                '\u{1f}' => self.format.is_for_merging = true,
                'W' => match number("width")? {
                    0 => return Err(format!("invalid width '{shown}'")),
                    width => self.format.width = width,
                },
                '\u{4}' => self.format.left_column = true,
                '\u{5}' => self.format.hides_common = true,
                'q' => self.is_brief = true,
                's' => self.says_identical = true,
                'p' => self.format.heading = Some(regex(b"^[[:alpha:]$_]")?),
                'F' => self.format.heading = Some(regex(&text)?),
                'L' if self.labels.len() >= 2 => {
                    return Err(String::from("too many file label options"));
                }
                'L' => self.labels.push(text),
                't' => self.format.expands_tabs = true,
                'T' => self.format.initial_tab = true,
                '\u{6}' => match number("tabsize")? {
                    0 => return Err(format!("invalid tabsize '{shown}'")),
                    size => self.format.tab_size = size,
                },
                '\u{7}' => self.format.hides_blanks = true,
                '\u{8}' => {
                    self.format.has_color = match shown.as_str() {
                        "always" => true,
                        "never" => false,
                        "" | "auto" => io::stdout().is_terminal(),
                        _ => return Err(format!("invalid color '{shown}'")),
                    }
                }
                'r' => self.is_recursive = true,
                'N' => self.missing_is_empty = [true; 2],
                '\u{9}' => self.missing_is_empty[0] = true,
                '\u{a}' => self.follows_links = false,
                'x' => self.excluded.push(text),
                'X' => {
                    let file = match text.as_slice() {
                        b"-" => path(b"/dev/stdin"),
                        name => path(name),
                    };
                    let lines =
                        fs::read(file).map_err(|err| format!("{shown}: {}", describe(&err)))?;
                    let lines = lines
                        .split(|byte| *byte == b'\n')
                        .filter(|line| !line.is_empty());
                    self.excluded.extend(lines.map(<[u8]>::to_vec));
                }
                'S' => self.first_name = Some(text),
                '\u{b}' => fixed[0] = Some(text),
                '\u{c}' => fixed[1] = Some(text),
                'i' => self.ignores_case = true,
                'E' => self.ignore_blanks(Blanks::Expanded),
                'Z' => self.ignore_blanks(Blanks::NotAtEnd),
                'b' => self.ignore_blanks(Blanks::AsOne),
                'w' => self.ignore_blanks(Blanks::Never),
                'B' => self.ignores_empty = true,
                'I' => ignored.push(text),
                '\u{d}' => self.strips_returns = true,
                'a' => self.is_text = true,
                'd' => self.is_minimal = true,
                '\u{f}' | 'h' => {
                    print!("{HELP}");
                    return Ok(false);
                }
                'v' => {
                    println!(
                        "diff (ristux) {}, compatible with GNU diffutils 3.10",
                        env!("CARGO_PKG_VERSION")
                    );
                    return Ok(false);
                }
                _ => {}
            }
        }
        if !digits.is_empty() {
            let context = digits
                .parse()
                .map_err(|_| format!("invalid context length '{digits}'"))?;
            self.format.style = match self.format.style {
                Style::Context(_) => Style::Context(context),
                Style::Unified(_) => Style::Unified(context),
                style => style,
            };
        }
        if !ignored.is_empty() {
            self.ignored = Some(regex(&ignored.join(&b"\\|"[..]))?);
        }
        Ok(true)
    }

    fn choose(&mut self, style: Style) -> Result<(), String> {
        let old = self.format.style;
        if self.has_style && std::mem::discriminant(&old) != std::mem::discriminant(&style) {
            return Err(String::from("conflicting output style options"));
        }
        self.has_style = true;
        self.format.style = style;
        Ok(())
    }

    fn ignore_blanks(&mut self, blanks: Blanks) {
        if self.blanks < blanks {
            self.blanks = blanks;
        }
    }

    fn found(&mut self, status: u8) {
        self.status = self.status.max(status);
    }

    fn trouble(&mut self, name: &[u8], err: &io::Error) {
        // Messages and results come in order.
        let _ = self.out.flush();
        complain(&format!(
            "{}: {}",
            String::from_utf8_lossy(name),
            describe(err)
        ));
        self.found(2);
    }

    fn say(&mut self, parts: &[&[u8]]) {
        let line = parts.concat();
        // An error shows up at the end, when everything is written.
        let _ = self.out.write_all(&line);
        let _ = self.out.write_all(b"\n");
    }

    fn look_at(&self, name: &[u8]) -> io::Result<Metadata> {
        match name {
            b"-" => fs::metadata("/dev/stdin"),
            _ if self.follows_links => fs::metadata(path(name)),
            _ => fs::symlink_metadata(path(name)),
        }
    }

    fn compare_arguments(&mut self, old: Vec<u8>, new: Vec<u8>) {
        let mut names = [old, new];
        let mut metas = [None, None];
        let mut errors = Vec::new();
        for (at, name) in names.iter().enumerate() {
            match self.look_at(name) {
                Ok(meta) => metas[at] = Some(meta),
                Err(err) => errors.push((at, err)),
            }
        }
        // One of both can be missing, if that was asked for.
        let is_fine = matches!(errors.as_slice(), [(at, err)]
            if err.kind() == io::ErrorKind::NotFound && self.missing_is_empty[*at]);
        if !is_fine && !errors.is_empty() {
            for (at, err) in errors {
                self.trouble(&names[at].clone(), &err);
            }
            return;
        }
        // A file is compared with the one of the same name in a directory.
        let is_directory = |meta: &Option<Metadata>| meta.as_ref().is_some_and(Metadata::is_dir);
        let inside = match (is_directory(&metas[0]), is_directory(&metas[1])) {
            (true, false) if metas[1].is_some() => Some((0, 1)),
            (false, true) if metas[0].is_some() => Some((1, 0)),
            _ => None,
        };
        if let Some((directory, file)) = inside {
            if names[file] == b"-" {
                let _ = self.out.flush();
                complain("cannot compare '-' to a directory");
                return self.found(2);
            }
            let name = names[file]
                .rsplit(|byte| *byte == b'/')
                .next()
                .unwrap_or_default();
            names[directory] = join(&names[directory], name);
            match self.look_at(&names[directory]) {
                Ok(meta) => metas[directory] = Some(meta),
                Err(err) => return self.trouble(&names[directory].clone(), &err),
            }
        }
        let [old, new] = names;
        let [old_meta, new_meta] = metas;
        let old = Entry {
            name: old,
            meta: old_meta,
        };
        let new = Entry {
            name: new,
            meta: new_meta,
        };
        self.compare(&old, &new, true);
    }

    fn compare(&mut self, old: &Entry, new: &Entry, is_argument: bool) {
        let is_missing = old.meta.is_none() || new.meta.is_none();
        if old.is_directory() && new.is_directory()
            || is_missing && (old.is_directory() || new.is_directory())
        {
            let place = |entry: &Entry| entry.meta.as_ref().map(|meta| (meta.dev(), meta.ino()));
            if place(old) == place(new) {
                return;
            }
            if is_argument || self.is_recursive {
                return self.directories(old, new);
            }
            return self.say(&[b"Common subdirectories: ", &old.name, b" and ", &new.name]);
        }
        if let (Some(old_meta), Some(new_meta)) = (&old.meta, &new.meta) {
            if old_meta.is_symlink() && new_meta.is_symlink() {
                let target = |name: &[u8]| fs::read_link(path(name)).ok();
                if target(&old.name) != target(&new.name) {
                    self.say(&[
                        b"Symbolic links ",
                        &old.name,
                        b" and ",
                        &new.name,
                        b" differ",
                    ]);
                    self.found(1);
                }
                return;
            }
            // Special files are only read when they were named.
            let is_plain = |meta: &Metadata| {
                meta.is_file() || is_argument && !meta.is_dir() && !meta.is_symlink()
            };
            if !is_plain(old_meta) || !is_plain(new_meta) {
                let (old_kind, new_kind) = (kind(old_meta), kind(new_meta));
                self.say(&[
                    b"File ",
                    &old.name,
                    b" is a ",
                    old_kind.as_bytes(),
                    b" while file ",
                    &new.name,
                    b" is a ",
                    new_kind.as_bytes(),
                ]);
                return self.found(1);
            }
            let is_same = old_meta.dev() == new_meta.dev() && old_meta.ino() == new_meta.ino();
            if is_same && old_meta.is_file() && !self.shows_all() {
                return self.identical(old, new);
            }
        }
        self.files(old, new, is_argument);
    }

    /// Whether files are written also when they are the same.
    fn shows_all(&self) -> bool {
        self.format.style == Style::SideBySide && !self.format.hides_common && !self.is_brief
    }

    fn identical(&mut self, old: &Entry, new: &Entry) {
        if self.says_identical {
            self.say(&[b"Files ", &old.name, b" and ", &new.name, b" are identical"]);
        }
    }

    /// The names in a directory, without those that nobody wants to see.
    fn names(&self, entry: &Entry) -> io::Result<Vec<Vec<u8>>> {
        if entry.meta.is_none() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for found in fs::read_dir(path(&entry.name))? {
            let name = found?.file_name().into_vec();
            let is_excluded = |pattern: &Vec<u8>| matches(pattern, &name, glob::Options::default());
            if !self.excluded.iter().any(is_excluded) {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn directories(&mut self, old: &Entry, new: &Entry) {
        let mut all: BTreeMap<Vec<u8>, [bool; 2]> = BTreeMap::new();
        for (at, entry) in [old, new].into_iter().enumerate() {
            match self.names(entry) {
                Ok(names) => {
                    for name in names {
                        all.entry(name).or_default()[at] = true;
                    }
                }
                Err(err) => return self.trouble(&entry.name, &err),
            }
        }
        // It only counts for the directories that were named.
        if let Some(first) = self.first_name.take() {
            all.retain(|name, _| *name >= first);
        }
        for (name, is_there) in all {
            let sides = [old, new];
            let mut entries = Vec::new();
            for (at, side) in sides.into_iter().enumerate() {
                let name = join(&side.name, &name);
                let meta = match is_there[at] {
                    true => match self.look_at(&name) {
                        Ok(meta) => Some(meta),
                        Err(err) => {
                            self.trouble(&name, &err);
                            continue;
                        }
                    },
                    false => None,
                };
                entries.push(Entry { name, meta });
            }
            let [old_entry, new_entry] = entries.as_slice() else {
                continue;
            };
            if let Some(at) = is_there.iter().position(|is_there| !is_there) {
                let is_directory = old_entry.is_directory() || new_entry.is_directory();
                let is_empty = self.missing_is_empty[at] && (self.is_recursive || !is_directory);
                if !is_empty {
                    self.say(&[b"Only in ", &sides[1 - at].name, b": ", &name]);
                    self.found(1);
                    continue;
                }
            }
            self.compare(old_entry, new_entry, false);
        }
    }

    fn read(&mut self, entry: &Entry) -> Option<Vec<u8>> {
        let result = match &entry.meta {
            None => Ok(Vec::new()),
            Some(_) if entry.is_input() => {
                let mut text = Vec::new();
                io::stdin().lock().read_to_end(&mut text).map(|_| text)
            }
            Some(_) => fs::read(path(&entry.name)),
        };
        match result {
            Ok(text) => Some(text),
            Err(err) => {
                self.trouble(&entry.name, &err);
                None
            }
        }
    }

    fn files(&mut self, old: &Entry, new: &Entry, is_argument: bool) {
        let (Some(mut old_text), Some(mut new_text)) = (self.read(old), self.read(new)) else {
            return;
        };

        if old_text == new_text {
            self.identical(old, new);
            if !self.shows_all() {
                return;
            }
        }
        let is_binary = |text: &[u8]| memchr::memchr(0, &text[..text.len().min(1 << 15)]).is_some();
        if !self.is_text && (is_binary(&old_text) || is_binary(&new_text)) {
            let start: &[u8] = if self.is_brief {
                b"Files "
            } else {
                b"Binary files "
            };
            self.say(&[start, &old.name, b" and ", &new.name, b" differ"]);
            return self.found(1);
        }
        if self.strips_returns {
            for text in [&mut old_text, &mut new_text] {
                let mut at = 0;
                let copy = text.clone();
                text.retain(|byte| {
                    at += 1;
                    *byte != b'\r' || copy.get(at).is_some_and(|next| *next != b'\n')
                });
            }
        }
        let old_lines: Vec<&[u8]> = old_text.split_inclusive(|byte| *byte == b'\n').collect();
        let new_lines: Vec<&[u8]> = new_text.split_inclusive(|byte| *byte == b'\n').collect();
        // Equal lines get the same number.
        let mut numbers: HashMap<Cow<'_, [u8]>, u32> = HashMap::new();
        let all = old_lines.iter().chain(&new_lines).map(|line| {
            let next = numbers.len() as u32;
            *numbers.entry(self.what_counts(line)).or_insert(next)
        });
        let mut old_numbers: Vec<u32> = all.collect();
        let new_numbers = old_numbers.split_off(old_lines.len());
        // What is the same at both ends does not have to be compared.
        let pairs = old_lines.iter().zip(&new_lines);
        let start = pairs.take_while(|(old, new)| old == new).count();
        let pairs = old_lines[start..]
            .iter()
            .rev()
            .zip(new_lines[start..].iter().rev());
        let end = pairs.take_while(|(old, new)| old == new).count();
        let context = match self.format.style {
            Style::Unified(context) | Style::Context(context) => context,
            _ => 0,
        };
        let (start, end) = (start.saturating_sub(context), end.saturating_sub(context));
        let mut changes = compare::changes(
            &old_numbers[start..old_numbers.len() - end],
            &new_numbers[start..new_numbers.len() - end],
            self.is_minimal,
        );
        for change in &mut changes {
            change.old += start;
            change.new += start;
        }
        let is_ignored = |line: &&[u8]| {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let is_empty = match self.blanks {
                Blanks::Count | Blanks::Expanded => line.is_empty(),
                _ => line.trim_ascii().is_empty(),
            };
            self.ignores_empty && is_empty
                || self
                    .ignored
                    .as_ref()
                    .is_some_and(|regex| regex.find_at(line, 0).is_some())
        };
        let ignores = self.ignores_empty || self.ignored.is_some();
        let changes: Vec<_> = changes
            .into_iter()
            .map(|change| {
                let removed = &old_lines[change.old..change.old + change.removed];
                let added = &new_lines[change.new..change.new + change.added];
                (
                    change,
                    ignores && removed.iter().chain(added).all(is_ignored),
                )
            })
            .collect();

        if changes.iter().all(|(_, is_ignored)| *is_ignored) {
            if !self.shows_all() {
                return self.identical(old, new);
            }
        } else {
            self.found(1);
        }
        if self.is_brief {
            return self.say(&[b"Files ", &old.name, b" and ", &new.name, b" differ"]);
        }
        if !is_argument {
            let options = self.options.clone();
            self.say(&[
                b"diff",
                &options,
                b" ",
                &quote_name(&old.name),
                b" ",
                &quote_name(&new.name),
            ]);
        }
        let old = Text {
            name: self.title(old, 0),
            lines: old_lines,
        };
        let new = Text {
            name: self.title(new, 1),
            lines: new_lines,
        };
        let mut printer = Printer {
            out: &mut self.out,
            format: &self.format,
            old: &old,
            new: &new,
        };
        // An error shows up at the end, when everything is written.
        let _ = printer.print(&changes);
    }

    /// The name and the time of a file, or what takes their place.
    fn title(&self, entry: &Entry, at: usize) -> Vec<u8> {
        if let Some(label) = self.labels.get(at) {
            return label.clone();
        }
        let (time, nanos) = match &entry.meta {
            Some(_) if entry.is_input() => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                let now = now.unwrap_or_default();
                (now.as_secs() as i64, i64::from(now.subsec_nanos()))
            }
            Some(meta) => (meta.mtime(), meta.mtime_nsec()),
            None => (0, 0),
        };
        let parts = dates::parts(time, false);
        let format = format!("\t%Y-%m-%d %H:%M:%S.{nanos:09} %z");
        [
            quote_name(&entry.name),
            dates::format(format.as_bytes(), time, &parts),
        ]
        .concat()
    }

    /// The part of a line that has to be equal.
    fn what_counts<'a>(&self, line: &'a [u8]) -> Cow<'a, [u8]> {
        if self.blanks == Blanks::Count && !self.ignores_case {
            return Cow::Borrowed(line);
        }
        let mut text = Vec::with_capacity(line.len());
        let content = match self.blanks {
            Blanks::Count => line,
            _ => line.strip_suffix(b"\n").unwrap_or(line),
        };
        let content = match self.blanks {
            Blanks::Count | Blanks::Expanded => content,
            _ => content.trim_ascii_end(),
        };
        let is_blank = |byte: u8| byte.is_ascii_whitespace() || byte == 0x0b;
        let mut column = 0;
        for byte in content {
            match self.blanks {
                Blanks::Expanded if *byte == b'\t' => {
                    let count = self.format.tab_size - column % self.format.tab_size;
                    text.resize(text.len() + count, b' ');
                    column += count;
                }
                Blanks::AsOne if is_blank(*byte) => {
                    if text.last() != Some(&b' ') {
                        text.push(b' ');
                    }
                }
                Blanks::Never if is_blank(*byte) => {}
                _ => {
                    text.push(*byte);
                    column += 1;
                }
            }
        }
        if self.ignores_case {
            text = match String::from_utf8(text) {
                Ok(text) => text.to_lowercase().into_bytes(),
                Err(err) => err.into_bytes().to_ascii_lowercase(),
            };
        }
        Cow::Owned(text)
    }
}
