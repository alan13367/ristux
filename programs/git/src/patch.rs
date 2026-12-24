//! How differences are shown: as patches, as numbers, and as lists of names.

use std::{borrow::Cow, fmt::Display, io::Write};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
    diff::blob::{Algorithm, Diff, InternedInput, Token},
};
use ristux_programs::regex::Regex;

use crate::{
    changes::{MODULE, Pair, Renames, Side},
    inside, names,
    repository::Git,
    stop::Result,
};

/// Which space does not count when lines are compared.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Space {
    #[default]
    Counts,
    AtEnd,
    Amount,
    All,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum WordStyle {
    Plain,
    Color,
    Porcelain,
}

/// What of a change is looked for with `-S` and `-G`.
#[derive(Clone)]
pub enum Pickaxe {
    /// The number of times that this is in the file.
    Count(Vec<u8>),
    /// A changed line that matches.
    Line(std::rc::Rc<Regex>),
}

/// What is shown, and how.
#[derive(Clone)]
pub struct Shape {
    pub patch: bool,
    pub raw: bool,
    pub stat: bool,
    pub numstat: bool,
    pub shortstat: bool,
    pub summary: bool,
    pub name_only: bool,
    pub name_status: bool,
    pub check: bool,
    pub is_quiet: bool,

    pub context: usize,
    pub between: usize,
    pub space: Space,
    pub ignores_blank_lines: bool,
    pub ignores_return: bool,
    pub algorithm: Algorithm,
    pub renames: Option<Renames>,
    pub words: Option<WordStyle>,
    pub word_pattern: Option<String>,
    pub whole_function: bool,
    pub full_index: bool,
    pub abbreviation: Option<usize>,
    pub binary: bool,
    pub as_text: bool,
    pub old_prefix: String,
    pub new_prefix: String,
    pub is_reversed: bool,
    pub ends_with_null: bool,
    pub color: bool,
    pub stat_width: Option<usize>,
    pub stat_name_width: Option<usize>,
    pub stat_count: Option<usize>,
    pub letters: String,
    pub pickaxe: Option<Pickaxe>,
    pub shows_all_found: bool,
    pub relative: Option<BString>,
    pub modules: inside::Form,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            patch: false,
            raw: false,
            stat: false,
            numstat: false,
            shortstat: false,
            summary: false,
            name_only: false,
            name_status: false,
            check: false,
            is_quiet: false,
            context: 3,
            between: 0,
            space: Space::Counts,
            ignores_blank_lines: false,
            ignores_return: false,
            algorithm: Algorithm::Myers,
            renames: Some(Renames::default()),
            words: None,
            word_pattern: None,
            whole_function: false,
            full_index: false,
            abbreviation: None,
            binary: false,
            as_text: false,
            old_prefix: "a/".into(),
            new_prefix: "b/".into(),
            is_reversed: false,
            ends_with_null: false,
            color: false,
            stat_width: None,
            stat_name_width: None,
            stat_count: None,
            letters: String::new(),
            pickaxe: None,
            shows_all_found: false,
            relative: None,
            modules: inside::Form::Short,
        }
    }
}

pub const BOLD: &str = "\x1b[1m";
pub const RED: &str = "\x1b[31m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const CYAN: &str = "\x1b[36m";
const RESET: &str = "\x1b[m";
const WRONG_SPACE: &str = "\x1b[41m";

impl Shape {
    /// Whether anything but the patch is asked for.
    pub fn has_list(&self) -> bool {
        self.raw || self.has_numbers() || self.name_only || self.name_status || self.check
    }

    fn has_numbers(&self) -> bool {
        self.stat || self.numstat || self.shortstat || self.summary
    }

    pub fn paint(&self, color: &str, text: impl Display) -> String {
        match self.color {
            true => format!("{color}{text}{RESET}"),
            false => text.to_string(),
        }
    }

    /// The part of a line that is compared.
    fn key<'a>(&self, line: &'a [u8]) -> Cow<'a, [u8]> {
        let mut line = line;
        if self.ignores_return
            && let Some(rest) = line.strip_suffix(b"\r\n")
        {
            line = rest;
        }
        match self.space {
            Space::Counts => Cow::Borrowed(line),
            Space::AtEnd => Cow::Borrowed(line.trim_end()),
            Space::All => {
                let is_ink = |byte: &u8| !byte.is_ascii_whitespace();
                Cow::Owned(line.iter().copied().filter(is_ink).collect())
            }
            Space::Amount => {
                let mut key = Vec::with_capacity(line.len());
                for byte in line.trim_end() {
                    match byte.is_ascii_whitespace() {
                        true if key.last() == Some(&b' ') => {}
                        true => key.push(b' '),
                        false => key.push(*byte),
                    }
                }
                Cow::Owned(key)
            }
        }
    }

    /// The ranges of lines that differ.
    pub fn changes(&self, old: &[&[u8]], new: &[&[u8]]) -> Vec<Change> {
        // Git leaves the equal end out when no context is needed, which can move a change.
        let (old, new) = match self.context {
            0 => without_equal_end(old, new),
            _ => (old, new),
        };
        let mut input = InternedInput::new(&b""[..], &b""[..]);
        let (olds, news): (Vec<_>, Vec<_>) = (
            old.iter().map(|line| self.key(line)).collect(),
            new.iter().map(|line| self.key(line)).collect(),
        );
        input.update_before(olds.iter().map(AsRef::as_ref));
        input.update_after(news.iter().map(AsRef::as_ref));
        let diff = Diff::compute(self.algorithm, &input);
        let mut removed: Vec<bool> = (0..old.len())
            .map(|at| diff.is_removed(at as u32))
            .collect();
        let mut added: Vec<bool> = (0..new.len()).map(|at| diff.is_added(at as u32)).collect();
        let keys = |tokens: &[Token]| tokens.iter().map(|token| token.0).collect::<Vec<u32>>();
        let (old_keys, new_keys) = (keys(&input.before), keys(&input.after));
        crate::slide::tidy(
            (old, new),
            (&old_keys, &new_keys),
            (&mut removed, &mut added),
        );
        let mut changes: Vec<Change> = Vec::new();
        let (mut one, mut other) = (0, 0);
        while one < old.len() || other < new.len() {
            let count = |flags: &[bool]| flags.iter().take_while(|flag| **flag).count();
            let change = Change {
                old: one..one + count(&removed[one..]),
                new: other..other + count(&added[other..]),
            };
            (one, other) = (change.old.end + 1, change.new.end + 1);
            if !change.old.is_empty() || !change.new.is_empty() {
                changes.push(change);
            }
            // At the end, one of them can be a step ahead.
            (one, other) = (one.min(old.len()), other.min(new.len()));
        }
        if self.ignores_blank_lines {
            let is_blank = |line: &&[u8]| line.trim().is_empty();
            changes.retain(|change| {
                !(old[change.old.clone()].iter().all(is_blank)
                    && new[change.new.clone()].iter().all(is_blank))
            });
        }
        changes
    }
}

