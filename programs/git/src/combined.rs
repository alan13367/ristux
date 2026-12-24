//! The difference between a merge and all of its parents.

use std::io::Write;

use gix::{ObjectId, bstr::ByteSlice};

use crate::{
    changes::{Pair, Side},
    names,
    patch::{BOLD, CYAN, GREEN, RED, Shape, is_binary, lines_of},
    repository::Git,
    stop::Result,
};

/// A file of a merge, as each parent has it.
pub struct Joined {
    pub parents: Vec<Option<Side>>,
    pub result: Option<Side>,
    /// The letter for each parent.
    pub letters: String,
}

/// Lines that are gone, with a bit for each parent that had them.
type Gone<'a> = Vec<(&'a [u8], u32)>;

/// A line of the result, or the end of it.
#[derive(Default)]
struct Place<'a> {
    /// Lines that were before this one.
    gone: Gone<'a>,
    /// A bit for each parent that does not have this line.
    added: u32,
}

/// Puts the missing lines of another parent into those that are known, so that equal ones are
/// shown once.
fn join<'a>(known: Gone<'a>, more: &[&'a [u8]], bit: u32) -> Gone<'a> {
    let (rows, columns) = (known.len(), more.len());
    let mut lens = vec![vec![0usize; columns + 1]; rows + 1];
    for i in 0..rows {
        for j in 0..columns {
            lens[i + 1][j + 1] = match known[i].0 == more[j] {
                true => lens[i][j] + 1,
                false => lens[i + 1][j].max(lens[i][j + 1]),
            };
        }
    }
    let (mut i, mut j) = (rows, columns);
    let mut joined = Vec::with_capacity(rows + columns);
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && known[i - 1].0 == more[j - 1] {
            joined.push((known[i - 1].0, known[i - 1].1 | bit));
            (i, j) = (i - 1, j - 1);
        } else if j > 0 && (i == 0 || lens[i][j - 1] >= lens[i - 1][j]) {
            joined.push((more[j - 1], bit));
            j -= 1;
        } else {
            joined.push(known[i - 1]);
            i -= 1;
        }
    }
    joined.reverse();
    joined
}

impl Git {
    /// The files that differ from every parent.
    pub fn joined(&self, by_parent: Vec<Vec<Pair>>) -> Vec<Joined> {
        let count = by_parent.len();
        let mut parents = by_parent.into_iter();
        let mut found: Vec<Joined> = Vec::new();
        for pair in parents.next().unwrap_or_default() {
            found.push(Joined {
                letters: pair.letter().to_string(),
                parents: vec![pair.old],
                result: pair.new,
            });
        }
        for pairs in parents {
            for pair in pairs {
                let path = pair.path().to_owned();
                let known = found.iter_mut().find(|one| one.path() == path.as_bstr());
                if let Some(known) = known {
                    known.letters.push(pair.letter());
                    known.parents.push(pair.old);
                }
            }
            let len = found.iter().map(|one| one.parents.len()).max().unwrap_or(0);
            found.retain(|one| one.parents.len() == len);
        }
        found.retain(|one| one.parents.len() == count);
        found
    }

