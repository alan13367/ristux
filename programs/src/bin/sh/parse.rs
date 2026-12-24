//! Reads commands.

use std::{cell::OnceCell, collections::HashMap, rc::Rc};

use crate::syntax::{
    Anchor, AndOr, Argument, AssignedValue, Assignment, CaseEnd, CaseItem, Command, Descriptor,
    HereText, Index, Kind, List, Name, Operation, Parameter, Part, Pipeline, Redirect,
    RedirectKind, Simple, Test, TestOperator, TimeFormat, Word,
};

#[derive(Debug)]
pub enum Error {
    /// More text could make it right.
    Incomplete(String),
    Wrong(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub type Aliases = HashMap<Vec<u8>, Vec<u8>>;

const RESERVED: &[&[u8]] = &[
    b"if",
    b"then",
    b"else",
    b"elif",
    b"fi",
    b"do",
    b"done",
    b"case",
    b"esac",
    b"while",
    b"until",
    b"for",
    b"select",
    b"function",
    b"{",
    b"}",
    b"!",
    b"[[",
    b"time",
    b"coproc",
    b"in",
];

/// Those that end a list of commands.
const ENDS: &[&[u8]] = &[
    b"then", b"else", b"elif", b"fi", b"do", b"done", b"esac", b"}",
];

/// Commands whose arguments can be assignments.
const DECLARATIONS: &[&[u8]] = &[b"declare", b"typeset", b"local", b"export", b"readonly"];

const TESTS: &[&str] = &[
    "-eq", "-ne", "-lt", "-le", "-gt", "-ge", "-nt", "-ot", "-ef",
];

/// Where a piece of text ends, and what has a meaning in it.
#[derive(Clone, Copy, PartialEq)]
enum Until {
    /// At a blank or an operator.
    Blank,
    /// The same, but round brackets belong to the text.
    BlankInRegex,
    /// At a `"`.
    Quote,
    /// At one of these, inside `${...}`. The flag tells whether that is in double quotes.
    Mark(&'static [u8], bool),
    /// The end of the text, which is as in double quotes, but has no end.
    End,
    /// The same, but quotes have their meaning, too.
    EndWithQuotes,
}

pub struct Parser {
    text: Vec<u8>,
    at: usize,
    first_line: u32,
    /// A place whose line is known.
    known_line: (usize, u32),
    aliases: Option<Rc<Aliases>>,
    /// Up to where text came from an alias, and its name.
    expanded: Vec<(usize, Vec<u8>)>,
    extended_globs: bool,
    /// Whether no more text can follow.
    is_complete: bool,
    /// The line that would end a text that is not complete, and whether tabs before it count.
    pub wanted: Option<(Rc<[u8]>, bool)>,
    waiting: Vec<HereText>,
    depth: usize,
}

pub fn is_name(text: &[u8]) -> bool {
    text.first().is_some_and(|byte| !byte.is_ascii_digit()) && name_len(text) == text.len()
}

/// How long the name at the start of a text is.
pub fn name_len(text: &[u8]) -> usize {
    if text.first().is_none_or(u8::is_ascii_digit) {
        return 0;
    }
    let is_part = |byte: &&u8| byte.is_ascii_alphanumeric() || **byte == b'_';
    text.iter().take_while(is_part).count()
}

fn is_meta(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')'
    )
}

fn show(text: &[u8]) -> String {
    String::from_utf8_lossy(text).into_owned()
}

/// Reads escapes such as `\n`, as in `$'...'` and `echo -e`. The flag allows `\0101` and
/// ends the text at `\c`. Gives whether it was ended.
pub fn unescape(text: &[u8], for_echo: bool) -> (Vec<u8>, bool) {
    let mut result = Vec::with_capacity(text.len());
    let mut at = 0;
    while let Some(byte) = text.get(at) {
        at += 1;
        if *byte != b'\\' {
            result.push(*byte);
            continue;
        }
        let Some(next) = text.get(at) else {
            result.push(b'\\');
            break;
        };
        at += 1;
        let digits = |at: usize, most: usize, base: u32| {
            let digits = text.get(at..).unwrap_or_default().iter().take(most);
            let digits = digits.map_while(|byte| char::from(*byte).to_digit(base));
            digits.fold((0_u32, 0), |(value, len), digit| {
                (value.wrapping_mul(base) + digit, len + 1)
            })
        };
        match next {
            b'a' => result.push(7),
            b'b' => result.push(8),
            b'c' if for_echo => return (result, true),
            b'c' => {
                if let Some(byte) = text.get(at) {
                    result.push(byte.to_ascii_uppercase() & 0x1f);
                    at += 1;
                }
            }
            b'e' | b'E' => result.push(27),
            b'f' => result.push(12),
            b'n' => result.push(b'\n'),
            b'r' => result.push(b'\r'),
            b't' => result.push(b'\t'),
            b'v' => result.push(11),
            b'\\' => result.push(b'\\'),
            b'\'' | b'"' | b'?' if !for_echo => result.push(*next),
            b'0'..=b'7' if !for_echo || *next == b'0' => {
                let start = if for_echo { at } else { at - 1 };
                let (value, len) = digits(start, 3, 8);
                result.push(value as u8);
                at = start + len;
            }
            b'x' => {
                let (value, len) = digits(at, 2, 16);
                match len {
                    0 => result.extend(b"\\x"),
                    _ => result.push(value as u8),
                }
                at += len;
            }
            b'u' | b'U' => {
                let (value, len) = digits(at, if *next == b'u' { 4 } else { 8 }, 16);
                match char::from_u32(value).filter(|_| len > 0) {
                    Some(char) => result.extend(char.to_string().bytes()),
                    None => result.extend([b'\\', *next]),
                }
                at += len;
            }
            _ => result.extend([b'\\', *next]),
        }
    }
    (result, false)
}

impl Parser {
    pub fn new(text: Vec<u8>, first_line: u32) -> Self {
        Self {
            text,
            at: 0,
            first_line,
            known_line: (0, 0),
            aliases: None,
            expanded: Vec::new(),
            extended_globs: false,
            is_complete: true,
            wanted: None,
            waiting: Vec::new(),
            depth: 0,
        }
    }

    pub fn set_up(&mut self, aliases: Option<Rc<Aliases>>, extended_globs: bool) {
        self.aliases = aliases;
        self.extended_globs = extended_globs;
    }

    /// Says that more text can follow, so that a `<<` without an end is an error.
    pub fn expect_more(&mut self) {
        self.is_complete = false;
    }

    /// Reads another piece of text in the same way.
    fn inside(&self, text: Vec<u8>) -> Self {
        Self {
            text,
            at: 0,
            first_line: self.first_line + self.known_line.1,
            known_line: (0, 0),
            aliases: None,
            expanded: Vec::new(),
            extended_globs: self.extended_globs,
            is_complete: true,
            wanted: None,
            waiting: Vec::new(),
            depth: self.depth,
        }
    }

    /// Whether only blanks and comments follow.
    pub fn is_at_end(&self) -> bool {
        let lines = self.rest().split(|byte| *byte == b'\n');
        lines
            .map(<[u8]>::trim_ascii_start)
            .all(|line| line.is_empty() || line.starts_with(b"#"))
    }

    pub fn place(&self) -> usize {
        self.at
    }

    pub fn line(&mut self) -> u32 {
        let (mut at, mut line) = self.known_line;
        if at > self.at {
            (at, line) = (0, 0);
        }
        let end = self.at.min(self.text.len());
        line += self.text[at..end]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count() as u32;
        self.known_line = (end, line);
        self.first_line + line
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn peek_at(&self, distance: usize) -> Option<u8> {
        self.text.get(self.at + distance).copied()
    }

    fn rest(&self) -> &[u8] {
        self.text.get(self.at..).unwrap_or_default()
    }

    fn starts_with(&self, text: &[u8]) -> bool {
        self.rest().starts_with(text)
    }

    fn takes(&mut self, text: &[u8]) -> bool {
        let is_there = self.starts_with(text);
        if is_there {
            self.at += text.len();
        }
        is_there
    }

    /// The error for something that does not belong here.
    fn unexpected<T>(&self) -> Result<T> {
        let rest = self.rest();
        let len = match rest.first() {
            None => {
                return Err(Error::Incomplete(String::from(
                    "syntax error: unexpected end of file",
                )));
            }
            Some(b'\n') => {
                return Err(Error::Wrong(String::from(
                    "syntax error near unexpected token `newline'",
                )));
            }
            Some(_) if rest.starts_with(b";;&") => 3,
            Some(_)
                if [&b"&&"[..], b"||", b";;", b";&", b">>", b"<<"]
                    .iter()
                    .any(|sign| rest.starts_with(sign)) =>
            {
                2
            }
            Some(byte) if is_meta(*byte) => 1,
            Some(_) => rest.iter().take_while(|byte| !is_meta(**byte)).count(),
        };
        Err(Error::Wrong(format!(
            "syntax error near unexpected token `{}'",
            show(&rest[..len])
        )))
    }

    fn unclosed<T>(&self, sign: &str) -> Result<T> {
        Err(Error::Incomplete(format!(
            "unexpected EOF while looking for matching `{sign}'"
        )))
    }

    fn skip_blanks(&mut self) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t') => self.at += 1,
                Some(b'\\') if self.peek_at(1) == Some(b'\n') => self.at += 2,
                Some(b'#') => {
                    self.at += self
                        .rest()
                        .iter()
                        .take_while(|byte| **byte != b'\n')
                        .count()
                }
                _ => break,
            }
        }
    }