/// Takes blocks of 1024 bytes away from the end, as long as both have the same ones.
fn without_equal_end<'a, 'b>(
    old: &'a [&'b [u8]],
    new: &'a [&'b [u8]],
) -> (&'a [&'b [u8]], &'a [&'b [u8]]) {
    let mut equal = 0;
    for (one, other) in old.iter().rev().zip(new.iter().rev()) {
        if one != other {
            let pairs = one.iter().rev().zip(other.iter().rev());
            equal += pairs.take_while(|(one, other)| one == other).count();
            break;
        }
        equal += one.len();
    }
    let left_out = equal / 1024 * 1024;
    let mut far = 0;
    let mut count = 0;
    for line in old.iter().rev() {
        far += line.len();
        if far >= left_out {
            break;
        }
        count += 1;
    }
    (&old[..old.len() - count], &new[..new.len() - count])
}

#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub old: std::ops::Range<usize>,
    pub new: std::ops::Range<usize>,
}

pub fn lines_of(content: &[u8]) -> Vec<&[u8]> {
    content.split_inclusive(|byte| *byte == b'\n').collect()
}

pub fn is_binary(content: &[u8]) -> bool {
    content.iter().take(8000).any(|byte| *byte == 0)
}

/// Whether a line can start a function, as far as that can be said for all languages.
fn starts_function(line: &[u8]) -> bool {
    let first = line.first().copied().unwrap_or(b' ');
    first.is_ascii_alphabetic() || first == b'_' || first == b'$'
}

/// The contents of a pair.
struct Loaded {
    old: Vec<u8>,
    new: Vec<u8>,
    is_binary: bool,
}

/// What one file adds to the numbers.
struct Numbers {
    name: String,
    /// The name without shortening, and the one it had, for `-z`.
    names: (BString, Option<BString>),
    is_binary: bool,
    is_unmerged: bool,
    added: usize,
    deleted: usize,
}

/// A mode as it is written in patches.
fn mode_of(side: Option<&Side>) -> u32 {
    side.map_or(0, |side| side.mode)
}

/// A name with its prefix, in quotes if needed.
fn with_prefix(git: &Git, prefix: &str, path: &BStr) -> BString {
    let mut name = BString::from(prefix);
    name.extend_from_slice(path);
    names::quote(name.as_bstr(), git.flag("core.quotePath", true), false)
}

impl Git {
    /// The shown part of an identifier, which can be one of an object that is not kept.
    pub fn abbreviate(&self, id: ObjectId, shape: &Shape) -> String {
        let text = id.to_hex().to_string();
        if shape.full_index {
            return text;
        }
        let shortest = self.short_len();
        match shape.abbreviation {
            Some(len) => text[..len.clamp(4, text.len())].to_owned(),
            None if id.is_null() => text[..shortest].to_owned(),
            None => match self.repo.has_object(id) {
                true => self.short(id),
                false => text[..shortest].to_owned(),
            },
        }
    }

    /// The length that identifiers usually need in this repository.
    pub fn short_len(&self) -> usize {
        if let Some(len) = self.setting("core.abbrev").and_then(|len| len.parse().ok()) {
            return usize::clamp(len, 4, 40);
        }
        let count = self.repo.objects.packed_object_count().unwrap_or(0);
        let bits = u64::BITS - count.leading_zeros();
        usize::max(7, (bits as usize).div_ceil(2))
    }

    /// Whether `.gitattributes` says that a file is text (`diff`) or not (`-diff`).
    fn is_said_to_be_text(&self, path: &BStr) -> Option<bool> {
        self.attribute(path, "diff").map(|value| value != "unset")
    }

    /// The value of an attribute, which is `set` or `unset` when it is only there or not.
    pub fn attribute(&self, path: &BStr, name: &str) -> Option<String> {
        use gix::attrs::StateRef;
        let index = self.repo.index_or_empty().ok()?;
        let source = gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping;
        let mut stack = self.repo.attributes_only(&index, source).ok()?;
        let mut found = stack.selected_attribute_matches([name]);
        let entry = stack.at_entry(path, None).ok()?;
        entry.matching_attributes(&mut found);
        let state = found.iter_selected().next()?.assignment.state;
        match state {
            StateRef::Set => Some("set".into()),
            StateRef::Unset => Some("unset".into()),
            StateRef::Value(value) => Some(value.as_bstr().to_string()),
            StateRef::Unspecified => None,
        }
    }

    fn has_attributes(&self) -> bool {
        // Asking for each file takes time, and most repositories have none.
        let top = self.repo.workdir().map(|top| top.join(".gitattributes"));
        top.is_some_and(|file| file.exists())
            || self.repo.git_dir().join("info/attributes").exists()
    }

