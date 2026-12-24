//! Reads a pattern, and writes it in the syntax of `regex-automata`.

use std::{iter::Peekable, str::Chars};

use super::{Options, has_only_bytes};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Syntax {
    Basic,
    #[default]
    Extended,
    Perl,
}

#[derive(Clone, Debug)]
pub(super) enum Node {
    Empty,
    Char(char),
    /// Any character.
    Any,
    /// Any character but a line end, as `.` in Perl.
    AnyInLine,
    /// A set in the syntax of `regex-automata`.
    Set(String),
    Look(Look),
    Group(usize, Box<Node>),
    /// Together with flags such as `i`, which hold inside.
    Flags(String, Box<Node>),
    Concat(Vec<Node>),
    Alternatives(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        kind: Repeat,
    },
    Same(usize),
    /// Text before or after this place.
    Around {
        node: Box<Node>,
        is_behind: bool,
        is_negative: bool,
    },
    /// What was found before this does not belong to the match.
    Keep,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Repeat {
    Greedy,
    Lazy,
    /// Never gives anything back.
    Possessive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Look {
    /// `^` and `$`, which depend on the options.
    Start,
    End,
    TextStart,
    TextEnd,
    /// The end, or before a line end that is the last character.
    LastLineEnd,
    WordEdge,
    NoWordEdge,
    WordStart,
    WordEnd,
    /// No letter before, or after, whatever is on the other side.
    NoWordBefore,
    NoWordAfter,
}

pub(super) struct Parsed {
    pub node: Node,
    pub groups: usize,
    pub needs_backtracking: bool,
    /// Whether the first match can be shorter than others that begin there.
    pub is_ambiguous: bool,
}

type Result<T> = std::result::Result<T, String>;

const GROUP: &str = r"Unmatched ( or \(";
const NO_GROUP: &str = r"Unmatched ) or \)";
const BRACKET: &str = "Unmatched [, [^, [:, [., or [=";
const BACKSLASH: &str = "Trailing backslash";
const REFERENCE: &str = "Invalid back reference";
const REPEAT: &str = "Invalid preceding regular expression";

fn fail<T>(message: &str) -> Result<T> {
    Err(String::from(message))
}

struct Parser<'a> {
    rest: Peekable<Chars<'a>>,
    syntax: Syntax,
    options: Options,
    groups: usize,
    /// Those that have ended, which references can name.
    ended: Vec<usize>,
    names: Vec<(String, usize)>,
    depth: usize,
    needs_backtracking: bool,
    choices: usize,
    /// Whether `.` in Perl means line ends too.
    dot_all: bool,
    /// Whether spaces and comments are left out, as with `(?x)`.
    is_spaced: bool,
}

/// What the next characters are, after backslashes were looked at.
enum Token {
    Char(char),
    /// Something with a meaning, by its name in extended syntax.
    Special(char),
    /// A backslash and a letter.
    Escape(char),
}

pub(super) fn parse(text: &str, options: Options) -> Result<Parsed> {
    let mut parser = Parser {
        rest: text.chars().peekable(),
        syntax: options.syntax,
        options,
        groups: 0,
        ended: Vec::new(),
        names: Vec::new(),
        depth: 0,
        needs_backtracking: false,
        choices: 0,
        dot_all: false,
        is_spaced: false,
    };
    let node = parser.alternatives()?;
    if parser.rest.peek().is_some() {
        return fail(NO_GROUP);
    }
    Ok(Parsed {
        node,
        groups: parser.groups,
        needs_backtracking: parser.needs_backtracking,
        is_ambiguous: parser.choices > 1,
    })
}

impl Parser<'_> {
    fn alternatives(&mut self) -> Result<Node> {
        let mut parts = vec![self.sequence()?];
        while self.takes_special('|') {
            // Alternatives count twice, because one is enough for a shorter match.
            self.choices += 2;
            parts.push(self.sequence()?);
        }
        Ok(match parts.len() {
            1 => parts.remove(0),
            _ => Node::Alternatives(parts),
        })
    }