    /// Skips lines without commands, and reads the texts that belong to `<<` before them.
    fn skip_lines(&mut self) -> Result<()> {
        loop {
            self.skip_blanks();
            if self.peek() != Some(b'\n') {
                return Ok(());
            }
            self.at += 1;
            self.here_texts()?;
        }
    }

    fn here_texts(&mut self) -> Result<()> {
        for here in std::mem::take(&mut self.waiting) {
            let mut body = Vec::new();
            loop {
                if self.at >= self.text.len() {
                    // As in other shells, the end of the text ends it, too.
                    if !self.is_complete {
                        self.wanted = Some((Rc::clone(&here.delimiter), here.strips_tabs));
                        let delimiter = show(&here.delimiter);
                        return Err(Error::Incomplete(format!(
                            "here-document delimited by end-of-file (wanted `{delimiter}')"
                        )));
                    }
                    break;
                }
                let rest = self.rest();
                let len = rest
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .unwrap_or(rest.len());
                let mut line = &rest[..len];
                if here.strips_tabs {
                    let tabs = line.iter().take_while(|byte| **byte == b'\t').count();
                    line = &line[tabs..];
                }
                let is_end = *line == *here.delimiter;
                if !is_end {
                    body.extend(line);
                    body.push(b'\n');
                }
                self.at = (self.at + len + 1).min(self.text.len());
                if is_end {
                    break;
                }
            }
            let source: Rc<[u8]> = body.as_slice().into();
            let parts = match here.is_quoted {
                true => vec![Part::Quoted(body)],
                false => self.inside(body).parts(Until::End)?,
            };
            let _ = here.word.set(Word {
                parts,
                source,
                has_braces: false,
            });
        }
        Ok(())
    }

    /// The next word, if it is written without quotes and the like.
    fn plain_word(&self) -> &[u8] {
        let rest = self.rest();
        let len = rest.iter().take_while(|byte| !is_meta(**byte)).count();
        &rest[..len]
    }

    fn is_word(&self, word: &[u8]) -> bool {
        self.plain_word() == word
    }

    fn takes_word(&mut self, word: &[u8]) -> bool {
        let is_there = self.is_word(word);
        if is_there {
            self.at += word.len();
        }
        is_there
    }

    /// Replaces the next word if it is an alias.
    fn expand_alias(&mut self) {
        let Some(aliases) = self.aliases.clone() else {
            return;
        };
        // Where the next word begins, if that one can be an alias, too.
        let mut next = None;
        loop {
            let at = self.at;
            self.expanded.retain(|(end, _)| *end > at);
            let word = self.plain_word().to_vec();
            if word.is_empty() || self.expanded.iter().any(|(_, name)| *name == word) {
                break;
            }
            let Some(value) = aliases.get(&word) else {
                break;
            };
            self.text.splice(at..at + word.len(), value.iter().copied());
            for (end, _) in &mut self.expanded {
                *end = *end + value.len() - word.len();
            }
            let old_len = word.len();
            self.expanded.push((at + value.len(), word));
            next = match value.last() {
                Some(b' ' | b'\t') => Some(at + value.len()),
                _ => next.map(|end: usize| end + value.len() - old_len),
            };
            self.skip_blanks();
        }
        if let Some(end) = next {
            let at = std::mem::replace(&mut self.at, end);
            // This must not forget what the word before came from.
            let outer = self.expanded.clone();
            self.skip_blanks();
            self.expand_alias();
            self.expanded.extend(outer);
            self.at = at;
        }
    }

    /// The next line of commands, or nothing at the end of the text.
    pub fn next(&mut self) -> Result<Option<List>> {
        self.skip_lines()?;
        if self.at >= self.text.len() {
            return Ok(None);
        }
        let mut list = List::new();
        loop {
            let command = self.and_or()?;
            let in_background = command.in_background;
            list.push(command);
            self.skip_blanks();
            let has_sign = in_background
                || !self.starts_with(b";;") && !self.starts_with(b";&") && self.takes(b";");
            self.skip_blanks();
            match self.peek() {
                None => break,
                Some(b'\n') => {
                    self.at += 1;
                    self.here_texts()?;
                    break;
                }
                Some(_) if !has_sign => return self.unexpected(),
                Some(_) => {}
            }
        }
        if !self.waiting.is_empty() {
            self.here_texts()?;
        }
        Ok(Some(list))
    }

    fn is_list_end(&self) -> bool {
        match self.peek() {
            None | Some(b')') => true,
            Some(b';') => self.starts_with(b";;") || self.starts_with(b";&"),
            _ => ENDS.contains(&self.plain_word()),
        }
    }

