//! Moves groups of changed lines to where people expect them. A group can often go up or down
//! without changing what the patch does, as when a function is added between others.
//!
//! The rules and numbers are those of Git, so that patches come out the same.

/// Lines in a row that are only in one version, or the place between two equal lines.
#[derive(Clone, Copy)]
struct Group {
    start: usize,
    end: usize,
}

/// One version of a file.
struct Version<'a> {
    lines: &'a [&'a [u8]],
    /// Lines with the same number count as equal.
    keys: &'a [u32],
    is_changed: &'a mut [bool],
}

const FARTHEST: usize = 100;
const MOST_BLANKS: usize = 20;
const DEEPEST: i32 = 200;

/// The indentation of a line, or `None` if it is blank.
fn indent(line: &[u8]) -> Option<i32> {
    let mut found = 0;
    for byte in line {
        match byte {
            b' ' => found += 1,
            b'\t' => found += 8 - found % 8,
            byte if byte.is_ascii_whitespace() || *byte == 0x0b => {}
            _ => return Some(found),
        }
        if found >= DEEPEST {
            return Some(DEEPEST);
        }
    }
    None
}

impl Version<'_> {
    fn changed(&self, at: usize) -> bool {
        self.is_changed.get(at).copied().unwrap_or(false)
    }

    fn end_from(&self, start: usize) -> usize {
        (start..).find(|at| !self.changed(*at)).unwrap_or(start)
    }

    fn first(&self) -> Group {
        Group {
            start: 0,
            end: self.end_from(0),
        }
    }

    fn next(&self, group: &mut Group) -> bool {
        if group.end >= self.lines.len() {
            return false;
        }
        group.start = group.end + 1;
        group.end = self.end_from(group.start);
        true
    }

    fn previous(&self, group: &mut Group) {
        let Some(end) = group.start.checked_sub(1) else {
            return;
        };
        group.end = end;
        group.start = self.start_until(end);
    }

    fn start_until(&self, end: usize) -> usize {
        let mut start = end;
        while start > 0 && self.changed(start - 1) {
            start -= 1;
        }
        start
    }

    /// Moves a group by one line, and joins it with another one that it meets.
    fn up(&mut self, group: &mut Group) -> bool {
        if group.start == 0 || self.keys[group.start - 1] != self.keys[group.end - 1] {
            return false;
        }
        group.start -= 1;
        group.end -= 1;
        self.is_changed[group.start] = true;
        self.is_changed[group.end] = false;
        group.start = self.start_until(group.start);
        true
    }

    fn down(&mut self, group: &mut Group) -> bool {
        if group.end >= self.lines.len() || self.keys[group.start] != self.keys[group.end] {
            return false;
        }
        self.is_changed[group.start] = false;
        self.is_changed[group.end] = true;
        group.start += 1;
        group.end = self.end_from(group.end + 1);
        true
    }

    /// How bad it is to cut the file before a line: the indentation there, and a penalty.
    fn cut(&self, at: usize) -> (i32, i32) {
        let look = |line: &&[u8]| indent(line);
        let count = |lines: &mut dyn Iterator<Item = &&[u8]>| {
            let mut blanks = 0;
            for line in lines {
                if let Some(found) = look(line) {
                    return (blanks, Some(found));
                }
                blanks += 1;
                if blanks == MOST_BLANKS {
                    return (blanks, Some(0));
                }
            }
            (blanks, None)
        };
        let own = self.lines.get(at).and_then(look);
        let (blanks_before, before) = count(&mut self.lines[..at].iter().rev());
        let (blanks_after, after) = count(&mut self.lines.iter().skip(at + 1));
        let mut penalty = 0;
        if before.is_none() && blanks_before == 0 {
            penalty += 1;
        }
        if at >= self.lines.len() {
            penalty += 21;
        }
        let blanks_after = if own.is_none() { 1 + blanks_after } else { 0 };
        let blanks = blanks_before + blanks_after;
        penalty += -30 * blanks as i32 + 6 * blanks_after as i32;
        let found = own.or(after);
        let has_blanks = blanks > 0;
        if let (Some(found), Some(before)) = (found, before) {
            penalty += match (found.cmp(&before), has_blanks) {
                (std::cmp::Ordering::Greater, false) => -4,
                (std::cmp::Ordering::Greater, true) => 10,
                (std::cmp::Ordering::Equal, _) => 0,
                (std::cmp::Ordering::Less, _) if after.is_some_and(|after| after > found) => {
                    if has_blanks {
                        17
                    } else {
                        24
                    }
                }
                (std::cmp::Ordering::Less, _) => {
                    if has_blanks {
                        17
                    } else {
                        23
                    }
                }
            };
        }
        (found.unwrap_or(-1), penalty)
    }

    /// Whether to end a group of `len` lines at `new` is at least as good as at `old`.
    fn is_as_good(&self, new: usize, old: usize, len: usize) -> bool {
        let score = |end: usize| {
            let (one, other) = (self.cut(end), self.cut(end - len));
            (one.0 + other.0, one.1 + other.1)
        };
        let (new, old) = (score(new), score(old));
        60 * (new.0 - old.0).signum() + (new.1 - old.1) <= 0
    }
}