    fn load(&self, pair: &Pair, shape: &Shape, asks: bool) -> Result<Loaded> {
        let read = |side: &Option<Side>| match side {
            Some(side) if side.mode != 0 => self.content(side),
            _ => Ok(Vec::new()),
        };
        let (old, new) = (read(&pair.old)?, read(&pair.new)?);
        let said = if asks {
            self.is_said_to_be_text(pair.path())
        } else {
            None
        };
        let is_binary = !shape.as_text
            && !said.unwrap_or(false)
            && (said == Some(false) || is_binary(&old) || is_binary(&new));
        Ok(Loaded {
            old,
            new,
            is_binary,
        })
    }

    /// Leaves out what is not asked for: other letters, or changes without a text.
    pub fn select(&self, mut pairs: Vec<Pair>, shape: &Shape) -> Result<Vec<Pair>> {
        if !shape.letters.is_empty() {
            let wanted: Vec<char> = shape
                .letters
                .chars()
                .filter(char::is_ascii_uppercase)
                .collect();
            let refused = |letter: char| shape.letters.contains(letter.to_ascii_lowercase());
            let is_wanted = |pair: &Pair| {
                let letter = pair.letter();
                !refused(letter) && (wanted.is_empty() || wanted.contains(&letter))
            };
            // `*` keeps all if one of them is wanted.
            match shape.letters.contains('*') {
                true if pairs.iter().any(is_wanted) => {}
                true => pairs.clear(),
                false => pairs.retain(is_wanted),
            }
        }
        if let Some(pickaxe) = &shape.pickaxe {
            let mut found = Vec::new();
            for pair in &pairs {
                found.push(self.has_change(pair, pickaxe, shape)?);
            }
            match shape.shows_all_found {
                true if found.contains(&true) => {}
                _ => {
                    let mut found = found.into_iter();
                    pairs.retain(|_| found.next() == Some(true));
                }
            }
        }
        // What is only a change of space is no change when space does not count.
        let hides =
            shape.space != Space::Counts || shape.ignores_blank_lines || shape.ignores_return;
        if hides && !shape.raw && !shape.name_only && !shape.name_status {
            let mut left = Vec::new();
            for pair in pairs {
                let is_same_file = matches!((&pair.old, &pair.new), (Some(old), Some(new))
                    if old.mode == new.mode && old.path == new.path);
                if is_same_file {
                    let loaded = self.load(&pair, shape, false)?;
                    if !loaded.is_binary
                        && shape
                            .changes(&lines_of(&loaded.old), &lines_of(&loaded.new))
                            .is_empty()
                    {
                        continue;
                    }
                }
                left.push(pair);
            }
            pairs = left;
        }
        Ok(pairs)
    }

    fn has_change(&self, pair: &Pair, pickaxe: &Pickaxe, shape: &Shape) -> Result<bool> {
        let loaded = self.load(pair, shape, false)?;
        Ok(match pickaxe {
            Pickaxe::Count(text) => {
                let count = |content: &[u8]| content.find_iter(text).count();
                count(&loaded.old) != count(&loaded.new)
            }
            Pickaxe::Line(pattern) => {
                let (old, new) = (lines_of(&loaded.old), lines_of(&loaded.new));
                let matches = |line: &&[u8]| pattern.is_match(line.trim_end_with(|c| c == '\n'));
                shape.changes(&old, &new).into_iter().any(|change| {
                    old[change.old].iter().any(matches) || new[change.new].iter().any(matches)
                })
            }
        })
    }

    /// Shows all formats that are asked for. `indent` is the room that a graph takes.
    pub fn show(&self, pairs: &[Pair], shape: &Shape, indent: usize, out: &mut Vec<u8>) -> Result {
        let mut is_first = true;
        if shape.raw || shape.name_only || shape.name_status {
            for pair in pairs {
                self.write_name(pair, shape, out)?;
            }
            is_first = pairs.is_empty();
        }
        let asks = (shape.patch || shape.has_numbers()) && self.has_attributes();
        if shape.has_numbers() {
            let mut numbers = Vec::new();
            for pair in pairs {
                numbers.push(self.count(pair, shape, asks)?);
            }
            if shape.numstat {
                write_numbers(&numbers, shape, self, out)?;
            }
            if shape.stat {
                write_stat(&numbers, shape, indent, out)?;
            }
            if shape.stat || shape.shortstat {
                write_total(&numbers, shape, out)?;
            }
            if shape.summary {
                self.write_summary(pairs, out)?;
            }
            is_first = false;
        }
        if shape.patch {
            if !is_first && !pairs.is_empty() {
                out.push(if shape.ends_with_null { b'\0' } else { b'\n' });
            }
            for pair in pairs {
                self.write_patch(pair, shape, asks, out)?;
            }
        }
        Ok(())
    }

    /// A name as lists show it.
    fn listed(&self, path: &BStr, shape: &Shape) -> BString {
        let path = match &shape.relative {
            Some(top) => path.strip_prefix(top.as_slice()).unwrap_or(path).as_bstr(),
            None => path,
        };
        match shape.ends_with_null {
            true => path.to_owned(),
            false => names::quote(path, self.flag("core.quotePath", true), false),
        }
    }