    /// Looks whether something special comes next, and skips it.
    fn takes_special(&mut self, wanted: char) -> bool {
        let mut ahead = self.rest.clone();
        let first = ahead.next();
        let is_there = match self.syntax {
            Syntax::Basic => first == Some('\\') && ahead.next() == Some(wanted),
            _ => first == Some(wanted),
        };
        if is_there {
            self.rest = ahead;
        }
        is_there
    }

    /// Whether the sequence ends here.
    fn is_at_end(&self) -> bool {
        let mut ahead = self.rest.clone();
        let is_basic = self.syntax == Syntax::Basic;
        match (ahead.next(), is_basic) {
            (None, _) => true,
            (Some('|'), false) => true,
            // Without a group it is an ordinary character in extended syntax.
            (Some(')'), false) => {
                self.depth > 0 || self.syntax == Syntax::Perl || self.options.is_strict
            }
            (Some('\\'), true) => matches!(ahead.next(), Some('|' | ')')),
            _ => false,
        }
    }

    fn token(&mut self) -> Result<Token> {
        let Some(next) = self.rest.next() else {
            return fail(BACKSLASH);
        };
        let is_basic = self.syntax == Syntax::Basic;
        if next != '\\' {
            return Ok(match next {
                '.' | '[' | '*' | '^' | '$' => Token::Special(next),
                '(' | '{' | '+' | '?' if !is_basic => Token::Special(next),
                _ => Token::Char(next),
            });
        }
        match self.rest.next() {
            None => fail(BACKSLASH),
            Some(next @ ('(' | '{' | '+' | '?')) if is_basic => Ok(Token::Special(next)),
            Some(next) if next.is_ascii_alphanumeric() => Ok(Token::Escape(next)),
            Some(next @ ('<' | '>' | '`' | '\'')) => Ok(Token::Escape(next)),
            Some(next) => Ok(Token::Char(next)),
        }
    }

    fn skip_spaces(&mut self) {
        while self.is_spaced {
            if self.rest.next_if_eq(&'#').is_some() {
                while !matches!(self.rest.next(), None | Some('\n')) {}
            } else if self.rest.next_if(char::is_ascii_whitespace).is_none() {
                break;
            }
        }
    }

    fn sequence(&mut self) -> Result<Node> {
        self.skip_spaces();
        let mut parts: Vec<Node> = Vec::new();
        // Nothing that could be repeated yet. A `*` is an ordinary character then.
        let mut is_start = true;
        while !self.is_at_end() {
            let before = self.rest.clone();
            let token = self.token()?;
            if let Token::Special(sign @ ('*' | '+' | '?' | '{')) = token {
                if is_start {
                    match (self.syntax, sign) {
                        (Syntax::Extended, _) if self.options.is_strict => return fail(REPEAT),
                        (Syntax::Perl, '{') => {}
                        (Syntax::Perl, _) => return fail("Nothing to repeat"),
                        (Syntax::Basic, '{') => return fail(REPEAT),
                        (Syntax::Basic, _) => {}
                        // As in GNU `grep`, it has no meaning in extended syntax.
                        (Syntax::Extended, '{') if self.interval()?.is_none() => {
                            self.rest = before;
                            self.rest.next();
                        }
                        (Syntax::Extended, _) => continue,
                    }
                    parts.push(Node::Char(sign));
                    is_start = false;
                    continue;
                }
                let range = match sign {
                    '*' => Some((0, None)),
                    '+' => Some((1, None)),
                    '?' => Some((0, Some(1))),
                    _ => self.interval()?,
                };
                let Some((min, max)) = range else {
                    // Not a number of repetitions after all.
                    self.rest = before;
                    self.rest.next();
                    parts.push(Node::Char('{'));
                    continue;
                };
                self.repeat(&mut parts, min, max);
                self.skip_spaces();
                continue;
            }
            let node = self.atom(token, parts.is_empty())?;
            is_start = matches!(node, Node::Look(Look::Start)) && self.syntax != Syntax::Perl;
            parts.push(node);
            self.skip_spaces();
        }
        Ok(match parts.len() {
            0 => Node::Empty,
            1 => parts.remove(0),
            _ => Node::Concat(parts),
        })
    }

