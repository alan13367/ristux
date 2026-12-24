//! Reads the commands of a script.

use std::{collections::HashMap, rc::Rc};

use ristux_programs::regex::{Options, Regex, Syntax};

pub enum Address {
    Line(u64),
    /// The first line, and how far the next ones are apart.
    Step(u64, u64),
    Last,
    Pattern(Option<Rc<Regex>>),
}

pub enum RangeEnd {
    Line(u64),
    Last,
    Pattern(Option<Rc<Regex>>),
    /// A number of lines more.
    Count(u64),
    /// Up to a line whose number is a multiple of this.
    Multiple(u64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Case {
    Keep,
    Upper,
    Lower,
    NextUpper,
    NextLower,
}

pub enum Part {
    Text(Vec<u8>),
    Group(usize),
    Case(Case),
}

pub struct Substitution {
    pub regex: Option<Rc<Regex>>,
    pub parts: Vec<Part>,
    pub all: bool,
    /// The first match to replace, counted from 1.
    pub number: usize,
    pub prints: bool,
    /// Whether the result is run as a command.
    pub runs: bool,
    pub file: Option<usize>,
}

pub enum Action {
    /// The start of a block, and where it ends.
    Block(usize),
    Nothing,
    PrintLineNumber,
    Append(Vec<u8>),
    Insert(Vec<u8>),
    Change(Vec<u8>),
    Branch(usize),
    BranchIfDone(usize),
    BranchIfNotDone(usize),
    Delete,
    DeleteFirstLine,
    Run(Vec<u8>),
    PrintFileName,
    CopyHold,
    AppendHold,
    KeepInHold,
    AppendToHold,
    List(Option<usize>),
    Next,
    AppendNext,
    Print,
    PrintFirstLine,
    Quit(u8, bool),
    ReadFile(Vec<u8>),
    ReadLine(Vec<u8>),
    Substitute(Box<Substitution>),
    Write(usize),
    WriteFirstLine(usize),
    Exchange,
    Translate(HashMap<Vec<u8>, Vec<u8>>),
    Empty,
}

pub struct Command {
    pub start: Option<Address>,
    pub end: Option<RangeEnd>,
    pub is_negated: bool,
    pub action: Action,
}

pub struct Script {
    pub commands: Vec<Command>,
    /// The files that commands write to.
    pub files: Vec<Vec<u8>>,
    /// Whether the first line is `#n`.
    pub is_quiet: bool,
}

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
    syntax: Syntax,
    is_sandboxed: bool,
    files: Vec<Vec<u8>>,
}

type Result<T> = std::result::Result<T, String>;

fn fail<T>(message: &str) -> Result<T> {
    Err(String::from(message))
}

/// Reads a script. Errors come with the place where they were found.
pub fn parse(
    text: &[u8],
    syntax: Syntax,
    is_sandboxed: bool,
) -> std::result::Result<Script, (Option<usize>, String)> {
    let mut parser = Parser {
        text,
        at: 0,
        syntax,
        is_sandboxed,
        files: Vec::new(),
    };
    match parser.commands() {
        Ok(commands) => Ok(Script {
            commands,
            files: parser.files,
            is_quiet: text.starts_with(b"#n\n") || text == b"#n",
        }),
        // Those that are only found at the end belong to no place.
        Err(err) if err.starts_with("can't find label") || err.starts_with("character class") => {
            Err((None, err))
        }
        Err(err) => Err((Some(parser.at), err)),
    }
}

/// The byte that an escape such as `\t` or `\x41` stands for, and its length.
fn escape(text: &[u8]) -> Option<(u8, usize)> {
    let number = |digits: usize, base: u32| {
        let digits = text[1..].iter().take(digits);
        let digits = digits.map_while(|byte| char::from(*byte).to_digit(base));
        let (value, len) = digits.fold((0, 0), |(value, len), digit| {
            (value * base + digit, len + 1)
        });
        (len > 0).then_some((value as u8, len + 1))
    };
    match text.first()? {
        b'a' => Some((7, 1)),
        b'f' => Some((12, 1)),
        b'n' => Some((b'\n', 1)),
        b'r' => Some((b'\r', 1)),
        b't' => Some((b'\t', 1)),
        b'v' => Some((11, 1)),
        b'c' => text
            .get(1)
            .map(|byte| (byte.to_ascii_uppercase() ^ 0x40, 2)),
        b'd' => number(3, 10),
        b'o' => number(3, 8),
        b'x' => number(2, 16),
        _ => None,
    }
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let next = self.peek();
        self.at += 1;
        next
    }