    /// Shows a file with a column for each parent. When `is_dense`, parts that are taken from
    /// one parent as they are do not appear.
    pub fn write_joined(
        &self,
        file: &Joined,
        is_dense: bool,
        shape: &Shape,
        out: &mut Vec<u8>,
    ) -> Result {
        let read = |side: &Option<Side>| match side {
            Some(side) => self.content(side),
            None => Ok(Vec::new()),
        };
        let result = read(&file.result)?;
        let parents: Vec<Vec<u8>> = file.parents.iter().map(read).collect::<Result<_>>()?;
        let count = parents.len();
        let all = (1u32 << count) - 1;
        let id = |side: &Option<Side>, content: &[u8]| -> Result<ObjectId> {
            Ok(match side {
                None => self.repo.object_hash().null(),
                Some(Side { id: Some(id), .. }) => *id,
                Some(_) => self.id_of(content)?,
            })
        };
        let quote = |prefix: &str| {
            let mut name = gix::bstr::BString::from(prefix);
            name.extend_from_slice(file.path());
            names::quote(name.as_bstr(), self.flag("core.quotePath", true), false)
        };
        let word = if is_dense { "cc" } else { "combined" };
        let mut head = vec![format!("diff --{word} {}", quote(""))];
        let mut ids = Vec::new();
        for (side, content) in file.parents.iter().zip(&parents) {
            ids.push(self.abbreviate(id(side, content)?, shape));
        }
        let new = self.abbreviate(id(&file.result, &result)?, shape);
        head.push(format!("index {}..{new}", ids.join(",")));
        let mode = file.result.as_ref().map_or(0, |side| side.mode);
        let modes: Vec<u32> = file
            .parents
            .iter()
            .map(|side| side.as_ref().map_or(0, |side| side.mode))
            .collect();
        let list: Vec<String> = modes.iter().map(|mode| format!("{mode:06o}")).collect();
        let is_new = modes.iter().all(|mode| *mode == 0);
        if file.result.is_none() {
            head.push(format!("deleted file mode {}", list.join(",")));
        } else if is_new {
            head.push(format!("new file mode {mode:06o}"));
        } else if modes.iter().any(|one| *one != mode) {
            head.push(format!("mode {}..{mode:06o}", list.join(",")));
        }
        let mut body = Vec::new();
        if !shape.as_text && (is_binary(&result) || parents.iter().any(|one| is_binary(one))) {
            writeln!(body, "Binary files differ")?;
        } else {
            let lines = lines_of(&result);
            let olds: Vec<Vec<&[u8]>> = parents.iter().map(|one| lines_of(one)).collect();
            write_places(&lines, &olds, all, is_dense, shape, &mut body)?;
            if !body.is_empty() {
                let nothing = || gix::bstr::BString::from("/dev/null");
                let from = if is_new {
                    nothing()
                } else {
                    quote(&shape.old_prefix)
                };
                let to = match file.result {
                    None => nothing(),
                    Some(_) => quote(&shape.new_prefix),
                };
                head.push(format!("--- {from}"));
                head.push(format!("+++ {to}"));
            }
        }
        // Nothing is said about a file that only took parts of its parents.
        if body.is_empty() && is_dense && modes.iter().all(|one| *one == mode) {
            return Ok(());
        }
        for line in head {
            writeln!(out, "{}", shape.paint(BOLD, line))?;
        }
        out.append(&mut body);
        Ok(())
    }
}

impl Joined {
    pub fn path(&self) -> &gix::bstr::BStr {
        let sides = std::iter::once(&self.result).chain(&self.parents);
        let side = sides.flatten().next();
        side.map_or("".into(), |side| side.path.as_bstr())
    }
}