    /// Commands up to a word such as `done`, or a sign that ends them.
    fn list(&mut self) -> Result<List> {
        let mut list = List::new();
        self.depth += 1;
        if self.depth > 300 {
            return Err(Error::Wrong(String::from("commands are nested too deep")));
        }
        loop {
            self.skip_lines()?;
            if self.is_list_end() {
                break;
            }
            let command = self.and_or()?;
            let in_background = command.in_background;
            list.push(command);
            self.skip_blanks();
            let has_sign = in_background
                || !self.starts_with(b";;") && !self.starts_with(b";&") && self.takes(b";");
            self.skip_blanks();
            if !has_sign && self.peek() != Some(b'\n') {
                break;
            }
        }
        self.depth -= 1;
        if list.is_empty() {
            return self.unexpected();
        }
        Ok(list)
    }

    fn and_or(&mut self) -> Result<AndOr> {
        let first = self.pipeline()?;
        let mut rest = Vec::new();
        loop {
            self.skip_blanks();
            let is_and = self.starts_with(b"&&");
            if !is_and && !self.starts_with(b"||") {
                break;
            }
            self.at += 2;
            self.skip_lines()?;
            rest.push((is_and, self.pipeline()?));
        }
        let in_background = self.peek() == Some(b'&');
        self.at += usize::from(in_background);
        Ok(AndOr {
            first,
            rest,
            in_background,
        })
    }

    fn pipeline(&mut self) -> Result<Pipeline> {
        let mut time = None;
        let mut is_negated = false;
        loop {
            self.skip_blanks();
            self.expand_alias();
            if time.is_none() && self.takes_word(b"time") {
                self.skip_blanks();
                time = Some(match self.takes_word(b"-p") {
                    true => TimeFormat::Posix,
                    false => TimeFormat::Usual,
                });
                self.skip_blanks();
                self.takes_word(b"--");
            } else if self.takes_word(b"!") {
                is_negated = !is_negated;
            } else {
                break;
            }
        }
        let mut commands = Vec::new();
        self.skip_blanks();
        // `time` alone is allowed, and so is `!`.
        if (time.is_some() || is_negated) && matches!(self.peek(), None | Some(b'\n' | b';' | b'&'))
        {
            return Ok(Pipeline {
                is_negated,
                time,
                commands,
            });
        }
        loop {
            let mut command = self.command()?;
            self.skip_blanks();
            let is_pipe = self.peek() == Some(b'|') && !self.starts_with(b"||");
            if is_pipe {
                self.at += 1;
                if self.takes(b"&") {
                    // `|&` stands for `2>&1 |`.
                    command.redirects.push(Redirect {
                        file: Some(Descriptor::Number(2)),
                        kind: RedirectKind::CopyOutput(Word {
                            parts: vec![Part::Quoted(b"1".to_vec())],
                            source: Rc::from(&b"1"[..]),
                            has_braces: false,
                        }),
                    });
                }
            }
            commands.push(command);
            if !is_pipe {
                break;
            }
            self.skip_lines()?;
        }
        Ok(Pipeline {
            is_negated,
            time,
            commands,
        })
    }

    fn command(&mut self) -> Result<Command> {
        self.skip_blanks();
        self.expand_alias();
        let line = self.line();
        let kind = match self.compound()? {
            Some(kind) => kind,
            None => return self.simple(line),
        };
        let mut redirects = Vec::new();
        if !matches!(kind, Kind::Function(..) | Kind::Coprocess(..)) {
            loop {
                self.skip_blanks();
                match self.redirect()? {
                    Some(redirect) => redirects.push(redirect),
                    None => break,
                }
            }
        }
        Ok(Command {
            kind,
            redirects,
            line,
        })
    }

    fn expect_word(&mut self, word: &[u8]) -> Result<()> {
        self.skip_lines()?;
        match self.takes_word(word) {
            true => Ok(()),
            false => self.unexpected(),
        }
    }

    /// `do ... done`, or `{ ... }`.
    fn loop_body(&mut self) -> Result<List> {
        self.skip_lines()?;
        if self.takes_word(b"{") {
            let body = self.list()?;
            self.expect_word(b"}")?;
            return Ok(body);
        }
        self.expect_word(b"do")?;
        let body = self.list()?;
        self.expect_word(b"done")?;
        Ok(body)
    }

    fn compound(&mut self) -> Result<Option<Kind>> {
        if self.starts_with(b"((") {
            let start = self.at;
            self.at += 2;
            if let Some(expression) = self.arithmetic()? {
                return Ok(Some(Kind::Arithmetic(expression)));
            }
            self.at = start;
        }
        if self.takes(b"(") {
            let list = self.list()?;
            self.skip_lines()?;
            if !self.takes(b")") {
                return self.unexpected();
            }
            return Ok(Some(Kind::Subshell(list)));
        }
        let word = self.plain_word().to_vec();
        if !RESERVED.contains(&word.as_slice()) || word == b"in" {
            return Ok(None);
        }
        // It can also be the name of a function.
        self.at += word.len();
        Ok(Some(match word.as_slice() {
            b"{" => {
                let list = self.list()?;
                self.expect_word(b"}")?;
                Kind::Group(list)
            }
            b"if" => {
                let mut branches = Vec::new();
                let mut otherwise = None;
                loop {
                    let condition = self.list()?;
                    self.expect_word(b"then")?;
                    branches.push((condition, self.list()?));
                    self.skip_lines()?;
                    if self.takes_word(b"elif") {
                        continue;
                    }
                    if self.takes_word(b"else") {
                        otherwise = Some(self.list()?);
                    }
                    self.expect_word(b"fi")?;
                    break;
                }
                Kind::If(branches, otherwise)
            }
            b"while" | b"until" => {
                let condition = self.list()?;
                Kind::Loop(condition, word == b"until", self.loop_body()?)
            }
            b"for" | b"select" => self.for_loop(word == b"select")?,
            b"case" => self.case()?,
            b"[[" => {
                let test = self.test_or()?;
                self.skip_lines()?;
                if !self.takes_word(b"]]") {
                    return self.unexpected();
                }
                Kind::Test(test)
            }
            b"function" => {
                self.skip_blanks();
                let name = self.plain_word().to_vec();
                if name.is_empty() {
                    return self.unexpected();
                }
                self.at += name.len();
                self.skip_blanks();
                if self.takes(b"(") {
                    self.skip_blanks();
                    if !self.takes(b")") {
                        return self.unexpected();
                    }
                }
                self.function(&name)?
            }
            b"coproc" => {
                self.skip_blanks();
                let start = self.at;
                let name = self.plain_word().to_vec();
                self.at += name.len();
                self.skip_blanks();
                // The first word is a name only before a command that is more than words.
                let has_name = is_name(&name)
                    && !RESERVED.contains(&name.as_slice())
                    && (self.peek() == Some(b'(') || RESERVED.contains(&self.plain_word()));
                let name = if has_name {
                    show(&name)
                } else {
                    String::from("COPROC")
                };
                if !has_name {
                    self.at = start;
                }
                Kind::Coprocess(name.into(), Box::new(self.command()?))
            }
            _ => {
                self.at -= word.len();
                return self.unexpected();
            }
        }))
    }

    fn function(&mut self, name: &[u8]) -> Result<Kind> {
        self.skip_lines()?;
        let body = self.command()?;
        if matches!(body.kind, Kind::Simple(_)) {
            return self.unexpected();
        }
        Ok(Kind::Function(show(name).into(), Rc::new(body)))
    }

