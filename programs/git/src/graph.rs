//! The lines that `git log --graph` draws beside the commits.
//!
//! Each branch has a column. `mapping` says for each place on the screen to which column the
//! line there belongs, and lines move to the left until each is in its own.

use gix::ObjectId;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Padding,
    Skip,
    BeforeCommit,
    Commit,
    AfterMerge,
    Collapsing,
}

#[derive(Clone, Copy)]
struct Column {
    commit: ObjectId,
    color: usize,
}

pub struct Graph {
    commit: Option<ObjectId>,
    parents: Vec<ObjectId>,
    width: usize,
    expansion_row: usize,
    step: Step,
    last_step: Step,
    commit_index: usize,
    last_commit_index: usize,
    /// Whether the first parent of a merge is to the left (0), or not (1).
    merge_layout: Option<usize>,
    edges_added: isize,
    last_edges_added: isize,
    columns: Vec<Column>,
    new_columns: Vec<Column>,
    mapping: Vec<Option<usize>>,
    old_mapping: Vec<Option<usize>>,
    color: usize,
    is_colored: bool,
}

const COLORS: [&str; 12] = [
    "\x1b[31m",
    "\x1b[32m",
    "\x1b[33m",
    "\x1b[34m",
    "\x1b[35m",
    "\x1b[36m",
    "\x1b[1;31m",
    "\x1b[1;32m",
    "\x1b[1;33m",
    "\x1b[1;34m",
    "\x1b[1;35m",
    "\x1b[1;36m",
];

/// A line that is being drawn, with the room that it takes.
#[derive(Default)]
struct Line {
    text: String,
    width: usize,
}

impl Graph {
    pub fn new(is_colored: bool) -> Self {
        Self {
            commit: None,
            parents: Vec::new(),
            width: 0,
            expansion_row: 0,
            step: Step::Padding,
            last_step: Step::Padding,
            commit_index: 0,
            last_commit_index: 0,
            merge_layout: None,
            edges_added: 0,
            last_edges_added: 0,
            columns: Vec::new(),
            new_columns: Vec::new(),
            mapping: Vec::new(),
            old_mapping: Vec::new(),
            color: COLORS.len() - 1,
            is_colored,
        }
    }

    /// Goes on to the next commit.
    pub fn update(&mut self, commit: ObjectId, parents: Vec<ObjectId>) {
        self.commit = Some(commit);
        self.parents = parents;
        self.last_commit_index = self.commit_index;
        self.update_columns(commit);
        self.expansion_row = 0;
        self.step = if self.step != Step::Padding {
            Step::Skip
        } else if self.needs_line_before() {
            Step::BeforeCommit
        } else {
            Step::Commit
        };
    }

    fn update_columns(&mut self, commit: ObjectId) {
        std::mem::swap(&mut self.columns, &mut self.new_columns);
        self.new_columns.clear();
        let most = self.columns.len() + self.parents.len();
        self.mapping = vec![None; 2 * most.max(1)];
        self.old_mapping
            .resize(self.mapping.len().max(self.old_mapping.len()), None);
        self.width = 0;
        self.last_edges_added = self.edges_added;
        self.edges_added = 0;
        let mut is_seen = false;
        for at in 0..=self.columns.len() {
            let is_known = at < self.columns.len();
            if !is_known && is_seen {
                break;
            }
            let there = if is_known {
                self.columns[at].commit
            } else {
                commit
            };
            if there != commit {
                self.insert(there, None);
                continue;
            }
            is_seen = true;
            self.commit_index = at;
            self.merge_layout = None;
            for parent in self.parents.clone() {
                if self.parents.len() > 1 || !is_known {
                    self.color = (self.color + 1) % COLORS.len();
                }
                self.insert(parent, Some(at));
            }
            // A commit takes some room, also without a parent.
            if self.parents.is_empty() {
                self.width += 2;
            }
        }
        while self.mapping.len() > 1 && self.mapping.last() == Some(&None) {
            self.mapping.pop();
        }
    }

