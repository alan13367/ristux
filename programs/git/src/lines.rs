//! `git log -L`, which follows some lines of a file through the history.

use std::{collections::HashMap, io::Write, ops::Range};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    changes::{Filter, Renames, Side, Source},
    patch::{BOLD, CYAN, Change, GREEN, RED, Shape, lines_of},
    repository::{Git, extended_pattern},
    stop::{Result, fatal},
};

/// The lines of a file that matter, counted from 0, in their order.
#[derive(Clone, Debug, PartialEq)]
pub struct Traced {
    path: BString,
    ranges: Vec<Range<usize>>,
}

/// Puts ranges in order, and those that touch each other together.
pub fn tidy(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.retain(|range| !range.is_empty());
    ranges.sort_by_key(|range| range.start);
    let mut tidied: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match tidied.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => tidied.push(range),
        }
    }
    tidied
}

fn overlaps(one: &Range<usize>, other: &Range<usize>) -> bool {
    one.end > other.start && other.end > one.start
}

/// The same lines before the changes.
fn before(ranges: &[Range<usize>], changes: &[Change]) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    for range in ranges {
        let mut start = range.start;
        let mut shift = 0isize;
        let mut add = |part: Range<usize>, shift: isize| {
            let moved = |line: usize| line.saturating_add_signed(shift);
            found.push(moved(part.start)..moved(part.end));
        };
        for change in changes {
            if change.new.start >= range.end && !overlaps(range, &change.new) {
                break;
            }
            if overlaps(range, &change.new) {
                add(start..change.new.start.max(start), shift);
                start = change.new.end;
            }
            shift = change.old.end as isize - change.new.end as isize;
        }
        add(start..range.end.max(start), shift);
    }
    found.extend(
        changes
            .iter()
            .filter(|change| ranges.iter().any(|range| overlaps(range, &change.new)))
            .map(|change| change.old.clone()),
    );
    tidy(found)
}

/// Reads one end of a range, which counts from `from` on.
fn place(text: &str, lines: &[&[u8]], from: usize, is_end: bool) -> Result<usize> {
    let number = |text: &str| match text.parse::<usize>() {
        Ok(number) => Ok(number),
        Err(_) => fatal(format!(
            "-L argument not 'start,end:file' or ':funcname:file': {text}"
        )),
    };
    if text.is_empty() {
        return Ok(if is_end { lines.len() } else { 1 });
    }
    if let Some(pattern) = text.strip_prefix('/') {
        let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        let regex = extended_pattern(pattern, false)?;
        let found = lines[from.min(lines.len())..]
            .iter()
            .position(|line| regex.is_match(line.trim_end_with(|end| end == '\n')));
        return match found {
            Some(at) => Ok(from + at + 1),
            None => fatal(format!(
                "-L parameter '{pattern}' starting at line {}: no match",
                from + 1
            )),
        };
    }
    if is_end && let Some(count) = text.strip_prefix('+') {
        return Ok(from + number(count)?);
    }
    if is_end && let Some(count) = text.strip_prefix('-') {
        return Ok((from + 2).saturating_sub(number(count)?));
    }
    number(text)
}

/// Reads a range of lines, or the name of a function if it is an error.
pub fn range_of(
    range: std::result::Result<&str, &str>,
    lines: &[&[u8]],
    path: &BString,
) -> Result<Range<usize>> {
    match range {
        Ok(range) => {
            let (start, end) = range.split_once(',').unwrap_or((range, ""));
            let start = place(start, lines, 0, false)?.max(1);
            let end = place(end, lines, start - 1, true)?;
            if start > lines.len() {
                let count = lines.len();
                let end = if count == 1 { "" } else { "s" };
                return fatal(format!("file {path} has only {count} line{end}"));
            }
            let (start, end) = (start.min(end), start.max(end));
            Ok(start - 1..end.min(lines.len()))
        }
        Err(name) => {
            let regex = extended_pattern(name, false)?;
            let starts = |line: &&[u8]| {
                let first = line.first().copied().unwrap_or(b' ');
                first.is_ascii_alphabetic() || first == b'_' || first == b'$'
            };
            let start = lines
                .iter()
                .position(|line| starts(line) && regex.is_match(line));
            let Some(start) = start else {
                return fatal(format!(
                    "-L parameter '{name}' starting at line 1: no match"
                ));
            };
            let len = lines[start + 1..].iter().position(starts);
            Ok(start..len.map_or(lines.len(), |len| start + 1 + len))
        }
    }
}