    fn takes(&mut self, wanted: u8) -> bool {
        let is_there = self.peek() == Some(wanted);
        self.at += usize::from(is_there);
        is_there
    }

    fn skip(&mut self, is_skipped: impl Fn(u8) -> bool) {
        while self.peek().is_some_and(&is_skipped) {
            self.at += 1;
        }
    }

    fn skip_blanks(&mut self) {
        self.skip(|byte| byte == b' ' || byte == b'\t');
    }

    fn number(&mut self) -> Option<u64> {
        let mut value = None;
        while let Some(digit) = self.peek().filter(u8::is_ascii_digit) {
            let so_far = value.unwrap_or(0_u64);
            value = Some(
                so_far
                    .saturating_mul(10)
                    .saturating_add(u64::from(digit - b'0')),
            );
            self.at += 1;
        }
        value
    }

    /// The text up to a delimiter, without the backslash before delimiters inside.
    fn delimited(&mut self, end: u8, is_regex: bool) -> Option<Vec<u8>> {
        let mut text = Vec::new();
        loop {
            let next = self.next()?;
            if next == end {
                return Some(text);
            }
            if next == b'\\' {
                let after = self.next()?;
                if after == end {
                    // It only keeps its meaning if it has none of its own.
                    if !is_regex && after == b'&' {
                        text.push(b'\\');
                    }
                } else if after == b'\n' && is_regex {
                    text.extend(b"\\n");
                    continue;
                } else {
                    text.push(b'\\');
                }
                text.push(after);
                continue;
            }
            text.push(next);
            if next == b'[' && is_regex {
                let len = self.set_len(end);
                text.extend(&self.text[self.at..self.at + len]);
                self.at += len;
            }
        }
    }

    /// How long a set in brackets is that has the delimiter inside, after the `[`.
    fn set_len(&self, end: u8) -> usize {
        let rest = &self.text[self.at..];
        let mut at = usize::from(rest.first() == Some(&b'^'));
        at += usize::from(rest.get(at) == Some(&b']'));
        let mut has_end = false;
        while let Some(byte) = rest.get(at) {
            match byte {
                b']' if has_end => return at + 1,
                b']' | b'\n' => return 0,
                b'[' if matches!(rest.get(at + 1), Some(b':' | b'.' | b'=')) => {
                    let kind = rest[at + 1];
                    let inside = &rest[at + 2..];
                    match inside.windows(2).position(|pair| pair == [kind, b']']) {
                        Some(len) => at += len + 3,
                        None => return 0,
                    }
                }
                _ => has_end |= *byte == end,
            }
            at += 1;
        }
        0
    }

    fn regex(&self, pattern: &[u8], ignore_case: bool, lines: bool) -> Result<Option<Rc<Regex>>> {
        if pattern.is_empty() {
            return Ok(None);
        }
        let options = Options {
            syntax: self.syntax,
            ignore_case,
            is_multi_line: lines,
            has_escapes: true,
            is_strict: true,
            ..Options::default()
        };
        Regex::new(pattern, options).map(|regex| Some(Rc::new(regex)))
    }

    fn pattern_address(&mut self, end: u8) -> Result<Option<Rc<Regex>>> {
        let Some(pattern) = self.delimited(end, true) else {
            return fail("unterminated address regex");
        };
        let (mut ignore_case, mut lines) = (false, false);
        loop {
            match self.peek() {
                Some(b'I') => ignore_case = true,
                Some(b'M') => lines = true,
                _ => break,
            }
            self.at += 1;
        }
        self.regex(&pattern, ignore_case, lines)
    }

    fn address(&mut self) -> Result<Option<Address>> {
        let address = match self.peek() {
            Some(b'0'..=b'9') => {
                let first = self.number().unwrap_or(0);
                if self.takes(b'~') {
                    Address::Step(first, self.number().unwrap_or(0))
                } else {
                    Address::Line(first)
                }
            }
            Some(b'$') => {
                self.at += 1;
                Address::Last
            }
            Some(b'/') => {
                self.at += 1;
                Address::Pattern(self.pattern_address(b'/')?)
            }
            Some(b'\\') => {
                self.at += 1;
                let end = self.next().ok_or("unterminated address regex")?;
                Address::Pattern(self.pattern_address(end)?)
            }
            _ => return Ok(None),
        };
        Ok(Some(address))
    }