    fn insert(&mut self, commit: ObjectId, from: Option<usize>) {
        let known = self
            .new_columns
            .iter()
            .position(|column| column.commit == commit);
        let index = known.unwrap_or_else(|| {
            let color = self.columns.iter().find(|column| column.commit == commit);
            let color = color.map_or(self.color, |column| column.color);
            self.new_columns.push(Column { commit, color });
            self.new_columns.len() - 1
        });
        let place = match from {
            Some(from) if self.parents.len() > 1 && self.merge_layout.is_none() => {
                // The first parent decides whether the merge leans to the left or the right.
                let distance = from as isize - index as isize;
                let shift = if distance > 1 { 2 * distance - 3 } else { 1 };
                let layout = usize::from(distance <= 0);
                self.merge_layout = Some(layout);
                self.edges_added = self.parents.len() as isize + layout as isize - 2;
                let place = self.width as isize + (layout as isize - 1) * shift;
                self.width += 2 * layout;
                place.max(0) as usize
            }
            _ if self.edges_added > 0
                && self.width >= 2
                && self.mapping.get(self.width - 2) == Some(&Some(index)) =>
            {
                self.edges_added = -1;
                self.width - 2
            }
            _ => {
                self.width += 2;
                self.width - 2
            }
        };
        if place >= self.mapping.len() {
            self.mapping.resize(place + 1, None);
        }
        self.mapping[place] = Some(index);
    }

    fn dashes(&self) -> usize {
        (self.parents.len() + self.merge_layout.unwrap_or(0)).saturating_sub(3)
    }

    fn needs_line_before(&self) -> bool {
        self.parents.len() >= 3
            && self.commit_index + 1 < self.columns.len()
            && self.expansion_row < self.dashes() * 2
    }

    /// Whether each line is in its own column.
    fn is_settled(&self) -> bool {
        let is_right = |(at, target): (usize, &Option<usize>)| target.is_none_or(|to| to == at / 2);
        self.mapping.iter().enumerate().all(is_right)
    }

    fn go_to(&mut self, step: Step) {
        self.last_step = self.step;
        self.step = step;
    }

    fn draw(&self, line: &mut Line, column: Option<Column>, sign: char) {
        match column.filter(|_| self.is_colored) {
            Some(column) => {
                line.text += COLORS[column.color];
                line.text.push(sign);
                line.text += "\x1b[m";
            }
            None => line.text.push(sign),
        }
        line.width += 1;
    }

    fn finish(&self, mut line: Line) -> String {
        while line.width < self.width {
            self.draw(&mut line, None, ' ');
        }
        line.text
    }

    /// The next line, and whether it is the one with the commit.
    pub fn next_line(&mut self) -> (String, bool) {
        let mut line = Line::default();
        let mut has_commit = false;
        match self.step {
            Step::Padding => {
                for column in &self.new_columns {
                    self.draw(&mut line, Some(*column), '|');
                    self.draw(&mut line, None, ' ');
                }
            }
            Step::Skip => {
                for _ in 0..3 {
                    self.draw(&mut line, None, '.');
                }
                let next = match self.needs_line_before() {
                    true => Step::BeforeCommit,
                    false => Step::Commit,
                };
                self.go_to(next);
            }
            Step::BeforeCommit => self.draw_before(&mut line),
            Step::Commit => {
                self.draw_commit(&mut line);
                has_commit = true;
            }
            Step::AfterMerge => self.draw_after_merge(&mut line),
            Step::Collapsing => self.draw_collapsing(&mut line),
        }
        (self.finish(line), has_commit)
    }