fn write_places(
    lines: &[&[u8]],
    olds: &[Vec<&[u8]>],
    all: u32,
    is_dense: bool,
    shape: &Shape,
    out: &mut Vec<u8>,
) -> Result {
    let mut places: Vec<Place<'_>> = Vec::new();
    places.resize_with(lines.len() + 1, Place::default);
    // Where the line of a parent is that belongs to each place.
    let mut starts: Vec<Vec<usize>> = Vec::new();
    for (parent, old) in olds.iter().enumerate() {
        let bit = 1 << parent;
        let mut start = vec![0usize; lines.len() + 2];
        let (mut at, mut from) = (0, 0);
        for change in shape.changes(old, lines) {
            while at < change.new.start {
                start[at] = from;
                (at, from) = (at + 1, from + 1);
            }
            let gone = &old[change.old.clone()];
            // Lines that went are shown before those that came.
            let known = std::mem::take(&mut places[change.new.start].gone);
            places[change.new.start].gone = join(known, gone, bit);
            start[at] = from;
            from = change.old.end;
            for place in change.new {
                places[place].added |= bit;
                if place > at {
                    start[place] = from;
                }
                at = place + 1;
            }
        }
        while at <= lines.len() {
            start[at] = from;
            (at, from) = (at + 1, from + 1);
        }
        start[lines.len() + 1] = old.len();
        starts.push(start);
    }
    let is_changed = |place: &Place<'_>| place.added != 0 || !place.gone.is_empty();
    let mut wanted: Vec<bool> = places.iter().map(is_changed).collect();
    // A place that only has missing lines before it is itself one of those around them.
    let tail = |end: usize| end - usize::from(places[end - 1].added == 0);
    let len = places.len();
    if is_dense {
        let mut start = 0;
        while start < len {
            if !wanted[start] {
                start += 1;
                continue;
            }
            // Changes that are close to each other are judged together.
            let mut end = start + 1;
            loop {
                while end < len && wanted[end] {
                    end += 1;
                }
                let far = (tail(end) + shape.context).min(len);
                match (end..far).rfind(|at| wanted[*at]) {
                    Some(next) => end = next + 1,
                    None => break,
                }
            }
            let mut masks = places[start..end].iter().flat_map(|place| {
                let gone = place.gone.iter().map(|line| line.1);
                gone.chain((place.added != 0).then_some(place.added))
            });
            let first = masks.next().unwrap_or(all);
            if first != all && masks.all(|mask| mask == first) {
                wanted[start..end].fill(false);
            }
            start = end;
        }
    }
    // Adds the lines around the changes. Those before a change do not show what is missing.
    let mut hides_gone = vec![false; len];
    let next = |wanted: &[bool], from: usize, is_wanted: bool| {
        (from..len)
            .find(|at| wanted[*at] == is_wanted)
            .unwrap_or(len)
    };
    let mut at = next(&wanted, 0, true);
    while at < len {
        for before in at.saturating_sub(shape.context)..at {
            hides_gone[before] |= !wanted[before];
            wanted[before] = true;
        }
        loop {
            let end = next(&wanted, at, false);
            if end == len {
                at = len;
                break;
            }
            let following = next(&wanted, end, true);
            let end = tail(end);
            if following < len && following < end + shape.context {
                wanted[end..following].fill(true);
                at = following;
                continue;
            }
            at = following;
            wanted[end..(end + shape.context).min(len)].fill(true);
            break;
        }
    }
    let count = olds.len();
    let mut start = 0;
    while let Some(from) = (start..len).find(|at| wanted[*at]) {
        let stop = next(&wanted, from, false);
        // The place after the last line has only lines that are gone.
        let to = stop.min(lines.len());
        let signs = "@".repeat(count + 1);
        let mut place = signs.clone();
        for start in &starts {
            place += &format!(" -{},{}", start[from] + 1, start[stop] - start[from]);
        }
        place += &format!(" +{},{} {signs}", from + 1, to - from);
        write!(out, "{}", shape.paint(CYAN, place))?;
        // Only lines that are not shown give a heading, and one letter less than there is room.
        let is_start = |line: &&&[u8]| {
            let first = line.first().copied().unwrap_or(b' ');
            first.is_ascii_alphabetic() || first == b'_' || first == b'$'
        };
        let heading = lines[start..from.max(start)].iter().rev().find(is_start);
        let heading = heading.copied().unwrap_or_default();
        let text = heading[..heading.len().min(40)].trim_end();
        if !text.is_empty() {
            let text = text[..text.len() - 1].as_bstr();
            write!(
                out,
                "{}",
                shape.paint("", format!(" {}", shape.paint("", text)))
            )?;
        }
        out.push(b'\n');
        let mut write = |signs: String, color: &str, line: &[u8]| -> Result {
            let (text, has_end) = match line.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (line, false),
            };
            out.extend_from_slice(if shape.color { color.as_bytes() } else { b"" });
            out.extend_from_slice(signs.as_bytes());
            out.extend_from_slice(text);
            out.extend_from_slice(if shape.color { b"\x1b[m" } else { b"" });
            out.push(b'\n');
            if !has_end {
                out.extend_from_slice(" ".repeat(count).as_bytes());
                out.extend_from_slice(b"\\ No newline at end of file\n");
            }
            Ok(())
        };
        let columns = |mask: u32, sign: char| -> String {
            let sign = |parent: usize| {
                if mask & (1u32 << parent) != 0 {
                    sign
                } else {
                    ' '
                }
            };
            (0..count).map(sign).collect()
        };
        for at in from..stop {
            for (line, mask) in places[at].gone.iter().filter(|_| !hides_gone[at]) {
                write(columns(*mask, '-'), RED, line)?;
            }
            if at < lines.len() {
                let mask = places[at].added;
                let color = if mask == 0 { "" } else { GREEN };
                write(columns(mask, '+'), color, lines[at])?;
            }
        }
        start = stop;
    }
    Ok(())
}
