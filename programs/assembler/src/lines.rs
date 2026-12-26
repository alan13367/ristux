//! Goes through a program line by line, with macros, repetitions, and conditions.

use std::collections::{HashMap, VecDeque};

use crate::{
    Error,
    expression::{Parser, Token, Value, is_in_name, is_name_start, tokens},
    frames::Frames,
    instruction::{self, Result_, Way},
    object,
    program::{
        ALLOC, EXECUTE, Fragment, GROUP, MERGE, NOBITS, NOTE, PROGBITS, Program, STRINGS, TLS,
        WRITE,
    },
};

/// A macro in a macro that never ends is a mistake.
const MOST_LINES: usize = 10_000_000;
const MOST_ERRORS: usize = 20;

#[derive(Clone)]
struct Line {
    number: usize,
    text: String,
}

#[derive(Clone)]
struct Macro {
    parameters: Vec<Parameter>,
    body: Vec<Line>,
}

#[derive(Clone)]
struct Parameter {
    name: String,
    usual: Option<String>,
    is_required: bool,
    takes_all: bool,
}

/// An `.if` that is not at its end.
struct Condition {
    is_active: bool,
    /// One of its parts was true.
    is_done: bool,
    /// What is around it is active.
    can_be: bool,
}

struct Assembler {
    lines: VecDeque<Line>,
    macros: HashMap<String, Macro>,
    conditions: Vec<Condition>,
    program: Program,
    frames: Frames,
    is_intel: bool,
    /// How often a macro was used, for `\@`.
    uses: usize,
}

