//! Finds which lines were removed and added, in the way of Myers: "An O(ND) Difference Algorithm
//! and Its Variations", 1986. The two ends of the shortest path are looked for at the same time,
//! so memory only grows with the number of lines.

/// Lines that are replaced by others. One of both can be empty.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    pub old: usize,
    pub new: usize,
    pub removed: usize,
    pub added: usize,
}

/// After so many steps any good path is taken, because the best one takes too long.
const PATIENCE: usize = 4096;

/// Compares lines that are given as numbers, which are the same for equal lines.
pub fn changes(old: &[u32], new: &[u32], is_minimal: bool) -> Vec<Change> {
    let kinds = old
        .iter()
        .chain(new)
        .max()
        .map_or(0, |last| *last as usize + 1);
    let mut old_side = Side::new(old, new, kinds);
    let mut new_side = Side::new(new, old, kinds);
    if !is_minimal {
        old_side.leave_out_common();
        new_side.leave_out_common();
    }
    let old_rest = old_side.rest();
    let new_rest = new_side.rest();
    let size = old_rest.len() + new_rest.len() + 3;
    let mut search = Search {
        old: old_rest.iter().map(|at| old[*at]).collect(),
        new: new_rest.iter().map(|at| new[*at]).collect(),
        forward: vec![0; size],
        backward: vec![0; size],
        patience: if is_minimal { usize::MAX } else { PATIENCE },
        removed: Vec::new(),
        added: Vec::new(),
    };
    search.run(0, search.old.len(), 0, search.new.len());
    for at in search.removed {
        old_side.changed[old_rest[at]] = true;
    }
    for at in search.added {
        new_side.changed[new_rest[at]] = true;
    }
    slide(old, &mut old_side.changed, &new_side.changed);
    slide(new, &mut new_side.changed, &old_side.changed);
    collect(&old_side.changed, &new_side.changed)
}

/// What is known about the lines of one file before the search.
struct Side {
    /// How often each line is in the other file.
    matches: Vec<usize>,
    changed: Vec<bool>,
}

impl Side {
    fn new(own: &[u32], other: &[u32], kinds: usize) -> Self {
        let mut counts = vec![0; kinds];
        for line in other {
            counts[*line as usize] += 1;
        }
        let matches: Vec<usize> = own.iter().map(|line| counts[*line as usize]).collect();
        // What is not in the other file has certainly changed.
        let changed = matches.iter().map(|count| *count == 0).collect();
        Self { matches, changed }
    }

    /// Lines such as `}` are everywhere. Between lines that are not in the other file, they
    /// belong to what is new, even where one could be found that is equal.
    fn leave_out_common(&mut self) {
        let mut many = 5;
        let mut size = self.matches.len() / 64;
        while size > 3 {
            many *= 2;
            size /= 4;
        }
        let is_common = |count: usize| count > many;
        let mut at = 0;
        while at < self.changed.len() {
            if !self.changed[at] {
                at += 1;
                continue;
            }
            // A stretch without lines that say something, from one new line to another.
            let mut end = at;
            let mut last_new = at;
            let mut common = 0;
            let mut common_till_last = 0;
            while end < self.changed.len() && (self.changed[end] || is_common(self.matches[end])) {
                match self.matches[end] {
                    0 => {
                        last_new = end;
                        common_till_last = common;
                    }
                    _ => common += 1,
                }
                end += 1;
            }
            if common_till_last * 4 <= last_new + 1 - at {
                self.fill(at, last_new + 1);
            }
            at = end;
        }
    }

    /// Counts the common lines of a stretch as changed, but not many in a row, and not those near
    /// its ends, which could belong to what is around it.
    fn fill(&mut self, start: usize, end: usize) {
        let mut longest = 1;
        let mut size = (end - start) / 4;
        while size > 3 {
            longest *= 2;
            size /= 4;
        }
        let is_new: Vec<bool> = self.matches[start..end]
            .iter()
            .map(|count| *count == 0)
            .collect();
        // How many lines at an end come before three new ones in a row, or a new one that is
        // far enough inside.
        let edge = |lines: &mut dyn Iterator<Item = &bool>| {
            let mut in_row = 0;
            for (at, is_new) in lines.enumerate() {
                in_row = if *is_new { in_row + 1 } else { 0 };
                if in_row == 3 || at >= 8 && *is_new {
                    return at;
                }
            }
            is_new.len()
        };
        let first = edge(&mut is_new.iter());
        let last = is_new.len() - edge(&mut is_new.iter().rev());
        let mut at = 0;
        while at < is_new.len() {
            let len = is_new[at..].iter().take_while(|is_new| !**is_new).count();
            if len <= longest {
                for index in at.max(first)..(at + len).min(last) {
                    self.changed[start + index] = true;
                }
            }
            at += len + 1;
        }
    }