    fn for_loop(&mut self, is_select: bool) -> Result<Kind> {
        self.skip_blanks();
        if !is_select && self.takes(b"((") {
            let mut parts = Vec::new();
            for end in [&b";"[..], b";", b"))"] {
                let start = self.at;
                let Some(len) = self.arithmetic_len(end) else {
                    return self.unclosed(")");
                };
                let source = self.text[start..start + len].to_vec();
                self.at = start + len + end.len();
                parts.push(self.arithmetic_word(source)?);
            }
            self.skip_blanks();
            self.takes(b";");
            let body = self.loop_body()?;
            let Ok(parts) = <[Word; 3]>::try_from(parts) else {
                return self.unexpected();
            };
            return Ok(Kind::ForArithmetic(Box::new(parts), body));
        }
        let name = self.plain_word().to_vec();
        if !is_name(&name) {
            return match name.is_empty() {
                true => self.unexpected(),
                false => Err(Error::Wrong(format!(
                    "`{}': not a valid identifier",
                    show(&name)
                ))),
            };
        }
        self.at += name.len();
        self.skip_blanks();
        let had_sign = self.takes(b";");
        self.skip_lines()?;
        let mut words = None;
        if !had_sign && self.takes_word(b"in") {
            let mut list = Vec::new();
            loop {
                self.skip_blanks();
                match self.word()? {
                    Some(word) => list.push(word),
                    None => break,
                }
            }
            if !self.takes(b";") && self.peek() != Some(b'\n') {
                return self.unexpected();
            }
            words = Some(list);
        }
        let body = self.loop_body()?;
        let name = show(&name).into();
        Ok(match is_select {
            true => Kind::Select(name, words, body),
            false => Kind::For(name, words, body),
        })
    }

    fn case(&mut self) -> Result<Kind> {
        self.skip_blanks();
        let Some(word) = self.word()? else {
            return self.unexpected();
        };
        self.expect_word(b"in")?;
        let mut items = Vec::new();
        loop {
            self.skip_lines()?;
            if self.takes_word(b"esac") {
                break;
            }
            self.takes(b"(");
            let mut patterns = Vec::new();
            loop {
                self.skip_blanks();
                match self.word()? {
                    Some(pattern) => patterns.push(pattern),
                    None => return self.unexpected(),
                }
                self.skip_blanks();
                if !self.takes(b"|") {
                    break;
                }
            }
            if !self.takes(b")") {
                return self.unexpected();
            }
            self.skip_lines()?;
            let body = match self.is_list_end() {
                true => List::new(),
                false => self.list()?,
            };
            self.skip_lines()?;
            let ends = [
                (&b";;&"[..], CaseEnd::Continue),
                (b";;", CaseEnd::Stop),
                (b";&", CaseEnd::FallThrough),
            ];
            let end = ends
                .into_iter()
                .find(|(sign, _)| self.takes(sign))
                .map(|(_, end)| end);
            items.push(CaseItem {
                patterns,
                body,
                end: end.unwrap_or(CaseEnd::Stop),
            });
            if end.is_none() {
                self.expect_word(b"esac")?;
                break;
            }
        }
        Ok(Kind::Case(word, items))
    }

    fn test_or(&mut self) -> Result<Test> {
        let mut left = self.test_and()?;
        loop {
            self.skip_lines()?;
            if !self.takes(b"||") {
                return Ok(left);
            }
            left = Test::Or(Box::new(left), Box::new(self.test_and()?));
        }
    }

    fn test_and(&mut self) -> Result<Test> {
        let mut left = self.test_one()?;
        loop {
            self.skip_lines()?;
            if !self.takes(b"&&") {
                return Ok(left);
            }
            left = Test::And(Box::new(left), Box::new(self.test_one()?));
        }
    }

    fn test_word(&mut self, until: Until) -> Result<Word> {
        self.skip_blanks();
        let before = std::mem::replace(&mut self.extended_globs, true);
        let word = self.word_until(until);
        self.extended_globs = before;
        match word? {
            Some(word) => Ok(word),
            None => self.unexpected(),
        }
    }

    fn test_one(&mut self) -> Result<Test> {
        self.depth += 1;
        if self.depth > 300 {
            return Err(Error::Wrong(String::from("commands are nested too deep")));
        }
        let test = self.test_inside();
        self.depth -= 1;
        test
    }

    fn test_inside(&mut self) -> Result<Test> {
        self.skip_lines()?;
        if self.takes_word(b"!") {
            return Ok(Test::Not(Box::new(self.test_one()?)));
        }
        if self.takes(b"(") {
            let test = self.test_or()?;
            self.skip_lines()?;
            return match self.takes(b")") {
                true => Ok(test),
                false => self.unexpected(),
            };
        }
        let plain = self.plain_word();
        if let [b'-', letter] = *plain
            && letter.is_ascii_alphabetic()
        {
            let start = self.at;
            self.at += 2;
            self.skip_blanks();
            // Before an operator, it is an ordinary word.
            let is_operator = self.is_word(b"]]")
                || self.is_word(b"==")
                || self.is_word(b"=")
                || self.is_word(b"!=");
            if !is_operator && !matches!(self.peek(), None | Some(b'\n' | b'&' | b'|' | b')')) {
                return Ok(Test::Unary(letter, self.test_word(Until::Blank)?));
            }
            self.at = start;
        }
        if self.is_word(b"]]") {
            return self.unexpected();
        }
        let left = self.test_word(Until::Blank)?;
        self.skip_blanks();
        let operator = if self.takes_word(b"=~") {
            TestOperator::MatchesRegex
        } else if self.takes_word(b"==") || self.takes_word(b"=") {
            TestOperator::Matches
        } else if self.takes_word(b"!=") {
            TestOperator::MatchesNot
        } else if self.takes(b"<") {
            TestOperator::Before
        } else if self.takes(b">") {
            TestOperator::After
        } else if let Some(name) = TESTS.iter().find(|name| self.is_word(name.as_bytes())) {
            self.at += name.len();
            TestOperator::Other(name)
        } else {
            return Ok(Test::Word(left));
        };
        let until = match operator {
            TestOperator::MatchesRegex => Until::BlankInRegex,
            _ => Until::Blank,
        };
        let right = self.test_word(until)?;
        Ok(Test::Binary(operator, left, right))
    }