    fn range_end(&mut self) -> Result<RangeEnd> {
        self.skip_blanks();
        let sign = self.peek();
        if matches!(sign, Some(b'+' | b'~')) {
            self.at += 1;
            let number = self.number().ok_or("expected number")?;
            return Ok(match sign {
                Some(b'+') => RangeEnd::Count(number),
                _ => RangeEnd::Multiple(number),
            });
        }
        match self.address()? {
            Some(Address::Line(line) | Address::Step(line, _)) => Ok(RangeEnd::Line(line)),
            Some(Address::Last) => Ok(RangeEnd::Last),
            Some(Address::Pattern(regex)) => Ok(RangeEnd::Pattern(regex)),
            None => fail("unexpected `,'"),
        }
    }

    /// Makes sure that nothing else follows a command.
    fn end_command(&mut self) -> Result<()> {
        self.skip_blanks();
        match self.peek() {
            None | Some(b'}' | b'#') => Ok(()),
            Some(b'\n' | b';') => {
                self.at += 1;
                Ok(())
            }
            Some(b'\r') if matches!(self.text.get(self.at + 1), None | Some(b'\n')) => {
                self.at += 1;
                Ok(())
            }
            Some(_) => fail("extra characters after command"),
        }
    }

    /// The text of `a`, `i`, or `c`.
    fn text(&mut self) -> Result<Vec<u8>> {
        self.skip_blanks();
        if self.peek().is_none() {
            return fail("expected \\ after `a', `c' or `i'");
        }
        if self.takes(b'\\') {
            let start = self.at;
            self.skip_blanks();
            if !self.takes(b'\n') {
                self.at = start;
            }
        }
        let mut text = Vec::new();
        while let Some(next) = self.next() {
            match next {
                b'\n' => break,
                b'\\' => {
                    let rest = self.text.get(self.at..).unwrap_or_default();
                    match escape(rest).filter(|_| !text.is_empty()) {
                        Some((byte, len)) => {
                            text.push(byte);
                            self.at += len;
                        }
                        None => text.extend(self.next()),
                    }
                }
                _ => text.push(next),
            }
        }
        // `$a\` without a text only ends the last line.
        if !text.is_empty() || self.text.last() == Some(&b'\n') {
            text.push(b'\n');
        }
        Ok(text)
    }

    /// The rest of the line, for names of files.
    fn rest_of_line(&mut self) -> Vec<u8> {
        self.skip_blanks();
        let start = self.at.min(self.text.len());
        self.skip(|byte| byte != b'\n');
        let line = self.text[start..self.at.min(self.text.len())].to_vec();
        self.at += 1;
        line
    }

    fn file(&mut self) -> Result<usize> {
        let name = self.rest_of_line();
        if name.is_empty() {
            return fail("missing filename in r/R/w/W commands");
        }
        if let Some(known) = self.files.iter().position(|file| *file == name) {
            return Ok(known);
        }
        self.files.push(name);
        Ok(self.files.len() - 1)
    }

    fn label(&mut self, is_definition: bool) -> Vec<u8> {
        self.skip_blanks();
        let start = self.at.min(self.text.len());
        self.skip(|byte| {
            !byte.is_ascii_whitespace() && byte != b';' && (is_definition || byte != b'}')
        });
        self.text[start..self.at.min(self.text.len())].to_vec()
    }

    fn replacement(&self, text: &[u8], groups: Option<usize>) -> Result<Vec<Part>> {
        let mut parts = Vec::new();
        let mut plain = Vec::new();
        let mut at = 0;
        let mut add = |plain: &mut Vec<u8>, part| {
            if !plain.is_empty() {
                parts.push(Part::Text(std::mem::take(plain)));
            }
            parts.extend(part);
        };
        while let Some(byte) = text.get(at) {
            at += 1;
            match byte {
                b'&' => add(&mut plain, Some(Part::Group(0))),
                b'\\' => {
                    let Some(next) = text.get(at) else {
                        break;
                    };
                    let case = match next {
                        b'0'..=b'9' => {
                            let group = usize::from(next - b'0');
                            if groups.is_some_and(|groups| group > groups) {
                                return Err(format!(
                                    "invalid reference \\{group} on `s' command's RHS"
                                ));
                            }
                            add(&mut plain, Some(Part::Group(group)));
                            at += 1;
                            continue;
                        }
                        b'U' => Some(Case::Upper),
                        b'L' => Some(Case::Lower),
                        b'u' => Some(Case::NextUpper),
                        b'l' => Some(Case::NextLower),
                        b'E' => Some(Case::Keep),
                        _ => None,
                    };
                    if let Some(case) = case {
                        add(&mut plain, Some(Part::Case(case)));
                        at += 1;
                    } else if let Some((byte, len)) = escape(&text[at..]) {
                        plain.push(byte);
                        at += len;
                    } else {
                        plain.push(*next);
                        at += 1;
                    }
                }
                _ => plain.push(*byte),
            }
        }
        add(&mut plain, None);
        Ok(parts)
    }

