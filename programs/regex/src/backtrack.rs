//! Finds what automatons cannot: back references, text around a place, and the like.
//! It tries one way after the other, and so can take long; see `gave_up`.

use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    Options, Span, char_len, has_only_bytes,
    syntax::{Look, Node, Parsed, Repeat, Syntax},
};

/// How many steps one search may take. This is about a second.
const STEP_LIMIT: usize = 100_000_000;
/// How long a program may be, because repetitions are written out.
const SIZE_LIMIT: usize = 200_000;

static GAVE_UP: AtomicBool = AtomicBool::new(false);

/// Whether a search ended early since the last call, so that its answer may be wrong.
pub(super) fn gave_up() -> bool {
    GAVE_UP.swap(false, Ordering::Relaxed)
}

type Ranges = Box<[(char, char)]>;
type Slots = Vec<Option<usize>>;

enum Step {
    Set(Ranges),
    /// Goes on at the first place, and later at the second one.
    Split(usize, usize),
    Jump(usize),
    /// Keeps the place in a slot.
    Save(usize),
    /// Goes elsewhere if nothing was read since the place in the slot.
    Progress(usize, usize),
    /// Whether each line counts, and whether only English letters do.
    Look(Look, bool, bool),
    Same(usize, bool),
    Around {
        steps: Vec<Step>,
        /// The most bytes it can take, if it looks at the text before.
        behind: Option<usize>,
        is_negative: bool,
    },
    /// Takes the first way only.
    Once(Vec<Step>),
    Match,
}

pub(super) struct Program {
    steps: Vec<Step>,
    groups: usize,
    slots: usize,
    /// Takes the longest match, not the first.
    is_longest: bool,
}

#[derive(Clone, Copy)]
struct Flags {
    ignore_case: bool,
    is_multi_line: bool,
    is_ascii: bool,
}

struct Compiler {
    slots: usize,
    size: usize,
}

/// The smallest and the largest number of characters.
fn width(node: &Node) -> (usize, Option<usize>) {
    match node {
        Node::Empty | Node::Look(_) | Node::Around { .. } | Node::Keep => (0, Some(0)),
        Node::Char(_) | Node::Any | Node::AnyInLine | Node::Set(_) => (1, Some(1)),
        Node::Group(_, node) | Node::Flags(_, node) => width(node),
        Node::Same(_) => (0, None),
        Node::Concat(parts) => parts.iter().map(width).fold((0, Some(0)), |all, part| {
            let max = all.1.zip(part.1).map(|(a, b)| a.saturating_add(b));
            (all.0.saturating_add(part.0), max)
        }),
        Node::Alternatives(parts) => {
            let parts: Vec<_> = parts.iter().map(width).collect();
            let min = parts.iter().map(|part| part.0).min().unwrap_or(0);
            let max = parts.iter().map(|part| part.1).collect::<Option<Vec<_>>>();
            (min, max.and_then(|max| max.into_iter().max()))
        }
        Node::Repeat { node, min, max, .. } => {
            let part = width(node);
            let max = part.1.zip(*max).map(|(a, b)| a.saturating_mul(b as usize));
            (part.0.saturating_mul(*min as usize), max)
        }
    }
}

impl Compiler {
    fn push(&mut self, steps: &mut Vec<Step>, step: Step) -> Result<usize, String> {
        self.size += 1;
        if self.size > SIZE_LIMIT {
            return Err(String::from("Regular expression too big"));
        }
        steps.push(step);
        Ok(steps.len() - 1)
    }

    /// The characters that a node such as a set stands for.
    fn ranges(node: &Node, flags: Flags) -> Result<Ranges, String> {
        if let (Node::Char(char), false) = (node, flags.ignore_case) {
            return Ok(Box::new([(*char, *char)]));
        }
        let mut source = String::new();
        node.write(&mut source);
        let set = regex_syntax::ParserBuilder::new()
            .case_insensitive(flags.ignore_case)
            .unicode(!has_only_bytes())
            .utf8(!has_only_bytes())
            .build()
            .parse(&source)
            .map_err(|_| String::from("Invalid regular expression"))?;
        let ranges = match set.kind() {
            regex_syntax::hir::HirKind::Class(regex_syntax::hir::Class::Unicode(class)) => class
                .iter()
                .map(|range| (range.start(), range.end()))
                .collect(),
            regex_syntax::hir::HirKind::Class(regex_syntax::hir::Class::Bytes(class)) => class
                .iter()
                .map(|range| (char::from(range.start()), char::from(range.end())))
                .collect(),
            regex_syntax::hir::HirKind::Literal(literal) if has_only_bytes() => literal
                .0
                .iter()
                .map(|byte| (char::from(*byte), char::from(*byte)))
                .collect(),
            regex_syntax::hir::HirKind::Literal(literal) => String::from_utf8_lossy(&literal.0)
                .chars()
                .map(|char| (char, char))
                .collect(),
            _ => Vec::new(),
        };
        Ok(ranges.into_boxed_slice())
    }

