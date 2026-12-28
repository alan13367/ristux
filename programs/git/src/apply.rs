//! `git apply`: does to files what a patch says, or nothing at all when a part does not fit.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
};

use crate::{
    changes::{LINK, MODULE},
    files::check_name,
    index::{Entry, Index, directories},
    merge::{Favor, join_text},
    names::quote,
    patch::{lines_of, total_line},
    repository::Git,
    spaces::{Rule, is_blank},
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

const KNOWN: Known = Known {
    usage: "git apply [<options>] [<patch>...]

    --exclude <path>      don't apply changes matching the given path
    --include <path>      apply changes matching the given path
    -p <num>              remove <num> leading slashes from traditional diff paths
    --no-add              ignore additions made by the patch
    --add                 opposite of --no-add
    --[no-]stat           instead of applying the patch, output diffstat for the input
    --[no-]numstat        show number of added and deleted lines in decimal notation
    --[no-]summary        instead of applying the patch, output a summary for the input
    --[no-]check          instead of applying the patch, see if the patch is applicable
    --[no-]index          make sure the patch is applicable to the current index
    -N, --[no-]intent-to-add
                          mark new files with `git add --intent-to-add`
    --[no-]cached         apply a patch without touching the working tree
    --[no-]unsafe-paths   accept a patch that touches outside the working area
    --[no-]apply          also apply the patch (use with --stat/--summary/--check)
    -3, --[no-]3way       attempt three-way merge, fall back on normal patch if that fails
    --ours                for conflicts, use our version
    --theirs              for conflicts, use their version
    --union               for conflicts, use a union version
    --[no-]build-fake-ancestor <file>
                          build a temporary index based on embedded index information
    -z                    paths are separated with NUL character
    -C <n>                ensure at least <n> lines of context match
    --whitespace <action> detect new or modified lines that have whitespace errors
    --ignore-space-change ignore changes in whitespace when finding context
    --ignore-whitespace   ignore changes in whitespace when finding context
    -R, --[no-]reverse    apply the patch in reverse
    --[no-]unidiff-zero   don't expect at least one line of context
    --[no-]reject         leave the rejected hunks in corresponding *.rej files
    --[no-]allow-overlap  allow overlapping hunks
    -v, --[no-]verbose    be more verbose
    -q, --[no-]quiet      be more quiet
    --[no-]inaccurate-eof tolerate incorrectly detected missing new-line at the end of file
    --[no-]recount        do not trust the line counts in the hunk headers
    --[no-]directory <root>
                          prepend <root> to all filenames
    --[no-]allow-empty    don't return error for empty patches
",
    options: "/exclude= /include= p= /add /stat /numstat /summary /check /index N/intent-to-add \
              /cached /unsafe-paths /apply 3/3way /ours /theirs /union /build-fake-ancestor= z \
              C= /whitespace= /ignore-space-change /ignore-whitespace R/reverse /unidiff-zero \
              /reject /allow-overlap v/verbose q/quiet /inaccurate-eof /recount /directory= \
              /allow-empty /binary",
    style: Style::Usual,
};

/// What happens with wrong space in new lines.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum OnSpace {
    Nothing,
    #[default]
    Warn,
    Fix,
    Error,
    ErrorAll,
}

/// How a patch is applied.
#[derive(Clone, Debug, Default)]
pub struct Way {
    /// How many directories are cut off from the names. `None` finds it out.
    pub strip: Option<usize>,
    pub directory: BString,
    pub with_index: bool,
    pub only_index: bool,
    pub is_reversed: bool,
    pub merges: bool,
    pub favor: Favor,
    pub rejects: bool,
    pub adds_later: bool,
    pub without_adding: bool,
    pub least_context: Option<usize>,
    pub on_space: OnSpace,
    pub ignores_space: bool,
    pub needs_no_context: bool,
    pub recounts: bool,
    pub is_verbose: bool,
    pub is_quiet: bool,
    pub overlaps: bool,
    /// Whether a text without any patch is fine.
    pub accepts_nothing: bool,
    /// Nothing is written.
    pub only_checks: bool,
    /// Not even that is found out, whether it fits.
    pub only_reads: bool,
    /// Patterns for names, and whether files with such a name are wanted.
    pub limits: Vec<(String, bool)>,
    /// Files outside of this directory are left alone.
    pub prefix: BString,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Both,
    Old,
    New,
}

#[derive(Clone, Debug)]
struct Line {
    kind: Kind,
    /// With the end of the line, if it has one.
    text: Vec<u8>,
    /// Where it is in the patch.
    at: usize,
}

#[derive(Clone, Debug)]
struct Hunk {
    old: (usize, usize),
    new: (usize, usize),
    lines: Vec<Line>,
    /// As it is in the patch.
    raw: Vec<u8>,
}

#[derive(Clone, Debug)]
enum Binary {
    Whole(Vec<u8>),
    Delta(Vec<u8>),
}

/// The changes of one file.
#[derive(Clone, Debug, Default)]
struct Patch {
    old_name: Option<BString>,
    new_name: Option<BString>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    is_new: Option<bool>,
    is_gone: Option<bool>,
    is_rename: bool,
    is_copy: bool,
    alike: Option<u32>,
    old_id: String,
    new_id: String,
    hunks: Vec<Hunk>,
    is_binary: bool,
    binary: Vec<Binary>,
}

/// What comes out for a file.
struct Done {
    content: Option<Vec<u8>>,
    mode: u32,
    failed: Vec<usize>,
    /// The versions of a file with a conflict.
    stages: Option<[Option<ObjectId>; 3]>,
}

/// Ends everything, as the patch cannot be read.
fn complain<T>(what: impl Into<String>) -> Result<T> {
    Err(Stop::Error(what.into(), 128))
}

/// Says that one file cannot be changed.
fn refuse<T>(what: impl Into<String>) -> Result<T> {
    Err(Stop::Error(what.into(), 1))
}

/// Keeps count of wrong space.
struct Spaces<'a> {
    rule: Rule,
    way: &'a Way,
    source: Cell<&'a str>,
    errors: Cell<usize>,
    fixed: Cell<usize>,
}

impl Spaces<'_> {
    fn record(&self, line: usize, what: &str, text: &[u8]) {
        self.errors.set(self.errors.get() + 1);
        let shows_all = self.way.on_space == OnSpace::ErrorAll;
        if !self.way.is_quiet && (shows_all || self.errors.get() <= MOST_SHOWN) {
            eprintln!("{}:{line}: {what}.", self.source.get());
            eprintln!("{}", bare(text).as_bstr());
        }
    }
}

/// So many lines with wrong space are shown.
const MOST_SHOWN: usize = 5;

struct Reader<'a, 'b> {
    way: &'a Way,
    spaces: &'a Spaces<'b>,
    lines: Vec<&'a [u8]>,
    at: usize,
    strip: Option<usize>,
    /// Lines that Git forgets to count.
    uncounted: usize,
    checks_space: bool,
}

/// Removes directories from the start of a name.
fn stripped(name: &[u8], count: usize) -> Option<BString> {
    let mut rest = name;
    for _ in 0..count {
        let at = rest.find_byte(b'/')?;
        rest = rest[at..].trim_start_with(|sign| sign == '/');
    }
    (!rest.is_empty()).then(|| rest.into())
}