    fn rest(&self) -> Vec<usize> {
        (0..self.changed.len())
            .filter(|at| !self.changed[*at])
            .collect()
    }
}

struct Search {
    old: Vec<u32>,
    new: Vec<u32>,
    /// How far the paths from the start and from the end got on each diagonal.
    forward: Vec<isize>,
    backward: Vec<isize>,
    patience: usize,
    removed: Vec<usize>,
    added: Vec<usize>,
}

impl Search {
    fn run(&mut self, mut old: usize, mut old_end: usize, mut new: usize, mut new_end: usize) {
        while old < old_end && new < new_end && self.old[old] == self.new[new] {
            old += 1;
            new += 1;
        }
        while old < old_end && new < new_end && self.old[old_end - 1] == self.new[new_end - 1] {
            old_end -= 1;
            new_end -= 1;
        }
        if old == old_end {
            self.added.extend(new..new_end);
        } else if new == new_end {
            self.removed.extend(old..old_end);
        } else {
            let (old_middle, new_middle) = self.middle(old, old_end, new, new_end);
            self.run(old, old_middle, new, new_middle);
            self.run(old_middle, old_end, new_middle, new_end);
        }
    }

    /// A point on the shortest path between two corners, somewhere in the middle.
    fn middle(&mut self, old: usize, old_end: usize, new: usize, new_end: usize) -> (usize, usize) {
        let (start, end) = (old as isize, old_end as isize);
        let (new_start, new_end) = (new as isize, new_end as isize);
        // Diagonals are named by the difference of the places, plus this to have no negative ones.
        let shift = self.new.len() as isize + 1;
        let place = |diagonal: isize| (diagonal + shift) as usize;
        let (lowest, highest) = (start - new_end, end - new_start);
        let (first, last) = (start - new_start, end - new_end);
        let meets_forward = (first - last) % 2 != 0;
        let (mut low, mut high) = (first, first);
        let (mut back_low, mut back_high) = (last, last);
        self.forward[place(first)] = start;
        self.backward[place(last)] = end;
        let mut steps = 0;
        loop {
            steps += 1;
            if low > lowest {
                low -= 1;
                self.forward[place(low - 1)] = -1;
            } else {
                low += 1;
            }
            if high < highest {
                high += 1;
                self.forward[place(high + 1)] = -1;
            } else {
                high -= 1;
            }
            let mut diagonal = high;
            while diagonal >= low {
                let below = self.forward[place(diagonal - 1)];
                let above = self.forward[place(diagonal + 1)];
                let mut x = if below < above { above } else { below + 1 };
                let mut y = x - diagonal;
                while x < end && y < new_end && self.old[x as usize] == self.new[y as usize] {
                    x += 1;
                    y += 1;
                }
                self.forward[place(diagonal)] = x;
                let is_met = meets_forward && (back_low..=back_high).contains(&diagonal);
                if is_met && self.backward[place(diagonal)] <= x {
                    return (x as usize, y as usize);
                }
                diagonal -= 2;
            }
            if back_low > lowest {
                back_low -= 1;
                self.backward[place(back_low - 1)] = isize::MAX;
            } else {
                back_low += 1;
            }
            if back_high < highest {
                back_high += 1;
                self.backward[place(back_high + 1)] = isize::MAX;
            } else {
                back_high -= 1;
            }
            let mut diagonal = back_high;
            while diagonal >= back_low {
                let below = self.backward[place(diagonal - 1)];
                let above = self.backward[place(diagonal + 1)];
                let mut x = if below < above { below } else { above - 1 };
                let mut y = x - diagonal;
                while x > start
                    && y > new_start
                    && self.old[x as usize - 1] == self.new[y as usize - 1]
                {
                    x -= 1;
                    y -= 1;
                }
                self.backward[place(diagonal)] = x;
                let is_met = !meets_forward && (low..=high).contains(&diagonal);
                if is_met && x <= self.forward[place(diagonal)] {
                    return (x as usize, y as usize);
                }
                diagonal -= 2;
            }
            if steps >= self.patience {
                return self.furthest((low, high), (start, end), (new_start, new_end));
            }
        }
    }