    fn separate(&mut self, node: &Node, flags: Flags) -> Result<Vec<Step>, String> {
        let mut steps = Vec::new();
        self.add(node, flags, &mut steps)?;
        self.push(&mut steps, Step::Match)?;
        Ok(steps)
    }

    fn add(&mut self, node: &Node, mut flags: Flags, steps: &mut Vec<Step>) -> Result<(), String> {
        match node {
            Node::Empty => {}
            Node::Char(_) | Node::Any | Node::AnyInLine | Node::Set(_) => {
                let set = Step::Set(Self::ranges(node, flags)?);
                self.push(steps, set)?;
            }
            Node::Look(look) => {
                self.push(
                    steps,
                    Step::Look(*look, flags.is_multi_line, flags.is_ascii),
                )?;
            }
            Node::Group(number, node) => {
                self.push(steps, Step::Save(number * 2))?;
                self.add(node, flags, steps)?;
                self.push(steps, Step::Save(number * 2 + 1))?;
            }
            Node::Flags(names, node) => {
                let mut is_on = true;
                for name in names.chars() {
                    match name {
                        '-' => is_on = false,
                        'i' => flags.ignore_case = is_on,
                        'm' => flags.is_multi_line = is_on,
                        'u' => flags.is_ascii = !is_on,
                        _ => {}
                    }
                }
                self.add(node, flags, steps)?;
            }
            Node::Concat(parts) => {
                for part in parts {
                    self.add(part, flags, steps)?;
                }
            }
            Node::Alternatives(parts) => {
                let mut ends = Vec::new();
                for (index, part) in parts.iter().enumerate() {
                    if index + 1 == parts.len() {
                        self.add(part, flags, steps)?;
                        break;
                    }
                    let split = self.push(steps, Step::Split(0, 0))?;
                    self.add(part, flags, steps)?;
                    ends.push(self.push(steps, Step::Jump(0))?);
                    steps[split] = Step::Split(split + 1, steps.len());
                }
                let end = steps.len();
                for jump in ends {
                    steps[jump] = Step::Jump(end);
                }
            }
            Node::Repeat {
                node,
                min,
                max,
                kind: Repeat::Possessive,
            } => {
                let greedy = Node::Repeat {
                    node: node.clone(),
                    min: *min,
                    max: *max,
                    kind: Repeat::Greedy,
                };
                let once = Step::Once(self.separate(&greedy, flags)?);
                self.push(steps, once)?;
            }
            Node::Repeat {
                node,
                min,
                max,
                kind,
            } => self.repeat(node, (*min, *max), *kind == Repeat::Lazy, flags, steps)?,
            Node::Same(number) => {
                self.push(steps, Step::Same(*number, flags.ignore_case))?;
            }
            Node::Around {
                node,
                is_behind,
                is_negative,
            } => {
                let behind = match (is_behind, width(node).1) {
                    (false, _) => None,
                    (true, Some(max)) => Some(max.saturating_mul(4)),
                    (true, None) => {
                        return Err(String::from(
                            "length of lookbehind assertion is not limited",
                        ));
                    }
                };
                let around = Step::Around {
                    steps: self.separate(node, flags)?,
                    behind,
                    is_negative: *is_negative,
                };
                self.push(steps, around)?;
            }
            Node::Keep => {
                self.push(steps, Step::Save(0))?;
            }
        }
        Ok(())
    }

