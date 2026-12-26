//! Commands about names and the space of files: `rename`, `whereis`, `namei`, `fallocate`,
//! `run-parts`, and `blockdev`.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, FileTypeExt, MetadataExt, PermissionsExt},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
};

use ristux_programs::{
    args::Known,
    describe, disks, path,
    processes::Names,
    regex::{Options, Regex, Syntax},
};

use crate::{Outcome, options, shown, size, tree::mode_text};

const RENAME_HELP: &str = "\
Usage: rename [OPTION]... FROM TO FILE...
       rename [OPTION]... 's/PATTERN/REPLACEMENT/FLAGS' FILE...
Rename files. FROM is replaced by TO in each name, once. The other form replaces what an
expression finds, as in sed, and 'y/abc/xyz/' replaces letters.

  -n, --no-act, --nono  only show what would happen, with -v
  -o, --no-overwrite    leave files that exist already
  -f, --force           replace them, also with an expression
  -a, --all             replace FROM everywhere in the name
  -l, --last            replace the last one
  -d, --filename        an expression changes only the last part of a path
  -i, --interactive     ask before a file gets replaced
  -s, --symlink         change where links lead to instead
  -v, --verbose         show the names
";

const RENAME: Known = Known {
    short: "nofaldisvhV",
    long: &[
        ("no-act", 'n'),
        ("nono", 'n'),
        ("no-overwrite", 'o'),
        ("force", 'f'),
        ("all", 'a'),
        ("last", 'l'),
        ("filename", 'd'),
        ("nopath", 'd'),
        ("interactive", 'i'),
        ("symlink", 's'),
        ("verbose", 'v'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

/// One command of an expression.
enum Change {
    Replace {
        pattern: Regex,
        with: Vec<u8>,
        all: bool,
    },
    Letters(Vec<char>, Vec<char>),
}

/// Splits `s/a/b/g` at the character after the letter. A backslash before it takes that away.
fn split_expression(text: &str) -> Option<(char, [String; 2], String)> {
    let mut chars = text.chars();
    let mut kind = chars.next()?;
    if kind == 't' && chars.next()? == 'r' {
        kind = 'y';
    }
    let mark = chars.next()?;
    if !matches!(kind, 's' | 'y') || mark.is_alphanumeric() || mark.is_whitespace() {
        return None;
    }
    let mut parts = vec![String::new()];
    while let Some(letter) = chars.next() {
        let is_last = parts.len() == 3;
        let part = parts.last_mut()?;
        if letter == '\\' {
            match chars.next()? {
                next if next == mark => part.push(next),
                next => part.extend(['\\', next]),
            }
        } else if letter == mark && !is_last {
            parts.push(String::new());
        } else {
            part.push(letter);
        }
    }
    let [first, second, flags] = <[String; 3]>::try_from(parts).ok()?;
    Some((kind, [first, second], flags))
}

/// `a-c` stands for all from `a` to `c`.
fn letters(text: &str) -> Vec<char> {
    let all: Vec<char> = text.chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index < all.len() {
        if index + 2 < all.len() && all[index + 1] == '-' {
            found.extend(all[index]..=all[index + 2]);
            index += 3;
        } else {
            found.push(all[index]);
            index += 1;
        }
    }
    found
}

/// Reads commands with `;` between them. Nothing if it does not look like an expression.
fn expression(text: &str) -> Option<Result<Vec<Change>, String>> {
    let mut changes = Vec::new();
    for part in text.split(';').map(str::trim).filter(|it| !it.is_empty()) {
        let (kind, [first, second], flags) = split_expression(part)?;
        if kind == 'y' {
            let (from, mut to) = (letters(&first), letters(&second));
            // The last one also stands for all that have no partner.
            let last = to.last().copied();
            to.resize(from.len(), last.unwrap_or('\0'));
            let to = if last.is_none() { from.clone() } else { to };
            changes.push(Change::Letters(from, to));
            continue;
        }
        if flags.chars().any(|it| !"gi".contains(it)) {
            return Some(Err(format!("unknown flags: '{flags}'")));
        }
        let options = Options {
            syntax: Syntax::Perl,
            ignore_case: flags.contains('i'),
            has_escapes: true,
            ..Options::default()
        };
        match Regex::new(first.as_bytes(), options) {
            Ok(pattern) => changes.push(Change::Replace {
                pattern,
                with: second.into_bytes(),
                all: flags.contains('g'),
            }),
            Err(err) => return Some(Err(format!("{first}: {err}"))),
        }
    }
    (!changes.is_empty()).then_some(Ok(changes))
}

impl Change {
    fn apply(&self, name: &str) -> Option<String> {
        let (pattern, with, all) = match self {
            Self::Letters(from, to) => {
                let change = |letter: char| {
                    let place = from.iter().position(|it| *it == letter);
                    place.map_or(letter, |index| to[index])
                };
                return Some(name.chars().map(change).collect());
            }
            Self::Replace { pattern, with, all } => (pattern, with, *all),
        };
        let text = name.as_bytes();
        let (mut output, mut done, mut from) = (Vec::new(), 0, 0);
        while let Some(groups) = pattern.captures_at(text, from) {
            let Some((start, end)) = groups.first().copied().flatten() else {
                break;
            };
            output.extend_from_slice(&text[done..start]);
            fill(with, text, &groups, &mut output);
            done = end;
            from = if end == start { end + 1 } else { end };
            if !all || from > text.len() {
                break;
            }
        }
        output.extend_from_slice(&text[done.min(text.len())..]);
        String::from_utf8(output).ok()
    }
}

/// Puts what the groups found into a replacement, for `$1`, `${1}`, `\1`, and `$&`. `\U`, `\L`,
/// and `\E` change the case of what follows, and `\u` and `\l` of the next letter.
fn fill(with: &[u8], text: &[u8], groups: &[Option<(usize, usize)>], output: &mut Vec<u8>) {
    let (mut all, mut one) = (None, None);
    let mut put = |bytes: &[u8], all: Option<bool>, one: &mut Option<bool>| {
        for letter in String::from_utf8_lossy(bytes).chars() {
            let changed: String = match one.take().or(all) {
                Some(true) => letter.to_uppercase().collect(),
                Some(false) => letter.to_lowercase().collect(),
                None => letter.into(),
            };
            output.extend_from_slice(changed.as_bytes());
        }
    };
    let mut rest = with;
    while let Some((first, after)) = rest.split_first() {
        rest = after;
        if !matches!(first, b'$' | b'\\') {
            // A letter can have several bytes.
            let len = after
                .iter()
                .take_while(|byte| **byte & 0xc0 == 0x80)
                .count();
            let whole = &with[with.len() - after.len() - 1..][..len + 1];
            put(whole, all, &mut one);
            rest = &after[len..];
            continue;
        }
        let has_braces = *first == b'$' && after.first() == Some(&b'{');
        let digits = &after[usize::from(has_braces)..];
        let len = digits
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let group = match std::str::from_utf8(&digits[..len]).map(str::parse::<usize>) {
            Ok(Ok(number)) => Some((number, len + 2 * usize::from(has_braces))),
            _ if *first == b'$' && after.first() == Some(&b'&') => Some((0, 1)),
            _ => None,
        };
        if let Some((number, len)) = group {
            if let Some((start, end)) = groups.get(number).copied().flatten() {
                put(&text[start..end], all, &mut one);
            }
            rest = after.get(len..).unwrap_or_default();
            continue;
        }
        if *first == b'$' {
            put(b"$", all, &mut one);
            continue;
        }
        let Some((letter, after)) = after.split_first() else {
            break;
        };
        rest = after;
        match letter {
            b'U' => all = Some(true),
            b'L' => all = Some(false),
            b'E' => all = None,
            b'u' => one = Some(true),
            b'l' => one = Some(false),
            b't' => put(b"\t", None, &mut None),
            b'n' => put(b"\n", None, &mut None),
            other => put(&[*other], all, &mut one),
        }
    }
}

fn asks(question: &str) -> bool {
    eprint!("{question}");
    let mut answer = String::new();
    let _ = io::stdin().read_line(&mut answer);
    answer.trim_start().starts_with(['y', 'Y'])
}

pub fn rename() -> Outcome {
    let Some(found) = options(&RENAME, "rename", RENAME_HELP)? else {
        return Ok(0);
    };
    let usage = || {
        (
            1,
            "not enough arguments\nTry 'rename --help' for more information.".into(),
        )
    };
    let first = shown(found.rest.first().ok_or_else(usage)?);
    let changes = expression(&first).transpose().map_err(|err| (1, err))?;
    let used = if changes.is_some() { 1 } else { 2 };
    if found.rest.len() <= used {
        return Err(usage());
    }
    let second = shown(&found.rest[used - 1]);
    let new_name = |name: &str| -> Option<String> {
        let Some(changes) = &changes else {
            if found.has('a') {
                return Some(name.replace(&first, &second));
            }
            let at = if found.has('l') {
                name.rfind(&first)
            } else {
                name.find(&first)
            }?;
            return Some(format!(
                "{}{second}{}",
                &name[..at],
                &name[at + first.len()..]
            ));
        };
        changes
            .iter()
            .try_fold(name.to_owned(), |name, change| change.apply(&name))
    };
    let (mut renamed, mut failed) = (0, 0);
    for old in &found.rest[used..] {
        let old = shown(old);
        let mut fail = |text: String| {
            eprintln!("rename: {text}");
            failed += 1;
        };
        if let Err(err) = fs::symlink_metadata(&old)
            && changes.is_none()
        {
            fail(format!("{old}: not accessible: {}", describe(&err)));
            continue;
        }
        if found.has('s') {
            let target = match fs::read_link(&old) {
                Ok(target) => target.display().to_string(),
                Err(err) => {
                    fail(format!("{old}: not a symbolic link: {}", describe(&err)));
                    continue;
                }
            };
            let Some(new) = new_name(&target).filter(|new| *new != target) else {
                continue;
            };
            if found.has('v') {
                println!("{old}: `{target}' -> `{new}'");
            }
            if !found.has('n') {
                let changed =
                    fs::remove_file(&old).and_then(|()| std::os::unix::fs::symlink(&new, &old));
                if let Err(err) = changed {
                    fail(format!(
                        "{old}: symlinking to {new} failed: {}",
                        describe(&err)
                    ));
                    continue;
                }
            }
            renamed += 1;
            continue;
        }
        // The simple form never touches the directory, as on Linux.
        let is_last_only = changes.is_none() && !first.contains('/') || found.has('d');
        let at = old
            .trim_end_matches('/')
            .rfind('/')
            .filter(|_| is_last_only);
        let (directory, name) = old.split_at(at.map_or(0, |at| at + 1));
        let Some(new) = new_name(name).filter(|new| new != name) else {
            continue;
        };
        let new = format!("{directory}{new}");
        let exists = fs::symlink_metadata(&new).is_ok();
        if exists && found.has('o') {
            if found.has('v') {
                println!("Skipping existing file: `{new}'");
            }
            continue;
        }
        // As the command for expressions does on Debian.
        if exists && changes.is_some() && !found.has('f') {
            fail(format!("{old} not renamed: {new} already exists"));
            continue;
        }
        if exists && found.has('i') && !asks(&format!("rename: overwrite `{new}'? ")) {
            continue;
        }
        if !found.has('n')
            && let Err(err) = fs::rename(&old, &new)
        {
            fail(format!("{old}: rename to {new} failed: {}", describe(&err)));
            continue;
        }
        if found.has('v') || (found.has('n') && changes.is_some()) {
            match (&changes, found.has('n')) {
                (Some(_), true) => println!("rename({old}, {new})"),
                (Some(_), false) => println!("{old} renamed as {new}"),
                (None, _) => println!("`{old}' -> `{new}'"),
            }
        }
        renamed += 1;
    }
    // Those for expressions only say whether something went wrong.
    Ok(match (failed, renamed) {
        (0, 0) if changes.is_none() => 4,
        (0, _) => 0,
        (_, 0) => 1,
        _ => {
            if changes.is_some() {
                1
            } else {
                2
            }
        }
    })
}

const WHEREIS_HELP: &str = "\
Usage: whereis [OPTION]... NAME...
Find the program, its source, and its manual.

  -b          only programs
  -m          only manuals
  -s          only sources
  -B DIR...   where to look for programs
  -M DIR...   where to look for manuals
  -S DIR...   where to look for sources
  -f          ends such a list
  -u          only those that have not exactly one of each kind
  -g          NAME is a pattern
  -l          show where they are looked for
";

/// Compares a file with a name, without its ending and those of packed files.
fn fits_name(file: &str, wanted: &str, is_pattern: bool) -> bool {
    let options = ristux_programs::glob::Options::default();
    if is_pattern {
        return ristux_programs::glob::matches(wanted.as_bytes(), file.as_bytes(), options);
    }
    let mut file = file.strip_prefix("s.").unwrap_or(file);
    for ending in [".gz", ".xz", ".bz2", ".Z", ".zst"] {
        file = file.strip_suffix(ending).unwrap_or(file);
    }
    file == wanted
        || file
            .strip_prefix(wanted)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('.'))
}

pub fn whereis() -> Outcome {
    const KINDS: [(char, &str); 3] = [('b', "bin"), ('m', "man"), ('s', "src")];

    let mut args = ristux_programs::args::all()
        .into_iter()
        .map(|it| shown(&it))
        .peekable();
    let mut wanted = [false; 3];
    let mut own: [Option<Vec<PathBuf>>; 3] = [None, None, None];
    let (mut names, mut is_unusual, mut is_pattern, mut is_list) = (vec![], false, false, false);
    while let Some(arg) = args.next() {
        let Some(letters) = arg.strip_prefix('-').filter(|it| !it.is_empty()) else {
            names.push(arg);
            continue;
        };
        match letters {
            "-help" => {
                print!("{WHEREIS_HELP}");
                return Ok(0);
            }
            "-version" | "V" => {
                println!("whereis (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            _ => {}
        }
        for letter in letters.chars() {
            match letter {
                'b' => wanted[0] = true,
                'm' => wanted[1] = true,
                's' => wanted[2] = true,
                'u' => is_unusual = true,
                'g' => is_pattern = true,
                'l' => is_list = true,
                'f' => {}
                'h' => {
                    print!("{WHEREIS_HELP}");
                    return Ok(0);
                }
                'B' | 'M' | 'S' => {
                    let index = "BMS".find(letter).unwrap_or(0);
                    let list = own[index].get_or_insert_default();
                    while let Some(place) = args.next_if(|it| !it.starts_with('-')) {
                        list.push(place.into());
                    }
                }
                _ => {
                    return Err((
                        1,
                        "bad usage\nTry 'whereis --help' for more information.".into(),
                    ));
                }
            }
        }
    }
    if names.is_empty() && !is_list {
        let text = "not enough arguments\nTry 'whereis --help' for more information.";
        return Err((1, text.into()));
    }
    let own_path = std::env::var_os("PATH").unwrap_or_default();
    let usual = [
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/bin",
        "/sbin",
        "/etc",
        "/usr/local/bin",
    ];
    let programs = usual
        .iter()
        .map(PathBuf::from)
        .chain(std::env::split_paths(&own_path));
    let below = |place: &str| {
        let entries = fs::read_dir(place).into_iter().flatten().flatten();
        let mut found: Vec<PathBuf> = entries
            .map(|it| it.path())
            .filter(|it| it.is_dir())
            .collect();
        found.sort();
        found
    };
    let manuals = below("/usr/share/man")
        .into_iter()
        .chain(["/usr/share/doc/ristux".into()]);
    let defaults: [Vec<PathBuf>; 3] = [programs.collect(), manuals.collect(), below("/usr/src")];
    let mut lists = Vec::new();
    for (own, usual) in own.into_iter().zip(defaults) {
        let mut seen = HashSet::new();
        let list = own.unwrap_or(usual).into_iter();
        // `/bin` and `/usr/bin` can be the same.
        let list = list.filter(|it| {
            fs::metadata(it)
                .is_ok_and(|data| data.is_dir() && seen.insert((data.dev(), data.ino())))
        });
        lists.push(list.collect::<Vec<_>>());
    }
    if is_list {
        for ((_, name), list) in KINDS.iter().zip(&lists) {
            for place in list {
                println!("{name}: {}", place.display());
            }
        }
    }
    let is_every = wanted == [false; 3];
    for name in names {
        // Only the last part counts, without its ending.
        let base = name.rsplit('/').next().unwrap_or_default();
        let base = if is_pattern {
            base
        } else {
            base.split('.').next().unwrap_or(base)
        };
        let mut line = Vec::new();
        let mut is_usual = true;
        for (list, _) in lists
            .iter()
            .zip(&wanted)
            .filter(|(_, wanted)| is_every || **wanted)
        {
            let before = line.len();
            for place in list {
                let entries = fs::read_dir(place).into_iter().flatten().flatten();
                let names = entries.filter_map(|it| it.file_name().into_string().ok());
                let mut fitting: Vec<String> = names
                    .filter(|file| fits_name(file, base, is_pattern) && !place.join(file).is_dir())
                    .collect();
                fitting.sort();
                line.extend(
                    fitting
                        .iter()
                        .map(|file| place.join(file).display().to_string()),
                );
            }
            is_usual &= line.len() == before + 1;
        }
        if is_unusual && is_usual {
            continue;
        }
        let mut seen = HashSet::new();
        line.retain(|it| seen.insert(it.clone()));
        let start = if line.is_empty() {
            format!("{base}:")
        } else {
            format!("{base}: ")
        };
        println!("{start}{}", line.join(" "));
    }
    Ok(0)
}

const NAMEI_HELP: &str = "\
Usage: namei [OPTION]... PATH...
Show each part of a path, and where links on the way lead.

  -x, --mountpoints  a directory where a volume begins has a D
  -m, --modes        show the mode of each part
  -o, --owners       show the owner and the group of each part
  -l, --long         the same as -m -o -v
  -n, --nosymlinks   do not follow links
  -v, --vertical     put modes and owners into columns
";

const NAMEI: Known = Known {
    short: "xmolnvhV",
    long: &[
        ("mountpoints", 'x'),
        ("modes", 'm'),
        ("owners", 'o'),
        ("long", 'l'),
        ("nosymlinks", 'n'),
        ("vertical", 'v'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// More of them on the way must be a circle.
const MOST_LINKS: usize = 20;

struct Part {
    level: usize,
    name: String,
    data: Option<fs::Metadata>,
    target: Option<PathBuf>,
    is_mount: bool,
    error: Option<String>,
}

/// Adds the parts of a path, and those of the links in it. Returns where it leads, if it does.
fn follow(
    base: &Path,
    place: &Path,
    level: usize,
    links: &mut usize,
    is_followed: bool,
    parts: &mut Vec<Part>,
) -> Option<PathBuf> {
    let mut current = base.to_owned();
    // The parts of a `Path` would not have those that are only a dot.
    let text = place.as_os_str().as_bytes();
    let root = text.starts_with(b"/").then_some(&b"/"[..]);
    let names = text.split(|it| *it == b'/').filter(|it| !it.is_empty());
    for part in root.into_iter().chain(names) {
        let name = String::from_utf8_lossy(part).into_owned();
        let next = match part {
            b"/" => PathBuf::from("/"),
            _ => current.join(OsStr::from_bytes(part)),
        };
        let data = fs::symlink_metadata(&next);
        let mut entry = Part {
            level,
            name,
            data: None,
            target: None,
            is_mount: false,
            error: None,
        };
        let data = match data {
            Ok(data) => data,
            Err(err) => {
                entry.error = Some(describe(&err));
                parts.push(entry);
                return None;
            }
        };
        let above = fs::metadata(next.join("..")).map(|it| (it.dev(), it.ino()));
        entry.is_mount = data.is_dir()
            && above.is_ok_and(|above| above.0 != data.dev() || above == (data.dev(), data.ino()));
        entry.target = fs::read_link(&next).ok();
        let target = entry.target.clone();
        entry.data = Some(data);
        parts.push(entry);
        current = match target {
            Some(target) if is_followed => {
                *links += 1;
                if *links > MOST_LINKS {
                    return None;
                }
                follow(&current, &target, level + 1, links, true, parts)?
            }
            _ => next,
        };
    }
    Some(current)
}

fn kind_letter(mode: u32) -> char {
    match mode & 0o170_000 {
        0o040_000 => 'd',
        0o120_000 => 'l',
        0o060_000 => 'b',
        0o020_000 => 'c',
        0o010_000 => 'p',
        0o140_000 => 's',
        _ => '-',
    }
}

pub fn namei() -> Outcome {
    let Some(found) = options(&NAMEI, "namei", NAMEI_HELP)? else {
        return Ok(0);
    };
    if found.rest.is_empty() {
        let text = "pathname argument is missing\nTry 'namei --help' for more information.";
        return Err((1, text.into()));
    }
    let has = |letter| found.has(letter) || (found.has('l') && letter != 'x' && letter != 'n');
    let (users, groups) = (Names::users(), Names::groups());
    let mut status = 0;
    for place in &found.rest {
        let place = shown(place);
        let mut parts = Vec::new();
        let mut links = 0;
        let end = follow(
            Path::new(""),
            Path::new(&place),
            0,
            &mut links,
            !has('n'),
            &mut parts,
        );
        if end.is_none() {
            status = 1;
        }
        println!("f: {place}");
        let owner = |data: &fs::Metadata| (users.name(data.uid()), groups.name(data.gid()));
        let widths = parts.iter().filter_map(|it| it.data.as_ref().map(owner));
        let widths = widths.fold((0, 0), |most, it| {
            (most.0.max(it.0.len()), most.1.max(it.1.len()))
        });
        for part in &parts {
            let indent = "  ".repeat(part.level);
            let mut line = String::new();
            if !has('v') {
                line.push_str(&indent);
            }
            let Some(data) = &part.data else {
                let mut width = 3 + part.level * 2;
                if has('m') {
                    width += 9;
                }
                if has('o') {
                    width += widths.0 + widths.1 + 2;
                }
                if !has('v') {
                    width += 1;
                }
                let line = " ".repeat(width);
                let error = part.error.as_deref().unwrap_or_default();
                println!("{line}{} - {error}", part.name);
                continue;
            };
            let mode = mode_text(data.mode());
            let is_marked = part.is_mount && has('x');
            let kind = if is_marked {
                'D'
            } else {
                kind_letter(data.mode())
            };
            if !has('v') {
                line.push(' ');
            }
            line.push(kind);
            if has('m') {
                line.push_str(&mode[1..]);
            }
            if has('o') {
                let (user, group) = owner(data);
                line.push_str(&format!(" {user:<0$} {group:<1$}", widths.0, widths.1));
            }
            if has('v') {
                line.push_str(&indent);
            }
            line.push(' ');
            line.push_str(&part.name);
            if let Some(target) = &part.target {
                line.push_str(&format!(" -> {}", target.display()));
            }
            println!("{line}");
        }
        if links > MOST_LINKS {
            eprintln!("namei: {place}: exceeded limit of symlinks");
        }
    }
    Ok(status)
}

const FALLOCATE_HELP: &str = "\
Usage: fallocate [OPTION]... FILE
Reserve space for a file, or give some back.

  -l, --length N      how many bytes, also with KiB, MiB, GiB, KB, and so on
  -o, --offset N      where it begins
  -p, --punch-hole    turn the range into a hole that takes no space
  -d, --dig-holes     turn all parts that are zero into holes
  -z, --zero-range    fill the range with zeros
  -n, --keep-size     the file does not get longer
  -x, --posix         the same as without options
  -v, --verbose       say what was done
";

const FALLOCATE: Known = Known {
    short: "l:o:pdznxvcihV",
    long: &[
        ("length=", 'l'),
        ("offset=", 'o'),
        ("punch-hole", 'p'),
        ("dig-holes", 'd'),
        ("zero-range", 'z'),
        ("keep-size", 'n'),
        ("posix", 'x'),
        ("verbose", 'v'),
        ("collapse-range", 'c'),
        ("insert-range", 'i'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

fn allocate(file: &File, mode: i32, offset: u64, len: u64) -> io::Result<()> {
    // SAFETY: Only passes numbers.
    match unsafe { libc::fallocate(file.as_raw_fd(), mode, offset as i64, len as i64) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Such as `12.3 MiB`, with as many digits as Linux shows.
fn human(bytes: u64) -> String {
    let mut unit = 0;
    let mut value = bytes as f64;
    while value >= 1024.0 && unit < 6 {
        value /= 1024.0;
        unit += 1;
    }
    let name = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"][unit];
    match (value * 10.0).round() % 10.0 == 0.0 {
        true => format!("{value:.0} {name}"),
        false => format!("{value:.1} {name}"),
    }
}

pub fn fallocate() -> Outcome {
    const KEEP_SIZE: i32 = 1;
    const PUNCH_HOLE: i32 = 2;
    const COLLAPSE: i32 = 8;
    const ZERO: i32 = 0x10;
    const INSERT: i32 = 0x20;

    let Some(found) = options(&FALLOCATE, "fallocate", FALLOCATE_HELP)? else {
        return Ok(0);
    };
    let place = match &found.rest[..] {
        [] => return Err((1, "no filename specified".into())),
        [place] => shown(place),
        _ => return Err((1, "unexpected number of arguments".into())),
    };
    let number = |letter, what| match found.value(letter) {
        Some(text) => size(&shown(text)).ok_or((1, format!("invalid {what} value specified"))),
        None => Ok(0),
    };
    let (len, offset) = (number('l', "length")?, number('o', "offset")?);
    let is_digging = found.has('d');
    if !is_digging && found.value('l').is_none() {
        return Err((1, "no length argument specified".into()));
    }
    if !is_digging && len == 0 {
        return Err((1, "invalid length value specified".into()));
    }
    let mut mode = if found.has('n') { KEEP_SIZE } else { 0 };
    for (letter, bits) in [
        ('p', PUNCH_HOLE | KEEP_SIZE),
        ('c', COLLAPSE),
        ('i', INSERT),
        ('z', ZERO),
    ] {
        if found.has(letter) {
            mode |= bits;
        }
    }
    let failed = |err: &io::Error| (1, format!("cannot open {place}: {}", describe(err)));
    let mut access = OpenOptions::new();
    // Only what adds something makes a file.
    access
        .read(true)
        .write(true)
        .create(mode & !KEEP_SIZE == 0 && !is_digging)
        .truncate(false);
    let file = access.open(&place).map_err(|err| failed(&err))?;
    let said = |bytes: u64, what: &str| {
        if found.has('v') {
            println!("{place}: {} ({bytes} bytes) {what}.", human(bytes));
        }
    };
    if is_digging {
        let data = file.metadata().map_err(|err| failed(&err))?;
        let block = data.blksize().max(512);
        let end = if len == 0 {
            data.len()
        } else {
            data.len().min(offset + len)
        };
        let mut position = offset.next_multiple_of(block);
        let mut bytes = vec![0; block as usize];
        let (mut hole, mut freed) = (None, 0);
        while position < end {
            let part = &mut bytes[..(end - position).min(block) as usize];
            let is_empty =
                file.read_exact_at(part, position).is_ok() && part.iter().all(|it| *it == 0);
            if is_empty {
                hole.get_or_insert(position);
            }
            let next = position + block;
            if let Some(start) = hole.filter(|_| !is_empty || next >= end) {
                let stop = if is_empty { next.min(end) } else { position };
                allocate(&file, PUNCH_HOLE | KEEP_SIZE, start, stop - start)
                    .map_err(|err| (1, format!("fallocate failed: {}", describe(&err))))?;
                freed += stop - start;
                hole = None;
            }
            position = next;
        }
        said(freed, "converted to sparse holes");
        return Ok(0);
    }
    if let Err(err) = allocate(&file, mode, offset, len) {
        let text = "fallocate failed";
        return Err((1, format!("{text}: {}", describe(&err))));
    }
    said(
        len,
        match mode & !KEEP_SIZE {
            PUNCH_HOLE => "hole created",
            COLLAPSE => "removed",
            INSERT => "inserted",
            ZERO => "zeroed",
            _ => "allocated",
        },
    );
    Ok(0)
}

const RUN_PARTS_HELP: &str = "\
Usage: run-parts [OPTION]... DIRECTORY...
Run all programs in a directory, in the order of their names.

  -a, --arg ARGUMENT   give each of them ARGUMENT
      --test           only show which would run
      --list           show all files that fit
      --reverse        the other way around
      --exit-on-error  end when one fails
      --lsbsysinit     only names as for the start of the system
      --regex PATTERN  only names that fit PATTERN
      --report         show the name of those that say something
      --new-session    each of them gets a session of its own
  -u, --umask MASK     the usual rights of new files (022)
  -v, --verbose        show their names
";

const RUN_PARTS: Known = Known {
    short: "a:u:vdhV",
    long: &[
        ("arg=", 'a'),
        ("umask=", 'u'),
        ("verbose", 'v'),
        ("debug", 'd'),
        ("test", 't'),
        ("list", 'l'),
        ("reverse", 'r'),
        ("exit-on-error", 'e'),
        ("lsbsysinit", 's'),
        ("regex=", 'x'),
        ("report", 'p'),
        ("new-session", 'n'),
        ("stdin", 'i'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn run_parts() -> Outcome {
    let Some(found) = options(&RUN_PARTS, "run-parts", RUN_PARTS_HELP)? else {
        return Ok(0);
    };
    if found.rest.is_empty() {
        return Err((
            1,
            "missing operand\nTry `run-parts --help' for more information.".into(),
        ));
    }
    let mask = match found.value('u') {
        Some(text) => {
            u32::from_str_radix(&shown(text), 8).map_err(|_| (1, format!("bad umask value")))?
        }
        None => 0o022,
    };
    let pattern = match found.value('x') {
        Some(text) => {
            let options = Options {
                syntax: Syntax::Extended,
                ..Options::default()
            };
            let pattern = Regex::new(text, options);
            Some(
                pattern
                    .map_err(|err| (1, format!("failed to compile regular expression: {err}")))?,
            )
        }
        None => None,
    };
    let is_plain = |letter: u8| letter.is_ascii_alphanumeric() || b"_-".contains(&letter);
    let fits = |name: &str| match &pattern {
        Some(pattern) => pattern.is_match(name.as_bytes()),
        // Names of packages can have a domain with points.
        None if found.has('s') => {
            let is_low = |it: u8| it.is_ascii_lowercase() || it.is_ascii_digit();
            let has_domain = name.rsplit_once('-').is_some_and(|(start, end)| {
                let start = start.strip_prefix('_').unwrap_or(start);
                let mut parts = start.split('-');
                let is_right = |it: u8| is_low(it) || b"_.".contains(&it);
                parts.all(|it| !it.is_empty() && it.bytes().all(is_right))
                    && end.bytes().all(is_low)
            });
            has_domain || name.bytes().all(is_plain)
        }
        None => name.bytes().all(is_plain),
    };
    let args = found.options.iter().filter(|it| it.0 == 'a');
    let args: Vec<String> = args
        .filter_map(|it| Some(shown(it.1.as_deref()?)))
        .collect();
    // SAFETY: Always works.
    unsafe { libc::umask(mask as libc::mode_t) };
    let mut status = 0;
    for directory in &found.rest {
        let directory = path(directory);
        // One that is not there is no mistake, as on Debian.
        let entries = fs::read_dir(&directory).into_iter().flatten();
        let names = entries
            .flatten()
            .filter_map(|it| it.file_name().into_string().ok());
        let mut names: Vec<String> = names.filter(|name| fits(name)).collect();
        names.sort();
        if found.has('r') {
            names.reverse();
        }
        for name in names {
            let program = directory.join(&name);
            let is_program = fs::metadata(&program)
                .is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0);
            let shown = program.display();
            if found.has('l') {
                if program.is_file() {
                    println!("{shown}");
                }
                continue;
            }
            if !is_program {
                continue;
            }
            if found.has('t') {
                println!("{shown}");
                continue;
            }
            if found.has('v') {
                let words = args.iter().map(|it| format!(" {it}"));
                eprintln!("run-parts: executing {shown}{}", words.collect::<String>());
            }
            let mut command = Command::new(&program);
            command.args(&args);
            if found.has('n') {
                use std::os::unix::process::CommandExt;
                // SAFETY: The call may be used there.
                unsafe {
                    command.pre_exec(|| {
                        libc::setsid();
                        Ok(())
                    });
                }
            }
            let result = if found.has('p') {
                command.output().map(|output| {
                    if !output.stdout.is_empty() || !output.stderr.is_empty() {
                        println!("{shown}:");
                        let _ = io::Write::write_all(&mut io::stdout(), &output.stdout);
                        let _ = io::Write::write_all(&mut io::stderr(), &output.stderr);
                    }
                    output.status
                })
            } else {
                command.status()
            };
            status = match &result {
                Ok(result) if result.success() => status,
                Ok(result) => result.code().unwrap_or(1) as u8,
                Err(_) => 1,
            };
            let message = match result {
                Ok(result) if result.success() => continue,
                Ok(result) => match (result.code(), result.signal()) {
                    (Some(code), _) => format!("{shown} exited with return code {code}"),
                    (_, signal) => {
                        format!(
                            "{shown} exited because of uncaught signal {}",
                            signal.unwrap_or(0)
                        )
                    }
                },
                Err(err) => format!("failed to exec {shown}: {}", describe(&err)),
            };
            eprintln!("run-parts: {message}");
            if found.has('e') {
                return Ok(status);
            }
        }
    }
    Ok(status)
}

const BLOCKDEV_HELP: &str = "\
Usage: blockdev [-v|-q] COMMAND... DEVICE...
       blockdev --report [DEVICE]...
Ask the kernel about a disk or partition, or change a setting.

  -q                only show errors
  -v                say what the numbers mean
      --report      show a table

      --getsz       size in sectors of 512 bytes
      --getsize64   size in bytes
      --getss       size of a logical sector
      --getpbsz     size of a physical sector
      --getiomin    the smallest access
      --getioopt    the best size of an access
      --getbsz      size of a block
      --getra       how many sectors are read ahead
      --getro       whether it cannot be written
      --setro       forbid writing
      --setrw       allow writing
      --flushbufs   write everything to the disk
      --rereadpt    read the table of partitions again
";

pub fn blockdev() -> Outcome {
    const BLKROSET: u64 = 0x125d;
    const BLKRRPART: u64 = 0x125f;

    let args: Vec<String> = ristux_programs::args::all()
        .iter()
        .map(|it| shown(it))
        .collect();
    let tried = "\nTry 'blockdev --help' for more information.";
    let is_device = |arg: &&String| !arg.starts_with('-');
    let devices: Vec<&String> = args.iter().filter(is_device).collect();
    let commands: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|it| it.starts_with('-'))
        .collect();
    if commands.iter().any(|it| ["-h", "--help"].contains(it)) {
        print!("{BLOCKDEV_HELP}");
        return Ok(0);
    }
    if commands.iter().any(|it| ["-V", "--version"].contains(it)) {
        println!("blockdev (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let all = disks::all().unwrap_or_default();
    if commands.contains(&"--report") {
        println!("RO    RA   SSZ   BSZ        StartSec            Size   Device");
        for device in &all {
            let place = device.path();
            if !devices.is_empty() && !devices.iter().any(|it| **it == place) {
                continue;
            }
            // A partition begins where the table of its disk says.
            let number = device.partition();
            let disk = device
                .parent
                .as_ref()
                .and_then(|it| File::open(format!("/dev/{it}")).ok());
            let table = disk.and_then(|it| disks::table(&it));
            let entry =
                table.and_then(|it| it.entries.into_iter().find(|it| Some(it.number) == number));
            println!(
                "{} {:5} {:5} {:5} {:15} {:15}   {place}",
                if device.is_read_only { "ro" } else { "rw" },
                256,
                512,
                4096,
                entry.map_or(0, |it| it.start),
                device.sectors * 512
            );
        }
        return Ok(0);
    }
    let wanted: Vec<&str> = commands
        .iter()
        .copied()
        .filter(|it| !["-v", "-q"].contains(it))
        .collect();
    if wanted.is_empty() {
        return Err((1, format!("not enough arguments{tried}")));
    }
    const KNOWN: [(&str, &str); 16] = [
        ("--getsz", "get size in 512-byte sectors"),
        (
            "--getsize",
            "get 32-bit sector count (deprecated, use --getsz)",
        ),
        ("--getsize64", "get size in bytes"),
        ("--getss", "get logical block (sector) size"),
        ("--getpbsz", "get physical block (sector) size"),
        ("--getiomin", "get minimum I/O size"),
        ("--getioopt", "get optimal I/O size"),
        ("--getbsz", "get blocksize"),
        ("--getra", "get readahead"),
        ("--getfra", "get filesystem readahead"),
        ("--getalignoff", "get alignment offset in bytes"),
        ("--getro", "get read-only"),
        ("--setro", "set read-only"),
        ("--setrw", "set read-write"),
        ("--flushbufs", "flush buffers"),
        ("--rereadpt", "reread partition table"),
    ];
    if let Some(name) = wanted
        .iter()
        .find(|name| !KNOWN.iter().any(|it| it.0 == **name))
    {
        return Err((1, format!("Unknown command: {name}{tried}")));
    }
    if devices.is_empty() {
        return Err((1, format!("no device specified{tried}")));
    }
    for place in devices {
        let cannot = |err: &io::Error| (1, format!("cannot open {place}: {}", describe(err)));
        let file = File::open(place).map_err(|err| cannot(&err))?;
        let data = file.metadata().map_err(|err| cannot(&err))?;
        let known = all.iter().find(|it| {
            (
                libc::major(data.rdev() as _) as u32,
                libc::minor(data.rdev() as _) as u32,
            ) == it.number
        });
        let device = known.filter(|_| data.file_type().is_block_device());
        let sectors = match device {
            Some(device) => Some(device.sectors),
            None => data.is_file().then(|| data.len() / 512),
        };
        for name in &wanted {
            let failed = |code: i32| {
                let err = io::Error::from_raw_os_error(code);
                (
                    1,
                    format!(
                        "ioctl error on {}: {}",
                        name.trim_start_matches('-'),
                        describe(&err)
                    ),
                )
            };
            // A file has only a size.
            if let Some(sectors) = sectors.filter(|_| device.is_none())
                && name.starts_with("--getsz") | name.starts_with("--getsize")
            {
                println!(
                    "{}",
                    if *name == "--getsize64" {
                        data.len()
                    } else {
                        sectors
                    }
                );
                continue;
            }
            let device = device.ok_or_else(|| failed(libc::ENOTTY))?;
            let set = |request: u64, value: i32| {
                // SAFETY: The kernel only reads the number.
                match unsafe { libc::ioctl(file.as_raw_fd(), request as _, &raw const value) } {
                    0 => Ok(None),
                    _ => Err(failed(
                        io::Error::last_os_error().raw_os_error().unwrap_or(0),
                    )),
                }
            };
            let value = match *name {
                "--getsz" | "--getsize" => Some(device.sectors),
                "--getsize64" => Some(device.sectors * 512),
                "--getss" | "--getpbsz" | "--getiomin" => Some(512),
                "--getbsz" => Some(4096),
                "--getra" | "--getfra" => Some(256),
                "--getioopt" | "--getalignoff" => Some(0),
                "--getro" => Some(device.is_read_only.into()),
                "--setro" => set(BLKROSET, 1)?,
                "--setrw" => set(BLKROSET, 0)?,
                "--rereadpt" => set(BLKRRPART, 0)?,
                _ => {
                    file.sync_all()
                        .map_err(|err| failed(err.raw_os_error().unwrap_or(0)))?;
                    None
                }
            };
            let is_verbose = commands.contains(&"-v");
            let text = KNOWN.iter().find(|it| it.0 == *name).map_or("", |it| it.1);
            match value {
                Some(value) if is_verbose => println!("{text}: {value}"),
                Some(value) => println!("{value}"),
                None if is_verbose => println!("{text} succeeded."),
                None => {}
            }
        }
    }
    Ok(0)
}