    fn repeat(&mut self, parts: &mut Vec<Node>, min: u32, max: Option<u32>) {
        let Some(node) = parts.pop() else {
            return;
        };
        if Some(min) != max {
            self.choices += 1;
        }
        let kind = match self.rest.peek() {
            Some('?') if self.syntax == Syntax::Perl => Repeat::Lazy,
            Some('+') if self.syntax == Syntax::Perl => Repeat::Possessive,
            _ => Repeat::Greedy,
        };
        if kind != Repeat::Greedy {
            self.rest.next();
            self.needs_backtracking |= kind == Repeat::Possessive;
        }
        parts.push(Node::Repeat {
            node: Box::new(node),
            min,
            max,
            kind,
        });
    }

    fn number(&mut self) -> Option<u32> {
        let mut value = None;
        while let Some(digit) = self.rest.peek().and_then(|next| next.to_digit(10)) {
            self.rest.next();
            let so_far: u32 = value.unwrap_or(0);
            value = Some(so_far.saturating_mul(10).saturating_add(digit));
        }
        value
    }

    /// The numbers after `{`, or nothing if this is an ordinary character.
    fn interval(&mut self) -> Result<Option<(u32, Option<u32>)>> {
        const LIMIT: u32 = 32767;
        let is_basic = self.syntax == Syntax::Basic;
        let min = self.number();
        let has_comma = self.rest.next_if_eq(&',').is_some();
        let max = if has_comma { self.number() } else { min };
        let has_end = match is_basic {
            true => self.rest.next_if_eq(&'\\').is_some() && self.rest.next_if_eq(&'}').is_some(),
            false => self.rest.next_if_eq(&'}').is_some(),
        };
        let is_number =
            min.is_some() || has_comma && (max.is_some() || self.syntax != Syntax::Perl);
        if !has_end || !is_number {
            return match is_basic {
                true if self.rest.peek().is_none() => fail(r"Unmatched \{"),
                true => fail(r"Invalid content of \{\}"),
                false => Ok(None),
            };
        }
        let min = min.unwrap_or(0);
        if max.is_some_and(|max| max < min) {
            return fail(r"Invalid content of \{\}");
        }
        if min.max(max.unwrap_or(0)) > LIMIT {
            return fail("Regular expression too big");
        }
        Ok(Some((min, max)))
    }

    fn atom(&mut self, token: Token, is_first: bool) -> Result<Node> {
        let is_basic = self.syntax == Syntax::Basic;
        let is_perl = self.syntax == Syntax::Perl;
        Ok(match token {
            Token::Char(next) => Node::Char(next),
            Token::Escape(letter) => self.escape(letter)?,
            Token::Special('.') if is_perl && !self.dot_all => Node::AnyInLine,
            Token::Special('.') => Node::Any,
            Token::Special('[') => Node::Set(self.set()?),
            Token::Special('^') if !is_basic || is_first => Node::Look(Look::Start),
            Token::Special('$') if is_perl => Node::Look(Look::End),
            Token::Special('$') if !is_basic || self.is_at_end() => Node::Look(Look::End),
            Token::Special('(') => self.group(is_first)?,
            Token::Special(next) => Node::Char(next),
        })
    }

    fn group(&mut self, is_first: bool) -> Result<Node> {
        self.depth += 1;
        if self.depth > 200 {
            return fail("Regular expression too big");
        }
        let is_special = self.syntax == Syntax::Perl && self.rest.next_if_eq(&'?').is_some();
        let node = if is_special {
            self.perl_group(is_first)?
        } else {
            self.groups += 1;
            let number = self.groups;
            self.numbered_group(number)?
        };
        self.depth -= 1;
        Ok(node)
    }

    fn numbered_group(&mut self, number: usize) -> Result<Node> {
        let node = self.inside()?;
        self.ended.push(number);
        Ok(Node::Group(number, Box::new(node)))
    }

    fn inside(&mut self) -> Result<Node> {
        let node = self.alternatives()?;
        if self.takes_special(')') {
            Ok(node)
        } else {
            fail(GROUP)
        }
    }

    /// The name of a group, up to a certain character.
    fn name(&mut self, end: char) -> Result<String> {
        let mut name = String::new();
        loop {
            match self.rest.next() {
                Some(next) if next == end => return Ok(name),
                Some(next) if next == '_' || next.is_alphanumeric() => name.push(next),
                _ => return fail("Syntax error in the name of a group"),
            }
        }
    }