    fn substitution(&mut self) -> Result<Action> {
        const OPEN: &str = "unterminated `s' command";
        let end = self
            .next()
            .filter(|end| !matches!(end, b'\n' | b'\\'))
            .ok_or(OPEN)?;
        let pattern = self.delimited(end, true).ok_or(OPEN)?;
        let new = self.delimited(end, false).ok_or(OPEN)?;
        let (mut ignore_case, mut lines) = (false, false);
        let mut found = Substitution {
            regex: None,
            parts: Vec::new(),
            all: false,
            number: 1,
            prints: false,
            runs: false,
            file: None,
        };
        let mut has_number = false;
        loop {
            match self.peek() {
                Some(b'g') if found.all => return fail("multiple `g' options to `s' command"),
                Some(b'p') if found.prints => return fail("multiple `p' options to `s' command"),
                Some(b'0'..=b'9') if has_number => {
                    return fail("multiple number options to `s' command");
                }
                Some(b'i' | b'I') => ignore_case = true,
                Some(b'm' | b'M') => lines = true,
                Some(b'g') => found.all = true,
                Some(b'p') => found.prints = true,
                Some(b'e') if !self.is_sandboxed => found.runs = true,
                Some(b'0'..=b'9') => {
                    has_number = true;
                    found.number = self.number().unwrap_or(1) as usize;
                    if found.number == 0 {
                        return fail("number option to `s' command may not be zero");
                    }
                    continue;
                }
                Some(b'w' | b'e') if self.is_sandboxed => {
                    self.at += 1;
                    return fail("e/r/w commands disabled in sandbox mode");
                }
                Some(b'w') => {
                    self.at += 1;
                    found.file = Some(self.file()?);
                    break;
                }
                Some(b'}' | b'#' | b';' | b'\n' | b' ' | b'\t' | b'\r') | None => {
                    self.end_command()?;
                    break;
                }
                Some(_) => {
                    self.at += 1;
                    return fail("unknown option to `s'");
                }
            }
            self.at += 1;
        }
        found.regex = self.regex(&pattern, ignore_case, lines)?;
        found.parts = self.replacement(&new, found.regex.as_ref().map(|regex| regex.groups()))?;
        Ok(Action::Substitute(Box::new(found)))
    }

    fn translation(&mut self) -> Result<Action> {
        const OPEN: &str = "unterminated `y' command";
        let end = self.next().ok_or(OPEN)?;
        let from = self.delimited(end, false).ok_or(OPEN)?;
        let to = self.delimited(end, false).ok_or(OPEN)?;
        let chars = |text: &[u8]| {
            let mut chars = Vec::new();
            let mut at = 0;
            while at < text.len() {
                if text[at] == b'\\' && at + 1 < text.len() {
                    at += 1;
                    let (byte, len) = escape(&text[at..]).unwrap_or((text[at], 1));
                    chars.push(vec![byte]);
                    at += len;
                    continue;
                }
                let len = ristux_programs::regex::char_len(text, at);
                chars.push(text[at..at + len].to_vec());
                at += len;
            }
            chars
        };
        let (from, to) = (chars(&from), chars(&to));
        if from.len() != to.len() {
            return fail("strings for `y' command are different lengths");
        }
        self.end_command()?;
        let mut map = HashMap::new();
        for (from, to) in from.into_iter().zip(to) {
            map.entry(from).or_insert(to);
        }
        Ok(Action::Translate(map))
    }