    fn draw_before(&mut self, line: &mut Line) {
        let mut is_seen = false;
        for (at, column) in self.columns.iter().enumerate() {
            if Some(column.commit) == self.commit {
                is_seen = true;
                self.draw(line, Some(*column), '|');
                for _ in 0..self.expansion_row {
                    self.draw(line, None, ' ');
                }
            } else {
                let leans = is_seen
                    && (self.expansion_row > 0
                        || self.last_step == Step::AfterMerge && self.last_commit_index < at);
                self.draw(line, Some(*column), if leans { '\\' } else { '|' });
            }
            self.draw(line, None, ' ');
        }
        self.expansion_row += 1;
        if !self.needs_line_before() {
            self.go_to(Step::Commit);
        }
    }

    fn draw_commit(&mut self, line: &mut Line) {
        let mut is_seen = false;
        for at in 0..=self.columns.len() {
            let column = self.columns.get(at).copied();
            if column.is_none() && is_seen {
                break;
            }
            if column.is_none_or(|column| Some(column.commit) == self.commit) {
                is_seen = true;
                self.draw(line, None, '*');
                if self.parents.len() > 2 {
                    let dashes = self.dashes();
                    for dash in 0..dashes {
                        let place = (self.commit_index + dash + 2) * 2;
                        let target = self.mapping.get(place).copied().flatten();
                        let target = target.and_then(|to| self.new_columns.get(to).copied());
                        self.draw(line, target, '-');
                        self.draw(line, target, if dash + 1 == dashes { '.' } else { '-' });
                    }
                }
            } else {
                let leans_right = is_seen
                    && (self.edges_added > 1
                        || self.edges_added == 1
                            && self.last_step == Step::AfterMerge
                            && self.last_edges_added > 0
                            && self.last_commit_index < at);
                let leans_left = !(is_seen && self.edges_added >= 1)
                    && self.last_step == Step::Collapsing
                    && self.old_mapping.get(2 * at + 1) == Some(&Some(at))
                    && self
                        .mapping
                        .get(2 * at)
                        .copied()
                        .flatten()
                        .is_none_or(|to| to < at);
                let sign = match (leans_right, leans_left) {
                    (true, _) => '\\',
                    (_, true) => '/',
                    _ => '|',
                };
                self.draw(line, column, sign);
            }
            self.draw(line, None, ' ');
        }
        let next = if self.parents.len() > 1 {
            Step::AfterMerge
        } else if self.is_settled() {
            Step::Padding
        } else {
            Step::Collapsing
        };
        self.go_to(next);
    }

    fn draw_after_merge(&mut self, line: &mut Line) {
        let layout = self.merge_layout.unwrap_or(1);
        let mut is_seen = false;
        let mut parent_column = None;
        for at in 0..=self.columns.len() {
            let column = self.columns.get(at).copied();
            if column.is_none() && is_seen {
                break;
            }
            let there = column.map(|column| column.commit).or(self.commit);
            if there == self.commit {
                is_seen = true;
                let mut sign = layout;
                for (which, parent) in self.parents.iter().enumerate() {
                    let target = self.new_columns.iter().find(|one| one.commit == *parent);
                    self.draw(line, target.copied(), ['/', '|', '\\'][sign]);
                    if sign == 2 {
                        if self.edges_added > 0 || which + 1 < self.parents.len() {
                            self.draw(line, None, ' ');
                        }
                    } else {
                        sign += 1;
                    }
                }
                if self.edges_added == 0 {
                    self.draw(line, None, ' ');
                }
            } else if is_seen {
                self.draw(line, column, if self.edges_added > 0 { '\\' } else { '|' });
                self.draw(line, None, ' ');
            } else {
                self.draw(line, column, '|');
                if layout != 0 || at + 1 != self.commit_index {
                    match parent_column {
                        Some(_) => self.draw(line, parent_column, '_'),
                        None => self.draw(line, None, ' '),
                    }
                }
            }
            if there == self.parents.first().copied() {
                parent_column = column;
            }
        }
        let next = if self.is_settled() {
            Step::Padding
        } else {
            Step::Collapsing
        };
        self.go_to(next);
    }