    fn named_group(&mut self, end: char) -> Result<Node> {
        let name = self.name(end)?;
        self.groups += 1;
        let number = self.groups;
        self.names.push((name, number));
        self.numbered_group(number)
    }

    fn around(&mut self, is_behind: bool, is_negative: bool) -> Result<Node> {
        self.needs_backtracking = true;
        let node = Box::new(self.inside()?);
        Ok(Node::Around {
            node,
            is_behind,
            is_negative,
        })
    }

    /// What follows after `(?`.
    fn perl_group(&mut self, is_first: bool) -> Result<Node> {
        match self.rest.next() {
            Some(':') => self.inside(),
            Some('|') => {
                // Each alternative counts its groups from the same number.
                self.needs_backtracking = true;
                let (start, mut most) = (self.groups, self.groups);
                let mut parts = vec![self.sequence()?];
                while self.takes_special('|') {
                    most = most.max(self.groups);
                    self.groups = start;
                    parts.push(self.sequence()?);
                }
                self.groups = most.max(self.groups);
                match self.takes_special(')') {
                    true => Ok(Node::Alternatives(parts)),
                    false => fail(GROUP),
                }
            }
            Some('=') => self.around(false, false),
            Some('!') => self.around(false, true),
            Some('P') if self.rest.next_if_eq(&'<').is_some() => self.named_group('>'),
            Some('\'') => self.named_group('\''),
            Some('<') if self.rest.next_if_eq(&'=').is_some() => self.around(true, false),
            Some('<') if self.rest.next_if_eq(&'!').is_some() => self.around(true, true),
            Some('<') => self.named_group('>'),
            Some('>') => {
                self.needs_backtracking = true;
                let node = Box::new(self.inside()?);
                Ok(Node::Repeat {
                    node,
                    min: 1,
                    max: Some(1),
                    kind: Repeat::Possessive,
                })
            }
            Some('#') => {
                while !matches!(self.rest.next(), None | Some(')')) {}
                Ok(Node::Empty)
            }
            Some(first) => {
                let mut flags = String::new();
                let mut next = Some(first);
                while let Some(flag @ ('i' | 'm' | 's' | 'x' | '-')) = next {
                    flags.push(flag);
                    next = self.rest.next();
                }
                let before = (self.dot_all, self.is_spaced);
                let on = flags.split('-').next().unwrap_or_default();
                if flags.contains('s') {
                    self.dot_all = on.contains('s');
                }
                if flags.contains('x') {
                    self.is_spaced = on.contains('x');
                }
                let node = match next {
                    Some(':') => self.inside()?,
                    // They hold until the end of the group around it.
                    Some(')') if !flags.is_empty() => {
                        let node = self.alternatives()?;
                        if !is_first && matches!(node, Node::Alternatives(_)) {
                            return fail("Flags have to be at the start, or in a group");
                        }
                        node
                    }
                    _ => return fail("Unrecognized character after (? or (?-"),
                };
                (self.dot_all, self.is_spaced) = before;
                // Spaces are gone already.
                let flags = flags.replace('x', "");
                if matches!(&*flags, "" | "-") {
                    return Ok(node);
                }
                Ok(Node::Flags(flags, Box::new(node)))
            }
            None => fail(GROUP),
        }
    }

    fn named_reference(&mut self, name: &str) -> Result<Node> {
        let found = self.names.iter().find(|(other, _)| other == name);
        let number = found.map(|(_, number)| *number);
        self.reference(number.ok_or(REFERENCE)?)
    }

    fn reference(&mut self, number: usize) -> Result<Node> {
        if !self.ended.contains(&number) {
            return fail(REFERENCE);
        }
        self.needs_backtracking = true;
        Ok(Node::Same(number))
    }

    /// A character given as a number, such as in `\x41`.
    fn code(&mut self, base: u32, digits: usize) -> Option<char> {
        let mut value = None;
        for _ in 0..digits {
            let Some(digit) = self.rest.peek().and_then(|next| next.to_digit(base)) else {
                break;
            };
            self.rest.next();
            value = Some(value.unwrap_or(0) * base + digit);
        }
        value.and_then(char::from_u32)
    }