/// Moves all groups of one version, next to those of the other one where that is possible.
fn slide(own: &mut Version<'_>, other: &Version<'_>) {
    let (mut group, mut there) = (own.first(), other.first());
    loop {
        if group.end > group.start {
            let mut len;
            let mut earliest;
            let mut has_partner;
            loop {
                len = group.end - group.start;
                while own.up(&mut group) {
                    other.previous(&mut there);
                }
                earliest = group.end;
                has_partner = there.end > there.start;
                while own.down(&mut group) {
                    other.next(&mut there);
                    has_partner |= there.end > there.start;
                }
                // It may have grown by meeting others, and then has more ways to go.
                if len == group.end - group.start {
                    break;
                }
            }
            if group.end == earliest {
                // There is only this place.
            } else if has_partner {
                while there.end == there.start && own.up(&mut group) {
                    other.previous(&mut there);
                }
            } else {
                let first = earliest
                    .max((group.end - len).saturating_sub(1))
                    .max(group.end.saturating_sub(FARTHEST));
                let mut best = first;
                for end in first + 1..=group.end {
                    if own.is_as_good(end, best, len) {
                        best = end;
                    }
                }
                while group.end > best && own.up(&mut group) {
                    other.previous(&mut there);
                }
            }
        }
        if !own.next(&mut group) {
            return;
        }
        other.next(&mut there);
    }
}

/// Moves the changed lines of both versions. The keys say which lines are equal.
pub fn tidy(
    (old, new): (&[&[u8]], &[&[u8]]),
    (old_keys, new_keys): (&[u32], &[u32]),
    (removed, added): (&mut [bool], &mut [bool]),
) {
    let mut old = Version {
        lines: old,
        keys: old_keys,
        is_changed: removed,
    };
    let mut new = Version {
        lines: new,
        keys: new_keys,
        is_changed: added,
    };
    slide(&mut old, &new);
    slide(&mut new, &old);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_function_is_shown_whole() {
        let old: [&[u8]; 3] = [b"a {\n", b"  x\n", b"}\n"];
        let new: [&[u8]; 7] = [
            b"a {\n", b"  x\n", b"}\n", b"\n", b"b {\n", b"  x\n", b"}\n",
        ];
        // As the search for differences may leave it.
        let mut added = [false, false, true, true, true, true, false];
        let keys = [1, 2, 3, 4, 5, 2, 3];
        tidy(
            (&old, &new),
            (&keys[..3], &keys),
            (&mut [false; 3], &mut added),
        );
        assert_eq!(added, [false, false, false, true, true, true, true]);
    }

    #[test]
    fn indentation_counts_tabs() {
        assert_eq!(indent(b"  \tx"), Some(8));
        assert_eq!(indent(b" \n"), None);
    }
}