    /// The best point that the search from the start has reached.
    fn furthest(
        &self,
        diagonals: (isize, isize),
        old: (isize, isize),
        new: (isize, isize),
    ) -> (usize, usize) {
        let shift = self.new.len() as isize + 1;
        let mut best = (old.0, new.0);
        for diagonal in (diagonals.0..=diagonals.1).step_by(2) {
            let x = self.forward[(diagonal + shift) as usize]
                .min(old.1)
                .min(new.1 + diagonal);
            let y = x - diagonal;
            if x >= old.0 && y >= new.0 && x + y > best.0 + best.1 {
                best = (x, y);
            }
        }
        (best.0 as usize, best.1 as usize)
    }
}

/// The same change can often be told in several ways: of `a b a b`, either the first or the last
/// pair may be the new one. Takes the last one, unless another one is next to a change of the
/// other file, and joins changes that touch.
fn slide(lines: &[u32], changed: &mut [bool], other: &[bool]) {
    let mut at = 0;
    // The line of the other file that belongs to `at`.
    let mut beside = 0;
    let skip = |mut beside: usize| {
        while other.get(beside) == Some(&true) {
            beside += 1;
        }
        beside
    };
    let back = |mut beside: usize| {
        beside -= 1;
        while other[beside] {
            beside -= 1;
        }
        beside
    };
    loop {
        while at < lines.len() && !changed[at] {
            beside = skip(beside) + 1;
            at += 1;
        }
        if at == lines.len() {
            return;
        }
        let mut start = at;
        while at < lines.len() && changed[at] {
            at += 1;
        }
        beside = skip(beside);
        let mut fitting;
        loop {
            let len = at - start;
            while start > 0 && lines[start - 1] == lines[at - 1] {
                start -= 1;
                at -= 1;
                changed[start] = true;
                changed[at] = false;
                while start > 0 && changed[start - 1] {
                    start -= 1;
                }
                beside = back(beside);
            }
            fitting = (beside > 0 && other[beside - 1]).then_some(at);
            while at < lines.len() && lines[start] == lines[at] {
                changed[start] = false;
                changed[at] = true;
                start += 1;
                at += 1;
                while at < lines.len() && changed[at] {
                    at += 1;
                }
                let next = skip(beside + 1);
                if next > beside + 1 {
                    fitting = Some(at);
                }
                beside = next;
            }
            if at - start == len {
                break;
            }
        }
        while fitting.is_some_and(|fitting| fitting < at) {
            start -= 1;
            at -= 1;
            changed[start] = true;
            changed[at] = false;
            beside = back(beside);
        }
    }
}

fn collect(removed: &[bool], added: &[bool]) -> Vec<Change> {
    let mut changes = Vec::new();
    let (mut old, mut new) = (0, 0);
    let count =
        |flags: &[bool], from: usize| flags[from..].iter().take_while(|flag| **flag).count();
    while old < removed.len() || new < added.len() {
        let change = Change {
            old,
            new,
            removed: count(removed, old),
            added: count(added, new),
        };
        if change.removed + change.added > 0 {
            changes.push(change);
        }
        old += change.removed + 1;
        new += change.added + 1;
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The new lines, made from the old ones and the changes.
    fn apply(old: &[u32], new: &[u32], changes: &[Change]) -> Vec<u32> {
        let mut result = Vec::new();
        let mut at = 0;
        for change in changes {
            result.extend(&old[at..change.old]);
            assert_eq!(result.len(), change.new);
            result.extend(&new[change.new..change.new + change.added]);
            at = change.old + change.removed;
        }
        result.extend(&old[at..]);
        result
    }

    #[test]
    fn results_lead_to_the_new_file() {
        let mut seed = 1_u32;
        let mut random = |limit: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % limit
        };
        for round in 0..20_000 {
            let kinds = 1 + round % 9;
            let old: Vec<u32> = (0..random(24)).map(|_| random(kinds)).collect();
            let new: Vec<u32> = (0..random(24)).map(|_| random(kinds)).collect();
            for is_minimal in [false, true] {
                let changes = changes(&old, &new, is_minimal);
                assert_eq!(
                    apply(&old, &new, &changes),
                    new,
                    "{old:?} {new:?} {changes:?}"
                );
            }
        }
    }

    #[test]
    fn long_and_different() {
        let old: Vec<u32> = (0..30_000).map(|line| line % 7919).collect();
        let new: Vec<u32> = (0..30_000).map(|line| line * 31 % 7907).collect();
        let changes = changes(&old, &new, false);
        assert_eq!(apply(&old, &new, &changes), new);
    }
}