    fn character_escape(&mut self, letter: char) -> Option<char> {
        Some(match letter {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            'f' => '\x0c',
            'v' => '\x0b',
            'a' => '\x07',
            'e' if self.syntax == Syntax::Perl => '\x1b',
            'c' if self.syntax == Syntax::Perl => {
                let next = self.rest.next().filter(char::is_ascii)?;
                char::from(next.to_ascii_uppercase() as u8 ^ 0x40)
            }
            'x' if self.syntax == Syntax::Perl && self.rest.next_if_eq(&'{').is_some() => {
                let code = self.code(16, 8)?;
                self.rest.next_if_eq(&'}')?;
                code
            }
            'x' => self.code(16, 2)?,
            'd' if self.syntax != Syntax::Perl => self.code(10, 3)?,
            'o' if self.syntax != Syntax::Perl => self.code(8, 3)?,
            '0' => self.code(8, 2).unwrap_or('\0'),
            _ => return None,
        })
    }

    fn escape(&mut self, letter: char) -> Result<Node> {
        let is_perl = self.syntax == Syntax::Perl;
        if let Some(first @ 1..=9) = letter.to_digit(10) {
            let before = self.rest.clone();
            let more = match is_perl {
                true => self.number(),
                false => None,
            };
            let Some(more) = more else {
                return self.reference(first as usize);
            };
            let number = format!("{first}{more}").parse().unwrap_or(usize::MAX);
            if self.ended.contains(&number) {
                return self.reference(number);
            }
            // Numbers without such a group are those of characters.
            self.rest = before;
            let rest = self.code(8, 2).filter(|_| first < 8).ok_or(REFERENCE)?;
            let digits = if rest as u32 > 7 { 64 } else { 8 };
            let char = char::from_u32(first * digits + rest as u32).ok_or(REFERENCE)?;
            return Ok(Node::Char(char));
        }
        let node = match letter {
            // Those of Perl know only English letters, unless asked for others.
            'w' if is_perl => Node::Set(String::from("[0-9A-Za-z_]")),
            'W' if is_perl => Node::Set(String::from("[^0-9A-Za-z_]")),
            's' if is_perl => Node::Set(String::from(r"[\t-\r ]")),
            'S' if is_perl => Node::Set(String::from(r"[^\t-\r ]")),
            'd' if is_perl => Node::Set(String::from("[0-9]")),
            'D' if is_perl => Node::Set(String::from("[^0-9]")),
            'v' if is_perl => Node::Set(String::from(r"[\n-\r\x{85}\x{2028}\x{2029}]")),
            'V' if is_perl => Node::Set(String::from(r"[^\n-\r\x{85}\x{2028}\x{2029}]")),
            'b' | 'B' if is_perl => {
                let look = match letter {
                    'b' => Look::WordEdge,
                    _ => Look::NoWordEdge,
                };
                Node::Flags(String::from("-u"), Box::new(Node::Look(look)))
            }
            'X' if is_perl => Node::Concat(vec![
                Node::Any,
                Node::Repeat {
                    node: Box::new(Node::Set(String::from(r"\p{M}"))),
                    min: 0,
                    max: None,
                    kind: Repeat::Greedy,
                },
            ]),
            'g' if is_perl => {
                let is_named = self.rest.next_if_eq(&'{').is_some();
                let is_back = self.rest.next_if_eq(&'-').is_some();
                let number = match self.number() {
                    Some(number) if is_back => (self.groups + 1).checked_sub(number as usize),
                    Some(number) => Some(number as usize),
                    None if is_named => {
                        let name = self.name('}')?;
                        return self.named_reference(&name);
                    }
                    None => None,
                };
                if is_named && self.rest.next_if_eq(&'}').is_none() {
                    return fail(REFERENCE);
                }
                return self.reference(number.ok_or(REFERENCE)?);
            }
            'w' | 'W' | 's' | 'S' => Node::Set(format!("\\{letter}")),
            'b' => Node::Look(Look::WordEdge),
            'B' => Node::Look(Look::NoWordEdge),
            '<' => Node::Look(Look::WordStart),
            '>' => Node::Look(Look::WordEnd),
            '`' => Node::Look(Look::TextStart),
            '\'' => Node::Look(Look::TextEnd),
            'h' if is_perl => Node::Set(String::from(r"[ \t]")),
            'H' if is_perl => Node::Set(String::from(r"[^ \t]")),
            'N' if is_perl => Node::AnyInLine,
            'R' if is_perl => Node::Alternatives(vec![
                Node::Concat(vec![Node::Char('\r'), Node::Char('\n')]),
                Node::Set(String::from(r"[\r\n\x0b\x0c]")),
            ]),
            'A' if is_perl => Node::Look(Look::TextStart),
            'z' if is_perl => Node::Look(Look::TextEnd),
            'Z' if is_perl => Node::Look(Look::LastLineEnd),
            'K' if is_perl => {
                self.needs_backtracking = true;
                Node::Keep
            }
            'k' if is_perl => {
                let end = match self.rest.next() {
                    Some('<') => '>',
                    Some('{') => '}',
                    Some('\'') => '\'',
                    _ => return fail(REFERENCE),
                };
                let name = self.name(end)?;
                return self.named_reference(&name);
            }
            'p' | 'P' if is_perl => {
                let mut set = format!("\\{letter}");
                if self.rest.next_if_eq(&'{').is_some() {
                    set += &format!("{{{}}}", self.name('}')?);
                } else {
                    set.extend(self.rest.next());
                }
                Node::Set(set)
            }
            'Q' if is_perl => {
                let mut parts = Vec::new();
                while let Some(next) = self.rest.next() {
                    if next == '\\' && self.rest.next_if_eq(&'E').is_some() {
                        break;
                    }
                    parts.push(Node::Char(next));
                }
                Node::Concat(parts)
            }
            _ if is_perl || self.options.has_escapes => {
                Node::Char(self.character_escape(letter).unwrap_or(letter))
            }
            _ => Node::Char(letter),
        };
        Ok(node)
    }