    fn write_name(&self, pair: &Pair, shape: &Shape, out: &mut Vec<u8>) -> Result {
        let (between, end) = match shape.ends_with_null {
            true => ('\0', '\0'),
            false => ('\t', '\n'),
        };
        if shape.name_only {
            write!(out, "{}{end}", self.listed(pair.path(), shape))?;
            return Ok(());
        }
        if shape.raw {
            let id = |side: Option<&Side>| {
                let mut id = side.and_then(|side| side.id);
                if id.is_none() && self.is_only_dirty(pair) {
                    id = side.and_then(|side| self.module_id(side));
                }
                let id = id.unwrap_or(self.repo.object_hash().null());
                self.abbreviate(id, shape)
            };
            let (old, new) = (pair.old.as_ref(), pair.new.as_ref());
            write!(
                out,
                ":{:06o} {:06o} {} {} ",
                mode_of(old),
                mode_of(new),
                id(old),
                id(new)
            )?;
        }
        write!(out, "{}", pair.letter())?;
        if pair.is_rename() {
            write!(out, "{:03}", pair.percent())?;
            if let Some(old) = &pair.old {
                write!(out, "{between}{}", self.listed(old.path.as_bstr(), shape))?;
            }
        }
        write!(out, "{between}{}{end}", self.listed(pair.path(), shape))?;
        Ok(())
    }

    fn count(&self, pair: &Pair, shape: &Shape, asks: bool) -> Result<Numbers> {
        let quotes_all = self.flag("core.quotePath", true);
        let old = pair.old.as_ref().filter(|_| pair.is_rename());
        let old = old.map(|old| self.listed(old.path.as_bstr(), shape));
        let name = match &old {
            Some(old) => between_names(
                &old.to_string(),
                &self.listed(pair.path(), shape).to_string(),
            ),
            None => {
                let name = match &shape.relative {
                    Some(_) => self.listed(pair.path(), shape),
                    None => names::quote(pair.path(), quotes_all, false),
                };
                name.to_string()
            }
        };
        let names = (
            pair.path().to_owned(),
            pair.old.as_ref().map(|old| old.path.clone()),
        );
        let names = (names.0, names.1.filter(|_| pair.is_rename()));
        let mut numbers = Numbers {
            name,
            names,
            is_binary: false,
            is_unmerged: pair.is_unmerged,
            added: 0,
            deleted: 0,
        };
        if pair.is_unmerged || self.is_only_dirty(pair) {
            return Ok(numbers);
        }
        let loaded = self.load(pair, shape, asks)?;
        numbers.is_binary = loaded.is_binary;
        if loaded.is_binary {
            if loaded.old != loaded.new {
                (numbers.added, numbers.deleted) = (loaded.new.len(), loaded.old.len());
            }
        } else if loaded.old != loaded.new {
            for change in shape.changes(&lines_of(&loaded.old), &lines_of(&loaded.new)) {
                numbers.added += change.new.len();
                numbers.deleted += change.old.len();
            }
        }
        Ok(numbers)
    }

    /// New files, files that are gone, and other names and modes.
    pub fn write_summary(&self, pairs: &[Pair], out: &mut Vec<u8>) -> Result {
        let quotes_all = self.flag("core.quotePath", true);
        for pair in pairs {
            let name = names::quote(pair.path(), quotes_all, false);
            let (old, new) = (mode_of(pair.old.as_ref()), mode_of(pair.new.as_ref()));
            match pair.letter() {
                'A' => writeln!(out, " create mode {new:06o} {name}")?,
                'D' => writeln!(out, " delete mode {old:06o} {name}")?,
                letter @ ('R' | 'C') => {
                    let what = if letter == 'R' { "rename" } else { "copy" };
                    let from = pair.old.as_ref().map(|old| old.path.as_bstr());
                    let from = names::quote(from.unwrap_or_default(), quotes_all, false);
                    let names = between_names(&from.to_string(), &name.to_string());
                    writeln!(out, " {what} {names} ({}%)", pair.percent())?;
                    if old != new {
                        writeln!(out, " mode change {old:06o} => {new:06o}")?;
                    }
                }
                'U' => {}
                _ if old != new => writeln!(out, " mode change {old:06o} => {new:06o} {name}")?,
                _ => {}
            }
        }
        Ok(())
    }

