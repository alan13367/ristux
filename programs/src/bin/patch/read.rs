//! Takes the changes out of a text that `diff` or `git` has written. What is between them, such
//! as the text of an email, does not matter.

use ristux_programs::format::unquote_name;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Both,
    Old,
    New,
}

#[derive(Clone, Debug, Default)]
pub struct Hunk {
    pub old_start: usize,
    pub new_start: usize,
    pub lines: Vec<(Mark, Vec<u8>)>,
    /// What follows the place in the first line, usually the name of a function.
    pub title: Vec<u8>,
}

impl Hunk {
    pub fn side(&self, side: Mark) -> impl DoubleEndedIterator<Item = &[u8]> {
        let lines = self.lines.iter();
        lines
            .filter(move |line| line.0 == Mark::Both || line.0 == side)
            .map(|line| line.1.as_slice())
    }

    pub fn len(&self, side: Mark) -> usize {
        self.side(side).count()
    }

    /// The same change backwards.
    pub fn turn(&mut self) {
        std::mem::swap(&mut self.old_start, &mut self.new_start);
        for line in &mut self.lines {
            line.0 = match line.0 {
                Mark::Both => Mark::Both,
                Mark::Old => Mark::New,
                Mark::New => Mark::Old,
            };
        }
        // Lines that go are always written before those that come.
        for group in self
            .lines
            .chunk_by_mut(|left, right| (left.0 == Mark::Both) == (right.0 == Mark::Both))
        {
            group.sort_by_key(|line| line.0 == Mark::New);
        }
    }
}

/// The name of a file in a header, and whether its time says that it does not exist.
#[derive(Clone, Debug, Default)]
pub struct Name {
    pub text: Vec<u8>,
    /// The time, with the tab before it.
    pub time: Vec<u8>,
    pub is_missing: bool,
}

/// The changes of one file.
#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub old: Option<Name>,
    pub new: Option<Name>,
    pub index: Option<Name>,
    pub hunks: Vec<Hunk>,
    /// What only `git` says.
    pub from_git: bool,
    pub new_mode: Option<u32>,
    pub is_created: bool,
    pub is_deleted: bool,
    pub is_moved: bool,
    pub is_copied: bool,
    pub is_binary: bool,
    /// Where the patch begins in the text, and where its first change does, counted in lines.
    pub start: usize,
    pub first_line: usize,
    pub is_context: bool,
}

pub struct Reader<'a> {
    pub lines: Vec<&'a [u8]>,
    at: usize,
}

fn name(text: &[u8]) -> Name {
    let text = text.trim_ascii_start();
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let text = text.strip_suffix(b"\r").unwrap_or(text);
    let (name, rest) = match unquote_name(text) {
        Some((name, len)) => (name, &text[len..]),
        None => {
            // The time follows after a tab. Others put it after a blank.
            let tab = text.iter().position(|byte| *byte == b'\t');
            let end = tab.or_else(|| {
                let is_time = |at: &usize| {
                    let rest = &text[*at..];
                    rest.len() > 11
                        && rest[0] == b' '
                        && rest[1..5].iter().all(u8::is_ascii_digit)
                        && rest[5] == b'-'
                };
                (0..text.len()).find(is_time)
            });
            let end = end.unwrap_or(text.len());
            (text[..end].trim_ascii_end().to_vec(), &text[end..])
        }
    };
    let time = String::from_utf8_lossy(rest);
    let is_epoch = ["1970-01-01 00:00:00", "Thu Jan  1 00:00:00 1970"]
        .iter()
        .any(|epoch| time.contains(epoch));
    let is_epoch = is_epoch && !time.contains('+') || is_epoch && time.contains("+0000");
    Name {
        is_missing: name == b"/dev/null" || is_epoch,
        text: name,
        time: rest.to_vec(),
    }
}

/// Reads `12` or `12,3`, and gives what follows.
fn range(text: &[u8]) -> Option<(usize, Option<usize>, &[u8])> {
    let digits = |text: &[u8]| text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let number = |text: &[u8]| str::from_utf8(text).ok()?.parse().ok();
    let len = digits(text);
    let first = number(&text[..len])?;
    let rest = &text[len..];
    let Some(more) = rest.strip_prefix(b",") else {
        return Some((first, None, rest));
    };
    let len = digits(more);
    Some((first, Some(number(&more[..len])?), &more[len..]))
}