    /// One character of a set, or a whole class such as `\d`.
    fn set_part(&mut self, first: char) -> Result<SetPart> {
        if first == '[' {
            if let Some(kind @ (':' | '.' | '=')) = self.rest.peek().copied() {
                self.rest.next();
                return self.named_part(kind);
            }
            return Ok(SetPart::Char('['));
        }
        let is_perl = self.syntax == Syntax::Perl;
        if first != '\\' {
            return Ok(SetPart::Char(first));
        }
        let is_escape = is_perl || self.options.escapes_in_brackets;
        let Some(next) = self.rest.peek().copied() else {
            return fail(BRACKET);
        };
        if is_perl && matches!(next, 'd' | 'D' | 'w' | 'W' | 's' | 'S') {
            self.rest.next();
            return Ok(SetPart::Class(String::from(match next {
                'd' => "0-9",
                'D' => "[^0-9]",
                'w' => "0-9A-Za-z_",
                'W' => "[^0-9A-Za-z_]",
                's' => r"\t-\r ",
                _ => r"[^\t-\r ]",
            })));
        }
        if is_perl && next == 'h' {
            self.rest.next();
            return Ok(SetPart::Class(String::from(r" \t")));
        }
        if is_perl && next == 'b' {
            self.rest.next();
            return Ok(SetPart::Char('\x08'));
        }
        if (is_escape || self.options.has_escapes) && next.is_ascii_alphanumeric() {
            let before = self.rest.clone();
            self.rest.next();
            if let Some(char) = self.character_escape(next) {
                return Ok(SetPart::Char(char));
            }
            self.rest = before;
        }
        if is_escape {
            self.rest.next();
            return Ok(SetPart::Char(next));
        }
        Ok(SetPart::Char('\\'))
    }