    pub fn write_patch(&self, pair: &Pair, shape: &Shape, asks: bool, out: &mut Vec<u8>) -> Result {
        if pair.is_unmerged && pair.new.as_ref().is_none_or(|new| new.mode == 0) {
            let name = names::quote(pair.path(), self.flag("core.quotePath", true), false);
            writeln!(out, "* Unmerged path {name}")?;
            return Ok(());
        }
        // Another kind of file is one that went and one that came.
        if pair.letter() == 'T' {
            let halves = [
                Pair::new(pair.old.clone(), None),
                Pair::new(None, pair.new.clone()),
            ];
            for half in &halves {
                self.write_patch(half, shape, asks, out)?;
            }
            return Ok(());
        }
        let is_module = |side: &Option<Side>| side.as_ref().is_some_and(|one| one.mode == MODULE);
        if shape.modules != inside::Form::Short && (is_module(&pair.old) || is_module(&pair.new)) {
            return self.write_module(pair, shape, out);
        }
        let loaded = self.load(pair, shape, asks)?;
        let shorten = |path: &'_ BString| match &shape.relative {
            Some(top) => BString::from(path.strip_prefix(top.as_slice()).unwrap_or(path)),
            None => path.clone(),
        };
        let path = shorten(&pair.path().to_owned());
        let old_path = pair
            .old
            .as_ref()
            .map_or(path.clone(), |old| shorten(&old.path));
        let (old_prefix, new_prefix) = match shape.is_reversed {
            true => (&shape.new_prefix, &shape.old_prefix),
            false => (&shape.old_prefix, &shape.new_prefix),
        };
        let old_name = with_prefix(self, old_prefix, old_path.as_bstr());
        let new_name = with_prefix(self, new_prefix, path.as_bstr());
        let (old_mode, new_mode) = (mode_of(pair.old.as_ref()), mode_of(pair.new.as_ref()));
        let mut head = vec![format!("diff --git {old_name} {new_name}")];
        match (&pair.old, &pair.new) {
            (None, _) => head.push(format!("new file mode {new_mode:06o}")),
            (_, None) => head.push(format!("deleted file mode {old_mode:06o}")),
            _ if old_mode != new_mode => {
                head.push(format!("old mode {old_mode:06o}"));
                head.push(format!("new mode {new_mode:06o}"));
            }
            _ => {}
        }
        if pair.is_rename() {
            let what = if pair.is_copy { "copy" } else { "rename" };
            head.push(format!("similarity index {}%", pair.percent()));
            head.push(format!(
                "{what} from {}",
                with_prefix(self, "", old_path.as_bstr())
            ));
            head.push(format!(
                "{what} to {}",
                with_prefix(self, "", path.as_bstr())
            ));
        }
        let is_same = loaded.old == loaded.new && pair.old.is_some() && pair.new.is_some();
        if !is_same && !self.is_only_dirty(pair) {
            let id = |side: &Option<Side>, content: &[u8]| -> Result<ObjectId> {
                Ok(match side {
                    None => self.repo.object_hash().null(),
                    Some(Side { id: Some(id), .. }) => *id,
                    Some(side) if side.mode == MODULE => self
                        .module_id(side)
                        .unwrap_or(self.repo.object_hash().null()),
                    Some(_) => self.id_of(content)?,
                })
            };
            let (old, new) = (id(&pair.old, &loaded.old)?, id(&pair.new, &loaded.new)?);
            let mode = match old_mode == new_mode {
                true => format!(" {new_mode:06o}"),
                false => String::new(),
            };
            let full = Shape {
                full_index: shape.full_index || shape.binary && loaded.is_binary,
                ..shape.clone()
            };
            let (old, new) = (self.abbreviate(old, &full), self.abbreviate(new, &full));
            head.push(format!("index {old}..{new}{mode}"));
        }
        let name_or_nothing = |side: &Option<Side>, name: &BString| match side {
            Some(_) => name.clone(),
            None => BString::from("/dev/null"),
        };
        let (from, to) = (
            name_or_nothing(&pair.old, &old_name),
            name_or_nothing(&pair.new, &new_name),
        );
        let mut body = Vec::new();
        if loaded.is_binary && !is_same {
            if shape.binary {
                write_binary(&loaded, &mut body)?;
            } else {
                writeln!(body, "Binary files {from} and {to} differ")?;
            }
        } else if !is_same {
            let (old, new) = (lines_of(&loaded.old), lines_of(&loaded.new));
            self.write_hunks(&old, &new, shape, &mut body)?;
            if !body.is_empty() {
                // A name with a space ends with a tab, for programs that read patches.
                let end = |name: &BString| if name.contains(&b' ') { "\t" } else { "" };
                head.push(format!("--- {from}{}", end(&from)));
                head.push(format!("+++ {to}{}", end(&to)));
            }
        }
        for line in head {
            writeln!(out, "{}", shape.paint(BOLD, line))?;
        }
        out.append(&mut body);
        Ok(())
    }

    fn write_hunks(
        &self,
        old: &[&[u8]],
        new: &[&[u8]],
        shape: &Shape,
        out: &mut Vec<u8>,
    ) -> Result {
        let changes = shape.changes(old, new);
        let mut start = 0;
        let mut heading: &[u8] = b"";
        while start < changes.len() {
            let mut end = start + 1;
            while end < changes.len()
                && changes[end].old.start - changes[end - 1].old.end
                    <= 2 * shape.context + shape.between
            {
                end += 1;
            }
            let (first, last) = (&changes[start], &changes[end - 1]);
            let mut before = shape.context.min(first.old.start).min(first.new.start);
            let mut after = shape
                .context
                .min(old.len() - last.old.end)
                .min(new.len() - last.new.end);
            if shape.whole_function {
                (before, after, end) = whole_functions(old, new, &changes, start, shape);
            }
            let last = &changes[end - 1];
            let (old_range, new_range) = (
                first.old.start - before..last.old.end + after,
                first.new.start - before..last.new.end + after,
            );
            let above = old[..old_range.start].iter().rev();
            if let Some(line) = above.copied().find(|line| starts_function(line)) {
                heading = line;
            }
            let numbers = |range: &std::ops::Range<usize>| match range.len() {
                0 => format!("{},0", range.start),
                1 => format!("{}", range.start + 1),
                len => format!("{},{len}", range.start + 1),
            };
            let place = format!("@@ -{} +{} @@", numbers(&old_range), numbers(&new_range));
            write!(out, "{}", shape.paint(CYAN, place))?;
            let text = heading[..heading.len().min(80)].trim_end();
            if !text.is_empty() {
                write!(out, " {}", shape.paint(RESET, text.as_bstr()))?;
            }
            out.push(b'\n');
            let mut at = old_range.start;
            let mut parts = Vec::new();
            for change in &changes[start..end] {
                let shift = change.new.start - (change.old.start - at);
                parts.push((
                    &new[shift..change.new.start],
                    &old[change.old.clone()],
                    &new[change.new.clone()],
                ));
                at = change.old.end;
            }
            let rest = &new[last.new.end..new_range.end];
            match shape.words {
                Some(style) => write_words(&parts, rest, style, shape, out)?,
                None => {
                    for (same, gone, added) in parts {
                        for (kind, lines) in [(b' ', same), (b'-', gone), (b'+', added)] {
                            for line in lines {
                                write_line(kind, line, shape, out);
                            }
                        }
                    }
                    for line in rest {
                        write_line(b' ', line, shape, out);
                    }
                }
            }
            start = end;
        }
        Ok(())
    }
}