    fn simple(&mut self, line: u32) -> Result<Command> {
        let mut simple = Simple::default();
        let mut redirects = Vec::new();
        let mut is_declaration = false;
        loop {
            self.skip_blanks();
            if let Some(redirect) = self.redirect()? {
                redirects.push(redirect);
                continue;
            }
            if simple.arguments.is_empty() || is_declaration {
                if let Some(assignment) = self.assignment()? {
                    match is_declaration {
                        true => simple.arguments.push(Argument::Assignment(assignment)),
                        false => simple.assignments.push(assignment),
                    }
                    continue;
                }
                if simple.arguments.is_empty() && !simple.assignments.is_empty() {
                    self.expand_alias();
                }
            }
            let plain = self.plain_word().to_vec();
            let Some(word) = self.word()? else {
                break;
            };
            if simple.arguments.is_empty() {
                self.skip_blanks();
                let is_function = self.peek() == Some(b'(')
                    && simple.assignments.is_empty()
                    && redirects.is_empty();
                if is_function {
                    self.at += 1;
                    self.skip_blanks();
                    if !self.takes(b")") {
                        return self.unexpected();
                    }
                    let kind = self.function(&word.source)?;
                    return Ok(Command {
                        kind,
                        redirects,
                        line,
                    });
                }
            }
            simple.arguments.push(Argument::Word(word));
            // `command` and `builtin` leave the meaning to the next word.
            let is_prefix = |argument: &Argument| matches!(argument, Argument::Word(word) if matches!(&*word.source, b"command" | b"builtin"));
            let all_before = simple.arguments.len() - 1;
            if simple.arguments[..all_before].iter().all(is_prefix) {
                is_declaration = DECLARATIONS.contains(&plain.as_slice());
            }
        }
        if simple.arguments.is_empty() && simple.assignments.is_empty() && redirects.is_empty() {
            return self.unexpected();
        }
        Ok(Command {
            kind: Kind::Simple(simple),
            redirects,
            line,
        })
    }