fn bare(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

/// Two numbers such as `12,3`, of which the second one can be left out.
fn range(text: &[u8]) -> Option<(usize, usize)> {
    let text = text.to_str().ok()?;
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

/// The places of a hunk, from `@@ -1,2 +3,4 @@`.
fn places(line: &[u8]) -> Option<((usize, usize), (usize, usize))> {
    let rest = line.strip_prefix(b"@@ -")?;
    let (inner, _) = rest.split_once_str(" @@")?;
    let (old, new) = inner.split_once_str(" +")?;
    Some((range(old)?, range(new)?))
}

impl Reader<'_, '_> {
    /// The number of the current line.
    fn number(&self) -> usize {
        self.at + 1 - self.uncounted
    }

    /// Compares a name with the one that was read before, if there was one.
    fn agree(
        &self,
        known: &mut Option<BString>,
        text: &[u8],
        is_none: bool,
        side: &str,
        line: usize,
    ) -> Result {
        let is_nothing = text.starts_with(b"/dev/null");
        let bad =
            |what: String| complain(format!("git apply: bad git-diff - {what} on line {}", line));
        if is_none {
            return match is_nothing {
                true => Ok(()),
                false => bad("expected /dev/null".into()),
            };
        }
        let name = self.name(text, self.way.strip.unwrap_or(1));
        match known {
            Some(known) if name.as_ref() != Some(known) => {
                bad(format!("inconsistent {side} filename"))
            }
            Some(_) => Ok(()),
            None => {
                *known = name;
                Ok(())
            }
        }
    }

    fn line(&self) -> Option<&[u8]> {
        self.lines.get(self.at).copied()
    }

    /// The name in a line, which can be in quotes or have a time after it.
    fn name(&self, text: &[u8], strip: usize) -> Option<BString> {
        let text = bare(text);
        let name = match ristux_programs::format::unquote_name(text) {
            Some((name, _)) => name,
            None => {
                let end = text.find_byte(b'\t').unwrap_or(text.len());
                text[..end].to_vec()
            }
        };
        let name = stripped(&name, strip)?;
        Some(self.in_directory(name))
    }

    fn in_directory(&self, name: BString) -> BString {
        let mut whole = self.way.directory.clone();
        if !whole.is_empty() && !whole.ends_with(b"/") {
            whole.push(b'/');
        }
        whole.extend_from_slice(&name);
        whole
    }

    /// The name from `diff --git a/x b/x`, when it is the same on both sides.
    fn git_name(&self, line: &[u8], strip: usize) -> Option<BString> {
        let rest = bare(line.strip_prefix(b"diff --git ")?);
        if rest.starts_with(b"\"") || rest.ends_with(b"\"") {
            let (one, other) = match ristux_programs::format::unquote_name(rest) {
                Some((one, len)) => (one, rest.get(len + 1..)?.to_vec()),
                None => {
                    let at = rest.find(" \"")?;
                    (rest[..at].to_vec(), rest[at + 1..].to_vec())
                }
            };
            let other = ristux_programs::format::unquote_name(&other).map_or(other, |name| name.0);
            let (one, other) = (stripped(&one, strip)?, stripped(&other, strip)?);
            return (one == other).then(|| self.in_directory(one));
        }
        // A name can have spaces, so the right place is where both halves are the same.
        rest.find_iter(" ").find_map(|at| {
            let one = stripped(&rest[..at], strip)?;
            let other = stripped(&rest[at + 1..], strip)?;
            (one == other).then(|| self.in_directory(one))
        })
    }

    /// The next patch, if there is one.
    fn next(&mut self) -> Result<Option<Patch>> {
        while let Some(line) = self.line() {
            if line.starts_with(b"diff --git ") {
                let first = self.at;
                if let Some(patch) = self.git_patch()? {
                    return Ok(Some(patch));
                }
                self.at = first + 1;
                continue;
            }
            let follows = |at: usize, start: &[u8]| {
                self.lines
                    .get(self.at + at)
                    .is_some_and(|line| line.starts_with(start))
            };
            if line.starts_with(b"--- ") && follows(1, b"+++ ") && follows(2, b"@@ -") {
                return self.plain_patch().map(Some);
            }
            if places(line).is_some() {
                return complain(format!(
                    "patch fragment without header at line {}: {}",
                    self.at + 1,
                    bare(line).as_bstr()
                ));
            }
            self.at += 1;
        }
        Ok(None)
    }

    fn git_patch(&mut self) -> Result<Option<Patch>> {
        let strip = self.way.strip.unwrap_or(1);
        let first = self.lines[self.at];
        let usual = self.git_name(first, strip);
        let mut patch = Patch::default();
        let start = self.at;
        self.at += 1;
        // Git names this line for all that is wrong in the head.
        let second = self.number();
        while let Some(line) = self.line() {
            let text = bare(line);
            let mode = |text: &[u8]| {
                let text = text.trim().to_str().unwrap_or_default();
                u32::from_str_radix(text, 8).ok()
            };
            let less = strip.saturating_sub(1);
            if let Some(rest) = text.strip_prefix(b"old mode ") {
                patch.old_mode = mode(rest);
            } else if let Some(rest) = text.strip_prefix(b"new mode ") {
                patch.new_mode = mode(rest);
            } else if let Some(rest) = text.strip_prefix(b"deleted file mode ") {
                patch.is_gone = Some(true);
                patch.old_mode = mode(rest);
                patch.old_name = usual.clone();
            } else if let Some(rest) = text.strip_prefix(b"new file mode ") {
                patch.is_new = Some(true);
                patch.new_mode = mode(rest);
                patch.new_name = usual.clone();
            } else if let Some(rest) = text.strip_prefix(b"copy from ") {
                patch.is_copy = true;
                patch.old_name = self.name(rest, less);
            } else if let Some(rest) = text.strip_prefix(b"copy to ") {
                patch.is_copy = true;
                patch.new_name = self.name(rest, less);
            } else if let Some(rest) = text
                .strip_prefix(b"rename from ")
                .or(text.strip_prefix(b"rename old "))
            {
                patch.is_rename = true;
                patch.old_name = self.name(rest, less);
            } else if let Some(rest) = text
                .strip_prefix(b"rename to ")
                .or(text.strip_prefix(b"rename new "))
            {
                patch.is_rename = true;
                patch.new_name = self.name(rest, less);
            } else if let Some(rest) = text.strip_prefix(b"similarity index ") {
                let number = rest.trim_end_with(|sign| sign == '%').to_str().ok();
                patch.alike = number.and_then(|number| number.parse().ok());
            } else if text.starts_with(b"dissimilarity index ") {
            } else if let Some(rest) = text.strip_prefix(b"index ") {
                let rest = rest.to_str_lossy();
                let (ids, own) = rest.split_once(' ').unwrap_or((&rest, ""));
                if let Some((old, new)) = ids.split_once("..") {
                    (patch.old_id, patch.new_id) = (old.into(), new.into());
                }
                if !own.is_empty() {
                    patch.old_mode = mode(own.as_bytes());
                }
            } else if let Some(rest) = text.strip_prefix(b"--- ") {
                if rest.starts_with(b"/dev/null") {
                    patch.is_new = Some(true);
                }
                let is_new = patch.is_new == Some(true);
                let mut name = patch.old_name.take().or(usual.clone()).filter(|_| !is_new);
                self.agree(&mut name, rest, is_new, "old", second)?;
                patch.old_name = name;
            } else if let Some(rest) = text.strip_prefix(b"+++ ") {
                if rest.starts_with(b"/dev/null") {
                    patch.is_gone = Some(true);
                }
                let is_gone = patch.is_gone == Some(true);
                let mut name = patch.new_name.take().or(usual.clone()).filter(|_| !is_gone);
                self.agree(&mut name, rest, is_gone, "new", second)?;
                patch.new_name = name;
                self.at += 1;
                break;
            } else {
                break;
            }
            self.at += 1;
        }
        let is_new = patch.is_new == Some(true);
        let is_gone = patch.is_gone == Some(true);
        if patch.old_name.is_none() && !is_new {
            patch.old_name.clone_from(&usual);
        }
        if patch.new_name.is_none() && !is_gone {
            patch.new_name.clone_from(&usual);
        }
        if is_new {
            patch.old_name = None;
        }
        if is_gone {
            patch.new_name = None;
        }
        let (is_new, is_gone) = (is_new || patch.is_copy, is_gone);
        if patch.old_name.is_none() && !is_new || patch.new_name.is_none() && !is_gone {
            let s = if strip == 1 { "" } else { "s" };
            return complain(format!(
                "git diff header lacks filename information when removing {strip} leading \
                 pathname component{s} (line {})",
                self.at + 1
            ));
        }
        patch.is_new = Some(is_new && !patch.is_copy);
        patch.is_gone = Some(is_gone);
        self.body(&mut patch)?;
        let is_moved = patch.is_rename || patch.is_copy || patch.old_mode != patch.new_mode;
        let is_empty = patch.hunks.is_empty() && !patch.is_binary;
        if is_empty && !is_moved && !is_new && !is_gone {
            // The head alone says nothing.
            return match self.at > start + 1 {
                true if self.line().is_none() => {
                    complain(format!("patch with only garbage at line {}", start + 1))
                }
                _ => Ok(None),
            };
        }
        Ok(Some(patch))
    }

    fn plain_patch(&mut self) -> Result<Patch> {
        let read = |line: &[u8]| {
            let text = bare(&line[4..]);
            let (name, time) = text.split_once_str("\t").unwrap_or((text, b""));
            // A file that is not there has no name, or a time long ago.
            let is_nothing = name == b"/dev/null"
                || time.starts_with(b"1970-01-01 00:00:00")
                || time.starts_with(b"1969-12-31") && time.contains_str(":00:00");
            (text.to_vec(), is_nothing)
        };
        let (old, no_old) = read(self.lines[self.at]);
        let (new, no_new) = read(self.lines[self.at + 1]);
        let strip = match self.strip {
            Some(strip) => strip,
            None => {
                // Without a slash there is nothing to cut off.
                let name = if no_new { &old } else { &new };
                let strip = usize::from(name.contains(&b'/'));
                self.strip = Some(strip);
                strip
            }
        };
        let mut patch = Patch {
            is_new: Some(no_old),
            is_gone: Some(no_new),
            ..Patch::default()
        };
        let mut names = (self.name(&old, strip), self.name(&new, strip));
        for name in [&mut names.0, &mut names.1].into_iter().flatten() {
            // These names are as seen from the current directory.
            let mut whole = self.way.prefix.clone();
            whole.extend_from_slice(name);
            *name = whole;
        }
        let line = self.at + 1;
        // Of two names, the shorter one belongs to the file, as with `a.orig` and `a`.
        let name = match (no_old, no_new, names.0, names.1) {
            (true, _, _, name) | (_, true, name, _) => name,
            (_, _, Some(old), Some(new)) if old.len() < new.len() => Some(old),
            (_, _, old, new) => new.or(old),
        };
        let Some(name) = name else {
            return complain(format!("unable to find filename in patch at line {line}"));
        };
        patch.old_name = (!no_old).then(|| name.clone());
        patch.new_name = (!no_new).then_some(name);
        self.at += 2;
        self.body(&mut patch)?;
        Ok(patch)
    }

    fn body(&mut self, patch: &mut Patch) -> Result {
        // Space does not matter in files that are left alone.
        let name = patch.new_name.clone().unwrap_or(patch.name());
        self.checks_space = self.way.on_space != OnSpace::Nothing && self.way.wants(&name);
        while let Some((old, new)) = self.line().and_then(places) {
            let hunk = self.hunk(old, new)?;
            patch.hunks.push(hunk);
        }
        if !patch.hunks.is_empty() {
            return Ok(());
        }
        let Some(line) = self.line() else {
            return Ok(());
        };
        if bare(line) == b"GIT binary patch" {
            patch.is_binary = true;
            self.at += 1;
            while let Some(part) = self.binary()? {
                patch.binary.push(part);
            }
            if patch.binary.is_empty() {
                return complain(format!("unrecognized binary patch at line {}", self.at));
            }
        } else if line.starts_with(b"Binary files ") && bare(line).ends_with(b" differ")
            || line.starts_with(b"Files ") && bare(line).ends_with(b" differ")
        {
            patch.is_binary = true;
            self.at += 1;
        }
        Ok(())
    }

    fn hunk(&mut self, old: (usize, usize), new: (usize, usize)) -> Result<Hunk> {
        let first = self.at;
        self.at += 1;
        let mut hunk = Hunk {
            old,
            new,
            lines: Vec::new(),
            raw: Vec::new(),
        };
        let (mut olds, mut news) = (0, 0);
        while olds < old.1 || news < new.1 || self.way.recounts {
            let Some(line) = self.line() else {
                if self.way.recounts {
                    break;
                }
                return complain(format!("corrupt patch at line {}", self.number() - 1));
            };
            let (kind, text) = match line.first() {
                Some(b' ') => (Kind::Both, &line[1..]),
                // Some programs cut the space off from empty lines.
                Some(b'\n') => (Kind::Both, line),
                Some(b'-') => (Kind::Old, &line[1..]),
                Some(b'+') => (Kind::New, &line[1..]),
                Some(b'\\') => {
                    self.without_end(&mut hunk);
                    // The same as below, when only the end of the hunk tells that it is over.
                    let goes_on = |line: &[u8]| matches!(line.first(), Some(b' ' | b'+' | b'-'));
                    if self.way.recounts && !self.line().is_some_and(goes_on) {
                        self.uncounted += 1;
                    }
                    continue;
                }
                _ if self.way.recounts => break,
                _ => return complain(format!("corrupt patch at line {}", self.number())),
            };
            let is_end = line.starts_with(b"-- \n") || line.starts_with(b"diff ");
            if self.way.recounts && is_end {
                break;
            }
            olds += usize::from(kind != Kind::New);
            news += usize::from(kind != Kind::Old);
            if !self.way.recounts && (olds > old.1 || news > new.1) {
                return complain(format!("corrupt patch at line {}", self.number()));
            }
            let is_added = kind
                == if self.way.is_reversed {
                    Kind::Old
                } else {
                    Kind::New
                };
            let text = text.to_vec();
            // Lines around a change are corrected as well.
            let is_corrected =
                kind == Kind::Both && self.way.on_space == OnSpace::Fix && !self.way.is_reversed;
            if (is_added || is_corrected)
                && self.checks_space
                && let Some(wrong) = self.spaces.rule.check(&text)
            {
                self.spaces.record(self.number(), &wrong, &text);
            }
            let at = self.number();
            hunk.lines.push(Line { kind, text, at });
            self.at += 1;
        }
        if self.line().is_some_and(|line| line.starts_with(b"\\")) {
            self.without_end(&mut hunk);
            self.uncounted += 1;
        }
        (hunk.old.1, hunk.new.1) = (olds, news);
        hunk.raw = self.lines[first..self.at].concat();
        Ok(hunk)
    }

    /// The line before `\ No newline at end of file` has no end.
    fn without_end(&mut self, hunk: &mut Hunk) {
        if let Some(line) = hunk.lines.last_mut()
            && line.text.ends_with(b"\n")
        {
            line.text.pop();
        }
        self.at += 1;
    }

    /// One of the two parts of a binary patch.
    fn binary(&mut self) -> Result<Option<Binary>> {
        let Some(line) = self.line() else {
            return Ok(None);
        };
        let text = bare(line).to_str_lossy().into_owned();
        let (is_delta, size) = match text.split_once(' ') {
            Some(("literal", size)) => (false, size),
            Some(("delta", size)) => (true, size),
            _ => return Ok(None),
        };
        let start = self.number();
        let corrupt = |number: usize, line: &[u8]| {
            complain(format!(
                "corrupt binary patch at line {number}: {}",
                bare(line).as_bstr()
            ))
        };
        let Ok(size) = size.parse::<usize>() else {
            return corrupt(start, line);
        };
        let mut packed = Vec::new();
        self.at += 1;
        while let Some(line) = self.line() {
            let digits = bare(line);
            let count = match digits.first() {
                None => break,
                Some(letter @ b'A'..=b'Z') => usize::from(letter - b'A') + 1,
                Some(letter @ b'a'..=b'z') => usize::from(letter - b'a') + 27,
                Some(_) => return corrupt(self.number(), line),
            };
            match from_85(&digits[1..]).filter(|bytes| bytes.len() >= count) {
                Some(bytes) => packed.extend_from_slice(&bytes[..count]),
                None => return corrupt(self.number(), line),
            }
            self.at += 1;
        }
        self.at += 1;
        let mut content = Vec::new();
        let unpacked = flate2::read::ZlibDecoder::new(&packed[..])
            .take((size as u64).saturating_add(1))
            .read_to_end(&mut content);
        if unpacked.is_err() || content.len() != size {
            return corrupt(start, text.as_bytes());
        }
        Ok(Some(match is_delta {
            true => Binary::Delta(content),
            false => Binary::Whole(content),
        }))
    }
}

/// Reads groups of five digits as four bytes each.
fn from_85(text: &[u8]) -> Option<Vec<u8>> {
    const DIGITS: &[u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    if !text.len().is_multiple_of(5) {
        return None;
    }
    let mut bytes = Vec::new();
    for group in text.chunks(5) {
        let mut number = 0u32;
        for digit in group {
            let digit = DIGITS.find_byte(*digit)? as u32;
            number = number.checked_mul(85)?.checked_add(digit)?;
        }
        bytes.extend_from_slice(&number.to_be_bytes());
    }
    Some(bytes)
}

/// Makes a text from another one and the steps of a delta, as packs have them.
fn undo_delta(base: &[u8], delta: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = delta.iter().copied();
    let mut size = || {
        let (mut size, mut shift) = (0usize, 0);
        loop {
            let byte = bytes.next()?;
            size |= usize::from(byte & 0x7f).checked_shl(shift)?;
            shift += 7;
            if byte & 0x80 == 0 {
                return Some(size);
            }
        }
    };
    let (from, to) = (size()?, size()?);
    if from != base.len() {
        return None;
    }
    let mut out = Vec::new();
    while let Some(step) = bytes.next() {
        if step & 0x80 == 0 {
            if step == 0 {
                return None;
            }
            for _ in 0..step {
                out.push(bytes.next()?);
            }
            continue;
        }
        let mut number = |bits: std::ops::Range<u8>| {
            let mut number = 0;
            for (place, bit) in bits.enumerate() {
                if step & (1 << bit) != 0 {
                    number |= usize::from(bytes.next()?) << (8 * place);
                }
            }
            Some(number)
        };
        let start = number(0..4)?;
        let len = match number(4..7)? {
            0 => 0x10000,
            len => len,
        };
        out.extend_from_slice(base.get(start..start.checked_add(len)?)?);
    }
    (out.len() == to).then_some(out)
}

/// Whether two lines are the same apart from how much space there is.
fn is_alike(one: &[u8], other: &[u8]) -> bool {
    let without_end =
        |line: &'_ [u8]| -> Vec<u8> { line.trim_end_with(|end| matches!(end, '\r' | '\n')).into() };
    let words = |line: &[u8]| -> Vec<Vec<u8>> {
        let line = without_end(line);
        let mut words: Vec<Vec<u8>> = vec![Vec::new()];
        let mut was_space = false;
        for byte in line {
            let is_space = byte.is_ascii_whitespace();
            if is_space && !was_space {
                words.push(Vec::new());
            } else if !is_space && let Some(word) = words.last_mut() {
                word.push(byte);
            }
            was_space = is_space;
        }
        words
    };
    words(one) == words(other)
}

/// A file that hunks are applied to. Lines that a hunk has made are not for the next ones.
struct Image {
    lines: Vec<(Vec<u8>, bool)>,
}

/// Lines that a hunk looks for. For each it is known whether it stays.
type Wanted = Vec<(Vec<u8>, bool)>;

impl Way {
    /// Whether a file is one of those that were asked for.
    fn wants(&self, name: &BString) -> bool {
        let options = ristux_programs::glob::Options::default();
        let fits =
            |pattern: &str| ristux_programs::glob::matches(pattern.as_bytes(), name, options);
        let limit = self.limits.iter().find(|limit| fits(&limit.0));
        let is_wanted = match limit {
            Some(limit) => limit.1,
            // With a list of files that are wanted, others are not.
            None => !self.limits.iter().any(|limit| limit.1),
        };
        is_wanted && name.starts_with(self.prefix.as_slice())
    }

    /// Whether the lines are at a place. Gives what they are called afterwards, as space can be
    /// different there.
    fn matches(
        &self,
        rule: Rule,
        image: &Image,
        wanted: &Wanted,
        at: usize,
        ends: (bool, bool),
    ) -> Option<Vec<Vec<u8>>> {
        let left = image.lines.len() - at;
        let is_short = wanted.len() > left;
        // Empty lines at the end may be missing when wrong space is corrected.
        let is_fixed = self.on_space == OnSpace::Fix;
        if is_short && !(is_fixed && rule.at_end_of_file)
            || ends.0 && at != 0
            || ends.1 && wanted.len() < left
        {
            return None;
        }
        let here = &image.lines[at..at + wanted.len().min(left)];
        if here.iter().any(|(_, is_done)| *is_done) {
            return None;
        }
        let all = |fits: &dyn Fn(&[u8], &[u8]) -> bool| {
            here.iter()
                .zip(wanted)
                .all(|(here, wanted)| fits(&here.0, &wanted.0))
        };
        if !is_short && all(&|here, wanted| here == wanted) {
            return Some(here.iter().map(|line| line.0.clone()).collect());
        }
        if self.ignores_space {
            let is_same = !is_short && all(&is_alike);
            return is_same.then(|| here.iter().map(|line| line.0.clone()).collect());
        }
        let rest = &wanted[here.len()..];
        if !is_fixed
            || !all(&|here, wanted| rule.fix(here) == rule.fix(wanted))
            || !rest.iter().all(|line| is_blank(&line.0))
        {
            return None;
        }
        Some(wanted.iter().map(|line| rule.fix(&line.0)).collect())
    }

    /// Looks for lines, first where they should be, and then farther and farther away.
    fn find(
        &self,
        rule: Rule,
        image: &Image,
        wanted: &Wanted,
        at: isize,
        ends: (bool, bool),
    ) -> Option<(usize, Vec<Vec<u8>>)> {
        let count = image.lines.len();
        let start = match ends {
            (true, _) => 0,
            (_, true) => count.checked_sub(wanted.len()).unwrap_or(count),
            _ => usize::try_from(at).unwrap_or(count).min(count),
        };
        let farther = (1..=count).flat_map(|far| [start.checked_add(far), start.checked_sub(far)]);
        let places = farther.flatten().filter(|at| *at <= count);
        std::iter::once(start).chain(places).find_map(|at| {
            let found = self.matches(rule, image, wanted, at, ends)?;
            Some((at, found))
        })
    }

    fn apply_hunk(&self, spaces: &Spaces, image: &mut Image, hunk: &Hunk, number: usize) -> bool {
        let rule = spaces.rule;
        let is_same = |line: &&Line| line.kind == Kind::Both;
        let context = (
            hunk.lines.iter().take_while(is_same).count(),
            hunk.lines.iter().rev().take_while(is_same).count(),
        );
        let (mut leading, mut trailing) = context;
        let (from, to, new_kind) = match self.is_reversed {
            true => (hunk.new.0, hunk.old.0, Kind::Old),
            false => (hunk.old.0, hunk.new.0, Kind::New),
        };
        let mut lines = &hunk.lines[..];
        let mut at = to.saturating_sub(1) as isize;
        let mut ends = (
            from == 0 || from == 1 && !self.needs_no_context,
            trailing == 0 && !self.needs_no_context,
        );
        let least = self.least_context.unwrap_or(usize::MAX);
        let wanted = |lines: &[Line]| -> Wanted {
            let lines = lines.iter().filter(|line| line.kind != new_kind);
            let line = |line: &Line| (line.text.clone(), line.kind == Kind::Both);
            lines.map(line).collect()
        };
        let found = loop {
            if let Some(found) = self.find(rule, image, &wanted(lines), at, ends) {
                break Some(found);
            }
            if leading <= least && trailing <= least {
                break None;
            }
            if ends != (false, false) {
                ends = (false, false);
                continue;
            }
            // Fewer lines around the change may fit.
            if leading >= trailing {
                lines = &lines[1..];
                at -= 1;
                leading -= 1;
            }
            if trailing > leading {
                lines = &lines[..lines.len() - 1];
                trailing -= 1;
            }
        };
        let Some((found, old)) = found else {
            if self.is_verbose {
                let text = wanted(&hunk.lines).into_iter().map(|line| line.0);
                let text = text.collect::<Vec<_>>().concat();
                eprintln!("error: while searching for:\n{}", text.as_bstr());
            }
            return false;
        };
        let count = old.len().min(image.lines.len() - found);
        let mut old = old.into_iter();
        let mut new: Vec<(Vec<u8>, bool)> = Vec::new();
        for line in lines {
            if line.kind != new_kind {
                let text = old.next().unwrap_or_default();
                if line.kind == Kind::Both {
                    new.push((text, !self.overlaps));
                }
                continue;
            }
            if self.without_adding {
                continue;
            }
            let mut text = line.text.clone();
            if self.on_space == OnSpace::Fix {
                text = rule.fix(&text);
                if text != line.text {
                    spaces.fixed.set(spaces.fixed.get() + 1);
                }
            }
            new.push((text, !self.overlaps));
        }
        // Empty lines that would be new at the end of the file.
        let (mut blank, mut first_blank) = (0, 0);
        for line in &hunk.lines {
            let is_empty = is_blank(&line.text);
            if line.kind == new_kind && !self.without_adding && is_empty {
                if blank == 0 {
                    first_blank = line.at;
                }
                blank += 1;
            } else if line.kind != Kind::Both || !is_empty {
                blank = 0;
            }
        }
        let is_last = found + count == image.lines.len();
        if blank > 0 && is_last && rule.at_end_of_file && self.on_space != OnSpace::Nothing {
            spaces.record(first_blank, "new blank line at EOF", b"+");
            if self.on_space == OnSpace::Fix {
                new.truncate(new.len().saturating_sub(blank));
            }
        }
        if self.is_verbose && found as isize != at {
            let far = found as isize - at;
            let far = if self.is_reversed { -far } else { far };
            let s = if far == 1 { "" } else { "s" };
            eprintln!(
                "Hunk #{number} succeeded at {} (offset {far} line{s}).",
                found + 1
            );
        }
        if (leading, trailing) != context && !self.is_quiet {
            eprintln!(
                "Context reduced to ({leading}/{trailing}) to apply fragment at {}",
                found + 1
            );
        }
        image.lines.splice(found..found + count, new);
        true
    }
}

/// What earlier patches in the same run made of a file.
type Earlier = HashMap<BString, Option<(Vec<u8>, u32)>>;

struct Applier<'a, 'b> {
    spaces: &'a Spaces<'b>,
    /// Files that some patch of the run removes or renames.
    leaving: HashSet<BString>,
    git: Option<&'a Git>,
    way: &'a Way,
    top: PathBuf,
    index: Option<Index>,
    earlier: Earlier,
}

/// The first and second side of a patch, turned around for `-R`.
fn turn(patch: &mut Patch) {
    std::mem::swap(&mut patch.old_name, &mut patch.new_name);
    std::mem::swap(&mut patch.old_mode, &mut patch.new_mode);
    std::mem::swap(&mut patch.old_id, &mut patch.new_id);
    std::mem::swap(&mut patch.is_new, &mut patch.is_gone);
    patch.binary.reverse();
    if patch.old_mode.is_none() && patch.is_new != Some(true) {
        // Without a change there is only one mode, and it stands at the old side.
        patch.old_mode = patch.new_mode.take();
    }
}

impl Patch {
    fn name(&self) -> BString {
        self.old_name
            .clone()
            .or(self.new_name.clone())
            .unwrap_or_default()
    }

    /// Whether the old name is gone afterwards.
    fn is_leaving(&self) -> bool {
        self.new_name.is_none() || self.is_rename
    }

    fn is_new(&self) -> bool {
        self.is_new == Some(true)
    }

    fn is_gone(&self) -> bool {
        self.is_gone == Some(true)
    }

    fn counts(&self, is_reversed: bool) -> (usize, usize) {
        let lines = self.hunks.iter().flat_map(|hunk| &hunk.lines);
        let (mut added, mut deleted) = (0, 0);
        for line in lines {
            match line.kind {
                Kind::New => added += 1,
                Kind::Old => deleted += 1,
                Kind::Both => {}
            }
        }
        if is_reversed {
            (deleted, added)
        } else {
            (added, deleted)
        }
    }
}

impl Applier<'_, '_> {
    fn complain(&self, what: &str) {
        if !self.way.is_quiet {
            eprintln!("error: {what}");
        }
    }

    fn report(&self, err: &Stop) {
        if !self.way.is_quiet {
            err.report();
        }
    }

    fn place(&self, name: &BStr) -> Result<PathBuf> {
        Ok(self.top.join(gix::path::from_bstr(name)?))
    }

    /// The file before the patch, and its mode, if it is of the right kind.
    fn before(&self, name: &BString, patch: &Patch) -> Result<(Vec<u8>, u32)> {
        let (content, mode) = self.source(name, patch)?;
        if let Some(wanted) = patch.old_mode {
            if wanted & 0o170000 != mode & 0o170000 {
                return refuse(format!("{name}: wrong type"));
            }
            if wanted != mode && !self.way.is_quiet {
                eprintln!("warning: {name} has type {mode:o}, expected {wanted:o}");
            }
        }
        Ok((content, mode))
    }

    fn source(&self, name: &BString, patch: &Patch) -> Result<(Vec<u8>, u32)> {
        // Renames and copies are made from the files as they were.
        if let Some(earlier) = self.earlier.get(name)
            && !patch.is_rename
            && !patch.is_copy
        {
            return match earlier {
                Some(found) => Ok(found.clone()),
                None => refuse(format!("{name}: has been deleted/renamed")),
            };
        }
        let mut found = None;
        if let (Some(index), Some(git)) = (&self.index, self.git)
            && (self.way.with_index || self.way.only_index)
        {
            let Some(entry) = index.get(name.as_bstr()) else {
                return refuse(format!("{name}: does not exist in index"));
            };
            if self.way.only_index {
                let content = match entry.mode {
                    MODULE => format!("Subproject commit {}\n", entry.id).into_bytes(),
                    _ => git.repo.find_object(entry.id)?.detach().data,
                };
                return Ok((content, entry.mode));
            }
            if !git.is_there(name.as_bstr()) {
                // One that is only in the index comes back.
                let entry = entry.clone();
                git.write_file(name.as_bstr(), entry.mode, entry.id)?;
            } else if git.is_changed(name.as_bstr(), entry, index)? {
                return refuse(format!("{name}: does not match index"));
            }
            found = Some(entry.mode);
        }
        let place = self.place(name.as_bstr())?;
        let facts = match fs::symlink_metadata(&place) {
            Ok(facts) => facts,
            Err(err) => {
                return refuse(format!("{name}: {}", ristux_programs::describe(&err)));
            }
        };
        let mode = match found {
            Some(mode) => mode,
            None if facts.is_symlink() => LINK,
            None if facts.is_dir() => MODULE,
            None if facts.permissions().mode() & 0o100 != 0 => 0o100755,
            None => 0o100644,
        };
        let content = match mode {
            LINK => gix::path::into_bstr(fs::read_link(&place)?)?.to_vec(),
            MODULE => match gix::open(&place)
                .ok()
                .and_then(|repo| repo.head_id().ok().map(|id| id.detach()))
            {
                Some(id) => format!("Subproject commit {id}\n").into_bytes(),
                None => return refuse(format!("{name}: wrong type")),
            },
            _ => {
                let content = fs::read(&place).about(format!("failed to read {name}"))?;
                match self.git {
                    Some(git) if self.is_in_tree() => git.file_to_git(name.as_bstr(), content)?,
                    _ => content,
                }
            }
        };
        Ok((content, mode))
    }

    fn is_in_tree(&self) -> bool {
        self.git.is_some_and(|git| git.repo.workdir().is_some())
    }

    /// Whether a new file may be made.
    fn check_free(&self, name: &BString, patch: &Patch) -> Result {
        let is_same = patch.old_name.as_ref() == Some(name);
        match self.earlier.get(name) {
            Some(None) => return Ok(()),
            _ if self.leaving.contains(name) => return Ok(()),
            Some(Some(_)) if !is_same => {
                return refuse(format!("{name}: already exists in working directory"));
            }
            _ if is_same => return Ok(()),
            _ => {}
        }
        if self.way.with_index || self.way.only_index {
            let is_there = |entry: &Entry| !entry.is_intent;
            let index = self.index.as_ref();
            if index
                .and_then(|index| index.get(name.as_bstr()))
                .is_some_and(is_there)
            {
                return refuse(format!("{name}: already exists in index"));
            }
        }
        if self.way.only_index {
            return Ok(());
        }
        match fs::symlink_metadata(self.place(name.as_bstr())?) {
            Ok(facts) if facts.is_dir() => Ok(()),
            Ok(_) => refuse(format!("{name}: already exists in working directory")),
            Err(_) => Ok(()),
        }
    }

    /// Refuses names outside the working tree, and those that go through a link.
    fn check_path(&self, name: &BString) -> Result {
        if check_name(name.as_bstr()).is_err() {
            return complain(format!("invalid path '{name}'"));
        }
        for above in directories(name.as_bstr()) {
            let in_run = self.earlier.get(above).cloned().flatten();
            let is_link = match in_run {
                Some((_, mode)) => mode == LINK,
                None if self.earlier.contains_key(above) => false,
                None if self.way.only_index => {
                    let index = self.index.as_ref();
                    let entry = index.and_then(|index| index.get(above));
                    entry.is_some_and(|entry| entry.mode == LINK)
                }
                None => self.place(above)?.is_symlink(),
            };
            if is_link {
                return refuse(format!("affected file '{name}' is beyond a symbolic link"));
            }
        }
        Ok(())
    }

    fn check(&mut self, patch: &Patch) -> Result<Done> {
        let name = patch.name();
        if self.way.is_verbose {
            let shown = shown_name(patch);
            eprintln!("Checking patch {shown}...");
        }
        for name in [&patch.old_name, &patch.new_name].into_iter().flatten() {
            self.check_path(name)?;
        }
        let (before, mode) = match &patch.old_name {
            Some(old) => self.before(old, patch)?,
            None => (Vec::new(), patch.new_mode.unwrap_or(0o100644)),
        };
        let mut is_there = false;
        if let Some(new) = &patch.new_name
            && (patch.is_new() || patch.is_rename || patch.is_copy)
        {
            match self.check_free(new, patch) {
                // Both sides may have made the same file.
                Err(_) if self.way.merges && patch.is_new() => is_there = true,
                other => other?,
            }
        }
        let new_mode = patch.new_mode.unwrap_or(mode);
        if !patch.is_new() && !patch.is_gone() && new_mode & 0o170000 != mode & 0o170000 {
            return refuse(format!(
                "new mode ({new_mode:o}) of {name} does not match old mode ({mode:o})"
            ));
        }
        let mut done = Done {
            content: None,
            mode: new_mode,
            failed: Vec::new(),
            stages: None,
        };
        let not_applied = || refuse(format!("{name}: patch does not apply"));
        let merged = match self.way.merges {
            true => self.merge(patch, is_there, &mut done)?,
            false => None,
        };
        let after = match merged {
            Some(content) => content,
            None => {
                if is_there {
                    return not_applied();
                }
                if self.way.merges && !self.way.is_quiet {
                    eprintln!("Falling back to direct application...");
                }
                match self.change(patch, &before, &mut done.failed) {
                    Ok(Some(content)) => content,
                    Ok(None) => return not_applied(),
                    Err(err) => {
                        self.report(&err);
                        return not_applied();
                    }
                }
            }
        };
        if patch.is_gone() {
            if !after.is_empty() {
                self.complain(&format!("removal patch leaves file contents"));
                return not_applied();
            }
        } else {
            done.content = Some(after);
        }
        if let Some(new) = &patch.new_name {
            let content = done.content.clone().unwrap_or_default();
            self.earlier.insert(new.clone(), Some((content, new_mode)));
        }
        if let Some(old) = patch.old_name.as_ref().filter(|_| patch.is_leaving()) {
            self.earlier.insert(old.clone(), None);
        }
        Ok(done)
    }

    /// The content after the patch, or nothing if a hunk does not fit. With `--reject`, the
    /// numbers of those are kept instead.
    fn change(
        &self,
        patch: &Patch,
        before: &[u8],
        failed: &mut Vec<usize>,
    ) -> Result<Option<Vec<u8>>> {
        let name = patch.name();
        if patch.is_binary {
            return self.change_binary(patch, before).map(Some);
        }
        let mut image = Image {
            lines: lines_of(before)
                .into_iter()
                .map(|line| (line.to_vec(), false))
                .collect(),
        };
        for (at, hunk) in patch.hunks.iter().enumerate() {
            if self.way.apply_hunk(self.spaces, &mut image, hunk, at + 1) {
                continue;
            }
            let line = if self.way.is_reversed {
                hunk.new.0
            } else {
                hunk.old.0
            };
            self.complain(&format!("patch failed: {name}:{line}"));
            if !self.way.rejects {
                return Ok(None);
            }
            failed.push(at);
        }
        let lines = image.lines.into_iter().map(|line| line.0);
        Ok(Some(lines.collect::<Vec<_>>().concat()))
    }

    fn change_binary(&self, patch: &Patch, before: &[u8]) -> Result<Vec<u8>> {
        let name = patch.name();
        let is_whole = |id: &str| ObjectId::from_hex(id.as_bytes()).ok();
        let (Some(old), Some(new)) = (is_whole(&patch.old_id), is_whole(&patch.new_id)) else {
            return refuse(format!(
                "cannot apply binary patch to '{name}' without full index line"
            ));
        };
        let id_of = |content: &[u8]| {
            gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, content)
                .or_else(|err| fatal(err.to_string()))
        };
        if patch.old_name.is_some() {
            let id = id_of(before)?;
            if id != old {
                return refuse(format!(
                    "the patch applies to '{name}' ({old}), which does not match the current \
                     contents."
                ));
            }
        } else if !before.is_empty() {
            return refuse(format!(
                "the patch applies to an empty '{name}' but it is not empty"
            ));
        }
        if new.is_null() {
            return Ok(Vec::new());
        }
        if let Some(git) = self.git
            && let Ok(object) = git.repo.find_object(new)
        {
            return Ok(object.detach().data);
        }
        let after = match patch.binary.first() {
            Some(Binary::Whole(content)) => Some(content.clone()),
            Some(Binary::Delta(delta)) => undo_delta(before, delta),
            None => {
                return refuse(format!(
                    "the necessary postimage {new} for '{name}' cannot be read"
                ));
            }
        };
        let Some(after) = after else {
            return refuse(format!("binary patch does not apply to '{name}'"));
        };
        if id_of(&after)? != new {
            return refuse(format!(
                "binary patch to '{name}' creates incorrect result (expecting {new}, got {})",
                id_of(&after)?
            ));
        }
        Ok(after)
    }

    /// Applies a patch to the file that it was made for, and brings the result together with
    /// the file as it is. Gives nothing when that is not possible.
    fn merge(&self, patch: &Patch, is_there: bool, done: &mut Done) -> Result<Option<Vec<u8>>> {
        let Some(git) = self.git else {
            return Ok(None);
        };
        let is_moved = patch.is_rename && patch.hunks.is_empty();
        if patch.is_gone() || patch.is_new() && !is_there || is_moved || patch.is_binary {
            return Ok(None);
        }
        let base = match patch.is_new() {
            true => Some(git.keep(gix::objs::Kind::Blob, b"")?),
            false => git.find(&patch.old_id).filter(|id| git.is_blob(*id)),
        };
        let Some(base) = base else {
            self.complain(&format!(
                "repository lacks the necessary blob to perform 3-way merge."
            ));
            return Ok(None);
        };
        if is_there && !self.way.is_quiet {
            eprintln!("Performing three-way merge...");
        }
        let base_text = git.repo.find_object(base)?.detach().data;
        let mut failed = Vec::new();
        let Some(theirs) = self.change(patch, &base_text, &mut failed)? else {
            return Ok(None);
        };
        let name = patch.new_name.clone().unwrap_or_default();
        let old = patch.old_name.clone().unwrap_or(name.clone());
        let ours = match self.before(&old, &Patch::default()) {
            Ok((content, _)) => content,
            Err(err) => {
                self.report(&err);
                self.complain(&format!("cannot read the current contents of '{old}'"));
                return Ok(None);
            }
        };
        let mut out = Vec::new();
        let is_clean = if ours == base_text || ours == theirs {
            out.clone_from(&theirs);
            true
        } else if theirs == base_text {
            out.clone_from(&ours);
            true
        } else {
            let texts = [&ours[..], &base_text, &theirs];
            join_text(
                crate::merge::conflict_style(git),
                texts,
                ["ours", "base", "theirs"],
                self.way.favor,
                7,
                &mut out,
            )
        };
        if is_clean {
            if !self.way.is_quiet {
                eprintln!("Applied patch to '{name}' cleanly.");
            }
            return Ok(Some(out));
        }
        let write = |text: &[u8]| git.keep(gix::objs::Kind::Blob, text);
        let common = (!patch.is_new()).then_some(base);
        done.stages = Some([common, Some(write(&ours)?), Some(write(&theirs)?)]);
        if !self.way.is_quiet {
            eprintln!("Applied patch to '{name}' with conflicts.");
        }
        Ok(Some(out))
    }

    fn remove(&mut self, name: &BString) -> Result {
        if let Some(index) = &mut self.index
            && (self.way.with_index || self.way.only_index)
        {
            index.files.remove(name);
        }
        if self.way.only_index {
            return Ok(());
        }
        let place = self.place(name.as_bstr())?;
        if place.is_dir() && !place.is_symlink() {
            let _ = fs::remove_dir(&place);
        } else {
            fs::remove_file(&place).about(format!("unable to remove file {name}"))?;
        }
        for above in place.ancestors().skip(1) {
            if above == self.top || !above.starts_with(&self.top) || fs::remove_dir(above).is_err()
            {
                break;
            }
        }
        Ok(())
    }

    fn create(&mut self, name: &BString, done: &Done, is_new: bool) -> Result {
        let content = done.content.clone().unwrap_or_default();
        if !self.way.only_index {
            let place = self.place(name.as_bstr())?;
            if let Some(above) = place.parent() {
                fs::create_dir_all(above).about(format!("unable to create '{name}'"))?;
            }
            match (done.mode, self.git) {
                (MODULE, _) => fs::create_dir_all(&place)?,
                (LINK, _) => {
                    if place.is_symlink() || place.exists() {
                        fs::remove_file(&place)?;
                    }
                    std::os::unix::fs::symlink(gix::path::from_bstr(content.as_bstr())?, &place)?;
                }
                (mode, Some(git)) if self.is_in_tree() => {
                    let id = git.keep(gix::objs::Kind::Blob, &content)?;
                    let content = git.git_to_file(name.as_bstr(), id)?;
                    git.forget_attributes(&place);
                    crate::files::put(&place, &content, mode)?;
                }
                (mode, _) => write_plain(&place, &content, mode)?,
            }
        }
        let (Some(git), Some(index)) = (self.git, &mut self.index) else {
            return Ok(());
        };
        if let Some(stages) = done.stages {
            let stages = stages
                .into_iter()
                .zip(1..)
                .filter_map(|(id, stage)| Some(Entry::new(done.mode, id?).at(stage)));
            index.files.insert(name.clone(), stages.collect());
            return Ok(());
        }
        if self.way.with_index || self.way.only_index {
            let entry = match (self.way.only_index, done.mode) {
                (false, mode) if mode != MODULE => git.add_file(name.as_bstr(), None)?,
                (_, MODULE) => {
                    let id = content.trim().strip_prefix(b"Subproject commit ");
                    let id = id.and_then(|id| ObjectId::from_hex(id).ok());
                    let Some(id) = id else {
                        return refuse(format!("corrupt patch for submodule {name}"));
                    };
                    Entry::new(MODULE, id)
                }
                (_, mode) => Entry::new(mode, git.keep(gix::objs::Kind::Blob, &content)?),
            };
            index.set(name.as_bstr(), entry);
        } else if is_new && self.way.adds_later {
            let empty = git.keep(gix::objs::Kind::Blob, b"")?;
            let entry = Entry {
                is_intent: true,
                ..Entry::new(done.mode, empty)
            };
            index.set(name.as_bstr(), entry);
        }
        Ok(())
    }

    /// Writes the hunks that did not fit next to the file.
    fn reject(&self, patch: &Patch, done: &Done) -> Result<bool> {
        let name = patch.new_name.clone().unwrap_or(patch.name());
        if done.failed.is_empty() {
            if self.way.is_verbose {
                eprintln!("Applied patch {} cleanly.", shown_name(patch));
            }
            return Ok(false);
        }
        let count = done.failed.len();
        let s = if count == 1 { "" } else { "s" };
        if !self.way.is_quiet {
            eprintln!(
                "Applying patch {} with {count} reject{s}...",
                shown_name(patch)
            );
        }
        let mut out = Vec::new();
        writeln!(out, "diff a/{name} b/{name}\t(rejected hunks)")?;
        for (at, hunk) in patch.hunks.iter().enumerate() {
            if !done.failed.contains(&at) {
                if !self.way.is_quiet {
                    eprintln!("Hunk #{} applied cleanly.", at + 1);
                }
                continue;
            }
            if !self.way.is_quiet {
                eprintln!("Rejected hunk #{}.", at + 1);
            }
            out.extend_from_slice(&hunk.raw);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        let mut path = self.place(name.as_bstr())?.into_os_string();
        path.push(".rej");
        if let Err(err) = fs::write(&path, out) {
            let why = ristux_programs::describe(&err);
            self.complain(&format!("cannot open {name}.rej: {why}"));
        }
        Ok(true)
    }
}

fn write_plain(place: &Path, content: &[u8], mode: u32) -> Result {
    use std::os::unix::fs::OpenOptionsExt;
    if place.is_symlink() || place.exists() {
        fs::remove_file(place)?;
    }
    let mode = if mode == 0o100755 { 0o777 } else { 0o666 };
    let mut options = fs::OpenOptions::new();
    let mut file = options
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(place)?;
    Ok(file.write_all(content)?)
}

fn shown_name(patch: &Patch) -> String {
    let quote = |name: &BString| quote(name.as_bstr(), true, false).to_string();
    match (&patch.old_name, &patch.new_name) {
        (Some(old), Some(new)) if old != new => format!("{} => {}", quote(old), quote(new)),
        _ => quote(&patch.name()),
    }
}

/// Reads all patches of a text. The names are checked against the limits.
fn read_all(text: &[u8], spaces: &Spaces) -> Result<Vec<Patch>> {
    let way = spaces.way;
    let mut reader = Reader {
        way,
        spaces,
        lines: lines_of(text),
        at: 0,
        strip: way.strip,
        uncounted: 0,
        checks_space: true,
    };
    let mut patches = Vec::new();
    let mut has_any = false;
    while let Some(mut patch) = reader.next()? {
        if way.is_reversed {
            turn(&mut patch);
        }
        has_any = true;
        let name = patch.new_name.clone().unwrap_or(patch.name());
        if way.wants(&name) {
            patches.push(patch);
        } else if way.is_verbose {
            eprintln!("Skipped patch '{}'.", shown_name(&patch));
        }
    }
    if way.is_reversed {
        patches.reverse();
    }
    if !has_any && !way.accepts_nothing {
        return complain("No valid patches in input (allow with \"--allow-empty\")");
    }
    Ok(patches)
}

/// Applies the patches in texts. Says whether all of them went in without conflicts.
pub fn apply(git: Option<&Git>, texts: &[(String, Vec<u8>)], way: &Way) -> Result<bool> {
    apply_and(git, texts, way, |_| Ok(()))
}

/// Applies patches, and gives those of each text to a function afterwards.
fn apply_and(
    git: Option<&Git>,
    texts: &[(String, Vec<u8>)],
    way: &Way,
    mut show: impl FnMut(&[Patch]) -> Result,
) -> Result<bool> {
    let top = match git.and_then(|git| git.repo.workdir()) {
        Some(top) => top.canonicalize()?,
        None => std::env::current_dir()?,
    };
    let needs_index = way.with_index || way.only_index || way.adds_later;
    let index = match git {
        Some(git) if needs_index => Some(Index::read(git)?),
        None if needs_index => return fatal("--index outside a repository"),
        _ => None,
    };
    let spaces = Spaces {
        rule: Rule::of(git),
        way,
        source: Cell::new(""),
        errors: Cell::new(0),
        fixed: Cell::new(0),
    };
    let mut applier = Applier {
        spaces: &spaces,
        leaving: HashSet::new(),
        git,
        way,
        top,
        index,
        earlier: HashMap::new(),
    };
    let stops = matches!(way.on_space, OnSpace::Error | OnSpace::ErrorAll);
    let mut is_wrong = false;
    let mut writes = !way.only_checks;
    for (source, text) in texts {
        spaces.source.set(source);
        let patches = read_all(text, &spaces)?;
        writes &= !(stops && spaces.errors.get() > 0);
        if writes || way.only_checks && !way.only_reads {
            is_wrong |= applier.apply(&patches, &mut writes)?;
        }
        show(&patches)?;
    }
    report_spaces(&spaces, writes)?;
    if let (Some(git), Some(index), true) = (git, &applier.index, writes) {
        index.write(git)?;
    }
    Ok(!is_wrong)
}

/// Says how many lines had wrong space.
fn report_spaces(spaces: &Spaces, has_written: bool) -> Result {
    let way = spaces.way;
    let errors = spaces.errors.get();
    if errors == 0 {
        return Ok(());
    }
    let s = |count: usize| if count == 1 { "" } else { "s" };
    if errors > MOST_SHOWN && way.on_space != OnSpace::ErrorAll && !way.is_quiet {
        let more = errors - MOST_SHOWN;
        eprintln!("warning: squelched {more} whitespace error{}", s(more));
    }
    let adds = format!(
        "{errors} line{} {} whitespace errors.",
        s(errors),
        if errors == 1 { "adds" } else { "add" }
    );
    if matches!(way.on_space, OnSpace::Error | OnSpace::ErrorAll) {
        return refuse(adds);
    }
    let fixed = spaces.fixed.get();
    if way.is_quiet {
    } else if fixed > 0 && has_written {
        eprintln!(
            "warning: {fixed} line{} applied after fixing whitespace errors.",
            s(fixed)
        );
    } else {
        eprintln!("warning: {adds}");
    }
    Ok(())
}

/// Applies a patch to those versions of files that it names itself. Gives their tree, and the tree
/// with the changes if all of them fit.
pub fn apply_to_known(
    git: &Git,
    source: &str,
    text: &[u8],
    way: &Way,
) -> Result<(ObjectId, Option<ObjectId>)> {
    let way = Way {
        with_index: false,
        only_index: true,
        rejects: false,
        ..way.clone()
    };
    let spaces = Spaces {
        rule: Rule::of(Some(git)),
        way: &way,
        source: Cell::new(source),
        errors: Cell::new(0),
        fixed: Cell::new(0),
    };
    let patches = read_all(text, &spaces)?;
    let mut index = Index::of_tree(git, None)?;
    for patch in &patches {
        let Some(name) = patch.old_name.as_ref() else {
            continue;
        };
        let known = git.find(&patch.old_id).filter(|id| git.is_blob(*id));
        let found = match known {
            Some(id) => Some((patch.old_mode.unwrap_or(0o100644), id)),
            // Without changes to the content, any version does.
            None if patch.hunks.is_empty() && !patch.is_binary => {
                let now = Index::read(git)?;
                now.get(name.as_bstr()).map(|entry| (entry.mode, entry.id))
            }
            None => None,
        };
        let Some((mode, id)) = found else {
            if patch.hunks.is_empty() && !patch.is_binary {
                return complain(format!(
                    "mode change for {name}, which is not in current HEAD"
                ));
            }
            return complain(format!("sha1 information is lacking or useless ({name})."));
        };
        index.set(name.as_bstr(), Entry::new(mode, id));
    }
    let base = index.write_tree(git)?;
    let mut applier = Applier {
        spaces: &spaces,
        leaving: HashSet::new(),
        git: Some(git),
        way: &way,
        top: PathBuf::new(),
        index: Some(index),
        earlier: HashMap::new(),
    };
    if applier.apply(&patches, &mut true).is_err() {
        return Ok((base, None));
    }
    report_spaces(&spaces, true)?;
    let index = applier.index.take();
    let after = index.map(|index| index.write_tree(git)).transpose()?;
    Ok((base, after))
}

impl Applier<'_, '_> {
    /// Applies the patches of one text. Says whether there were conflicts.
    fn apply(&mut self, patches: &[Patch], writes: &mut bool) -> Result<bool> {
        let way = self.way;
        self.earlier.clear();
        let leaving = patches.iter().filter(|patch| patch.is_leaving());
        self.leaving = leaving.filter_map(|patch| patch.old_name.clone()).collect();
        // Everything is tried first, so that nothing is written when something does not fit.
        let mut results = Vec::new();
        for patch in patches {
            match self.check(patch) {
                Ok(done) => results.push(Some(done)),
                Err(Stop::Error(why, 1)) => {
                    self.complain(&format!("{why}"));
                    results.push(None);
                }
                Err(err) => return Err(err),
            }
        }
        let mut is_wrong = results.iter().any(Option::is_none);
        if is_wrong && !way.rejects {
            return Err(Stop::Status(1));
        }
        // Empty lines at the end are only found when the hunks are tried.
        *writes &= way.on_space != OnSpace::Error && way.on_space != OnSpace::ErrorAll
            || self.spaces.errors.get() == 0;
        if !*writes {
            return Ok(false);
        }
        let pairs = || {
            let pairs = patches.iter().zip(&results);
            pairs.filter_map(|(patch, done)| Some((patch, done.as_ref()?)))
        };
        for (patch, _) in pairs() {
            let is_replaced = patch.old_name == patch.new_name || patch.is_copy;
            if let Some(old) = patch.old_name.as_ref().filter(|_| !is_replaced) {
                self.remove(old)?;
            }
        }
        for (patch, done) in pairs() {
            if let Some(new) = &patch.new_name {
                self.create(new, done, patch.is_new())?;
            }
        }
        let mut conflicts = Vec::new();
        for (patch, done) in pairs() {
            is_wrong |= self.reject(patch, done)?;
            if done.stages.is_some() {
                conflicts.push(patch.new_name.clone().unwrap_or_default());
            }
        }
        if is_wrong && way.rejects {
            return Err(Stop::Status(1));
        }
        conflicts.sort();
        for name in &conflicts {
            eprintln!("U {name}");
        }
        Ok(!conflicts.is_empty())
    }
}

fn show_numbers(patches: &[Patch], way: &Way, with_null: bool, out: &mut Vec<u8>) -> Result {
    for patch in patches {
        let (added, deleted) = patch.counts(way.is_reversed);
        let name = match with_null {
            true => format!("{}\0", patch.new_name.clone().unwrap_or(patch.name())),
            false => {
                let name = patch.new_name.clone().unwrap_or(patch.name());
                format!("{}\n", quote(name.as_bstr(), true, false))
            }
        };
        match patch.is_binary {
            true => write!(out, "-\t-\t{name}")?,
            false => write!(out, "{added}\t{deleted}\t{name}")?,
        }
    }
    Ok(())
}

fn show_stat(patches: &[Patch], way: &Way, out: &mut Vec<u8>) -> Result {
    let shown = |name: &BString| quote(name.as_bstr(), true, false).to_string();
    let names = patches
        .iter()
        .flat_map(|patch| [&patch.old_name, &patch.new_name]);
    let lengths = names.flatten().map(|name| shown(name).len());
    let longest = lengths.max().unwrap_or(0).min(50);
    let counts: Vec<_> = patches
        .iter()
        .map(|patch| patch.counts(way.is_reversed))
        .collect();
    let totals = counts.iter().map(|(added, deleted)| added + deleted);
    let most = totals.max().unwrap_or(0);
    let (mut all_added, mut all_deleted) = (0, 0);
    for (patch, (added, deleted)) in patches.iter().zip(counts) {
        all_added += added;
        all_deleted += deleted;
        let mut name = shown(patch.new_name.as_ref().unwrap_or(&patch.name()));
        if name.len() > longest {
            let from = name.len() + 3 - longest;
            let from = (from..name.len()).find(|at| name.is_char_boundary(*at));
            let end = &name[from.unwrap_or(name.len())..];
            name = format!("...{}", &end[end.find('/').unwrap_or(0)..]);
        }
        if patch.is_binary {
            writeln!(out, " {name:<longest$} |  Bin")?;
            continue;
        }
        let room = if longest + most > 70 {
            70 - longest
        } else {
            most
        };
        let (mut plus, mut minus) = (added, deleted);
        if most > 0 {
            let total = ((added + deleted) * room + most / 2) / most;
            plus = (added * room + most / 2) / most;
            minus = total.saturating_sub(plus);
        }
        let signs = "+".repeat(plus) + &"-".repeat(minus);
        writeln!(out, " {name:<longest$} |{:>5} {signs}", added + deleted)?;
    }
    write!(out, "{}", total_line(patches.len(), all_added, all_deleted))?;
    Ok(())
}

/// Two names, with what both begin with only once.
fn moved_name(old: &str, new: &str) -> String {
    let pairs = old.split_inclusive('/').zip(new.split_inclusive('/'));
    let same = pairs.take_while(|(old, new)| old == new && old.ends_with('/'));
    let len: usize = same.map(|(part, _)| part.len()).sum();
    match len {
        0 => format!("{old} => {new}"),
        _ => format!("{}{{{} => {}}}", &old[..len], &old[len..], &new[len..]),
    }
}

fn show_summary(patches: &[Patch], out: &mut Vec<u8>) -> Result {
    for patch in patches {
        let name = quote(
            patch.new_name.clone().unwrap_or(patch.name()).as_bstr(),
            true,
            false,
        );
        if patch.is_new() {
            writeln!(
                out,
                " create mode {:06o} {name}",
                patch.new_mode.unwrap_or(0o100644)
            )?;
        } else if patch.is_gone() {
            writeln!(
                out,
                " delete mode {:06o} {name}",
                patch.old_mode.unwrap_or(0o100644)
            )?;
        } else if patch.is_rename || patch.is_copy {
            let verb = if patch.is_rename { "rename" } else { "copy" };
            let alike = patch.alike.unwrap_or(0);
            let name = |name: &Option<BString>| name.clone().unwrap_or_default().to_string();
            let moved = moved_name(&name(&patch.old_name), &name(&patch.new_name));
            writeln!(out, " {verb} {moved} ({alike}%)")?;
        }
        if let (Some(old), Some(new)) = (patch.old_mode, patch.new_mode)
            && old != new
            && !patch.is_new()
            && !patch.is_gone()
        {
            let end = match patch.is_rename || patch.is_copy {
                true => String::new(),
                false => format!(" {name}"),
            };
            writeln!(out, " mode change {old:06o} => {new:06o}{end}")?;
        }
    }
    Ok(())
}

/// How patches are applied with some options, also for other commands.
pub fn way(git: Option<&Git>, words: &[String]) -> Result<Way> {
    way_of(git, &KNOWN.read(words)?)
}

fn way_of(git: Option<&Git>, words: &Words) -> Result<Way> {
    let has = |name: &str| words.has(name);
    let number = |name: &str| -> Result<Option<usize>> {
        match words.value(name).map(str::parse) {
            None => Ok(None),
            Some(Ok(number)) => Ok(Some(number)),
            Some(Err(_)) => Err(Stop::Error(
                format!("option `{name}' expects a numerical value"),
                129,
            )),
        }
    };
    let setting = git.and_then(|git| git.setting("apply.whitespace"));
    let on_space = words.value("whitespace").map(str::to_owned).or(setting);
    let on_space = match on_space.as_deref() {
        None | Some("warn") => OnSpace::Warn,
        Some("nowarn") => OnSpace::Nothing,
        Some("fix" | "strip") => OnSpace::Fix,
        Some("error") => OnSpace::Error,
        Some("error-all") => OnSpace::ErrorAll,
        Some(other) => {
            return Err(Stop::Error(
                format!("unrecognized whitespace option '{other}'"),
                129,
            ));
        }
    };
    let space_setting = git
        .as_ref()
        .and_then(|git| git.setting("apply.ignoreWhitespace"));
    let limits = words.options.iter().filter_map(|given| match given.name {
        "include" => Some((given.value.clone()?, true)),
        "exclude" => Some((given.value.clone()?, false)),
        _ => None,
    });
    let lists = ["stat", "numstat", "summary", "check"];
    let only_shows = lists.iter().any(|name| has(name)) && !has("apply");
    if has("3way") && has("reject") {
        return complain("options '--reject' and '--3way' cannot be used together");
    }
    if (has("index") || has("cached") || has("3way")) && git.is_none() {
        let name = ["index", "cached", "3way"]
            .into_iter()
            .find(|name| has(name));
        return fatal(format!(
            "'--{}' outside a repository",
            name.unwrap_or_default()
        ));
    }
    Ok(Way {
        strip: number("p")?,
        directory: words.value("directory").unwrap_or_default().into(),
        with_index: has("index") || has("3way") && !has("cached"),
        only_index: has("cached"),
        is_reversed: has("reverse"),
        merges: has("3way"),
        favor: match (has("ours"), has("theirs")) {
            (true, _) => Favor::Ours,
            (_, true) => Favor::Theirs,
            _ => Favor::None,
        },
        rejects: has("reject"),
        adds_later: has("intent-to-add") && !has("index") && !has("cached") && git.is_some(),
        without_adding: words.state("add") == Some(false),
        least_context: number("C")?,
        on_space,
        ignores_space: has("ignore-space-change")
            || has("ignore-whitespace")
            || space_setting.as_deref() == Some("change"),
        needs_no_context: has("unidiff-zero"),
        recounts: has("recount"),
        is_verbose: (has("verbose") || has("reject")) && !has("quiet"),
        is_quiet: has("quiet"),
        only_checks: only_shows,
        only_reads: only_shows && !has("check"),
        overlaps: has("allow-overlap"),
        accepts_nothing: has("allow-empty"),
        limits: limits.collect(),
        prefix: git
            .as_ref()
            .map(|git| git.prefix.clone())
            .unwrap_or_default(),
    })
}

/// `git apply`
pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::open().ok();
    let way = way_of(git.as_ref(), &words)?;
    let has = |name: &str| words.has(name);
    let mut texts = Vec::new();
    for name in &words.operands {
        if name == "-" {
            texts.push(("<stdin>".to_owned(), read_input()?));
            continue;
        }
        match fs::read(name) {
            Ok(text) => texts.push((name.clone(), text)),
            Err(err) => {
                let why = ristux_programs::describe(&err);
                return complain(format!("can't open patch '{name}': {why}"));
            }
        }
    }
    if words.operands.is_empty() {
        texts.push(("<stdin>".to_owned(), read_input()?));
    }
    let mut out = Vec::new();
    let result = apply_and(git.as_ref(), &texts, &way, |patches| {
        if has("stat") {
            show_stat(patches, &way, &mut out)?;
        }
        if has("numstat") {
            show_numbers(patches, &way, has("z"), &mut out)?;
        }
        if has("summary") {
            show_summary(patches, &mut out)?;
        }
        Ok(())
    });
    std::io::stdout().write_all(&out)?;
    let result = match result {
        Err(Stop::Error(_, status)) if way.is_quiet => Err(Stop::Status(status)),
        result => result,
    };
    match result? {
        true => Ok(()),
        false => Err(Stop::Status(1)),
    }
}

fn read_input() -> Result<Vec<u8>> {
    let mut text = Vec::new();
    std::io::stdin().read_to_end(&mut text)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spaces_of(way: &Way) -> Spaces<'_> {
        Spaces {
            rule: Rule::default(),
            way,
            source: Cell::new("x"),
            errors: Cell::new(0),
            fixed: Cell::new(0),
        }
    }

    fn change(way: &Way, before: &str, patch: &str) -> Option<String> {
        let spaces = spaces_of(way);
        let patches = read_all(patch.as_bytes(), &spaces).unwrap();
        let lines = lines_of(before.as_bytes());
        let mut image = Image {
            lines: lines
                .into_iter()
                .map(|line| (line.to_vec(), false))
                .collect(),
        };
        for hunk in &patches[0].hunks {
            if !way.apply_hunk(&spaces, &mut image, hunk, 1) {
                return None;
            }
        }
        let text: Vec<u8> = image.lines.into_iter().flat_map(|line| line.0).collect();
        Some(String::from_utf8(text).unwrap())
    }

    const PATCH: &str = "--- a/x\n+++ b/x\n@@ -2,3 +2,3 @@\n b\n-c\n+C\n d\n";

    #[test]
    fn hunks_are_found_where_they_moved_to() {
        let way = Way::default();
        assert_eq!(change(&way, "a\nb\nc\nd\n", PATCH).unwrap(), "a\nb\nC\nd\n");
        let moved = change(&way, "1\n2\n3\na\nb\nc\nd\n", PATCH).unwrap();
        assert_eq!(moved, "1\n2\n3\na\nb\nC\nd\n");
        assert_eq!(change(&way, "a\nb\nx\nd\n", PATCH), None);
    }

    #[test]
    fn patches_can_be_undone() {
        let way = Way {
            is_reversed: true,
            ..Way::default()
        };
        assert_eq!(change(&way, "a\nb\nC\nd\n", PATCH).unwrap(), "a\nb\nc\nd\n");
    }

    #[test]
    fn names_are_read() {
        let way = Way::default();
        let text = "diff --git a/a b b/a b\nold mode 100644\nnew mode 100755\n";
        let patches = read_all(text.as_bytes(), &spaces_of(&way)).unwrap();
        assert_eq!(patches[0].new_name.as_ref().unwrap(), "a b");
        assert_eq!(patches[0].new_mode, Some(0o100755));
    }

    #[test]
    fn deltas_are_undone() {
        // Copies two bytes from the second one on, and adds one.
        let delta = [4, 3, 0x91, 1, 2, 1, b'x'];
        assert_eq!(undo_delta(b"abcd", &delta).unwrap(), b"bcx");
        assert_eq!(undo_delta(b"abc", &delta), None);
    }
}