/// The places in the first line of a change of `diff -u`.
fn unified_places(line: &[u8]) -> Option<([usize; 4], &[u8])> {
    let (old, old_len, rest) = range(line.strip_prefix(b"@@ -")?)?;
    let (new, new_len, rest) = range(rest.strip_prefix(b" +")?)?;
    let rest = rest.strip_prefix(b" @@")?;
    Some(([old, old_len.unwrap_or(1), new, new_len.unwrap_or(1)], rest))
}

/// The line of a change of the usual `diff`, such as `3,4c5`.
fn normal_places(line: &[u8]) -> Option<(usize, usize, u8, usize, usize)> {
    let (old, old_end, rest) = range(line)?;
    let (letter, rest) = rest.split_first()?;
    let (new, new_end, rest) = range(rest)?;
    let is_end = rest.trim_ascii().is_empty();
    (is_end && b"acd".contains(letter)).then(|| {
        (
            old,
            old_end.unwrap_or(old),
            *letter,
            new,
            new_end.unwrap_or(new),
        )
    })
}

impl<'a> Reader<'a> {
    pub fn new(text: &'a [u8]) -> Self {
        Self {
            lines: text.split_inclusive(|byte| *byte == b'\n').collect(),
            at: 0,
        }
    }

    fn line(&self, ahead: usize) -> &'a [u8] {
        self.lines.get(self.at + ahead).copied().unwrap_or_default()
    }

    /// The changes of the next file, or nothing at the end.
    pub fn next(&mut self) -> Result<Option<Patch>, String> {
        let mut patch = Patch {
            start: self.at,
            ..Patch::default()
        };
        while self.at < self.lines.len() {
            let line = self.line(0);
            let next = self.line(1);
            if line.starts_with(b"diff --git ") {
                if patch.from_git && self.is_complete(&patch) {
                    return Ok(Some(patch));
                }
                patch = Patch {
                    start: patch.start,
                    from_git: true,
                    ..Patch::default()
                };
                self.git_names(&line[11..], &mut patch);
            } else if let Some(text) = line.strip_prefix(b"Index:") {
                patch.index = Some(name(text));
            } else if patch.from_git && self.git_line(line, &mut patch) {
                // Nothing more to do.
            } else if line.starts_with(b"--- ")
                && next.starts_with(b"+++ ")
                && self.line(2).starts_with(b"@@ -")
            {
                patch.old = Some(name(&line[4..]));
                patch.new = Some(name(&next[4..]));
                self.at += 2;
                return self.hunks(patch, Self::unified).map(Some);
            } else if line.starts_with(b"*** ")
                && next.starts_with(b"--- ")
                && self.line(2).starts_with(b"***************")
            {
                patch.old = Some(name(&line[4..]));
                patch.new = Some(name(&next[4..]));
                patch.is_context = true;
                self.at += 2;
                return self.hunks(patch, Self::context).map(Some);
            } else if unified_places(line).is_some() && (patch.index.is_some() || !patch.from_git) {
                return self.hunks(patch, Self::unified).map(Some);
            } else if normal_places(line).is_some()
                && (next.starts_with(b"< ") || next.starts_with(b"> "))
            {
                return self.hunks(patch, Self::normal).map(Some);
            }
            self.at += 1;
        }
        Ok((patch.from_git && self.is_complete(&patch)).then_some(patch))
    }

    /// Whether a part of `git` does something without changes of lines.
    fn is_complete(&self, patch: &Patch) -> bool {
        patch.is_created
            || patch.is_deleted
            || patch.is_moved
            || patch.is_copied
            || patch.is_binary
            || patch.new_mode.is_some()
    }

    fn git_names(&self, line: &[u8], patch: &mut Patch) {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let (old, new) = match unquote_name(line) {
            Some((old, len)) => (old, name(&line[len..]).text),
            // Without quotes, both names are the same apart from the first letter.
            None => {
                let middle = line.len() / 2;
                let is_even = line.get(middle) == Some(&b' ')
                    && line.get(1..middle) == line.get(middle + 2..);
                let at = if is_even {
                    Some(middle)
                } else {
                    line.iter().position(|byte| *byte == b' ')
                };
                let Some(at) = at else {
                    return;
                };
                (line[..at].to_vec(), line[at + 1..].to_vec())
            }
        };
        patch.old = Some(Name {
            text: old,
            ..Name::default()
        });
        patch.new = Some(Name {
            text: new,
            ..Name::default()
        });
    }

    fn git_line(&self, line: &[u8], patch: &mut Patch) -> bool {
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end();
        let mode = |text: &str| u32::from_str_radix(text, 8).ok();
        // These names have no letter in front, which the option `-p` would take away.
        let whole = |text: &str| {
            Some(Name {
                text: [b"a/", name(text.as_bytes()).text.as_slice()].concat(),
                ..Name::default()
            })
        };
        if let Some(text) = text.strip_prefix("new file mode ") {
            patch.is_created = true;
            patch.new_mode = mode(text);
        } else if text.starts_with("deleted file mode ") {
            patch.is_deleted = true;
        } else if let Some(text) = text.strip_prefix("new mode ") {
            patch.new_mode = mode(text);
        } else if let Some(text) = text.strip_prefix("rename from ") {
            patch.is_moved = true;
            patch.old = whole(text);
        } else if let Some(text) = text.strip_prefix("rename to ") {
            patch.new = whole(text);
        } else if let Some(text) = text.strip_prefix("copy from ") {
            patch.is_copied = true;
            patch.old = whole(text);
        } else if let Some(text) = text.strip_prefix("copy to ") {
            patch.new = whole(text);
        } else if text == "GIT binary patch" || text.starts_with("Binary files ") {
            patch.is_binary = true;
        } else {
            return false;
        }
        true
    }

    fn hunks(
        &mut self,
        mut patch: Patch,
        read: impl Fn(&mut Self) -> Result<Option<Hunk>, String>,
    ) -> Result<Patch, String> {
        patch.first_line = self.at;
        while let Some(hunk) = read(self)? {
            patch.hunks.push(hunk);
        }
        Ok(patch)
    }

    fn broken<T>(&self) -> Result<T, String> {
        let line = String::from_utf8_lossy(self.line(0)).trim_end().to_owned();
        Err(format!(
            "**** malformed patch at line {}: {line}\n",
            self.at + 1
        ))
    }

    /// Applies `\ No newline at end of file` to the line before.
    fn end(&mut self, line: &mut Vec<u8>) {
        if self.line(0).starts_with(b"\\ ") {
            self.at += 1;
            if line.ends_with(b"\n") {
                line.pop();
            }
        }
    }

    fn unified(&mut self) -> Result<Option<Hunk>, String> {
        let Some(([old, old_len, new, new_len], title)) = unified_places(self.line(0)) else {
            return Ok(None);
        };
        self.at += 1;
        let mut hunk = Hunk {
            old_start: old,
            new_start: new,
            lines: Vec::new(),
            title: title.trim_ascii_end().to_vec(),
        };
        let (mut old_left, mut new_left) = (old_len, new_len);
        while old_left > 0 || new_left > 0 {
            let line = self.line(0);
            let (mark, text) = match line.first() {
                Some(b' ') => (Mark::Both, &line[1..]),
                Some(b'-') => (Mark::Old, &line[1..]),
                Some(b'+') => (Mark::New, &line[1..]),
                // Blanks at the end get lost in emails.
                Some(b'\n' | b'\r' | b'\t') => (Mark::Both, line),
                None if old_left == new_left && self.at >= self.lines.len() && old_left < 3 => {
                    // Empty lines at the end, too.
                    (Mark::Both, b"\n".as_slice())
                }
                None => return Err(String::from("**** unexpected end of file in patch\n")),
                _ => return self.broken(),
            };
            let has_old = mark != Mark::New;
            let has_new = mark != Mark::Old;
            if has_old && old_left == 0 || has_new && new_left == 0 {
                return self.broken();
            }
            old_left -= usize::from(has_old);
            new_left -= usize::from(has_new);
            self.at += 1;
            let mut text = text.to_vec();
            self.end(&mut text);
            hunk.lines.push((mark, text));
        }
        Ok(Some(hunk))
    }

    fn context(&mut self) -> Result<Option<Hunk>, String> {
        let line = self.line(0);
        let Some(title) = line.strip_prefix(b"***************") else {
            return Ok(None);
        };
        self.at += 1;
        let mut hunk = Hunk {
            title: title.trim_ascii_end().to_vec(),
            ..Hunk::default()
        };
        let mut sides = [Vec::new(), Vec::new()];
        let mut lens = [0, 0];
        for (at, (sign, end)) in [(b"*** ", b" ****"), (b"--- ", b" ----")]
            .into_iter()
            .enumerate()
        {
            let place = self.line(0).strip_prefix(sign).and_then(range);
            let Some((first, last, rest)) = place.filter(|(.., rest)| rest.starts_with(end)) else {
                return self.broken();
            };
            let _ = rest;
            self.at += 1;
            // A single number is one line, or the place where none is.
            let last = last.unwrap_or(first);
            lens[at] = if first == 0 {
                0
            } else {
                last + 1 - first.min(last + 1)
            };
            if at == 0 {
                hunk.old_start = first;
            } else {
                hunk.new_start = first;
            }
            while let Some((sign, text)) = self.line(0).split_at_checked(2) {
                if !matches!(sign, b"  " | b"! " | b"- " | b"+ ")
                    || self.line(0).starts_with(end.trim_ascii())
                {
                    break;
                }
                self.at += 1;
                let mut text = text.to_vec();
                self.end(&mut text);
                sides[at].push((sign[0], text));
            }
        }
        let [old, new] = &mut sides;
        // A side without changes is left out, because it is the same as the other one.
        let plain = |lines: &[(u8, Vec<u8>)]| {
            lines
                .iter()
                .filter(|line| line.0 == b' ')
                .cloned()
                .collect::<Vec<_>>()
        };
        if old.is_empty() && lens[0] > 0 {
            *old = plain(new);
        }
        if new.is_empty() && lens[1] > 0 {
            *new = plain(old);
        }
        if old.is_empty() {
            hunk.old_start = lens[0].max(hunk.old_start);
        }
        let (mut old, mut new) = (old.iter().peekable(), new.iter().peekable());
        while old.peek().is_some() || new.peek().is_some() {
            while let Some((_, text)) = old.next_if(|line| line.0 != b' ') {
                hunk.lines.push((Mark::Old, text.clone()));
            }
            while let Some((_, text)) = new.next_if(|line| line.0 != b' ') {
                hunk.lines.push((Mark::New, text.clone()));
            }
            match (old.next(), new.next()) {
                (Some((_, left)), Some((_, right))) if left == right => {
                    hunk.lines.push((Mark::Both, left.clone()));
                }
                (None, None) => {}
                _ => return self.broken(),
            }
        }
        Ok(Some(hunk))
    }

    fn normal(&mut self) -> Result<Option<Hunk>, String> {
        let Some((old, old_end, letter, new, new_end)) = normal_places(self.line(0)) else {
            return Ok(None);
        };
        self.at += 1;
        let mut hunk = Hunk {
            old_start: old,
            new_start: new,
            ..Hunk::default()
        };
        let removed = if letter == b'a' {
            0
        } else {
            old_end + 1 - old.min(old_end + 1)
        };
        let added = if letter == b'd' {
            0
        } else {
            new_end + 1 - new.min(new_end + 1)
        };
        for (mark, sign, count) in [(Mark::Old, b"< ", removed), (Mark::New, b"> ", added)] {
            if mark == Mark::New && letter == b'c' {
                if !self.line(0).starts_with(b"---") {
                    return self.broken();
                }
                self.at += 1;
            }
            for _ in 0..count {
                let Some(text) = self.line(0).strip_prefix(sign) else {
                    return self.broken();
                };
                self.at += 1;
                let mut text = text.to_vec();
                self.end(&mut text);
                hunk.lines.push((mark, text));
            }
        }
        Ok(Some(hunk))
    }
}