    fn repeat(
        &mut self,
        node: &Node,
        (min, max): (u32, Option<u32>),
        is_lazy: bool,
        flags: Flags,
        steps: &mut Vec<Step>,
    ) -> Result<(), String> {
        let split = |inside, outside| match is_lazy {
            true => Step::Split(outside, inside),
            false => Step::Split(inside, outside),
        };
        for _ in 0..min {
            let before = steps.len();
            self.add(node, flags, steps)?;
            if steps.len() == before {
                return Ok(());
            }
        }
        let Some(max) = max else {
            let slot = self.slots;
            self.slots += 1;
            let start = self.push(steps, Step::Split(0, 0))?;
            self.push(steps, Step::Save(slot))?;
            self.add(node, flags, steps)?;
            let progress = self.push(steps, Step::Progress(slot, 0))?;
            self.push(steps, Step::Jump(start))?;
            let end = steps.len();
            steps[start] = split(start + 1, end);
            steps[progress] = Step::Progress(slot, end);
            return Ok(());
        };
        let mut splits = Vec::new();
        for _ in min..max {
            splits.push(self.push(steps, Step::Split(0, 0))?);
            self.add(node, flags, steps)?;
        }
        let end = steps.len();
        for place in splits {
            steps[place] = split(place + 1, end);
        }
        Ok(())
    }
}

fn char_at(text: &[u8], at: usize) -> Option<(char, usize)> {
    if has_only_bytes() {
        return text.get(at).map(|byte| (char::from(*byte), 1));
    }
    let len = char_len(text, at);
    let bytes = text.get(at..at + len)?;
    let char = std::str::from_utf8(bytes).ok()?.chars().next()?;
    Some((char, len))
}

fn is_word(char: char, is_ascii: bool) -> bool {
    let is_letter = match is_ascii || has_only_bytes() {
        true => char.is_ascii_alphanumeric(),
        false => char.is_alphanumeric(),
    };
    is_letter || char == '_'
}

fn is_word_before(text: &[u8], at: usize, is_ascii: bool) -> bool {
    let start = (at.saturating_sub(4)..at)
        .rev()
        .find(|start| text[*start] & 0xc0 != 0x80);
    let char = start.and_then(|start| char_at(text, start));
    char.is_some_and(|(char, _)| is_word(char, is_ascii))
}

fn holds(look: Look, (is_multi_line, is_ascii): (bool, bool), text: &[u8], at: usize) -> bool {
    let before = || is_word_before(text, at, is_ascii);
    let after = || char_at(text, at).is_some_and(|(char, _)| is_word(char, is_ascii));
    match look {
        Look::Start => at == 0 || is_multi_line && text[at - 1] == b'\n',
        Look::End => at == text.len() || is_multi_line && text[at] == b'\n',
        Look::TextStart => at == 0,
        Look::TextEnd => at == text.len(),
        Look::LastLineEnd => matches!(&text[at..], b"" | b"\n"),
        Look::WordEdge => before() != after(),
        Look::NoWordEdge => before() == after(),
        Look::WordStart => !before() && after(),
        Look::WordEnd => before() && !after(),
        Look::NoWordBefore => !before(),
        Look::NoWordAfter => !after(),
    }
}

/// How many bytes at a place are the same as others, if all are.
fn same_len(text: &[u8], at: usize, wanted: &[u8], ignore_case: bool) -> Option<usize> {
    if !ignore_case {
        return text[at..].starts_with(wanted).then_some(wanted.len());
    }
    let (mut here, mut there) = (at, 0);
    while there < wanted.len() {
        let (wanted_char, wanted_len) = char_at(wanted, there)?;
        let (char, len) = char_at(text, here)?;
        if !char.to_lowercase().eq(wanted_char.to_lowercase()) {
            return None;
        }
        here += len;
        there += wanted_len;
    }
    Some(here - at)
}

/// What to do when a way ends without a match.
enum Later {
    Try(usize, usize),
    Restore(usize, Option<usize>),
}

struct Search<'a> {
    text: &'a [u8],
    left: &'a Cell<usize>,
}