/// How many lines are around a hunk that has all of each function in it, and where the changes
/// end that belong to it.
fn whole_functions(
    old: &[&[u8]],
    new: &[&[u8]],
    changes: &[Change],
    start: usize,
    shape: &Shape,
) -> (usize, usize, usize) {
    let is_start = |line: &&[u8]| starts_function(line);
    let is_empty = |at: usize| old[at].trim().is_empty();
    let first = &changes[start];
    let mut before = shape.context.min(first.old.start).min(first.new.start);
    let mut place = first.old.start;
    let mut needs_more = true;
    if place >= old.len() {
        // Whole functions that are new at the end need nothing around them.
        needs_more = !new[first.new.start..].iter().any(is_start);
        place = old.len().saturating_sub(1);
    }
    if needs_more && !old.is_empty() {
        let mut above = old[..=place].iter().rposition(is_start).unwrap_or(0);
        while above > 0 && !is_empty(above - 1) && !is_start(&old[above - 1]) {
            above -= 1;
        }
        before = before.max(first.old.start - above.min(first.old.start));
        before = before.min(first.new.start);
    }
    let mut end = start + 1;
    loop {
        let last = &changes[end - 1];
        let left = (old.len() - last.old.end).min(new.len() - last.new.end);
        let mut stop = last.old.end + shape.context.min(left);
        let below = old[last.old.end..].iter().position(is_start);
        let mut below = below.map_or(old.len(), |len| last.old.end + len);
        while below > 0 && is_empty(below - 1) {
            below -= 1;
        }
        stop = stop.max(below);
        if let Some(next) = changes.get(end) {
            let line = next.old.start.min(old.len().saturating_sub(1));
            let is_same_function = line < stop || !old[stop + 1..=line].iter().any(is_start);
            if line.saturating_sub(shape.context) <= stop || is_same_function {
                end += 1;
                continue;
            }
        }
        return (before, stop - last.old.end, end);
    }
}

fn write_line(kind: u8, line: &[u8], shape: &Shape, out: &mut Vec<u8>) {
    let (text, has_end) = match line.strip_suffix(b"\n") {
        Some(text) => (text, true),
        None => (line, false),
    };
    match (shape.color, kind) {
        (true, b'+') => {
            // Space at the end of a new line stands out.
            let kept = text.trim_end().len();
            out.extend_from_slice(format!("{GREEN}+{RESET}").as_bytes());
            let indent = text[..kept].len() - text[..kept].trim_start().len();
            let mut start = 0;
            // Tabs keep their color, and spaces before them are wrong.
            while let Some(len) = text[start..indent].find_byte(b'\t') {
                if len > 0 {
                    write!(out, "{WRONG_SPACE}{}{RESET}", " ".repeat(len)).ok();
                }
                out.push(b'\t');
                start += len + 1;
            }
            for (color, part) in [(GREEN, &text[start..kept]), (WRONG_SPACE, &text[kept..])] {
                if !part.is_empty() {
                    out.extend_from_slice(color.as_bytes());
                    out.extend_from_slice(part);
                    out.extend_from_slice(RESET.as_bytes());
                }
            }
        }
        (true, b'-') => {
            out.extend_from_slice(RED.as_bytes());
            out.push(kind);
            out.extend_from_slice(text);
            out.extend_from_slice(RESET.as_bytes());
        }
        (is_colored, _) => {
            out.push(kind);
            out.extend_from_slice(text);
            if is_colored {
                out.extend_from_slice(RESET.as_bytes());
            }
        }
    }
    out.push(b'\n');
    if !has_end {
        out.extend_from_slice(b"\\ No newline at end of file\n");
    }
}

/// Where the words of a text are.
fn words_of(text: &[u8], pattern: Option<&Regex>) -> Vec<std::ops::Range<usize>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let word = match pattern {
            Some(pattern) => match pattern.find_at(text, at) {
                Some((start, end)) if start < end => start..end,
                Some(_) => {
                    at += 1;
                    continue;
                }
                None => break,
            },
            None => {
                let is_space = |byte: &u8| byte.is_ascii_whitespace();
                let Some(start) = text[at..].iter().position(|byte| !is_space(byte)) else {
                    break;
                };
                let len = text[at + start..].iter().position(is_space);
                at + start..len.map_or(text.len(), |len| at + start + len)
            }
        };
        // A word does not go over the end of a line.
        let line_end = text[word.clone()].iter().position(|byte| *byte == b'\n');
        let end = line_end.map_or(word.end, |len| word.start + len);
        at = word.end;
        if end > word.start {
            found.push(word.start..end);
        }
    }
    found
}