    /// How long the index at the start of the rest is, with its brackets.
    fn index_len(&self, start: usize) -> Option<usize> {
        let text = self.text.get(start..)?;
        if text.first() != Some(&b'[') {
            return None;
        }
        let mut depth = 0;
        let mut at = 0;
        while let Some(byte) = text.get(at) {
            match byte {
                b'\\' => at += 1,
                b'\'' | b'"' => {
                    at += 1;
                    at += text.get(at..)?.iter().position(|other| other == byte)?;
                }
                b'[' => depth += 1,
                b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(at + 1);
                    }
                }
                b'\n' => return None,
                _ => {}
            }
            at += 1;
        }
        None
    }

    fn assignment(&mut self) -> Result<Option<Assignment>> {
        let start = self.at;
        let len = name_len(self.rest());
        if len == 0 {
            return Ok(None);
        }
        let name: Rc<str> = show(&self.rest()[..len]).into();
        let mut at = start + len;
        let mut index = None;
        if let Some(len) = self.index_len(at) {
            index = Some(self.text[at + 1..at + len - 1].to_vec());
            at += len;
        }
        let appends = self.text.get(at) == Some(&b'+');
        at += usize::from(appends);
        if self.text.get(at) != Some(&b'=') {
            return Ok(None);
        }
        self.at = at + 1;
        let index = index.map(|index| self.index_word(index)).transpose()?;
        if self.peek() == Some(b'(') && index.is_none() {
            self.at += 1;
            let value = AssignedValue::Array(self.array_values()?);
            return Ok(Some(Assignment {
                name,
                index,
                appends,
                value,
            }));
        }
        let value = self.value()?;
        Ok(Some(Assignment {
            name,
            index,
            appends,
            value: AssignedValue::Text(value),
        }))
    }

    /// The text after a `=`, where `~` has a meaning at more places.
    fn value(&mut self) -> Result<Word> {
        let start = self.at;
        let mut parts = self.parts(Until::Blank)?;
        let mut is_start = true;
        let mut new = Vec::new();
        for part in parts.drain(..) {
            let Part::Text(text) = part else {
                is_start = false;
                new.push(part);
                continue;
            };
            let mut rest = text.as_slice();
            loop {
                if is_start && rest.first() == Some(&b'~') {
                    let len = rest
                        .iter()
                        .take_while(|byte| !matches!(byte, b'/' | b':'))
                        .count();
                    new.push(Part::Home(rest[1..len].to_vec()));
                    rest = &rest[len..];
                }
                match rest.iter().position(|byte| *byte == b':') {
                    Some(at) => {
                        new.push(Part::Text(rest[..=at].to_vec()));
                        rest = &rest[at + 1..];
                        is_start = true;
                    }
                    None => {
                        if !rest.is_empty() {
                            new.push(Part::Text(rest.to_vec()));
                            is_start = false;
                        }
                        break;
                    }
                }
            }
        }
        Ok(Word {
            parts: new,
            source: self.text[start..self.at].into(),
            has_braces: false,
        })
    }

    fn array_values(&mut self) -> Result<Vec<(Option<(Word, bool)>, Word)>> {
        let mut values = Vec::new();
        loop {
            self.skip_lines()?;
            if self.takes(b")") {
                return Ok(values);
            }
            if self.at >= self.text.len() {
                return self.unclosed(")");
            }
            if let Some(len) = self.index_len(self.at) {
                let after = &self.text[self.at + len..];
                let appends = after.starts_with(b"+=");
                if appends || after.starts_with(b"=") {
                    let index = self.text[self.at + 1..self.at + len - 1].to_vec();
                    self.at += len + 1 + usize::from(appends);
                    let index = self.index_word(index)?;
                    values.push((Some((index, appends)), self.value()?));
                    continue;
                }
            }
            match self.word()? {
                Some(word) => values.push((None, word)),
                None => return self.unexpected(),
            }
        }
    }

    pub fn index_word(&self, source: Vec<u8>) -> Result<Word> {
        let copy = source.as_slice().into();
        Ok(Word {
            parts: self.inside(source).parts(Until::EndWithQuotes)?,
            source: copy,
            has_braces: false,
        })
    }

    fn redirect(&mut self) -> Result<Option<Redirect>> {
        let start = self.at;
        let mut file = None;
        let digits = self
            .rest()
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits > 0 && matches!(self.peek_at(digits), Some(b'<' | b'>')) {
            let number = show(&self.rest()[..digits]).parse();
            file = Some(Descriptor::Number(number.unwrap_or(-1)));
            self.at += digits;
        } else if self.peek() == Some(b'{') {
            let mut len = name_len(&self.rest()[1..]);
            if len > 0 {
                len += self.index_len(self.at + 1 + len).unwrap_or(0);
            }
            let is_target = len > 0 && self.peek_at(len + 1) == Some(b'}');
            if is_target && matches!(self.peek_at(len + 2), Some(b'<' | b'>')) {
                file = Some(Descriptor::Variable(show(&self.rest()[1..=len]).into()));
                self.at += len + 2;
            }
        }
        // Those with a `(` belong to a word.
        let is_process = matches!(self.rest(), [b'<' | b'>', b'(', ..]);
        const SIGNS: &[&[u8]] = &[
            b"&>>", b"&>", b"<<<", b"<<-", b"<<", b"<&", b"<>", b"<", b">>", b">&", b">|", b">",
        ];
        let sign = SIGNS.iter().find(|sign| self.starts_with(sign));
        let Some(sign) = sign.filter(|_| !is_process) else {
            self.at = start;
            return Ok(None);
        };
        self.at += sign.len();
        self.skip_blanks();
        let word_start = self.at;
        let Some(word) = self.word()? else {
            return self.unexpected();
        };
        let kind = match *sign {
            b"&>>" => RedirectKind::Both(word, true),
            b"&>" => RedirectKind::Both(word, false),
            b"<<<" => RedirectKind::Line(word),
            b"<<-" | b"<<" => {
                let source = &self.text[word_start..self.at];
                let is_quoted = source
                    .iter()
                    .any(|byte| matches!(byte, b'\'' | b'"' | b'\\'));
                let mut delimiter = Vec::new();
                let mut bytes = source.iter();
                let mut quote = None;
                while let Some(byte) = bytes.next() {
                    match (byte, quote) {
                        (b'\'' | b'"', None) => quote = Some(byte),
                        (_, Some(open)) if open == byte => quote = None,
                        (b'\\', None) => delimiter.extend(bytes.next()),
                        _ => delimiter.push(*byte),
                    }
                }
                let here = HereText {
                    word: Rc::new(OnceCell::new()),
                    delimiter: delimiter.into(),
                    is_quoted,
                    strips_tabs: *sign == b"<<-",
                };
                self.waiting.push(here.clone());
                RedirectKind::Text(here)
            }
            b"<&" => RedirectKind::CopyInput(word),
            b"<>" => RedirectKind::ReadWrite(word),
            b"<" => RedirectKind::Read(word),
            b">>" => RedirectKind::Append(word),
            b">&" => RedirectKind::CopyOutput(word),
            b">|" => RedirectKind::Replace(word),
            _ => RedirectKind::Write(word),
        };
        Ok(Some(Redirect { file, kind }))
    }

    fn word(&mut self) -> Result<Option<Word>> {
        self.word_until(Until::Blank)
    }

    fn word_until(&mut self, until: Until) -> Result<Option<Word>> {
        let start = self.at;
        let mut parts = self.parts(until)?;
        if self.at == start {
            return Ok(None);
        }
        // `~` at the start, or in something that looks like an assignment.
        if let Some(Part::Text(text)) = parts.first() {
            let name = name_len(text);
            let home = match text.first() {
                Some(b'~') => Some(0),
                _ if name > 0 && text[name..].starts_with(b"=~") => Some(name + 1),
                _ => None,
            };
            if let Some(home) = home {
                let len = text[home..]
                    .iter()
                    .take_while(|byte| !matches!(byte, b'/' | b':'))
                    .count();
                let is_whole = home + len < text.len() || parts.len() == 1;
                if is_whole {
                    let pieces = [
                        Part::Text(text[..home].to_vec()),
                        Part::Home(text[home + 1..home + len].to_vec()),
                        Part::Text(text[home + len..].to_vec()),
                    ];
                    let is_used =
                        |part: &Part| !matches!(part, Part::Text(text) if text.is_empty());
                    parts.splice(..1, pieces.into_iter().filter(is_used));
                }
            }
        }
        let has_braces = parts
            .iter()
            .any(|part| matches!(part, Part::Text(text) if text.contains(&b'{')));
        Ok(Some(Word {
            parts,
            source: self.text[start..self.at].into(),
            has_braces,
        }))
    }

    /// Reads text with everything that stands for other text.
    fn parts(&mut self, until: Until) -> Result<Vec<Part>> {
        let mut parts = Vec::new();
        let mut plain: Vec<u8> = Vec::new();
        // In double quotes, only few characters have a meaning.
        let is_quoted = matches!(until, Until::Quote | Until::End | Until::Mark(_, true));
        let flush = |plain: &mut Vec<u8>, parts: &mut Vec<Part>| {
            if !plain.is_empty() {
                let text = std::mem::take(plain);
                parts.push(if is_quoted {
                    Part::Quoted(text)
                } else {
                    Part::Text(text)
                });
            }
        };
        let is_blank_end = matches!(until, Until::Blank | Until::BlankInRegex);
        let mut brackets = 0;
        loop {
            let Some(byte) = self.peek() else {
                match until {
                    Until::Quote => return self.unclosed("\""),
                    Until::Mark(..) => return self.unclosed("}"),
                    _ => break,
                }
            };
            match (until, byte) {
                (Until::Quote, b'"') => break,
                (Until::Mark(marks, _), _) if marks.contains(&byte) => break,
                (Until::BlankInRegex, b'(') => brackets += 1,
                (Until::BlankInRegex, b')') if brackets > 0 => brackets -= 1,
                (Until::BlankInRegex, b'|' | b'<' | b'>' | b'&') if brackets > 0 => {}
                (Until::BlankInRegex, b'|') if self.peek_at(1) != Some(b'|') => {}
                (Until::BlankInRegex, b' ' | b'\t') if brackets > 0 => {}
                (Until::Blank | Until::BlankInRegex, b'<' | b'>')
                    if self.peek_at(1) == Some(b'(') =>
                {
                    self.at += 2;
                    let list = self.list_in_brackets()?;
                    flush(&mut plain, &mut parts);
                    parts.push(Part::Process(list, byte == b'>'));
                    continue;
                }
                _ if is_blank_end && is_meta(byte) => break,
                _ => {}
            }
            let is_extended =
                matches!(byte, b'?' | b'*' | b'+' | b'@' | b'!') && self.peek_at(1) == Some(b'(');
            if is_extended && self.extended_globs && until == Until::Blank {
                self.at += 2;
                plain.extend([byte, b'(']);
                self.extended_glob(&mut plain, &mut parts)?;
                continue;
            }
            match byte {
                b'\\' => {
                    let Some(next) = self.peek_at(1) else {
                        self.at += 1;
                        plain.push(b'\\');
                        continue;
                    };
                    self.at += 2;
                    if next == b'\n' {
                        continue;
                    }
                    let has_meaning = match until {
                        Until::Quote => matches!(next, b'$' | b'`' | b'"' | b'\\'),
                        Until::End => matches!(next, b'$' | b'`' | b'\\'),
                        Until::Mark(_, true) => matches!(next, b'$' | b'`' | b'"' | b'\\' | b'}'),
                        _ => true,
                    };
                    if has_meaning {
                        flush(&mut plain, &mut parts);
                        parts.push(Part::Quoted(vec![next]));
                    } else {
                        plain.extend([b'\\', next]);
                    }
                }
                b'\'' if !is_quoted => {
                    let rest = &self.text[self.at + 1..];
                    let Some(len) = rest.iter().position(|byte| *byte == b'\'') else {
                        return self.unclosed("'");
                    };
                    flush(&mut plain, &mut parts);
                    parts.push(Part::Quoted(rest[..len].to_vec()));
                    self.at += len + 2;
                }
                b'"' if until != Until::End => {
                    self.at += 1;
                    let inside = self.parts(Until::Quote)?;
                    self.at += 1;
                    flush(&mut plain, &mut parts);
                    parts.push(Part::DoubleQuoted(inside));
                }
                b'$' => {
                    let start = self.at;
                    match self.dollar(is_quoted)? {
                        Some(part) => {
                            flush(&mut plain, &mut parts);
                            parts.push(part);
                        }
                        None => {
                            self.at = start + 1;
                            plain.push(b'$');
                        }
                    }
                }
                b'`' => {
                    self.at += 1;
                    let list = self.backquoted(is_quoted)?;
                    flush(&mut plain, &mut parts);
                    parts.push(Part::Command(list));
                }
                _ => {
                    self.at += 1;
                    plain.push(byte);
                }
            }
        }
        flush(&mut plain, &mut parts);
        Ok(parts)
    }

    /// The rest of something such as `@(a|b)`.
    fn extended_glob(&mut self, plain: &mut Vec<u8>, parts: &mut Vec<Part>) -> Result<()> {
        loop {
            let inside = self.parts(Until::Mark(b"|)(", false));
            let inside = match inside {
                Err(Error::Incomplete(_)) => return self.unclosed(")"),
                inside => inside?,
            };
            for part in inside {
                match part {
                    Part::Text(text) => plain.extend(text),
                    part => {
                        if !plain.is_empty() {
                            parts.push(Part::Text(std::mem::take(plain)));
                        }
                        parts.push(part);
                    }
                }
            }
            let Some(byte) = self.peek() else {
                return self.unclosed(")");
            };
            self.at += 1;
            plain.push(byte);
            match byte {
                b')' => return Ok(()),
                b'(' => self.extended_glob(plain, parts)?,
                _ => {}
            }
        }
    }

    /// Commands up to a `)`, which is skipped.
    fn list_in_brackets(&mut self) -> Result<Rc<List>> {
        // Aliases have no meaning here, because the text is not changed.
        let aliases = self.aliases.take();
        let waiting = std::mem::take(&mut self.waiting);
        self.skip_lines()?;
        let list = match self.peek() {
            Some(b')') => Ok(List::new()),
            None => self.unclosed(")"),
            _ => self.list(),
        };
        let list = match list {
            Ok(list) => list,
            Err(err) => return Err(err),
        };
        self.skip_lines()?;
        self.aliases = aliases;
        self.waiting = waiting;
        if self.at >= self.text.len() {
            return self.unclosed(")");
        }
        if !self.takes(b")") {
            return self.unexpected();
        }
        Ok(Rc::new(list))
    }

    /// The commands up to the next backquote.
    fn backquoted(&mut self, is_quoted: bool) -> Result<Rc<List>> {
        let mut source = Vec::new();
        loop {
            let Some(byte) = self.peek() else {
                return self.unclosed("`");
            };
            self.at += 1;
            match (byte, self.peek()) {
                (b'`', _) => break,
                (b'\\', Some(next)) => {
                    self.at += 1;
                    let is_escape =
                        matches!(next, b'$' | b'`' | b'\\') || is_quoted && next == b'"';
                    if !is_escape {
                        source.push(b'\\');
                    }
                    source.push(next);
                }
                _ => source.push(byte),
            }
        }
        let mut parser = self.inside(source);
        let mut list = List::new();
        let wrong = |err| match err {
            Error::Incomplete(message) | Error::Wrong(message) => Error::Wrong(message),
        };
        while let Some(more) = parser.next().map_err(wrong)? {
            list.extend(more);
        }
        Ok(Rc::new(list))
    }

    /// How far it is to the end of an arithmetic expression, or nothing if there is none.
    fn arithmetic_len(&self, end: &[u8]) -> Option<usize> {
        let text = self.rest();
        let mut depth = 0;
        let mut at = 0;
        while let Some(byte) = text.get(at) {
            if depth == 0 && text[at..].starts_with(end) {
                return Some(at);
            }
            match byte {
                b'\\' => at += 1,
                b'\'' | b'"' => {
                    at += 1;
                    at += text.get(at..)?.iter().position(|other| other == byte)?;
                }
                b'(' => depth += 1,
                b')' if depth == 0 => return None,
                b')' => depth -= 1,
                _ => {}
            }
            at += 1;
        }
        None
    }

    pub fn arithmetic_word(&self, source: Vec<u8>) -> Result<Word> {
        let copy = source.as_slice().into();
        Ok(Word {
            parts: self.inside(source).parts(Until::EndWithQuotes)?,
            source: copy,
            has_braces: false,
        })
    }

    /// Reads a text as if it stood in double quotes, where a `"` has no meaning.
    pub fn quoted_word(&mut self, source: Vec<u8>) -> Result<Word> {
        let copy = source.as_slice().into();
        Ok(Word {
            parts: self.inside(source).parts(Until::End)?,
            source: copy,
            has_braces: false,
        })
    }

    /// An expression up to `))`, which is skipped. Without one, these are commands.
    fn arithmetic(&mut self) -> Result<Option<Word>> {
        let Some(len) = self.arithmetic_len(b"))") else {
            return Ok(None);
        };
        let source = self.rest()[..len].to_vec();
        self.at += len + 2;
        self.arithmetic_word(source).map(Some)
    }

    /// What a `$` stands for, or nothing if it is only a character.
    fn dollar(&mut self, is_quoted: bool) -> Result<Option<Part>> {
        self.at += 1;
        let simple = |name| {
            Part::Parameter(Box::new(Parameter {
                name,
                index: None,
                is_indirect: false,
                operation: Operation::Get,
            }))
        };
        let Some(next) = self.peek() else {
            return Ok(None);
        };
        match next {
            b'\'' if !is_quoted => {
                self.at += 1;
                let mut len = 0;
                let rest = self.rest();
                loop {
                    match rest.get(len) {
                        None => return self.unclosed("'"),
                        Some(b'\'') => break,
                        Some(b'\\') => len += 2,
                        Some(_) => len += 1,
                    }
                }
                let text = unescape(&rest[..len], false).0;
                self.at += len + 1;
                Ok(Some(Part::Quoted(text)))
            }
            b'"' if !is_quoted => {
                self.at += 1;
                let inside = self.parts(Until::Quote)?;
                self.at += 1;
                Ok(Some(Part::DoubleQuoted(inside)))
            }
            b'(' => {
                if self.starts_with(b"((") {
                    let start = self.at;
                    self.at += 2;
                    if let Some(expression) = self.arithmetic()? {
                        return Ok(Some(Part::Arithmetic(expression.parts)));
                    }
                    self.at = start;
                }
                self.at += 1;
                self.list_in_brackets()
                    .map(|list| Some(Part::Command(list)))
            }
            b'[' => {
                let Some(len) = self.index_len(self.at) else {
                    return Ok(None);
                };
                let source = self.rest()[1..len - 1].to_vec();
                self.at += len;
                Ok(Some(Part::Arithmetic(self.arithmetic_word(source)?.parts)))
            }
            b'{' => {
                self.at += 1;
                self.parameter(is_quoted)
                    .map(|parameter| Some(Part::Parameter(Box::new(parameter))))
            }
            b'0'..=b'9' => {
                self.at += 1;
                Ok(Some(simple(Name::Position(usize::from(next - b'0')))))
            }
            b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!' => {
                self.at += 1;
                Ok(Some(simple(Name::Special(next))))
            }
            _ => {
                let len = name_len(self.rest());
                if len == 0 {
                    return Ok(None);
                }
                let name = show(&self.rest()[..len]).into();
                self.at += len;
                Ok(Some(simple(Name::Variable(name))))
            }
        }
    }

    fn parameter_name(&mut self) -> Option<Name> {
        let next = self.peek()?;
        if next.is_ascii_digit() {
            let len = self
                .rest()
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            let number = show(&self.rest()[..len]).parse().ok()?;
            self.at += len;
            return Some(Name::Position(number));
        }
        if matches!(next, b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!') {
            self.at += 1;
            return Some(Name::Special(next));
        }
        let len = name_len(self.rest());
        let name = show(&self.rest()[..len]).into();
        self.at += len;
        (len > 0).then_some(Name::Variable(name))
    }

    /// Text up to one of the marks inside `${...}`.
    fn operand(&mut self, marks: &'static [u8], is_quoted: bool) -> Result<Word> {
        let start = self.at;
        let mut parts = self.parts(Until::Mark(marks, is_quoted))?;
        if let (false, Some(Part::Text(text))) = (is_quoted, parts.first())
            && text.first() == Some(&b'~')
        {
            let len = text.iter().take_while(|byte| **byte != b'/').count();
            let pieces = [
                Part::Home(text[1..len].to_vec()),
                Part::Text(text[len..].to_vec()),
            ];
            parts.splice(..1, pieces);
        }
        Ok(Word {
            parts,
            source: self.text[start..self.at].into(),
            has_braces: false,
        })
    }

    /// What follows `${`, with the `}` at the end. Something wrong is an error only when it is
    /// needed.
    fn parameter(&mut self, is_quoted: bool) -> Result<Parameter> {
        let start = self.at;
        let message = match self.parameter_inside(is_quoted) {
            Err(Error::Wrong(message)) if message.ends_with("bad substitution") => message,
            result => return result,
        };
        self.at = start;
        let mut depth = 0;
        while let Some(byte) = self.peek() {
            self.at += 1;
            match byte {
                b'{' => depth += 1,
                b'}' if depth == 0 => {
                    return Ok(Parameter {
                        name: Name::Special(b'?'),
                        index: None,
                        is_indirect: false,
                        operation: Operation::Bad(message.into()),
                    });
                }
                b'}' => depth -= 1,
                _ => {}
            }
        }
        self.unclosed("}")
    }

    fn parameter_inside(&mut self, is_quoted: bool) -> Result<Parameter> {
        let start = self.at;
        let bad = |parser: &Self| {
            let rest = &parser.text[start..];
            let len = rest
                .iter()
                .position(|byte| *byte == b'}')
                .unwrap_or(rest.len());
            Error::Wrong(format!("${{{}}}: bad substitution", show(&rest[..len])))
        };
        let after = self.peek_at(1);
        // `${#name}`, but `${#}` and `${#-x}` are about the number of arguments.
        let is_len = self.peek() == Some(b'#')
            && (name_len(&self.rest()[1..]) > 0
                || after.is_some_and(|byte| byte.is_ascii_digit())
                || matches!(after, Some(b'@' | b'*' | b'?' | b'-' | b'$' | b'!' | b'#'))
                    && self.peek_at(2) == Some(b'}'));
        let is_indirect = self.peek() == Some(b'!')
            && after.is_some_and(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'@' | b'*' | b'#')
            })
            && !(matches!(after, Some(b'@' | b'*' | b'#')) && self.peek_at(2) != Some(b'}'));
        self.at += usize::from(is_len || is_indirect);
        let name = self
            .parameter_name()
            .ok_or_else(|| match self.text.len() > self.at {
                true => bad(self),
                false => Error::Incomplete(String::from(
                    "unexpected EOF while looking for matching `}'",
                )),
            })?;
        let mut index = None;
        if matches!(name, Name::Variable(_))
            && let Some(len) = self.index_len(self.at)
        {
            let source = self.rest()[1..len - 1].to_vec();
            self.at += len;
            index = Some(match source.as_slice() {
                b"@" => Index::All,
                b"*" => Index::Joined,
                _ => Index::One(self.index_word(source)?),
            });
        }
        let mut parameter = Parameter {
            name,
            index,
            is_indirect,
            operation: Operation::Get,
        };
        if is_len {
            parameter.operation = Operation::Length;
            return match self.takes(b"}") {
                true => Ok(parameter),
                false => Err(bad(self)),
            };
        }
        if is_indirect {
            let keys = match parameter.index {
                Some(Index::All) => Some(true),
                Some(Index::Joined) => Some(false),
                _ => None,
            };
            if let Some(is_all) = keys.filter(|_| self.peek() == Some(b'}')) {
                self.at += 1;
                parameter.is_indirect = false;
                parameter.operation = Operation::Keys(is_all);
                return Ok(parameter);
            }
            if self.starts_with(b"*}") || self.starts_with(b"@}") {
                parameter.is_indirect = false;
                parameter.operation = Operation::Names(self.peek() == Some(b'@'));
                self.at += 2;
                return Ok(parameter);
            }
        }
        let Some(sign) = self.peek() else {
            return self.unclosed("}");
        };
        self.at += 1;
        let has_colon = sign == b':' && matches!(self.peek(), Some(b'-' | b'=' | b'?' | b'+'));
        parameter.operation = match sign {
            b'}' => return Ok(parameter),
            b'-' | b'=' | b'?' | b'+' => {
                Operation::Default(sign, false, self.operand(b"}", is_quoted)?)
            }
            b':' if has_colon => {
                let sign = self.peek().unwrap_or(b'-');
                self.at += 1;
                Operation::Default(sign, true, self.operand(b"}", is_quoted)?)
            }
            b':' if self.peek() == Some(b'}') => return Err(bad(self)),
            b':' => {
                let offset = self.slice_part()?;
                let len = match self.takes(b":") {
                    true => Some(self.slice_part()?),
                    false => None,
                };
                Operation::Slice(offset, len)
            }
            b'#' | b'%' => {
                let is_longest = self.peek() == Some(sign);
                self.at += usize::from(is_longest);
                Operation::Remove(sign == b'%', is_longest, self.operand(b"}", false)?)
            }
            b'/' => {
                let all = self.takes(b"/");
                let anchor = match self.peek() {
                    Some(b'#') if !all => Anchor::Start,
                    Some(b'%') if !all => Anchor::End,
                    _ => Anchor::Anywhere,
                };
                self.at += usize::from(anchor != Anchor::Anywhere);
                let pattern = self.operand(b"/}", false)?;
                let new = match self.takes(b"/") {
                    true => Some(self.operand(b"}", false)?),
                    false => None,
                };
                Operation::Replace {
                    pattern,
                    new,
                    all,
                    anchor,
                }
            }
            b'^' | b',' | b'~' => {
                let all = self.peek() == Some(sign);
                self.at += usize::from(all);
                Operation::Case(sign, all, self.operand(b"}", false)?)
            }
            b'@' => {
                let letter = self
                    .peek()
                    .filter(u8::is_ascii_alphabetic)
                    .ok_or_else(|| bad(self))?;
                self.at += 1;
                Operation::Transform(letter)
            }
            _ => return Err(bad(self)),
        };
        match self.takes(b"}") {
            true => Ok(parameter),
            false if self.at >= self.text.len() => self.unclosed("}"),
            false => Err(bad(self)),
        }
    }

    /// A number after `:`, up to the next `:` or the end.
    fn slice_part(&mut self) -> Result<Word> {
        let text = self.rest();
        let (mut depth, mut questions, mut at) = (0, 0, 0);
        loop {
            match text.get(at) {
                None => return self.unclosed("}"),
                Some(b'(' | b'{' | b'[') => depth += 1,
                Some(b'}') if depth == 0 => break,
                Some(b')' | b'}' | b']') => depth -= 1,
                Some(b'?') => questions += 1,
                Some(b':') if depth == 0 && questions == 0 => break,
                Some(b':') if depth == 0 => questions -= 1,
                Some(_) => {}
            }
            at += 1;
        }
        let source = text[..at].to_vec();
        self.at += at;
        self.arithmetic_word(source)
    }
}