impl Search<'_> {
    /// Runs the steps from a place on. The slots are those of the match afterwards.
    fn run(
        &self,
        steps: &[Step],
        start: usize,
        slots: &mut Slots,
        wanted_end: Option<usize>,
        is_longest: bool,
    ) -> Option<usize> {
        let mut later: Vec<Later> = Vec::new();
        let mut best: Option<(usize, Slots)> = None;
        let (mut step, mut at) = (0, start);
        loop {
            let Some(left) = self.left.get().checked_sub(1) else {
                GAVE_UP.store(true, Ordering::Relaxed);
                break;
            };
            self.left.set(left);
            let mut next = Some((step + 1, at));
            match &steps[step] {
                Step::Set(ranges) => {
                    let found = char_at(self.text, at).filter(|(char, _)| {
                        ranges.iter().any(|(from, to)| (from..=to).contains(&char))
                    });
                    next = found.map(|(_, len)| (step + 1, at + len));
                }
                Step::Split(first, second) => {
                    later.push(Later::Try(*second, at));
                    next = Some((*first, at));
                }
                Step::Jump(target) => next = Some((*target, at)),
                Step::Save(slot) => {
                    later.push(Later::Restore(*slot, slots[*slot]));
                    slots[*slot] = Some(at);
                }
                Step::Progress(slot, end) => {
                    if slots[*slot] == Some(at) {
                        next = Some((*end, at));
                    }
                }
                Step::Look(look, is_multi_line, is_ascii) => {
                    if !holds(*look, (*is_multi_line, *is_ascii), self.text, at) {
                        next = None;
                    }
                }
                Step::Same(number, ignore_case) => {
                    let span = slots[number * 2].zip(slots[number * 2 + 1]);
                    next = span
                        .and_then(|(from, to)| self.text.get(from..to))
                        .and_then(|wanted| same_len(self.text, at, wanted, *ignore_case))
                        .map(|len| (step + 1, at + len));
                }
                Step::Around {
                    steps,
                    behind,
                    is_negative,
                } => {
                    let before = slots.clone();
                    let is_there = match behind {
                        None => self.run(steps, at, slots, None, false).is_some(),
                        Some(max) => (at.saturating_sub(*max)..=at)
                            .rev()
                            .any(|from| self.run(steps, from, slots, Some(at), false).is_some()),
                    };
                    if is_there == *is_negative {
                        *slots = before;
                        next = None;
                    } else if *is_negative {
                        *slots = before;
                    } else {
                        remember_changes(&before, slots, &mut later);
                    }
                }
                Step::Once(steps) => {
                    let before = slots.clone();
                    match self.run(steps, at, slots, None, false) {
                        Some(end) => {
                            remember_changes(&before, slots, &mut later);
                            next = Some((step + 1, end));
                        }
                        None => next = None,
                    }
                }
                Step::Match => {
                    let is_end = wanted_end.is_none_or(|end| end == at);
                    if is_end && !is_longest {
                        return Some(at);
                    }
                    if is_end && best.as_ref().is_none_or(|(end, _)| *end < at) {
                        best = Some((at, slots.clone()));
                        if at == self.text.len() {
                            break;
                        }
                    }
                    next = None;
                }
            }
            while next.is_none() {
                match later.pop() {
                    Some(Later::Try(step, at)) => next = Some((step, at)),
                    Some(Later::Restore(slot, value)) => slots[slot] = value,
                    None => break,
                }
            }
            match next {
                Some(place) => (step, at) = place,
                None => break,
            }
        }
        // After giving up, some are left.
        while let Some(entry) = later.pop() {
            if let Later::Restore(slot, value) = entry {
                slots[slot] = value;
            }
        }
        let (end, found) = best?;
        *slots = found;
        Some(end)
    }
}

fn remember_changes(before: &Slots, after: &Slots, later: &mut Vec<Later>) {
    for (slot, (old, new)) in before.iter().zip(after).enumerate() {
        if old != new {
            later.push(Later::Restore(slot, *old));
        }
    }
}

impl Program {
    pub fn new(parsed: &Parsed, options: Options) -> Result<Self, String> {
        let mut compiler = Compiler {
            slots: (parsed.groups + 1) * 2,
            size: 0,
        };
        let flags = Flags {
            is_ascii: false,
            ignore_case: options.ignore_case,
            is_multi_line: options.is_multi_line,
        };
        let steps = compiler.separate(&parsed.node, flags)?;
        Ok(Self {
            steps,
            groups: parsed.groups,
            slots: compiler.slots,
            is_longest: options.syntax != Syntax::Perl,
        })
    }

    pub fn find(&self, text: &[u8], start: usize) -> Option<Vec<Option<Span>>> {
        let left = Cell::new(STEP_LIMIT);
        let search = Search { text, left: &left };
        let mut slots = vec![None; self.slots];
        let mut at = start;
        while at <= text.len() && left.get() > 0 {
            slots.fill(None);
            slots[0] = Some(at);
            if let Some(end) = search.run(&self.steps, at, &mut slots, None, self.is_longest) {
                slots[1] = Some(end);
                let spans = (0..=self.groups).map(|group| {
                    let (from, to) = slots[group * 2].zip(slots[group * 2 + 1])?;
                    (from <= to).then_some((from, to))
                });
                return Some(spans.collect());
            }
            at += char_len(text, at);
        }
        None
    }
}