    fn commands(&mut self) -> Result<Vec<Command>> {
        let mut commands: Vec<Command> = Vec::new();
        let mut blocks: Vec<usize> = Vec::new();
        let mut labels: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut branches: Vec<(usize, Vec<u8>)> = Vec::new();
        loop {
            self.skip(|byte| byte.is_ascii_whitespace() || byte == b';');
            if self.peek().is_none() {
                break;
            }
            let start = self.address()?;
            self.skip_blanks();
            let mut end = None;
            if start.is_some() && self.takes(b',') {
                end = Some(self.range_end()?);
                self.skip_blanks();
            }
            let is_zero = matches!(start, Some(Address::Line(0)));
            if is_zero && !matches!(end, Some(RangeEnd::Pattern(_))) {
                return fail("invalid usage of line address 0");
            }
            let mut is_negated = false;
            while self.takes(b'!') {
                if is_negated {
                    return fail("multiple `!'s");
                }
                is_negated = true;
                self.skip_blanks();
            }
            let Some(name) = self.next() else {
                return fail("missing command");
            };
            if self.is_sandboxed && matches!(name, b'e' | b'r' | b'w' | b'W' | b'R') {
                return fail("e/r/w commands disabled in sandbox mode");
            }
            if end.is_some() && matches!(name, b'q' | b'Q') {
                return fail("command only uses one address");
            }
            let action = match name {
                b'#' if start.is_some() => return fail("comments don't accept any addresses"),
                b'#' => {
                    self.skip(|byte| byte != b'\n');
                    continue;
                }
                b':' => {
                    if start.is_some() {
                        return fail(": doesn't want any addresses");
                    }
                    let label = self.label(true);
                    if label.is_empty() {
                        return fail("\":\" lacks a label");
                    }
                    labels.insert(label, commands.len());
                    self.end_command()?;
                    continue;
                }
                b'{' => {
                    blocks.push(commands.len());
                    Action::Block(0)
                }
                b'}' => {
                    if start.is_some() {
                        return fail("} doesn't want any addresses");
                    }
                    let Some(block) = blocks.pop() else {
                        return fail("unexpected `}'");
                    };
                    commands[block].action = Action::Block(commands.len());
                    self.end_command()?;
                    continue;
                }
                b'a' => Action::Append(self.text()?),
                b'i' => Action::Insert(self.text()?),
                b'c' => Action::Change(self.text()?),
                b's' => self.substitution()?,
                b'y' => self.translation()?,
                b'r' | b'R' => {
                    let name_of_file = self.rest_of_line();
                    if name_of_file.is_empty() {
                        return fail("missing filename in r/R/w/W commands");
                    }
                    match name {
                        b'r' => Action::ReadFile(name_of_file),
                        _ => Action::ReadLine(name_of_file),
                    }
                }
                b'w' => Action::Write(self.file()?),
                b'W' => Action::WriteFirstLine(self.file()?),
                b'e' => Action::Run(self.rest_of_line()),
                b'b' | b't' | b'T' => {
                    let label = self.label(false);
                    self.end_command()?;
                    branches.push((commands.len(), label));
                    match name {
                        b'b' => Action::Branch(0),
                        b't' => Action::BranchIfDone(0),
                        _ => Action::BranchIfNotDone(0),
                    }
                }
                _ => {
                    let action = self.simple(name)?;
                    self.end_command()?;
                    action
                }
            };
            commands.push(Command {
                start,
                end,
                is_negated,
                action,
            });
        }
        if !blocks.is_empty() {
            self.at = 0;
            return fail("unmatched `{'");
        }
        for (branch, label) in branches {
            let target = match labels.get(&label) {
                _ if label.is_empty() => commands.len(),
                Some(target) => *target,
                None => {
                    let label = String::from_utf8_lossy(&label);
                    return Err(format!("can't find label for jump to `{label}'"));
                }
            };
            match &mut commands[branch].action {
                Action::Branch(to) | Action::BranchIfDone(to) | Action::BranchIfNotDone(to) => {
                    *to = target;
                }
                _ => {}
            }
        }
        Ok(commands)
    }

    fn simple(&mut self, name: u8) -> Result<Action> {
        Ok(match name {
            b'=' => Action::PrintLineNumber,
            b'd' => Action::Delete,
            b'D' => Action::DeleteFirstLine,
            b'F' => Action::PrintFileName,
            b'g' => Action::CopyHold,
            b'G' => Action::AppendHold,
            b'h' => Action::KeepInHold,
            b'H' => Action::AppendToHold,
            b'l' => {
                self.skip_blanks();
                Action::List(self.number().map(|width| width as usize))
            }
            b'n' => Action::Next,
            b'N' => Action::AppendNext,
            b'p' => Action::Print,
            b'P' => Action::PrintFirstLine,
            b'q' | b'Q' => {
                self.skip_blanks();
                Action::Quit(self.number().unwrap_or(0) as u8, name == b'q')
            }
            b'v' => {
                self.label(false);
                Action::Nothing
            }
            b'x' => Action::Exchange,
            b'z' => Action::Empty,
            _ => return Err(format!("unknown command: `{}'", char::from(name))),
        })
    }
}