impl Git {
    /// Reads the values of `-L` for a commit.
    pub fn traced(&self, values: &[&str], commit: ObjectId) -> Result<Vec<Traced>> {
        let mut found: Vec<Traced> = Vec::new();
        for value in values {
            let malformed = || {
                fatal(format!(
                    "-L argument not 'start,end:file' or ':funcname:file': {value}"
                ))
            };
            let (range, path) = match value.strip_prefix(':') {
                Some(rest) => match rest.split_once(':') {
                    Some((name, path)) => (Err(name), path),
                    None => return malformed(),
                },
                None => match value.rsplit_once(':') {
                    Some((range, path)) => (Ok(range), path),
                    None => return malformed(),
                },
            };
            let path = self.name(path)?;
            let tree = self.tree_of(commit)?;
            let Some(content) = self.content_at(tree, &path)? else {
                return fatal(format!("There is no path {path} in the commit"));
            };
            let lines = lines_of(&content);
            let range = range_of(range, &lines, &path)?;
            match found.iter_mut().find(|one| one.path == path) {
                Some(known) => {
                    known.ranges.push(range);
                    known.ranges = tidy(std::mem::take(&mut known.ranges));
                }
                None => found.push(Traced {
                    path,
                    ranges: vec![range],
                }),
            }
        }
        Ok(found)
    }

    /// The file with a name in a tree.
    pub fn content_at(&self, tree: ObjectId, path: &BString) -> Result<Option<Vec<u8>>> {
        let tree = self.repo.find_tree(tree)?;
        let entry = tree.lookup_entry(path.split_str("/"))?;
        Ok(match entry {
            Some(entry) if !entry.mode().is_tree() => Some(self.content(&Side {
                path: path.clone(),
                mode: u32::from(entry.mode().value()),
                id: Some(entry.object_id()),
            })?),
            _ => None,
        })
    }

    /// Goes from a commit to its parents. Gives the patch, if the lines changed here.
    pub fn trace(
        &self,
        traced: &mut HashMap<ObjectId, Vec<Traced>>,
        commit: ObjectId,
        shape: &Shape,
    ) -> Result<Option<Vec<u8>>> {
        let Some(files) = traced.remove(&commit) else {
            return Ok(None);
        };
        let info = self.info(commit)?;
        let parents = info.parents.clone();
        let mut out = Vec::new();
        let mut is_changed = false;
        let mut older = Vec::new();
        for parent in parents
            .iter()
            .copied()
            .map(Some)
            .chain(parents.is_empty().then_some(None))
        {
            let mut left = Vec::new();
            let mut is_same = true;
            for file in &files {
                let differs =
                    self.trace_file(file, parent, info.tree, shape, &mut left, &mut out)?;
                is_same &= !differs;
            }
            if is_same && parents.len() > 1 {
                // This parent has all of it, so the others do not matter.
                older = vec![(parent, left)];
                out.clear();
                is_changed = false;
                break;
            }
            is_changed |= !is_same;
            older.push((parent, left));
        }
        for (parent, files) in older {
            let Some(parent) = parent else {
                continue;
            };
            let known = traced.entry(parent).or_default();
            for file in files.into_iter().filter(|file| !file.ranges.is_empty()) {
                match known.iter_mut().find(|one| one.path == file.path) {
                    Some(one) => {
                        one.ranges.extend(file.ranges);
                        one.ranges = tidy(std::mem::take(&mut one.ranges));
                    }
                    None => known.push(file),
                }
            }
        }
        Ok((is_changed && parents.len() < 2).then_some(out))
    }