pub fn assemble(source: &str) -> Result<Vec<u8>, Vec<Error>> {
    let mut assembler = Assembler {
        lines: split(source),
        macros: HashMap::new(),
        conditions: Vec::new(),
        program: Program::new(),
        frames: Frames::default(),
        is_intel: false,
        uses: 0,
    };
    let mut errors = Vec::new();
    let mut count = 0;
    while let Some(line) = assembler.lines.pop_front() {
        count += 1;
        let result = match count > MOST_LINES {
            true => Err("the program does not end".into()),
            false => assembler.line(&line),
        };
        if let Err(message) = result {
            errors.push(Error {
                line: line.number,
                message,
            });
            if errors.len() >= MOST_ERRORS || count > MOST_LINES {
                return Err(errors);
            }
        }
    }
    if !assembler.conditions.is_empty() {
        errors.push(Error {
            line: 0,
            message: ".endif is missing".into(),
        });
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    (assembler.frames.finish(&mut assembler.program))
        .and_then(|()| object::write(&mut assembler.program))
        .map_err(|message| vec![Error { line: 0, message }])
}

/// Splits at the ends of lines and at `;`, and leaves out comments.
fn split(source: &str) -> VecDeque<Line> {
    let mut lines = VecDeque::new();
    let mut number = 1;
    let mut text = String::new();
    let mut start = 1;
    let mut chars = source.chars().peekable();
    let mut is_quoted = false;
    let mut push = |text: &mut String, number| {
        let line = std::mem::take(text);
        if !line.trim().is_empty() {
            lines.push_back(Line {
                number,
                text: line.trim().into(),
            });
        }
    };
    while let Some(c) = chars.next() {
        let next = chars.peek().copied();
        match c {
            '\n' => {
                push(&mut text, start);
                number += 1;
                start = number;
                is_quoted = false;
            }
            '\\' if is_quoted => {
                text.push(c);
                text.extend(chars.next());
            }
            '"' => {
                is_quoted = !is_quoted;
                text.push(c);
            }
            _ if is_quoted => text.push(c),
            // `'#'` and `';'` are numbers.
            '\'' if next.is_some_and(|next| next != '\n') => {
                text.push(c);
                text.extend(chars.next());
                if next == Some('\\') {
                    text.extend(chars.next_if(|c| *c != '\n'));
                }
                text.extend(chars.next_if_eq(&'\''));
            }
            ';' => push(&mut text, start),
            '#' => while chars.next_if(|c| *c != '\n').is_some() {},
            '/' if next == Some('/') => while chars.next_if(|c| *c != '\n').is_some() {},
            '/' if next == Some('*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    number += usize::from(c == '\n');
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                text.push(' ');
            }
            _ => text.push(c),
        }
    }
    push(&mut text, start);
    lines
}

/// The first word of a line, and what comes after it.
fn first_word(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    let end = line.find(|c| !is_in_name(c)).unwrap_or(line.len());
    (&line[..end], line[end..].trim_start())
}

impl Assembler {
    fn is_active(&self) -> bool {
        self.conditions.last().is_none_or(|last| last.is_active)
    }

    fn line(&mut self, line: &Line) -> Result<(), String> {
        let (word, rest) = first_word(&line.text);
        let lower = word.to_ascii_lowercase();
        if self.condition(&lower, rest)? || !self.is_active() {
            return Ok(());
        }
        // Labels, of which a line can have several.
        if let Some(after) = rest.strip_prefix(':')
            && !word.is_empty()
        {
            match word.parse() {
                Ok(number) => self.program.define_near(number)?,
                Err(_) => self.program.define(word)?,
            }
            return self.line(&Line {
                number: line.number,
                text: after.trim_start().into(),
            });
        }
        if line.text.is_empty() {
            return Ok(());
        }
        if line.text.starts_with('"') {
            return self.quoted_label(line);
        }
        if let Some(value) = rest.strip_prefix('=')
            && !value.starts_with('=')
            && word.starts_with(is_name_start)
        {
            return self.set(word, value);
        }
        if let Some(known) = self.macros.get(word).cloned() {
            return self.use_macro(line.number, &known, rest);
        }
        match lower.as_str() {
            ".macro" => return self.define_macro(rest),
            ".rept" | ".rep" | ".irp" | ".irpc" => return self.repeat(&lower, rest),
            _ => {}
        }
        if lower.starts_with('.') {
            return self.directive(&lower, rest);
        }
        let tokens = tokens(&line.text)?;
        self.instruction(&tokens)
    }

    fn quoted_label(&mut self, line: &Line) -> Result<(), String> {
        let tokens = tokens(&line.text)?;
        let [Token::Text(name), Token::Sign(":"), ..] = &tokens[..] else {
            return Err("this line is not known".into());
        };
        self.program.define(&String::from_utf8_lossy(name))?;
        let after = line.text.find("\":").map_or("", |at| &line.text[at + 2..]);
        self.line(&Line {
            number: line.number,
            text: after.trim_start().into(),
        })
    }

    fn instruction(&mut self, tokens: &[Token]) -> Result<(), String> {
        let mut parser = Parser {
            tokens,
            at: 0,
            is_intel: self.is_intel,
            symbols: &mut self.program,
        };
        match instruction::assemble(&mut parser)? {
            Result_::Plain(encoded)
            | Result_::Jump {
                near: Some(encoded),
                far: None,
            }
            | Result_::Jump {
                near: None,
                far: Some(encoded),
            } => self.program.push_encoded(encoded),
            Result_::Jump {
                near: Some(near),
                far: Some(far),
            } => self.program.section().fragments.push(Fragment::Jump {
                near,
                far,
                is_far: false,
            }),
            Result_::Jump { .. } => return Err("the jump is not possible".into()),
        }
        Ok(())
    }

    fn set(&mut self, name: &str, value: &str) -> Result<(), String> {
        let tokens = tokens(value)?;
        let mut parser = self.parser(&tokens);
        let mut value = parser.value()?;
        parser.finish()?;
        if let Some(number) = self.program.known(&value) {
            value = Value::number(number);
        }
        let index = self.program.symbol(name);
        if self.program.symbols[index].place.is_some() {
            return Err(format!("'{name}' exists already"));
        }
        self.program.symbols[index].value = Some(value);
        Ok(())
    }

    /// For what is not an instruction, where the syntax is always the same.
    fn parser<'a>(&'a mut self, tokens: &'a [Token]) -> Parser<'a> {
        Parser {
            tokens,
            at: 0,
            is_intel: false,
            symbols: &mut self.program,
        }
    }

    fn number(&mut self, text: &str) -> Result<i128, String> {
        let tokens = tokens(text)?;
        let mut parser = self.parser(&tokens);
        let value = parser.value()?;
        parser.finish()?;
        (self.program.known(&value)).ok_or_else(|| "the value has to be known here".into())
    }

    /// Whether the line is part of an `.if`.
    fn condition(&mut self, word: &str, rest: &str) -> Result<bool, String> {
        let can_be = self.is_active();
        let is_true = match word {
            _ if !word.starts_with(".if") => false,
            _ if !can_be => false,
            ".ifb" => rest.is_empty(),
            ".ifnb" => !rest.is_empty(),
            ".ifdef" | ".ifndef" | ".ifnotdef" => {
                let symbol = self
                    .program
                    .index(rest)
                    .map(|index| &self.program.symbols[index]);
                let exists =
                    symbol.is_some_and(|symbol| symbol.place.is_some() || symbol.value.is_some());
                exists == (word == ".ifdef")
            }
            ".ifc" | ".ifnc" | ".ifeqs" | ".ifnes" => {
                let (a, b) = rest.split_once(',').ok_or("',' is missing")?;
                (a.trim() == b.trim()) == matches!(word, ".ifc" | ".ifeqs")
            }
            ".if" | ".ifne" => self.number(rest)? != 0,
            ".ifeq" => self.number(rest)? == 0,
            ".iflt" => self.number(rest)? < 0,
            ".ifle" => self.number(rest)? <= 0,
            ".ifgt" => self.number(rest)? > 0,
            ".ifge" => self.number(rest)? >= 0,
            _ => return Err(format!("'{word}' is not supported")),
        };
        match word {
            _ if word.starts_with(".if") => self.conditions.push(Condition {
                is_active: is_true,
                is_done: is_true,
                can_be,
            }),
            ".elseif" | ".else" => {
                let missing = ".if is missing";
                let last = self.conditions.last().ok_or(missing)?;
                let can_be = last.can_be && !last.is_done;
                let is_true = can_be && (word == ".else" || self.number(rest)? != 0);
                let last = self.conditions.last_mut().ok_or(missing)?;
                last.is_active = is_true;
                last.is_done |= is_true;
            }
            ".endif" => {
                self.conditions.pop().ok_or(".if is missing")?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The lines up to the end of something that can contain itself.
    fn body(&mut self, starts: &[&str], ends: &[&str]) -> Result<Vec<Line>, String> {
        let mut depth = 0;
        let mut body = Vec::new();
        while let Some(line) = self.lines.pop_front() {
            let word = first_word(&line.text).0.to_ascii_lowercase();
            if starts.contains(&word.as_str()) {
                depth += 1;
            } else if ends.contains(&word.as_str()) {
                if depth == 0 {
                    return Ok(body);
                }
                depth -= 1;
            }
            body.push(line);
        }
        Err(format!("{} is missing", ends[0]))
    }

    fn define_macro(&mut self, rest: &str) -> Result<(), String> {
        let body = self.body(&[".macro"], &[".endm", ".endmacro"])?;
        let (name, rest) = first_word(rest);
        let mut parameters = Vec::new();
        for text in arguments(rest.trim_start_matches(',')) {
            let (text, usual) = match text.split_once('=') {
                Some((text, usual)) => (text.trim().to_owned(), Some(unquoted(usual.trim()))),
                None => (text, None),
            };
            let (name, kind) = text.split_once(':').unwrap_or((&text, ""));
            parameters.push(Parameter {
                name: name.trim().into(),
                usual,
                is_required: kind.trim() == "req",
                takes_all: kind.trim() == "vararg",
            });
        }
        self.macros.insert(name.into(), Macro { parameters, body });
        Ok(())
    }

    fn use_macro(&mut self, number: usize, known: &Macro, rest: &str) -> Result<(), String> {
        let mut values = vec![None; known.parameters.len()];
        let mut given = arguments(rest).into_iter();
        let mut next = 0;
        while let Some(text) = given.next() {
            let named = text.split_once('=').and_then(|(name, value)| {
                let name = name.trim();
                let index = known
                    .parameters
                    .iter()
                    .position(|known| known.name == name)?;
                Some((index, value.trim().to_owned()))
            });
            let (index, value) = named.unwrap_or((next, text));
            let parameter = known
                .parameters
                .get(index)
                .ok_or("there are too many arguments")?;
            values[index] = Some(match parameter.takes_all {
                true => {
                    let rest = [value].into_iter().chain(given.by_ref());
                    rest.collect::<Vec<_>>().join(", ")
                }
                false => unquoted(&value),
            });
            next = index + 1;
        }
        let mut names = Vec::new();
        for (parameter, value) in known.parameters.iter().zip(values) {
            let value = value.filter(|value| !value.is_empty() || !parameter.is_required);
            if value.is_none() && parameter.is_required {
                return Err(format!("the argument '{}' is missing", parameter.name));
            }
            let value = value
                .or_else(|| parameter.usual.clone())
                .unwrap_or_default();
            names.push((parameter.name.clone(), value));
        }
        self.uses += 1;
        names.push(("@".into(), self.uses.to_string()));
        self.insert(&known.body, &names, Some(number));
        Ok(())
    }

    fn repeat(&mut self, word: &str, rest: &str) -> Result<(), String> {
        let body = self.body(&[".rept", ".rep", ".irp", ".irpc"], &[".endr"])?;
        let mut rounds = Vec::new();
        if matches!(word, ".rept" | ".rep") {
            let count = self.number(rest)?;
            if count * body.len() as i128 > MOST_LINES as i128 {
                return Err("these are too many lines".into());
            }
            rounds.resize(count.max(0) as usize, Vec::new());
        } else {
            let (name, rest) = first_word(rest);
            let rest = rest.trim_start_matches(',').trim();
            let values = match word {
                ".irp" => arguments(rest),
                _ => rest.chars().map(String::from).collect(),
            };
            let round = |value: String| vec![(name.to_owned(), unquoted(&value))];
            rounds.extend(values.into_iter().map(round));
        }
        for names in rounds.iter().rev() {
            self.insert(&body, names, None);
        }
        Ok(())
    }

    /// Puts lines in front of the others, with values instead of `\name`.
    fn insert(&mut self, body: &[Line], names: &[(String, String)], number: Option<usize>) {
        for line in body.iter().rev() {
            self.lines.push_front(Line {
                number: number.unwrap_or(line.number),
                text: replace(&line.text, names),
            });
        }
    }

    fn directive(&mut self, word: &str, rest: &str) -> Result<(), String> {
        let tokens = tokens(rest)?;
        if let Some(what) = word.strip_prefix(".cfi_") {
            let mut parser = Parser {
                tokens: &tokens,
                at: 0,
                is_intel: false,
                symbols: &mut self.program,
            };
            self.frames.line(what, &mut parser)?;
            return parser.finish();
        }
        match word {
            ".intel_syntax" | ".att_syntax" => {
                self.is_intel = word == ".intel_syntax";
                let other = if self.is_intel { "prefix" } else { "noprefix" };
                return match rest == other {
                    true => Err(format!("'{word} {other}' is not supported")),
                    false => Ok(()),
                };
            }
            ".text" | ".data" | ".bss" | ".rodata" => {
                self.program.select(word, None);
                return Ok(());
            }
            ".section" | ".pushsection" => {
                if word == ".pushsection" {
                    let kept = (self.program.current, self.program.previous);
                    self.program.stack.push(kept);
                }
                return self.section(rest);
            }
            ".popsection" => {
                (self.program.current, self.program.previous) =
                    self.program.stack.pop().ok_or(".pushsection is missing")?;
                return Ok(());
            }
            ".previous" => {
                let program = &mut self.program;
                std::mem::swap(&mut program.current, &mut program.previous);
                return Ok(());
            }
            ".code64" | ".file" | ".ident" | ".loc" | ".addrsig" | ".addrsig_sym" | ".end"
            | ".title" | ".sbttl" | ".extern" => {
                if word == ".end" {
                    self.lines.clear();
                }
                return Ok(());
            }
            ".error" | ".err" => return Err(format!("the program says: {rest}")),
            ".warning" | ".print" => {
                eprintln!("{rest}");
                return Ok(());
            }
            ".set" | ".equ" | ".equiv" => {
                let (name, value) = rest.split_once(',').ok_or("',' is missing")?;
                return self.set(name.trim(), value);
            }
            _ => {}
        }
        let mut parser = Parser {
            tokens: &tokens,
            at: 0,
            is_intel: false,
            symbols: &mut self.program,
        };
        match word {
            ".globl" | ".global" | ".weak" | ".local" | ".hidden" | ".protected" | ".internal" => {
                let mut names = vec![symbol_name(&mut parser)?];
                while parser.take_sign(",") {
                    names.push(symbol_name(&mut parser)?);
                }
                parser.finish()?;
                for name in names {
                    bind(&mut self.program, &name, word);
                }
                return Ok(());
            }
            ".type" => {
                let name = symbol_name(&mut parser)?;
                parser.take_sign(",");
                let _ = parser.take_sign("@") || parser.take_sign("%");
                let kind = match parser.peek() {
                    Some(Token::Name(kind)) => kind.to_ascii_lowercase(),
                    Some(Token::Text(kind)) => String::from_utf8_lossy(kind).into_owned(),
                    _ => return Err("the type is missing".into()),
                };
                let kind = match kind.trim_start_matches("stt_") {
                    "notype" => 0,
                    "object" | "gnu_unique_object" => 1,
                    "function" | "func" => 2,
                    "common" => 5,
                    "tls_object" | "tls" => 6,
                    "gnu_indirect_function" | "gnu_ifunc" => 10,
                    other => return Err(format!("there is no type '{other}'")),
                };
                let index = self.program.symbol(&name);
                self.program.symbols[index].kind = kind;
                return Ok(());
            }
            ".size" => {
                let name = symbol_name(&mut parser)?;
                parser.expect(",")?;
                let value = parser.value()?;
                parser.finish()?;
                let index = self.program.symbol(&name);
                self.program.symbols[index].size = Some(value);
                return Ok(());
            }
            ".comm" | ".common" | ".lcomm" => {
                let name = symbol_name(&mut parser)?;
                parser.expect(",")?;
                let size = parser.number()? as u64;
                let align = match parser.take_sign(",") {
                    true => power_of_two(parser.number()?)?,
                    false => size.next_power_of_two().clamp(1, 16),
                };
                parser.finish()?;
                let index = self.program.symbol(&name);
                self.program.symbols[index].kind = 1;
                if word != ".lcomm" {
                    self.program.symbols[index].is_global = true;
                    self.program.symbols[index].common = Some((size, align));
                    return Ok(());
                }
                let kept = (self.program.current, self.program.previous);
                self.program.select(".bss", None);
                self.align(align, None, u64::MAX);
                self.program.define(&name)?;
                self.fill(Value::number(size.into()), false, 0);
                (self.program.current, self.program.previous) = kept;
                return Ok(());
            }
            ".align" | ".balign" | ".p2align" => {
                let number = match parser.is_sign(",") {
                    true => 0,
                    false => parser.number()?,
                };
                let to = match word {
                    ".p2align" => {
                        let power = u32::try_from(number).ok().filter(|power| *power < 32);
                        1 << power.ok_or("the alignment is too large")?
                    }
                    _ => power_of_two(number.max(1))?,
                };
                let mut fill = None;
                let mut most = u64::MAX;
                if parser.take_sign(",") {
                    if !parser.is_sign(",") && !parser.is_at_end() {
                        fill = Some(parser.number()? as u8);
                    }
                    if parser.take_sign(",") {
                        most = parser.number()? as u64;
                    }
                }
                parser.finish()?;
                self.align(to, fill, most);
                return Ok(());
            }
            ".org" | ".skip" | ".space" | ".zero" => {
                let count = parser.value()?;
                let byte = match parser.take_sign(",") {
                    true => parser.number()? as u8,
                    false => 0,
                };
                parser.finish()?;
                self.fill(count, word == ".org", byte);
                return Ok(());
            }
            ".fill" => {
                let count = parser.number()?;
                let mut size = 1;
                let mut value = 0;
                if parser.take_sign(",") {
                    size = parser.number()?.clamp(0, 8) as usize;
                    if parser.take_sign(",") {
                        value = parser.number()?;
                    }
                }
                parser.finish()?;
                if count * size as i128 > 1 << 30 {
                    return Err("so many bytes are not possible".into());
                }
                // Only four bytes come from the value.
                let unit = &u64::from(value as u32).to_le_bytes()[..size];
                self.program.push(&unit.repeat(count.max(0) as usize));
                return Ok(());
            }
            ".ascii" | ".asciz" | ".string" => {
                let mut bytes = Vec::new();
                loop {
                    let Some(Token::Text(text)) = parser.peek() else {
                        return Err("a text in \"\" is missing".into());
                    };
                    bytes.extend(text);
                    parser.at += 1;
                    if matches!(parser.peek(), Some(Token::Text(_))) {
                        continue;
                    }
                    if word != ".ascii" {
                        bytes.push(0);
                    }
                    if !parser.take_sign(",") {
                        break;
                    }
                }
                parser.finish()?;
                self.program.push(&bytes);
                return Ok(());
            }
            _ => {}
        }
        let size = match word {
            ".byte" => 1,
            ".word" | ".short" | ".value" | ".hword" | ".2byte" => 2,
            ".long" | ".int" | ".4byte" => 4,
            ".quad" | ".8byte" => 8,
            ".octa" => 16,
            _ => return Err(format!("'{word}' is not supported")),
        };
        let mut at = 0;
        while at < tokens.len() {
            let mut parser = self.parser(&tokens);
            parser.at = at;
            let value = parser.value()?;
            if !parser.is_at_end() {
                parser.expect(",")?;
            }
            at = parser.at;
            self.program.push_value(value, size, Way::Plain)?;
        }
        Ok(())
    }

    fn align(&mut self, to: u64, fill: Option<u8>, most: u64) {
        let section = self.program.section();
        section.align = section.align.max(to);
        section.fragments.push(Fragment::Align { to, fill, most });
    }

    fn fill(&mut self, count: Value, is_place: bool, byte: u8) {
        let section = self.program.section();
        section.fragments.push(Fragment::Fill {
            count,
            is_place,
            byte,
        });
    }

    fn section(&mut self, rest: &str) -> Result<(), String> {
        let parts = arguments(rest);
        let mut parts = parts.iter().map(|part| part.trim());
        let name = unquoted(parts.next().ok_or("the name of the section is missing")?);
        let Some(letters) = parts.next().filter(|part| part.starts_with('"')) else {
            self.program.select(&name, None);
            return Ok(());
        };
        let mut flags = 0;
        for letter in unquoted(letters).chars() {
            flags |= match letter {
                'a' => ALLOC,
                'w' => WRITE,
                'x' => EXECUTE,
                'M' => MERGE,
                'S' => STRINGS,
                'G' => GROUP,
                'T' => TLS,
                // Kept by the linker, left out by it, or both without a meaning for it.
                'R' => 0x20_0000,
                'e' => 0x8000_0000,
                'o' | '?' => 0,
                other => return Err(format!("a section has no property '{other}'")),
            };
        }
        let mut parts = parts.peekable();
        let kind = parts.next_if(|part| part.starts_with(['@', '%']));
        let kind = match kind.map(|kind| &kind[1..]) {
            None | Some("progbits") => match name.starts_with(".note.") && kind.is_none() {
                true => NOTE,
                false => PROGBITS,
            },
            Some("nobits") => NOBITS,
            Some("note") => NOTE,
            Some("init_array") => 14,
            Some("fini_array") => 15,
            Some("preinit_array") => 16,
            Some("unwind") => 0x7000_0001,
            Some(other) => return Err(format!("there is no kind of section '{other}'")),
        };
        let mut size = 0;
        if flags & MERGE != 0 {
            let text = parts
                .next()
                .ok_or("the size of the entries is missing")?
                .to_owned();
            size = self.number(&text)? as u64;
        }
        let mut group = None;
        if flags & GROUP != 0 {
            group = Some(unquoted(parts.next().ok_or("the group is missing")?));
        }
        self.program.select(&name, Some((kind, flags, size, group)));
        Ok(())
    }
}

fn bind(program: &mut Program, name: &str, word: &str) {
    let index = program.symbol(name);
    let symbol = &mut program.symbols[index];
    match word {
        ".globl" | ".global" => symbol.is_global = true,
        ".weak" => symbol.is_weak = true,
        ".internal" => symbol.visibility = 1,
        ".hidden" => symbol.visibility = 2,
        ".protected" => symbol.visibility = 3,
        _ => symbol.is_global = false,
    }
}

fn symbol_name(parser: &mut Parser) -> Result<String, String> {
    let name = match parser.peek() {
        Some(Token::Name(name)) => name.clone(),
        Some(Token::Text(name)) => String::from_utf8_lossy(name).into_owned(),
        _ => return Err("the name of a symbol is missing".into()),
    };
    parser.at += 1;
    Ok(name)
}

fn power_of_two(number: i128) -> Result<u64, String> {
    let number = u64::try_from(number)
        .ok()
        .filter(|number| number.is_power_of_two());
    (number.filter(|number| *number <= 1 << 31))
        .ok_or_else(|| "the alignment has to be a power of two".into())
}

/// Splits the arguments of a macro at commas, or at spaces where nothing goes on.
fn arguments(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut current = String::new();
    let mut depth = 0;
    let mut is_quoted = false;
    let mut chars = text.trim().chars().peekable();
    if chars.peek().is_none() {
        return found;
    }
    while let Some(c) = chars.next() {
        match c {
            '\\' if is_quoted => {
                current.push(c);
                current.extend(chars.next());
                continue;
            }
            '"' => is_quoted = !is_quoted,
            _ if is_quoted => {}
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                found.push(std::mem::take(&mut current).trim().into());
                continue;
            }
            c if c.is_whitespace() && depth == 0 => {
                while chars.next_if(|c| c.is_whitespace()).is_some() {}
                let is_sign = |c: char| "+-*/%&|^<>=!~,@:".contains(c);
                let goes_on = chars.peek().is_none_or(|next| is_sign(*next))
                    || current.trim_end().ends_with(is_sign)
                    || current.trim().is_empty();
                if !goes_on {
                    found.push(std::mem::take(&mut current).trim().into());
                    continue;
                }
            }
            _ => {}
        }
        current.push(c);
    }
    found.push(current.trim().into());
    found
}

fn unquoted(text: &str) -> String {
    match text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
    {
        Some(inner) => inner.replace("\\\"", "\""),
        None => text.into(),
    }
}

fn replace(text: &str, names: &[(String, String)]) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        result += &rest[..at];
        rest = &rest[at + 1..];
        // `\()` ends a name without being anything itself.
        if let Some(after) = rest.strip_prefix("()") {
            rest = after;
            continue;
        }
        let end = match rest.starts_with('@') {
            true => 1,
            false => rest
                .find(|c| !is_in_name(c) || c == '.')
                .unwrap_or(rest.len()),
        };
        match names.iter().find(|(name, _)| *name == rest[..end]) {
            Some((_, value)) => {
                result += value;
                rest = &rest[end..];
            }
            None => result.push('\\'),
        }
    }
    result + rest
}