    /// `[:digit:]`, `[.x.]`, or `[=x=]`, after the kind was read.
    fn named_part(&mut self, kind: char) -> Result<SetPart> {
        let mut name = String::new();
        loop {
            match self.rest.next() {
                None => return fail(BRACKET),
                Some(next) if next == kind && self.rest.next_if_eq(&']').is_some() => break,
                Some(next) => name.push(next),
            }
        }
        if kind != ':' {
            let mut letters = name.chars();
            return match (letters.next(), letters.next()) {
                (Some(letter), None) => Ok(SetPart::Char(letter)),
                _ => fail("Invalid collation character"),
            };
        }
        let ignore_case = self.options.ignore_case;
        let is_perl = self.syntax == Syntax::Perl;
        if is_perl || has_only_bytes() {
            let (is_negated, name) = match name.strip_prefix('^') {
                Some(name) if is_perl => (true, name),
                _ => (false, name.as_str()),
            };
            let class = match name {
                "alpha" => "A-Za-z",
                "digit" => "0-9",
                "alnum" => "0-9A-Za-z",
                "upper" | "lower" if ignore_case => "A-Za-z",
                "upper" => "A-Z",
                "lower" => "a-z",
                "space" => r"\t-\r ",
                "blank" => r"\t ",
                "punct" => r"!-/:-@\[-`{-~",
                "xdigit" => "0-9A-Fa-f",
                "cntrl" => r"\x00-\x1f\x7f",
                "print" => " -~",
                "graph" => "!-~",
                "word" if is_perl => "0-9A-Za-z_",
                "ascii" if is_perl => r"\x00-\x7f",
                _ => return fail("Invalid character class name"),
            };
            return Ok(SetPart::Class(match is_negated {
                true => format!("[^{class}]"),
                false => String::from(class),
            }));
        }
        let class = match name.as_str() {
            "alpha" => r"\p{Alphabetic}",
            "digit" => "0-9",
            "alnum" => r"\p{Alphabetic}0-9",
            "upper" | "lower" if ignore_case => r"\p{Lowercase}\p{Uppercase}",
            "upper" => r"\p{Uppercase}",
            "lower" => r"\p{Lowercase}",
            "space" => r"\s",
            "blank" => r" \t",
            "punct" => r"\p{P}\p{S}",
            "xdigit" => "0-9A-Fa-f",
            "cntrl" => r"\p{Cc}",
            "print" => r"[^\p{Cc}]",
            "graph" => r"[^\p{Cc}\s]",
            _ => return fail("Invalid character class name"),
        };
        Ok(SetPart::Class(String::from(class)))
    }

    /// What follows after `[`.
    fn set(&mut self) -> Result<String> {
        let mut ahead = self.rest.clone();
        if self.syntax != Syntax::Perl && ahead.next() == Some(':') {
            let name: String = ahead.take_while(|next| *next != ']').collect();
            if name.len() > 1 && name.ends_with(':') {
                return fail("character class syntax is [[:space:]], not [:space:]");
            }
        }
        let mut source = String::from("[");
        if self.rest.next_if_eq(&'^').is_some() {
            source.push('^');
        }
        let mut is_first = true;
        loop {
            let Some(next) = self.rest.next() else {
                return fail(BRACKET);
            };
            if next == ']' && !is_first {
                break;
            }
            is_first = false;
            let start = match self.set_part(next)? {
                SetPart::Class(class) => {
                    source += &class;
                    continue;
                }
                SetPart::Char(start) => start,
            };
            let mut ahead = self.rest.clone();
            let is_range = ahead.next() == Some('-') && !matches!(ahead.next(), None | Some(']'));
            if !is_range {
                push_escaped(&mut source, start);
                continue;
            }
            self.rest.next();
            let Some(next) = self.rest.next() else {
                return fail(BRACKET);
            };
            match self.set_part(next)? {
                SetPart::Char(end) if end < start => return fail("Invalid range end"),
                SetPart::Char(end) => {
                    push_escaped(&mut source, start);
                    source.push('-');
                    push_escaped(&mut source, end);
                }
                SetPart::Class(_) if self.syntax != Syntax::Perl => {
                    return fail("Invalid range end");
                }
                SetPart::Class(class) => {
                    push_escaped(&mut source, start);
                    source += r"\-";
                    source += &class;
                }
            }
        }
        source.push(']');
        Ok(source)
    }
}

enum SetPart {
    Char(char),
    Class(String),
}

fn push_escaped(source: &mut String, char: char) {
    if char.is_ascii() && !char.is_ascii_alphanumeric() {
        *source += &format!("\\x{:02x}", char as u32);
    } else if !char.is_ascii() && has_only_bytes() {
        *source += &format!("\\x{:02x}", char as u32 & 0xff);
    } else {
        source.push(char);
    }
}