    fn trace_file(
        &self,
        file: &Traced,
        parent: Option<ObjectId>,
        tree: ObjectId,
        shape: &Shape,
        left: &mut Vec<Traced>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let new = self.content_at(tree, &file.path)?.unwrap_or_default();
        let old_tree = parent
            .map(|id| self.info(id))
            .transpose()?
            .map(|info| info.tree);
        let mut old_path = file.path.clone();
        let mut old = match old_tree {
            Some(tree) => self.content_at(tree, &old_path)?,
            None => None,
        };
        if old.is_none() && old_tree.is_some() {
            // It may have had another name.
            let source = Source::Tree(old_tree);
            let mut all = Filter::new(self, &[])?;
            let pairs = self.compare(source, Source::Tree(Some(tree)), &mut all)?;
            let pairs = self.find_renames(pairs, source, &Renames::default())?;
            let pair = pairs.iter().find(|pair| pair.path() == file.path.as_bstr());
            if let Some(side) = pair.and_then(|pair| pair.old.as_ref()) {
                old_path.clone_from(&side.path);
                old = Some(self.content(side)?);
            }
        }
        let is_new = old.is_none();
        let old = old.unwrap_or_default();
        let (old, new) = (lines_of(&old), lines_of(&new));
        let changes = shape.changes(&old, &new);
        left.push(Traced {
            path: old_path.clone(),
            ranges: before(&file.ranges, &changes),
        });
        let touched: Vec<&Change> = changes
            .iter()
            .filter(|change| file.ranges.iter().any(|range| overlaps(range, &change.new)))
            .collect();
        if touched.is_empty() {
            return Ok(false);
        }
        let from = if is_new {
            "/dev/null".into()
        } else {
            format!("{}{old_path}", shape.old_prefix)
        };
        for line in [
            format!(
                "diff --git {}{old_path} {}{}",
                shape.old_prefix, shape.new_prefix, file.path
            ),
            format!("--- {from}"),
            format!("+++ {}{}", shape.new_prefix, file.path),
        ] {
            writeln!(out, "{}", shape.paint(BOLD, line))?;
        }
        for range in &file.ranges {
            let here: Vec<&&Change> = touched
                .iter()
                .filter(|change| overlaps(range, &change.new))
                .collect();
            let (Some(first), Some(last)) = (here.first(), here.last()) else {
                continue;
            };
            let start = first.old.start - first.new.start.saturating_sub(range.start);
            let end = last.old.end + range.end.saturating_sub(last.new.end);
            let start_shown = if end == 0 { 0 } else { start + 1 };
            let place = format!(
                "@@ -{start_shown},{} +{},{} @@",
                end - start,
                range.start + 1,
                range.len()
            );
            writeln!(out, "{}", shape.paint(CYAN, place))?;
            let mut at = range.start;
            let mut write = |sign: char, color: &str, lines: &[&[u8]]| -> Result {
                for line in lines {
                    let text = line.trim_end_with(|end| end == '\n');
                    writeln!(
                        out,
                        "{}",
                        shape.paint(color, format!("{sign}{}", text.as_bstr()))
                    )?;
                    if !line.ends_with(b"\n") {
                        writeln!(out, "\\ No newline at end of file")?;
                    }
                }
                Ok(())
            };
            for change in here {
                write(' ', "", &new[at..change.new.start.max(at)])?;
                at = at.max(change.new.start);
                write('-', RED, &old[change.old.clone()])?;
                let stop = change.new.end.min(range.end).max(at);
                write('+', GREEN, &new[at..stop])?;
                at = stop;
            }
            write(' ', "", &new[at..range.end])?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_go_back() {
        let change = |old, new| Change { old, new };
        // Two lines came before, so the same ones were two higher.
        assert_eq!(before(&[10..12], &[change(3..3, 3..5)]), [8..10]);
        // A changed line is followed to what it was.
        assert_eq!(before(&[4..8], &[change(5..8, 5..6)]), [4..10]);
        // New lines were nowhere.
        assert!(before(&[4..6], &[change(4..4, 4..6)]).is_empty());
    }
}