    fn draw_collapsing(&mut self, line: &mut Line) {
        std::mem::swap(&mut self.mapping, &mut self.old_mapping);
        // Both have the length of the one that was in use.
        let len = self.old_mapping.len();
        self.mapping = vec![None; len];
        // Only one line at a time moves by more than one place.
        let mut moving: Option<(usize, usize)> = None;
        for at in 0..len {
            let Some(target) = self.old_mapping[at] else {
                continue;
            };
            if target * 2 == at {
                self.mapping[at] = Some(target);
                continue;
            }
            let left = self.mapping[at - 1];
            let edge = match left {
                None => {
                    self.mapping[at - 1] = Some(target);
                    at
                }
                Some(there) if there == target => continue,
                Some(_) => {
                    self.mapping[at - 2] = Some(target);
                    at - 1
                }
            };
            if moving.is_none() {
                moving = Some((edge, target));
                for place in (target * 2 + 3..at.saturating_sub(2)).step_by(2) {
                    self.mapping[place] = Some(target);
                }
            }
        }
        self.old_mapping.clone_from(&self.mapping);
        if self.mapping.last() == Some(&None) {
            self.mapping.pop();
        }
        let mut is_drawn_flat = false;
        for at in 0..self.mapping.len() {
            let Some(target) = self.mapping[at] else {
                self.draw(line, None, ' ');
                continue;
            };
            let column = self.new_columns.get(target).copied();
            if target * 2 == at {
                self.draw(line, column, '|');
            } else if moving.is_some_and(|(edge, to)| to == target && at + 1 != edge) {
                if at != target * 2 + 3 {
                    self.mapping[at] = None;
                }
                is_drawn_flat = true;
                self.draw(line, column, '_');
            } else {
                if is_drawn_flat && moving.is_some_and(|(edge, _)| at < edge) {
                    self.mapping[at] = None;
                }
                self.draw(line, column, '/');
            }
        }
        if self.is_settled() {
            self.go_to(Step::Padding);
        }
    }

    pub fn is_finished(&self) -> bool {
        self.step == Step::Padding
    }

    /// A line without news, to go beside other text.
    pub fn padding_line(&mut self) -> String {
        if self.step != Step::Commit {
            return self.next_line().0;
        }
        let mut line = Line::default();
        for column in &self.columns {
            self.draw(&mut line, Some(*column), '|');
            let is_wide = Some(column.commit) == self.commit && self.parents.len() > 2;
            let room = if is_wide {
                (self.parents.len() - 2) * 2
            } else {
                1
            };
            for _ in 0..room {
                self.draw(&mut line, None, ' ');
            }
        }
        self.last_step = Step::Padding;
        self.finish(line)
    }

    pub fn width(&self) -> usize {
        self.width.max(self.new_columns.len() * 2)
    }

    /// Puts text beside the lines, as the text of the current commit.
    pub fn add_message(&mut self, text: &[u8], out: &mut Vec<u8>) {
        loop {
            let (line, has_commit) = self.next_line();
            out.extend_from_slice(line.as_bytes());
            if has_commit {
                break;
            }
            out.push(b'\n');
        }
        for (at, line) in text.split_inclusive(|byte| *byte == b'\n').enumerate() {
            if at > 0 {
                let next = self.next_line().0;
                out.extend_from_slice(next.as_bytes());
            }
            out.extend_from_slice(line);
        }
        if !self.is_finished() {
            let has_end = text.ends_with(b"\n");
            if !has_end {
                out.push(b'\n');
            }
            loop {
                let line = self.next_line().0;
                out.extend_from_slice(line.as_bytes());
                if self.is_finished() {
                    break;
                }
                out.push(b'\n');
            }
            if has_end {
                out.push(b'\n');
            }
        }
    }

    /// Puts text beside the lines that has nothing to do with them, such as a patch.
    pub fn add_text(&mut self, text: &[u8], out: &mut Vec<u8>) {
        for line in text.split_inclusive(|byte| *byte == b'\n') {
            let start = self.padding_line();
            out.extend_from_slice(start.as_bytes());
            out.extend_from_slice(line);
        }
    }
}