type Part<'a> = (&'a [&'a [u8]], &'a [&'a [u8]], &'a [&'a [u8]]);

fn write_words(
    parts: &[Part<'_>],
    rest: &[&[u8]],
    style: WordStyle,
    shape: &Shape,
    out: &mut Vec<u8>,
) -> Result {
    let pattern = match &shape.word_pattern {
        Some(pattern) => Some(crate::repository::extended_pattern(pattern, false)?),
        None => None,
    };
    let marks = match style {
        WordStyle::Porcelain => [("-", "\n"), ("+", "\n"), (" ", "\n")],
        WordStyle::Plain => [("[-", "-]"), ("{+", "+}"), ("", "")],
        WordStyle::Color => [("", ""), ("", ""), ("", "")],
    };
    let colors = [RED, GREEN, ""];
    let write = |out: &mut Vec<u8>, which: usize, text: &[u8]| {
        for piece in text.split_inclusive(|byte| *byte == b'\n') {
            let (line, has_end) = match piece.strip_suffix(b"\n") {
                Some(line) => (line, true),
                None => (piece, false),
            };
            if !line.is_empty() {
                let (start, end) = marks[which];
                let color = if shape.color { colors[which] } else { "" };
                out.extend_from_slice(color.as_bytes());
                out.extend_from_slice(start.as_bytes());
                out.extend_from_slice(line);
                if style == WordStyle::Porcelain {
                    if !color.is_empty() {
                        out.extend_from_slice(RESET.as_bytes());
                    }
                    out.extend_from_slice(end.as_bytes());
                } else {
                    out.extend_from_slice(end.as_bytes());
                    if !color.is_empty() {
                        out.extend_from_slice(RESET.as_bytes());
                    }
                }
            }
            if has_end {
                out.extend_from_slice(match style {
                    WordStyle::Porcelain => b"~\n",
                    _ => b"\n",
                });
            }
        }
    };
    let end_line = |text: &mut Vec<u8>| {
        if !text.is_empty() && !text.ends_with(b"\n") {
            text.push(b'\n');
        }
    };
    let plain = |out: &mut Vec<u8>, lines: &[&[u8]]| {
        for line in lines {
            let mut line = line.to_vec();
            end_line(&mut line);
            if style == WordStyle::Porcelain && line == b"\n" {
                out.extend_from_slice(b" \n");
            }
            if shape.color && line != b"\n" {
                line.pop();
                line.extend_from_slice(RESET.as_bytes());
                line.push(b'\n');
            }
            write(out, 2, &line);
        }
    };
    for (same, gone, added) in parts {
        plain(out, same);
        let (mut old, mut new) = (gone.concat(), added.concat());
        end_line(&mut old);
        end_line(&mut new);
        if new.is_empty() {
            write(out, 0, &old);
            continue;
        }
        let (olds, news) = (
            words_of(&old, pattern.as_ref()),
            words_of(&new, pattern.as_ref()),
        );
        let mut input = InternedInput::new(&b""[..], &b""[..]);
        input.update_before(olds.iter().map(|word| &old[word.clone()]));
        input.update_after(news.iter().map(|word| &new[word.clone()]));
        let mut diff = Diff::compute(shape.algorithm, &input);
        diff.postprocess_no_heuristic(&input);
        let mut at = 0;
        for hunk in diff.hunks() {
            let span = |words: &[std::ops::Range<usize>], range: std::ops::Range<u32>| {
                let (start, end) = (range.start as usize, range.end as usize);
                if start == end {
                    // Right after the word before.
                    let place = match start {
                        0 => 0,
                        _ => words[start - 1].end,
                    };
                    return place..place;
                }
                words[start].start..words[end - 1].end
            };
            let (removed, inserted) = (span(&olds, hunk.before), span(&news, hunk.after));
            write(out, 2, &new[at..inserted.start]);
            write(out, 0, &old[removed]);
            write(out, 1, &new[inserted.clone()]);
            at = inserted.end;
        }
        write(out, 2, &new[at..]);
    }
    plain(out, rest);
    Ok(())
}

/// Shows two names as one, as in `src/{a.rs => b.rs}`.
pub fn between_names(old: &str, new: &str) -> String {
    if old.starts_with('"') || new.starts_with('"') {
        return format!("{old} => {new}");
    }
    let (one, other) = (old.as_bytes(), new.as_bytes());
    let mut start = 0;
    for (at, (left, right)) in one.iter().zip(other).enumerate() {
        if left != right {
            break;
        }
        if *left == b'/' {
            start = at + 1;
        }
    }
    // The end can share the last `/` of the start.
    let mut end = 0;
    let limit = start.saturating_sub(1);
    let mut len = 0;
    while len < one.len() - limit.min(one.len()) && len < other.len() - limit.min(other.len()) {
        len += 1;
        let (left, right) = (one[one.len() - len], other[other.len() - len]);
        if left != right {
            break;
        }
        if left == b'/' {
            end = len;
        }
    }
    if start == 0 && end == 0 {
        return format!("{old} => {new}");
    }
    let middle = |name: &str| match name.len().checked_sub(end) {
        Some(stop) if stop > start => name[start..stop].to_owned(),
        _ => String::new(),
    };
    format!(
        "{}{{{} => {}}}{}",
        &old[..start],
        middle(old),
        middle(new),
        &old[old.len() - end..]
    )
}

fn write_numbers(numbers: &[Numbers], shape: &Shape, git: &Git, out: &mut Vec<u8>) -> Result {
    for file in numbers {
        if file.is_unmerged {
            continue;
        }
        match file.is_binary {
            true => write!(out, "-\t-\t")?,
            false => write!(out, "{}\t{}\t", file.added, file.deleted)?,
        }
        if !shape.ends_with_null {
            writeln!(out, "{}", file.name)?;
            continue;
        }
        match &file.names {
            (name, None) => write!(out, "{}\0", git.listed(name.as_bstr(), shape))?,
            (name, Some(old)) => write!(out, "\0{old}\0{name}\0")?,
        }
    }
    Ok(())
}

/// The numbers with a small graph for each file.
fn write_stat(numbers: &[Numbers], shape: &Shape, indent: usize, out: &mut Vec<u8>) -> Result {
    let digits = |number: usize| number.max(1).ilog10() as usize + 1;
    let shown = shape.stat_count.unwrap_or(usize::MAX);
    let shown = &numbers[..numbers.len().min(shown)];
    let width_of = ristux_programs::format::width_of;
    let (mut longest, mut most, mut binary_width) = (0, 0, 0);
    for file in shown {
        longest = longest.max(width_of(&file.name));
        if file.is_unmerged {
            binary_width = binary_width.max(8);
        } else if file.is_binary {
            // "Bin a -> b bytes"
            let width = 14 + digits(file.added) + digits(file.deleted);
            binary_width = binary_width.max(width);
        } else {
            most = most.max(file.added + file.deleted);
        }
    }
    let mut digits = digits(most);
    if shown.iter().any(|file| file.is_binary) {
        digits = digits.max(3);
    }
    let mut width = match shape.stat_width {
        Some(width) => width,
        None => {
            let screen = std::env::var("COLUMNS")
                .ok()
                .and_then(|text| text.parse().ok());
            let screen = screen.or_else(|| ristux_programs::terminal::size(1).map(|size| size.1));
            screen
                .filter(|width| *width > 0)
                .unwrap_or(80)
                .saturating_sub(indent)
        }
    };
    width = width.max(16 + 6 + digits);
    let mut graph = match most + 4 > binary_width {
        true => most,
        false => binary_width - 4,
    };
    let mut name_width = longest.min(shape.stat_name_width.unwrap_or(usize::MAX));
    if name_width + digits + 6 + graph > width {
        if graph > (width * 3 / 8).saturating_sub(digits + 6) {
            graph = (width * 3 / 8).saturating_sub(digits + 6).max(6);
        }
        if name_width > width - digits - 6 - graph {
            name_width = width - digits - 6 - graph;
        } else {
            graph = width - digits - 6 - name_width;
        }
    }
    for file in shown {
        let mut name = file.name.as_str();
        let mut dots = "";
        let wide = width_of(name);
        let mut room = name_width;
        if name_width < wide {
            dots = "...";
            room = name_width.saturating_sub(3);
            while width_of(name) > room {
                let mut chars = name.chars();
                chars.next();
                name = chars.as_str();
            }
            if let Some(slash) = name.find('/') {
                name = &name[slash..];
            }
        }
        let padding = " ".repeat(room.saturating_sub(width_of(name)));
        write!(out, " {dots}{name}{padding} |")?;
        if file.is_unmerged {
            writeln!(out, " Unmerged")?;
            continue;
        }
        if file.is_binary {
            write!(out, " {:>digits$}", "Bin")?;
            if file.added + file.deleted > 0 {
                let old = shape.paint(RED, file.deleted);
                let new = shape.paint(GREEN, file.added);
                write!(out, " {old} -> {new} bytes")?;
            }
            writeln!(out)?;
            continue;
        }
        let total = file.added + file.deleted;
        let (mut added, mut deleted) = (file.added, file.deleted);
        if graph <= most {
            let scale = |number: usize| match number {
                0 => 0,
                _ => 1 + number * (graph - 1) / most,
            };
            let mut all = scale(total);
            if all < 2 && added > 0 && deleted > 0 {
                all = 2;
            }
            if added < deleted {
                added = scale(added);
                deleted = all - added;
            } else {
                deleted = scale(deleted);
                added = all - deleted;
            }
        }
        write!(out, " {total:>digits$}")?;
        if total > 0 {
            out.push(b' ');
        }
        for (color, sign, count) in [(GREEN, "+", added), (RED, "-", deleted)] {
            if count > 0 {
                write!(out, "{}", shape.paint(color, sign.repeat(count)))?;
            }
        }
        writeln!(out)?;
    }
    if shown.len() < numbers.len() {
        writeln!(out, " ...")?;
    }
    Ok(())
}

fn write_total(numbers: &[Numbers], _: &Shape, out: &mut Vec<u8>) -> Result {
    // Changes that do not count leave nothing to say.
    if numbers.is_empty() {
        return Ok(());
    }
    let files = numbers.iter().filter(|file| !file.is_unmerged).count();
    let text = || numbers.iter().filter(|file| !file.is_binary);
    let added: usize = text().map(|file| file.added).sum();
    let deleted: usize = text().map(|file| file.deleted).sum();
    write!(out, "{}", total_line(files, added, deleted))?;
    Ok(())
}

/// The last line of the numbers.
pub fn total_line(files: usize, added: usize, deleted: usize) -> String {
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let mut line = format!(" {files} file{} changed", plural(files));
    if files > 0 {
        if added > 0 || deleted == 0 {
            line += &format!(", {added} insertion{}(+)", plural(added));
        }
        if deleted > 0 || added == 0 {
            line += &format!(", {deleted} deletion{}(-)", plural(deleted));
        }
    }
    line.push('\n');
    line
}

/// A patch that has the whole content of both sides.
fn write_binary(loaded: &Loaded, out: &mut Vec<u8>) -> Result {
    const DIGITS: &[u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    writeln!(out, "GIT binary patch")?;
    for content in [&loaded.new, &loaded.old] {
        writeln!(out, "literal {}", content.len())?;
        let mut packer =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        packer.write_all(content)?;
        let mut packed = packer.finish()?;
        // The usual way to pack, as zlib names it.
        packed[1] = 0x9c;
        for line in packed.chunks(52) {
            let len = line.len() as u8;
            out.push(if len <= 26 {
                b'A' + len - 1
            } else {
                b'a' + len - 27
            });
            for group in line.chunks(4) {
                let mut bytes = [0; 4];
                bytes[..group.len()].copy_from_slice(group);
                let mut number = u32::from_be_bytes(bytes);
                let mut digits = [0; 5];
                for digit in digits.iter_mut().rev() {
                    *digit = DIGITS[(number % 85) as usize];
                    number /= 85;
                }
                out.extend_from_slice(&digits);
            }
            out.push(b'\n');
        }
        out.push(b'\n');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_renames() {
        assert_eq!(between_names("a", "b"), "a => b");
        assert_eq!(between_names("src/a.rs", "src/b.rs"), "src/{a.rs => b.rs}");
        assert_eq!(between_names("a/x/c", "a/y/c"), "a/{x => y}/c");
        assert_eq!(between_names("a/c", "a/b/c"), "a/{ => b}/c");
        assert_eq!(between_names("a/b/c", "a/c"), "a/{b => }/c");
        assert_eq!(between_names("b.txt", "x/b.txt"), "b.txt => x/b.txt");
    }

    #[test]
    fn totals() {
        assert_eq!(total_line(1, 1, 0), " 1 file changed, 1 insertion(+)\n");
        assert_eq!(
            total_line(2, 0, 0),
            " 2 files changed, 0 insertions(+), 0 deletions(-)\n"
        );
        assert_eq!(total_line(1, 0, 2), " 1 file changed, 2 deletions(-)\n");
    }
}