impl Parsed {
    /// Applies those options that change the meaning of the whole pattern.
    pub fn apply(&mut self, options: Options) {
        let surround = |node: &mut Node, before, after| {
            let inside = std::mem::replace(node, Node::Empty);
            *node = Node::Concat(vec![Node::Look(before), inside, Node::Look(after)]);
        };
        if options.word {
            surround(&mut self.node, Look::NoWordBefore, Look::NoWordAfter);
            if options.syntax == Syntax::Perl
                && let Node::Concat(parts) = &mut self.node
            {
                for part in parts.iter_mut().step_by(2) {
                    let look = std::mem::replace(part, Node::Empty);
                    *part = Node::Flags(String::from("-u"), Box::new(look));
                }
            }
            // A shorter match can be a word where the first one is not.
            self.is_ambiguous = true;
        }
        if options.whole {
            surround(&mut self.node, Look::Start, Look::End);
        }
        if options.in_lines {
            self.node.stay_in_line();
        }
    }

    pub fn to_source(&self) -> String {
        let mut source = String::new();
        self.node.write(&mut source);
        source
    }
}

impl Node {
    /// Changes everything that could go beyond the line where it began.
    fn stay_in_line(&mut self) {
        match self {
            Self::Any => *self = Self::AnyInLine,
            Self::Set(set) => *set = format!("[{set}&&[^\\n]]"),
            Self::Look(look @ Look::TextStart) => *look = Look::Start,
            Self::Look(look @ (Look::TextEnd | Look::LastLineEnd)) => *look = Look::End,
            Self::Group(_, node)
            | Self::Flags(_, node)
            | Self::Repeat { node, .. }
            | Self::Around { node, .. } => node.stay_in_line(),
            Self::Concat(parts) | Self::Alternatives(parts) => {
                parts.iter_mut().for_each(Self::stay_in_line);
            }
            Self::Empty | Self::Char(_) | Self::AnyInLine | Self::Look(_) => {}
            Self::Same(_) | Self::Keep => {}
        }
    }

    pub(super) fn write(&self, source: &mut String) {
        let mut inside = |node: &Self, before: &str| {
            *source += before;
            node.write(source);
            source.push(')');
        };
        match self {
            Self::Group(_, node) => inside(node, "("),
            Self::Flags(flags, node) => inside(node, &format!("(?{flags}:")),
            Self::Empty | Self::Same(_) | Self::Around { .. } | Self::Keep => {}
            Self::Char(char) => push_escaped(source, *char),
            Self::Any => *source += "(?s:.)",
            Self::AnyInLine => *source += "[^\\n]",
            Self::Set(set) => *source += set,
            Self::Look(look) => {
                *source += match look {
                    Look::Start => "^",
                    Look::End => "$",
                    Look::TextStart => r"\A",
                    Look::TextEnd => r"\z",
                    Look::LastLineEnd => r"(?:\n?\z)",
                    Look::WordEdge => r"\b",
                    Look::NoWordEdge => r"\B",
                    Look::WordStart => r"\b{start}",
                    Look::WordEnd => r"\b{end}",
                    Look::NoWordBefore => r"\b{start-half}",
                    Look::NoWordAfter => r"\b{end-half}",
                }
            }
            Self::Concat(parts) => {
                for part in parts {
                    match part {
                        Self::Alternatives(_) => {
                            *source += "(?:";
                            part.write(source);
                            source.push(')');
                        }
                        _ => part.write(source),
                    }
                }
            }
            Self::Alternatives(parts) => {
                *source += "(?:";
                for (index, part) in parts.iter().enumerate() {
                    if index > 0 {
                        source.push('|');
                    }
                    part.write(source);
                }
                source.push(')');
            }
            Self::Repeat {
                node,
                min,
                max,
                kind,
            } => {
                *source += "(?:";
                node.write(source);
                source.push(')');
                *source += &match (min, max) {
                    (0, None) => String::from("*"),
                    (1, None) => String::from("+"),
                    (0, Some(1)) => String::from("?"),
                    (min, None) => format!("{{{min},}}"),
                    (min, Some(max)) => format!("{{{min},{max}}}"),
                };
                if *kind == Repeat::Lazy {
                    source.push('?');
                }
            }
        }
    }
}
