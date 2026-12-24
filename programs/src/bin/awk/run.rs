//! Runs a program.

use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::Ordering,
    collections::HashMap,
    ffi::OsStr,
    mem,
    os::unix::ffi::OsStrExt,
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

use ristux_programs::{
    dates, describe, path,
    regex::{self, Regex},
};

use crate::{
    lex, parse,
    streams::{self, Reader, Separator, Writer},
    tree::{
        ArrayName, Comparison, Expression, Function, Operator, Pattern, Place, Program, Redirect,
        Rule, Source, Statement, Target,
    },
    value::{Array, Cell, Value, number_text, printf},
};

/// The variables that have a meaning, in the order of their places.
pub const NAMES: &[&str] = &[
    "NF",
    "NR",
    "FNR",
    "FS",
    "OFS",
    "ORS",
    "RS",
    "SUBSEP",
    "CONVFMT",
    "OFMT",
    "RSTART",
    "RLENGTH",
    "FILENAME",
    "ENVIRON",
    "ARGC",
    "ARGV",
    "IGNORECASE",
    "RT",
    "FPAT",
    "PROCINFO",
    "ERRNO",
    "ARGIND",
    "FIELDWIDTHS",
];

const NF: usize = 0;
const NR: usize = 1;
const FNR: usize = 2;
const FS: usize = 3;
const OFS: usize = 4;
const ORS: usize = 5;
const RS: usize = 6;
const SUBSEP: usize = 7;
const CONVFMT: usize = 8;
const OFMT: usize = 9;
const RSTART: usize = 10;
const RLENGTH: usize = 11;
const FILENAME: usize = 12;
const ENVIRON: usize = 13;
const ARGC: usize = 14;
const ARGV: usize = 15;
const IGNORECASE: usize = 16;
const RT: usize = 17;
const FPAT: usize = 18;
const PROCINFO: usize = 19;
const ERRNO: usize = 20;
const ARGIND: usize = 21;
const FIELDWIDTHS: usize = 22;

/// What ends more than the current statement.
pub enum Stop {
    Next,
    NextFile,
    Exit,
    Error(String),
}

enum Flow {
    On,
    Break,
    Continue,
    Return(Value),
}

type Result<T> = std::result::Result<T, Stop>;

fn error<T>(message: impl Into<String>) -> Result<T> {
    Err(Stop::Error(message.into()))
}

pub struct Awk {
    program: Rc<Program>,
    globals: Vec<Cell>,
    /// The variables of all functions that are running.
    locals: Vec<Cell>,
    /// Where those of the current function begin.
    base: usize,
    depth: usize,
    line: Rc<[u8]>,
    fields: Vec<Value>,
    is_split: bool,
    /// Whether a field was changed, so that the line has to be put together again.
    is_line_old: bool,
    input: Option<Reader>,
    next_argument: usize,
    has_opened: bool,
    is_input_over: bool,
    in_range: Vec<bool>,
    regexes: HashMap<(Vec<u8>, bool), Rc<Regex>>,
    output: Writer,
    writers: HashMap<Vec<u8>, Writer>,
    readers: HashMap<Vec<u8>, Reader>,
    random: u64,
    seed: f64,
    pub status: u8,
    /// Whether to put the output for a file in its place, and what to add to the name of
    /// the old one.
    pub edits: Option<Vec<u8>>,
    /// The file that the output is for now, and where it goes until all is there.
    edited: Option<(Vec<u8>, Vec<u8>)>,
    pub is_sandboxed: bool,
}

fn char_count(text: &[u8]) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    let mut at = 0;
    let mut count = 0;
    while at < text.len() {
        at += regex::char_len(text, at);
        count += 1;
    }
    count
}

/// Where a character begins, or the end of the text.
fn char_start(text: &[u8], number: usize) -> usize {
    if text.is_ascii() {
        return number.min(text.len());
    }
    let mut at = 0;
    for _ in 0..number {
        if at >= text.len() {
            break;
        }
        at += regex::char_len(text, at);
    }
    at
}

/// The new text for a match, where `&` stands for the old one.
fn add_replacement(
    new: &mut Vec<u8>,
    replacement: &[u8],
    line: &[u8],
    groups: &[Option<regex::Span>],
    is_general: bool,
) {
    let group = |number: usize| match groups.get(number) {
        Some(Some((start, end))) => &line[*start..*end],
        _ => &[],
    };
    let mut at = 0;
    while let Some(byte) = replacement.get(at) {
        at += 1;
        match (byte, replacement.get(at)) {
            (b'&', _) => new.extend(group(0)),
            (b'\\', Some(next @ (b'&' | b'\\'))) => {
                new.push(*next);
                at += 1;
            }
            (b'\\', Some(digit @ b'0'..=b'9')) if is_general => {
                new.extend(group(usize::from(digit - b'0')));
                at += 1;
            }
            _ => new.push(*byte),
        }
    }
}

impl Awk {
    pub fn new(program: Program) -> Self {
        let mut globals = vec![Cell::default(); program.globals.len()];
        for (place, value) in [
            (FS, &b" "[..]),
            (OFS, b" "),
            (ORS, b"\n"),
            (RS, b"\n"),
            (SUBSEP, b"\x1c"),
            (CONVFMT, b"%.6g"),
            (OFMT, b"%.6g"),
        ] {
            globals[place] = Cell::Value(Value::text_of(value));
        }
        for place in [NF, NR, FNR, RSTART, ARGC, IGNORECASE, ARGIND] {
            globals[place] = Cell::Value(Value::Number(0.0));
        }
        globals[RLENGTH] = Cell::Value(Value::Number(-1.0));
        Self {
            in_range: vec![false; program.rules.len()],
            program: Rc::new(program),
            globals,
            locals: Vec::new(),
            base: 0,
            depth: 0,
            line: Rc::from([]),
            fields: Vec::new(),
            is_split: true,
            is_line_old: false,
            input: None,
            next_argument: 1,
            has_opened: false,
            is_input_over: false,
            regexes: HashMap::new(),
            output: Writer::standard(),
            writers: HashMap::new(),
            readers: HashMap::new(),
            random: 0,
            seed: 0.0,
            status: 0,
            edits: None,
            edited: None,
            is_sandboxed: false,
        }
    }

    /// Fills one of the arrays that the program finds.
    fn fill(&mut self, place: usize, entries: impl Iterator<Item = (Vec<u8>, Vec<u8>)>) {
        let mut array = Array::default();
        for (key, value) in entries {
            array.set(&key, Value::Input(value.into()));
        }
        self.globals[place] = Cell::Array(Rc::new(RefCell::new(array)));
    }

    pub fn set_arguments(&mut self, arguments: Vec<Vec<u8>>) {
        self.globals[ARGC] = Cell::Value(Value::Number(arguments.len() as f64));
        let numbered = arguments.into_iter().enumerate();
        self.fill(
            ARGV,
            numbered.map(|(index, text)| (index.to_string().into_bytes(), text)),
        );
    }

    /// Tells about this process and version.
    pub fn set_information(&mut self) {
        // SAFETY: These calls have no conditions.
        let numbers = unsafe {
            [
                ("pid", libc::getpid() as u32),
                ("ppid", libc::getppid() as u32),
                ("pgrpid", libc::getpgrp() as u32),
                ("uid", libc::getuid()),
                ("euid", libc::geteuid()),
                ("gid", libc::getgid()),
                ("egid", libc::getegid()),
            ]
        };
        let numbers = numbers.map(|(name, number)| (name, number.to_string()));
        let texts = [
            ("version", "5.2.1"),
            ("platform", "posix"),
            ("FS", "FS"),
            ("strftime", "%a %b %e %H:%M:%S %Z %Y"),
        ];
        let texts = texts.map(|(name, text)| (name, String::from(text)));
        let all = numbers.into_iter().chain(texts);
        self.fill(
            PROCINFO,
            all.map(|(name, text)| (name.into(), text.into_bytes())),
        );
    }

    pub fn set_environment(&mut self, variables: impl Iterator<Item = (Vec<u8>, Vec<u8>)>) {
        self.fill(ENVIRON, variables);
    }

    /// Handles `name=value`, from `-v` or between the names of files.
    pub fn assign(&mut self, name: &[u8], value: &[u8]) -> Result<()> {
        let name = String::from_utf8_lossy(name);
        let text = lex::unescape(value, None).map_or_else(|| value.to_vec(), |(text, _)| text);
        let place = self
            .program
            .globals
            .iter()
            .position(|global| **global == name);
        match place {
            Some(place) => self.set_place(Place::Global(place), Value::Input(text.into())),
            // Nothing asks for it.
            None => Ok(()),
        }
    }

    /// Splits `name=value`, if a text has this form.
    pub fn assignment(text: &[u8]) -> Option<(&[u8], &[u8])> {
        let at = text.iter().position(|byte| *byte == b'=')?;
        let name = &text[..at];
        let is_name = name.first().is_some_and(|byte| !byte.is_ascii_digit())
            && name
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
        is_name.then_some((name, &text[at + 1..]))
    }

    fn cell(&self, place: Place) -> &Cell {
        match place {
            Place::Global(place) => &self.globals[place],
            Place::Local(place) => &self.locals[self.base + place],
        }
    }

    fn cell_mut(&mut self, place: Place) -> &mut Cell {
        match place {
            Place::Global(place) => &mut self.globals[place],
            Place::Local(place) => &mut self.locals[self.base + place],
        }
    }

    fn name(&self, place: Place) -> String {
        match place {
            Place::Global(place) => self.program.globals[place].to_string(),
            Place::Local(_) => String::from("a parameter"),
        }
    }

    fn get_place(&mut self, place: Place) -> Result<Value> {
        if place == Place::Global(NF) {
            self.split_line()?;
        }
        match self.cell(place) {
            Cell::Value(value) => Ok(value.clone()),
            Cell::Array(_) => error(format!(
                "attempt to use array `{}' in a scalar context",
                self.name(place)
            )),
        }
    }

    fn set_place(&mut self, place: Place, value: Value) -> Result<()> {
        // They only matter for the next line.
        if matches!(place, Place::Global(FS | FPAT | FIELDWIDTHS)) {
            self.split_line()?;
            // The last one that was set counts.
            let others = [FPAT, FIELDWIDTHS].into_iter();
            for other in others.filter(|other| place != Place::Global(*other)) {
                self.globals[other] = Cell::default();
            }
        }
        if place == Place::Global(NF) {
            self.split_line()?;
            let count = value.number();
            if count < 0.0 {
                return error("NF set to negative value");
            }
            if count > 50_000_000.0 {
                return error("NF set to a value that is too large");
            }
            self.fields
                .resize(count as usize, Value::Input(Rc::from([])));
            self.is_line_old = true;
        }
        match self.cell_mut(place) {
            Cell::Value(old) => {
                *old = value;
                Ok(())
            }
            Cell::Array(_) => error(format!(
                "attempt to use array `{}' in a scalar context",
                self.name(place)
            )),
        }
    }

    fn array_at(&mut self, place: Place) -> Result<Rc<RefCell<Array>>> {
        match self.cell_mut(place) {
            Cell::Array(array) => return Ok(Rc::clone(array)),
            cell @ Cell::Value(Value::Empty) => {
                let array = Rc::default();
                *cell = Cell::Array(Rc::clone(&array));
                return Ok(array);
            }
            Cell::Value(_) => {}
        }
        error(format!(
            "attempt to use scalar `{}' as an array",
            self.name(place)
        ))
    }

    fn array(&mut self, name: &ArrayName) -> Result<Rc<RefCell<Array>>> {
        let mut array = self.array_at(name.place)?;
        for index in &name.path {
            let key = self.key(index)?;
            let inside = element_array(&array, &key)?;
            array = inside;
        }
        Ok(array)
    }

    fn global_text(&self, place: usize) -> Rc<[u8]> {
        match &self.globals[place] {
            Cell::Value(value) => value.text(b"%.6g"),
            Cell::Array(_) => Rc::from([]),
        }
    }

    fn text(&self, value: &Value) -> Rc<[u8]> {
        match value {
            Value::Number(number) if *number != number.trunc() => {
                value.text(&self.global_text(CONVFMT))
            }
            _ => value.text(b"%.6g"),
        }
    }

    fn ignores_case(&self) -> bool {
        matches!(&self.globals[IGNORECASE], Cell::Value(value) if value.is_true())
    }

    fn regex(&mut self, pattern: &[u8]) -> Result<Rc<Regex>> {
        let key = (pattern.to_vec(), self.ignores_case());
        if let Some(regex) = self.regexes.get(&key) {
            return Ok(Rc::clone(regex));
        }
        let regex = parse::regex(pattern, key.1).map_err(Stop::Error)?;
        if self.regexes.len() > 500 {
            self.regexes.clear();
        }
        self.regexes.insert(key, Rc::clone(&regex));
        Ok(regex)
    }

    /// The regular expression that an expression stands for.
    fn pattern(&mut self, expression: &Expression) -> Result<Rc<Regex>> {
        match expression {
            Expression::Regex(regex, _) if !self.ignores_case() => Ok(Rc::clone(regex)),
            Expression::Regex(_, pattern) => self.regex(pattern),
            Expression::Group(inside) => self.pattern(inside),
            _ => {
                let value = self.evaluate(expression)?;
                let text = self.text(&value);
                self.regex(&text)
            }
        }
    }

    /// Splits a text into fields. The second list has what stood between them.
    fn split(
        &mut self,
        text: &[u8],
        separator: &[u8],
        regex: Option<Rc<Regex>>,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let mut parts = Vec::new();
        let mut between = Vec::new();
        let part = |text: &[u8]| Value::Input(text.into());
        if text.is_empty() {
            return Ok((parts, between));
        }
        let regex = match (regex, separator) {
            (None, b" ") => {
                let mut at = 0;
                loop {
                    let start = at;
                    at += text[at..]
                        .iter()
                        .take_while(|byte| matches!(byte, b' ' | b'\t' | b'\n'))
                        .count();
                    if at == text.len() {
                        break;
                    }
                    if start > 0 {
                        between.push(part(&text[start..at]));
                    }
                    let len = text[at..]
                        .iter()
                        .take_while(|byte| !matches!(byte, b' ' | b'\t' | b'\n'))
                        .count();
                    parts.push(part(&text[at..at + len]));
                    at += len;
                }
                return Ok((parts, between));
            }
            (None, []) => {
                let mut at = 0;
                while at < text.len() {
                    let len = regex::char_len(text, at);
                    parts.push(part(&text[at..at + len]));
                    at += len;
                }
                return Ok((parts, between));
            }
            (None, [byte])
                if *byte != b'\\' && !(byte.is_ascii_alphabetic() && self.ignores_case()) =>
            {
                for text in text.split(|other| other == byte) {
                    parts.push(part(text));
                }
                between.resize(parts.len() - 1, part(separator));
                return Ok((parts, between));
            }
            (Some(regex), _) => regex,
            (None, _) => self.regex(separator)?,
        };
        let mut start = 0;
        let mut at = 0;
        while let Some((from, to)) = regex.find_at(text, at) {
            if from == to {
                if to >= text.len() {
                    break;
                }
                at = to + regex::char_len(text, to);
                continue;
            }
            parts.push(part(&text[start..from]));
            between.push(part(&text[from..to]));
            (start, at) = (to, to);
        }
        parts.push(part(&text[start..]));
        Ok((parts, between))
    }

    fn split_line(&mut self) -> Result<()> {
        if mem::replace(&mut self.is_split, true) {
            return Ok(());
        }
        let line = Rc::clone(&self.line);
        if let Cell::Value(widths @ (Value::Text(_) | Value::Input(_))) = &self.globals[FIELDWIDTHS]
        {
            self.fields = split_widths(&line, &widths.bytes(b""));
        } else if let Cell::Value(pattern @ (Value::Text(_) | Value::Input(_))) =
            &self.globals[FPAT]
        {
            let pattern = pattern.text(b"");
            let regex = self.regex(&pattern)?;
            let spans = regex.matches(&line).filter_map(|groups| *groups.first()?);
            self.fields = spans
                .map(|(start, end)| Value::Input(line[start..end].into()))
                .collect();
        } else {
            let mut separator = self.global_text(FS);
            // In paragraphs, lines are always fields, too.
            if self.global_text(RS).is_empty() && *separator != *b" " {
                separator = match &*separator {
                    [byte] if !byte.is_ascii_alphanumeric() => {
                        format!("[{}]|\n", char::from(*byte)).into_bytes().into()
                    }
                    other => [b"(", other, b")|\n"].concat().into(),
                };
            }
            self.fields = self.split(&line, &separator, None)?.0;
        }
        self.globals[NF] = Cell::Value(Value::Number(self.fields.len() as f64));
        Ok(())
    }

    fn set_line(&mut self, line: Rc<[u8]>) {
        self.line = line;
        self.is_split = false;
        self.is_line_old = false;
    }

    fn whole_line(&mut self) -> Rc<[u8]> {
        if mem::take(&mut self.is_line_old) {
            let separator = self.global_text(OFS);
            let format = self.global_text(CONVFMT);
            let mut line = Vec::new();
            for (index, field) in self.fields.iter().enumerate() {
                if index > 0 {
                    line.extend(&*separator);
                }
                line.extend(&*field.bytes(&format));
            }
            self.line = line.into();
        }
        Rc::clone(&self.line)
    }

    fn field_number(value: &Value) -> Result<usize> {
        let number = value.number();
        if number < 0.0 {
            return error(format!("attempt to access field {number}"));
        }
        Ok(number as usize)
    }

    fn get_field(&mut self, number: usize) -> Result<Value> {
        if number == 0 {
            return Ok(Value::Input(self.whole_line()));
        }
        self.split_line()?;
        Ok(self.fields.get(number - 1).cloned().unwrap_or_default())
    }

    fn set_field(&mut self, number: usize, value: Value) -> Result<()> {
        if number == 0 {
            let line = self.text(&value);
            self.set_line(line);
            return Ok(());
        }
        self.split_line()?;
        if number > 50_000_000 {
            return error("the number of a field is too large");
        }
        if number > self.fields.len() {
            self.fields.resize(number, Value::Input(Rc::from([])));
            self.globals[NF] = Cell::Value(Value::Number(number as f64));
        }
        self.fields[number - 1] = value;
        self.is_line_old = true;
        Ok(())
    }

    /// The key that one or more values stand for.
    fn key(&mut self, index: &[Expression]) -> Result<Rc<[u8]>> {
        if let [only] = index {
            let value = self.evaluate(only)?;
            return Ok(self.text(&value));
        }
        let separator = self.global_text(SUBSEP);
        let mut key = Vec::new();
        for (position, part) in index.iter().enumerate() {
            if position > 0 {
                key.extend(&*separator);
            }
            let value = self.evaluate(part)?;
            key.extend(&*self.text(&value));
        }
        Ok(key.into())
    }

    /// Reads a target, changes it, and gives the old and the new value.
    fn change(
        &mut self,
        target: &Target,
        change: impl FnOnce(f64) -> Result<f64>,
    ) -> Result<(f64, f64)> {
        match target {
            Target::Variable(place) => {
                let old = self.get_place(*place)?.number();
                let new = change(old)?;
                self.set_place(*place, Value::Number(new))?;
                Ok((old, new))
            }
            Target::Field(number) => {
                let number = Self::field_number(&self.evaluate(number)?)?;
                let old = self.get_field(number)?.number();
                let new = change(old)?;
                self.set_field(number, Value::Number(new))?;
                Ok((old, new))
            }
            Target::Element(place, index) => {
                let key = self.key(index)?;
                let array = self.array(place)?;
                let mut array = array.borrow_mut();
                let element = array.element(&key);
                let old = element.number();
                let new = change(old)?;
                *element = Value::Number(new);
                Ok((old, new))
            }
        }
    }

    fn set(&mut self, target: &Target, value: Value) -> Result<()> {
        match target {
            Target::Variable(place) => self.set_place(*place, value),
            Target::Field(number) => {
                let number = Self::field_number(&self.evaluate(number)?)?;
                self.set_field(number, value)
            }
            Target::Element(place, index) => {
                let key = self.key(index)?;
                self.array(place)?.borrow_mut().set(&key, value);
                Ok(())
            }
        }
    }

    fn get(&mut self, target: &Target) -> Result<Value> {
        match target {
            Target::Variable(place) => self.get_place(*place),
            Target::Field(number) => {
                let number = Self::field_number(&self.evaluate(number)?)?;
                self.get_field(number)
            }
            Target::Element(place, index) => {
                let key = self.key(index)?;
                let array = self.array(place)?;
                let value = array.borrow_mut().element(&key).clone();
                Ok(value)
            }
        }
    }

    fn calculate(operator: Operator, left: f64, right: f64) -> Result<f64> {
        Ok(match operator {
            Operator::Add => left + right,
            Operator::Subtract => left - right,
            Operator::Multiply => left * right,
            Operator::Divide if right == 0.0 => return error("division by zero attempted"),
            Operator::Divide => left / right,
            Operator::Modulo if right == 0.0 => return error("division by zero attempted in `%'"),
            Operator::Modulo => left % right,
            Operator::Power => left.powf(right),
        })
    }

    fn evaluate(&mut self, expression: &Expression) -> Result<Value> {
        Ok(match expression {
            Expression::Number(value) => Value::Number(*value),
            Expression::Text(text) => Value::Text(Rc::clone(text)),
            Expression::Regex(..) => {
                let regex = self.pattern(expression)?;
                let line = self.whole_line();
                Value::of(regex.is_match(&line))
            }
            Expression::Get(target) => self.get(target)?,
            Expression::Set(target, value) => {
                let value = self.evaluate(value)?;
                self.set(target, value.clone())?;
                value
            }
            Expression::Extend(place, parts) => {
                let mut added: Vec<u8> = Vec::new();
                for part in parts {
                    let value = self.evaluate(part)?;
                    added.extend(&*self.text(&value));
                }
                let mut value = match self.cell_mut(*place) {
                    Cell::Value(value) => mem::take(value),
                    Cell::Array(_) => self.get_place(*place)?,
                };
                match &mut value {
                    Value::Grown(text) => Rc::make_mut(text).extend(added),
                    value => {
                        let mut text = self.text(value).to_vec();
                        text.extend(added);
                        *value = Value::Grown(Rc::new(text));
                    }
                }
                self.set_place(*place, value.clone())?;
                value
            }
            Expression::Change(target, operator, value) => {
                let right = self.evaluate(value)?.number();
                let (_, new) = self.change(target, |old| Self::calculate(*operator, old, right))?;
                Value::Number(new)
            }
            Expression::Step(target, step, is_new) => {
                let (old, new) = self.change(target, |old| Ok(old + step))?;
                Value::Number(if *is_new { new } else { old })
            }
            Expression::Condition(condition, yes, no) => {
                let is_true = self.evaluate(condition)?.is_true();
                self.evaluate(if is_true { yes } else { no })?
            }
            Expression::And(left, right) => {
                Value::of(self.evaluate(left)?.is_true() && self.evaluate(right)?.is_true())
            }
            Expression::Or(left, right) => {
                Value::of(self.evaluate(left)?.is_true() || self.evaluate(right)?.is_true())
            }
            Expression::Not(inside) => Value::of(!self.evaluate(inside)?.is_true()),
            Expression::Negate(inside) => Value::Number(-self.evaluate(inside)?.number()),
            Expression::ToNumber(inside) => Value::Number(self.evaluate(inside)?.number()),
            Expression::Calculate(operator, left, right) => {
                let left = self.evaluate(left)?.number();
                let right = self.evaluate(right)?.number();
                Value::Number(Self::calculate(*operator, left, right)?)
            }
            Expression::Compare(comparison, left, right) => {
                let left = self.evaluate(left)?;
                let right = self.evaluate(right)?;
                let order = left.compare(&right, &self.global_text(CONVFMT));
                Value::of(match comparison {
                    Comparison::Less => order == Some(Ordering::Less),
                    Comparison::LessOrEqual => {
                        matches!(order, Some(Ordering::Less | Ordering::Equal))
                    }
                    Comparison::Equal => order == Some(Ordering::Equal),
                    Comparison::NotEqual => order != Some(Ordering::Equal),
                    Comparison::Greater => order == Some(Ordering::Greater),
                    Comparison::GreaterOrEqual => {
                        matches!(order, Some(Ordering::Greater | Ordering::Equal))
                    }
                })
            }
            Expression::Join(parts) => {
                let mut text = Vec::new();
                for part in parts {
                    match self.evaluate(part)? {
                        Value::Empty => {}
                        Value::Text(part) | Value::Input(part) => text.extend(&*part),
                        value => text.extend(&*self.text(&value)),
                    }
                }
                Value::Text(text.into())
            }
            Expression::Match(is_negated, value, pattern) => {
                let value = self.evaluate(value)?;
                let text = self.text(&value);
                let regex = self.pattern(pattern)?;
                Value::of(regex.is_match(&text) != *is_negated)
            }
            Expression::In(index, array) => {
                let key = self.key(index)?;
                let array = self.array(array)?;
                let is_there = array.borrow().contains(&key);
                Value::of(is_there)
            }
            Expression::Call(function, arguments) => self.call(*function, arguments)?,
            Expression::Builtin(name, arguments) => self.builtin(name, arguments)?,
            Expression::GetLine(target, source) => self.get_line(target.as_deref(), source)?,
            Expression::Group(inside) => self.evaluate(inside)?,
        })
    }

    fn call(&mut self, function: usize, arguments: &[Expression]) -> Result<Value> {
        let program = Rc::clone(&self.program);
        let function = &program.functions[function];
        if arguments.len() > function.parameters {
            eprintln!(
                "awk: warning: function `{}' called with more arguments than declared",
                function.name
            );
        }
        if self.depth >= 20_000 {
            return error(format!(
                "function `{}': called too many times inside itself",
                function.name
            ));
        }
        let mut cells = Vec::with_capacity(function.parameters);
        // Variables that were never set can become arrays inside.
        let mut open = Vec::new();
        for (index, argument) in arguments.iter().enumerate() {
            cells.push(match argument {
                Expression::Get(Target::Variable(place)) if *place != Place::Global(NF) => {
                    let cell = self.cell(*place).clone();
                    if matches!(cell, Cell::Value(Value::Empty)) {
                        open.push((index, *place));
                    }
                    cell
                }
                _ => match self.evaluate(argument)? {
                    Value::Array(array) => Cell::Array(array),
                    value => Cell::Value(value),
                },
            });
        }
        cells.resize(function.parameters, Cell::default());
        open.retain(|(index, _)| *index < function.parameters);
        let base = mem::replace(&mut self.base, self.locals.len());
        self.locals.append(&mut cells);
        self.depth += 1;
        let result = self.run_all(&function.body);
        self.depth -= 1;
        let mut cells = self.locals.split_off(self.base);
        self.base = base;
        for (index, place) in open {
            if let cell @ Cell::Array(_) = &mut cells[index]
                && matches!(self.cell(place), Cell::Value(Value::Empty))
            {
                *self.cell_mut(place) = mem::take(cell);
            }
        }
        Ok(match result? {
            Flow::Return(value) => value,
            _ => Value::Empty,
        })
    }

    fn argument(&mut self, arguments: &[Expression], index: usize) -> Result<Option<Value>> {
        arguments
            .get(index)
            .map(|argument| self.evaluate(argument))
            .transpose()
    }

    fn argument_text(&mut self, arguments: &[Expression], index: usize) -> Result<Rc<[u8]>> {
        let value = self.argument(arguments, index)?.unwrap_or_default();
        Ok(self.text(&value))
    }

    fn argument_number(&mut self, arguments: &[Expression], index: usize) -> Result<f64> {
        Ok(self
            .argument(arguments, index)?
            .unwrap_or_default()
            .number())
    }

    /// The array that an argument names, if there is one.
    fn argument_array(
        &mut self,
        arguments: &[Expression],
        index: usize,
    ) -> Result<Option<Rc<RefCell<Array>>>> {
        match arguments.get(index) {
            Some(Expression::Get(Target::Variable(place))) => self.array_at(*place).map(Some),
            Some(Expression::Get(Target::Element(array, index))) => {
                let array = self.array(array)?;
                let key = self.key(index)?;
                element_array(&array, &key).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn builtin(&mut self, name: &str, arguments: &[Expression]) -> Result<Value> {
        let number = |value| Ok(Value::Number(value));
        match name {
            "length" => {
                if let Some(Expression::Get(Target::Variable(place))) = arguments.first()
                    && let Cell::Array(array) = self.cell(*place)
                {
                    return number(array.borrow().len() as f64);
                }
                let text = match self.argument(arguments, 0)? {
                    None => self.whole_line(),
                    Some(Value::Array(array)) => return number(array.borrow().len() as f64),
                    Some(value) => self.text(&value),
                };
                number(char_count(&text) as f64)
            }
            "substr" => {
                let text = self.argument_text(arguments, 0)?;
                // As in GNU `awk`, what comes before the text counts as its start.
                let first = self.argument_number(arguments, 1)?.trunc().max(1.0);
                let end = match arguments.len() {
                    2 => f64::INFINITY,
                    _ => first + self.argument_number(arguments, 2)?.trunc(),
                };

                if end.is_nan() || end <= first {
                    return Ok(Value::text_of(b""));
                }
                let start = char_start(&text, first as usize - 1);
                let len = char_start(&text[start..], (end - first) as usize);
                Ok(Value::text_of(&text[start..start + len]))
            }
            "index" => {
                let text = self.argument_text(arguments, 0)?;
                let wanted = self.argument_text(arguments, 1)?;
                let found = memchr::memmem::find(&text, &wanted);
                number(found.map_or(0.0, |at| char_count(&text[..at]) as f64 + 1.0))
            }
            "split" | "patsplit" => self.split_text(name == "patsplit", arguments),
            "sub" | "gsub" | "gensub" => self.substitute(name, arguments),
            "match" => {
                let text = self.argument_text(arguments, 0)?;
                let regex = self.pattern(&arguments[1])?;
                let groups = regex.captures_at(&text, 0);
                let (start, len) = match groups.as_ref().and_then(|groups| *groups.first()?) {
                    Some((from, to)) => (
                        char_count(&text[..from]) as f64 + 1.0,
                        char_count(&text[from..to]) as f64,
                    ),
                    None => (0.0, -1.0),
                };
                if let Some(array) = self.argument_array(arguments, 2)? {
                    let mut array = array.borrow_mut();
                    array.clear();
                    let separator = self.global_text(SUBSEP);
                    for (index, group) in groups.iter().flatten().enumerate() {
                        let Some((from, to)) = *group else {
                            continue;
                        };
                        let key = index.to_string().into_bytes();
                        array.set(&key, Value::Input(text[from..to].into()));
                        let count = |text| Value::Number(char_count(text) as f64);
                        let Value::Number(before) = count(&text[..from]) else {
                            continue;
                        };
                        array.set(
                            &[&key, &*separator, b"start"].concat(),
                            Value::Number(before + 1.0),
                        );
                        array.set(
                            &[&key, &*separator, b"length"].concat(),
                            count(&text[from..to]),
                        );
                    }
                }
                self.globals[RSTART] = Cell::Value(Value::Number(start));
                self.globals[RLENGTH] = Cell::Value(Value::Number(len));
                number(start)
            }
            "sprintf" => {
                let mut values = Vec::new();
                for argument in arguments {
                    values.push(self.evaluate(argument)?);
                }
                self.format(&values).map(|text| Value::Text(text.into()))
            }
            "tolower" | "toupper" => {
                let text = self.argument_text(arguments, 0)?;
                if text.is_ascii() {
                    let text = match name {
                        "tolower" => text.to_ascii_lowercase(),
                        _ => text.to_ascii_uppercase(),
                    };
                    return Ok(Value::Text(text.into()));
                }
                let text = String::from_utf8_lossy(&text);
                let text = if name == "tolower" {
                    text.to_lowercase()
                } else {
                    text.to_uppercase()
                };
                Ok(Value::text_of(text.as_bytes()))
            }
            "sin" => number(self.argument_number(arguments, 0)?.sin()),
            "cos" => number(self.argument_number(arguments, 0)?.cos()),
            "exp" => number(self.argument_number(arguments, 0)?.exp()),
            "log" => number(self.argument_number(arguments, 0)?.ln()),
            "sqrt" => number(self.argument_number(arguments, 0)?.sqrt()),
            "int" => number(self.argument_number(arguments, 0)?.trunc()),
            "atan2" => {
                let y = self.argument_number(arguments, 0)?;
                number(y.atan2(self.argument_number(arguments, 1)?))
            }
            "rand" => {
                self.random = self.random.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut value = self.random;
                value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                number(((value ^ (value >> 31)) >> 11) as f64 / (1_u64 << 53) as f64)
            }
            "srand" => {
                let seed = match self.argument(arguments, 0)? {
                    Some(value) => value.number(),
                    None => now(),
                };
                self.random = seed.to_bits();
                number(mem::replace(&mut self.seed, seed))
            }
            "and" | "or" | "xor" | "lshift" | "rshift" | "compl" => {
                let mut result = None;
                for argument in arguments {
                    let value = self.evaluate(argument)?.number();
                    if value < 0.0 {
                        return error(format!("{name}: negative values are not allowed"));
                    }
                    let value = value as u64;
                    result = Some(match (result, name) {
                        (None, _) => value,
                        (Some(result), "and") => result & value,
                        (Some(result), "or") => result | value,
                        (Some(result), "xor") => result ^ value,
                        (Some(result), "lshift") => {
                            u64::checked_shl(result, value as u32).unwrap_or(0)
                        }
                        (Some(result), _) => u64::checked_shr(result, value as u32).unwrap_or(0),
                    });
                }
                let result = result.unwrap_or(0);
                // Numbers have 53 exact bits.
                number(if name == "compl" {
                    !result & ((1 << 53) - 1)
                } else {
                    result
                } as f64)
            }
            "strtonum" => {
                let value = self.evaluate(&arguments[0])?;
                if let Value::Number(_) = value {
                    return Ok(value);
                }
                let text = self.text(&value);
                let digits = text.trim_ascii();
                let is_octal = digits.len() > 1
                    && digits[0] == b'0'
                    && digits.iter().all(|byte| (b'0'..=b'7').contains(byte));
                number(match is_octal {
                    true => digits
                        .iter()
                        .fold(0.0, |value, digit| value * 8.0 + f64::from(digit - b'0')),
                    false => lex::number(digits, true).0,
                })
            }
            "isarray" | "typeof" => {
                let kind = match &arguments[0] {
                    Expression::Regex(..) => "regexp",
                    Expression::Get(Target::Variable(place)) => match self.cell(*place) {
                        Cell::Array(_) => "array",
                        Cell::Value(Value::Empty) => "untyped",
                        Cell::Value(value) => kind_of(value),
                    },
                    argument => match self.evaluate(argument)? {
                        Value::Empty => "unassigned",
                        value => kind_of(&value),
                    },
                };
                match name {
                    "isarray" => Ok(Value::of(kind == "array")),
                    _ => Ok(Value::text_of(kind.as_bytes())),
                }
            }
            "asort" | "asorti" => self.sort(name == "asorti", arguments),
            "system" => {
                let command = self.argument_text(arguments, 0)?;
                if self.is_sandboxed {
                    return error("'system' function not allowed in sandbox mode");
                }
                self.flush()?;
                self.export();
                number(streams::system(&command).unwrap_or(-1.0))
            }
            "close" => {
                let name = self.argument_text(arguments, 0)?;
                if let Some(writer) = self.writers.remove(&*name) {
                    return number(writer.close());
                }
                number(self.readers.remove(&*name).map_or(-1.0, Reader::close))
            }
            "fflush" => {
                self.flush()?;
                number(0.0)
            }
            "systime" => number(now().floor()),
            "strftime" => {
                let format = match arguments.is_empty() {
                    true => Rc::from(&b"%a %b %e %H:%M:%S %Z %Y"[..]),
                    false => self.argument_text(arguments, 0)?,
                };
                let time = self
                    .argument(arguments, 1)?
                    .map_or_else(now, |value| value.number()) as i64;
                let in_utc = self
                    .argument(arguments, 2)?
                    .is_some_and(|value| value.is_true());
                let text = dates::format(&format, time, &dates::parts(time, in_utc));
                Ok(Value::Text(text.into()))
            }
            "mktime" => {
                let text = self.argument_text(arguments, 0)?;
                let in_utc = self
                    .argument(arguments, 1)?
                    .is_some_and(|value| value.is_true());
                let text = String::from_utf8_lossy(&text);
                let numbers: Vec<i32> = text
                    .split_whitespace()
                    .map_while(|part| part.parse().ok())
                    .collect();
                let [year, month, day, hour, minute, second, ..] = numbers[..] else {
                    return number(-1.0);
                };
                let mut parts = dates::parts(0, true);
                parts.tm_year = year.saturating_sub(1900);
                parts.tm_mon = month.saturating_sub(1);
                parts.tm_mday = day;
                parts.tm_hour = hour;
                parts.tm_min = minute;
                parts.tm_sec = second;
                parts.tm_isdst = -1;
                number(dates::time(&mut parts, in_utc) as f64)
            }
            _ => error(format!("function `{name}' not defined")),
        }
    }

    fn split_text(&mut self, by_content: bool, arguments: &[Expression]) -> Result<Value> {
        let text = self.argument_text(arguments, 0)?;
        let regex = match arguments.get(2) {
            Some(pattern @ Expression::Regex(..)) => Some(self.pattern(pattern)?),
            _ => None,
        };
        let separator = match arguments.get(2) {
            Some(Expression::Regex(..)) => Rc::from([]),
            Some(separator) => {
                let value = self.evaluate(separator)?;
                self.text(&value)
            }
            None if by_content => self.global_text(FPAT),
            None => self.global_text(FS),
        };
        let (parts, between) = if by_content {
            let regex = match regex {
                Some(regex) => regex,
                None => self.regex(&separator)?,
            };
            let part = |start: usize, end: usize| Value::Input(text[start..end].into());
            let (mut parts, mut between) = (Vec::new(), Vec::new());
            let mut last = 0;
            for groups in regex.matches(&text) {
                if let Some(Some((start, end))) = groups.first() {
                    parts.push(part(*start, *end));
                    between.push(part(last, *start));
                    last = *end;
                }
            }
            between.push(part(last, text.len()));
            // The first one is what comes before all parts.
            between.remove(0);
            (parts, between)
        } else {
            self.split(&text, &separator, regex)?
        };
        let count = parts.len();
        for (index, values) in [(1, parts), (3, between)] {
            if let Some(array) = self.argument_array(arguments, index)? {
                let mut array = array.borrow_mut();
                array.clear();
                for (index, value) in values.into_iter().enumerate() {
                    array.set((index + 1).to_string().as_bytes(), value);
                }
            }
        }
        Ok(Value::Number(count as f64))
    }

    fn substitute(&mut self, name: &str, arguments: &[Expression]) -> Result<Value> {
        let regex = self.pattern(&arguments[0])?;
        let replacement = self.argument_text(arguments, 1)?;
        let is_general = name == "gensub";
        // Which match to replace, or all.
        let mut wanted = (name == "sub").then_some(1);
        if is_general {
            let how = self.evaluate(&arguments[2])?;
            let is_all = matches!(self.text(&how).first(), Some(b'g' | b'G'));
            wanted = (!is_all).then_some(how.number().max(1.0) as usize);
        }
        let target = arguments.get(if is_general { 3 } else { 2 });
        let text = match target {
            Some(target) => {
                let value = self.evaluate(target)?;
                self.text(&value)
            }
            None => self.whole_line(),
        };
        let mut new = Vec::new();
        let mut last = 0;
        let mut count = 0;
        for (index, groups) in regex.matches(&text).enumerate() {
            if wanted.is_some_and(|wanted| index + 1 < wanted) {
                continue;
            }
            let Some(Some((start, end))) = groups.first().copied() else {
                break;
            };
            new.extend(&text[last..start]);
            add_replacement(&mut new, &replacement, &text, &groups, is_general);
            last = end;
            count += 1;
            if wanted.is_some() {
                break;
            }
        }
        if is_general {
            new.extend(&text[last..]);
            return Ok(Value::Text(new.into()));
        }
        if count > 0 {
            new.extend(&text[last..]);
            let value = Value::Text(new.into());
            match target {
                Some(Expression::Get(target)) => self.set(target, value)?,
                _ => self.set_field(0, value)?,
            }
        }
        Ok(Value::Number(f64::from(count)))
    }

    /// Orders the elements of an array, as `PROCINFO["sorted_in"]` and others say.
    fn order(entries: &mut [(Rc<[u8]>, Value)], how: &[u8]) {
        let rank = |value: &Value| u8::from(!value.is_number());
        let by_value = |a: &Value, b: &Value| {
            let order = a.compare(b, b"%.6g").unwrap_or(Ordering::Equal);
            rank(a).cmp(&rank(b)).then(order)
        };
        let key_number = |key: &[u8]| Value::Input(key.into()).number();
        match how {
            b"@ind_str_asc" | b"@ind_str_desc" => entries.sort_by(|a, b| a.0.cmp(&b.0)),
            b"@ind_num_asc" | b"@ind_num_desc" => {
                entries.sort_by(|a, b| {
                    key_number(&a.0)
                        .total_cmp(&key_number(&b.0))
                        .then(a.0.cmp(&b.0))
                });
            }
            b"@val_str_asc" | b"@val_str_desc" => {
                entries.sort_by(|a, b| {
                    a.1.bytes(b"%.6g")
                        .cmp(&b.1.bytes(b"%.6g"))
                        .then(a.0.cmp(&b.0))
                });
            }
            b"@val_num_asc" | b"@val_num_desc" => {
                entries.sort_by(|a, b| a.1.number().total_cmp(&b.1.number()).then(a.0.cmp(&b.0)));
            }
            b"@val_type_asc" | b"@val_type_desc" | b"" => {
                entries.sort_by(|a, b| by_value(&a.1, &b.1))
            }
            _ => {}
        }
        if how.ends_with(b"_desc") {
            entries.reverse();
        }
    }

    /// The same, where the way can also be the name of a function of the program.
    fn order_by(&mut self, entries: &mut [(Rc<[u8]>, Value)], how: &[u8]) -> Result<()> {
        if how.is_empty() || how.starts_with(b"@") {
            Self::order(entries, how);
            return Ok(());
        }
        let program = Rc::clone(&self.program);
        let name = String::from_utf8_lossy(how);
        let is_wanted = |function: &Function| *function.name == *name;
        let Some(function) = program.functions.iter().position(is_wanted) else {
            return error(format!("sort comparison function `{name}' is not defined"));
        };
        let mut failure = None;
        // An order that makes no sense must not end the program.
        let mut sorted: Vec<(Rc<[u8]>, Value)> = Vec::with_capacity(entries.len());
        for entry in entries.iter() {
            let (mut low, mut high) = (0, sorted.len());
            while low < high && failure.is_none() {
                let middle = usize::midpoint(low, high);
                let other = &sorted[middle];
                let cells = [
                    Value::Input(Rc::clone(&other.0)),
                    other.1.clone(),
                    Value::Input(Rc::clone(&entry.0)),
                    entry.1.clone(),
                ];
                let result = self.call_with(&program.functions[function], cells.map(Cell::Value));
                match result {
                    Ok(value) if value.number() > 0.0 => high = middle,
                    Ok(_) => low = middle + 1,
                    Err(stop) => failure = Some(stop),
                }
            }
            sorted.insert(low, entry.clone());
        }
        entries.clone_from_slice(&sorted);
        failure.map_or(Ok(()), Err)
    }

    fn call_with(&mut self, function: &Function, cells: [Cell; 4]) -> Result<Value> {
        let mut cells = cells.map(|cell| match cell {
            Cell::Value(Value::Array(array)) => Cell::Array(array),
            cell => cell,
        });
        let base = mem::replace(&mut self.base, self.locals.len());
        for index in 0..function.parameters {
            self.locals
                .push(cells.get_mut(index).map(mem::take).unwrap_or_default());
        }
        let result = self.run_all(&function.body);
        self.locals.truncate(self.base);
        self.base = base;
        Ok(match result? {
            Flow::Return(value) => value,
            _ => Value::Empty,
        })
    }

    /// Lets commands see what the program changed in `ENVIRON`.
    fn export(&mut self) {
        let Cell::Array(variables) = &self.globals[ENVIRON] else {
            return;
        };
        for (name, value) in variables.borrow().iter() {
            let name = OsStr::from_bytes(name);
            let value = value.text(b"%.6g");
            let value = OsStr::from_bytes(&value);
            let is_possible = |text: &OsStr| !text.as_bytes().contains(&0);
            if name.is_empty() || name.as_bytes().contains(&b'=') {
                continue;
            }
            if is_possible(name)
                && is_possible(value)
                && std::env::var_os(name).as_deref() != Some(value)
            {
                // SAFETY: The first thread only waits for this one.
                unsafe { std::env::set_var(name, value) };
            }
        }
    }

    fn sort(&mut self, by_key: bool, arguments: &[Expression]) -> Result<Value> {
        let Some(source) = self.argument_array(arguments, 0)? else {
            return Ok(Value::Number(0.0));
        };
        let how = self.argument_text(arguments, 2)?;
        let mut entries: Vec<_> = source.borrow().iter().cloned().collect();
        let how: &[u8] = if by_key && how.is_empty() {
            b"@ind_str_asc"
        } else {
            &how
        };
        self.order_by(&mut entries, how)?;
        let target = self.argument_array(arguments, 1)?.unwrap_or(source);
        let mut target = target.borrow_mut();
        target.clear();
        let count = entries.len();
        for (index, (key, value)) in entries.into_iter().enumerate() {
            let value = if by_key { Value::Text(key) } else { value };
            target.set((index + 1).to_string().as_bytes(), value);
        }
        Ok(Value::Number(count as f64))
    }

    fn format(&mut self, values: &[Value]) -> Result<Vec<u8>> {
        let convert = self.global_text(CONVFMT);
        let Some((format, values)) = values.split_first() else {
            return Ok(Vec::new());
        };
        let mut rest = values.iter();
        let mut next = |position: Option<usize>| match position {
            Some(position) => values.get(position.wrapping_sub(1)).cloned(),
            None => rest.next().cloned(),
        };
        printf(&format.text(&convert), &mut next, &convert).map_err(Stop::Error)
    }

    fn flush(&mut self) -> Result<()> {
        self.output.flush().map_err(stop_quietly)?;
        for writer in self.writers.values_mut() {
            // A command may have ended already, which is its own business.
            let _ = writer.flush();
        }
        Ok(())
    }

    fn separator(&mut self) -> Result<Separator> {
        let text = self.global_text(RS);
        Ok(match &*text {
            [] => Separator::Paragraph,
            [byte] => Separator::Byte(*byte),
            pattern => Separator::Pattern(self.regex(pattern)?),
        })
    }

    /// Opens the next file that the arguments name. Gives whether there is one.
    fn open_next(&mut self) -> Result<bool> {
        loop {
            let count = self.get_place(Place::Global(ARGC))?.number() as usize;
            let index = self.next_argument;
            if index >= count {
                if mem::replace(&mut self.has_opened, true) {
                    return Ok(false);
                }
                self.input = Some(Reader::open(b"-").map_err(|err| Stop::Error(describe(&err)))?);
                self.globals[FILENAME] = Cell::Value(Value::Text(Rc::from(&b"-"[..])));
                break;
            }
            self.next_argument += 1;
            let array = self.array_at(Place::Global(ARGV))?;
            let argument = array
                .borrow()
                .get(index.to_string().as_bytes())
                .map(|value| value.text(b"%.6g"));
            let Some(argument) = argument.filter(|text| !text.is_empty()) else {
                continue;
            };
            if let Some((name, value)) = Self::assignment(&argument) {
                self.assign(name, value)?;
                continue;
            }
            self.has_opened = true;
            self.globals[FILENAME] = Cell::Value(Value::Input(Rc::clone(&argument)));
            self.globals[ARGIND] = Cell::Value(Value::Number(index as f64));
            match Reader::open(&argument) {
                Ok(reader) => {
                    self.input = Some(reader);
                    break;
                }
                Err(err) => {
                    let _ = self.output.flush();
                    let name = String::from_utf8_lossy(&argument).into_owned();
                    if err.raw_os_error() == Some(libc::EISDIR) {
                        eprintln!(
                            "awk: warning: command line argument `{name}' is a directory: skipped"
                        );
                    } else if self.program.begin_file.is_empty() {
                        return error(format!(
                            "cannot open file `{name}' for reading: {}",
                            describe(&err)
                        ));
                    } else {
                        // `BEGINFILE` can look at `ERRNO`, and has to go on to the next file.
                        self.globals[ERRNO] =
                            Cell::Value(Value::text_of(describe(&err).as_bytes()));
                        let program = Rc::clone(&self.program);
                        match self.run_all(&program.begin_file) {
                            Err(Stop::NextFile) => {}
                            Err(stop) => return Err(stop),
                            Ok(_) => {
                                return error(format!(
                                    "cannot open file `{name}' for reading: {}",
                                    describe(&err)
                                ));
                            }
                        }
                    }
                }
            }
        }
        self.globals[FNR] = Cell::Value(Value::Number(0.0));
        self.globals[ERRNO] = Cell::Value(Value::text_of(b""));
        self.set_line(Rc::from([]));
        self.start_edit()?;
        let program = Rc::clone(&self.program);
        match self.run_all(&program.begin_file) {
            Err(Stop::NextFile) => {
                self.input = None;
                self.open_next()
            }
            result => result.map(|_| true),
        }
    }

    fn close_input(&mut self) -> Result<()> {
        if self.input.take().is_some() {
            let program = Rc::clone(&self.program);
            self.run_all(&program.end_file)?;
            self.end_edit()?;
        }
        Ok(())
    }

    /// With `-i inplace`, sends the output to a new file, next to the one that is read.
    fn start_edit(&mut self) -> Result<()> {
        let name = self.global_text(FILENAME);
        if self.edits.is_none() || *name == *b"-" {
            return Ok(());
        }
        let failed = |err: std::io::Error| {
            let name = String::from_utf8_lossy(&name);
            Stop::Error(format!("inplace: cannot edit `{name}': {}", describe(&err)))
        };
        self.flush()?;
        let new = [&name[..], format!(".awk{}", std::process::id()).as_bytes()].concat();
        let mode = std::fs::metadata(path(&name))
            .map_err(failed)?
            .permissions();
        self.output = Writer::open(&new, &streams::Target::File).map_err(failed)?;
        std::fs::set_permissions(path(&new), mode).map_err(failed)?;
        self.edited = Some((name.to_vec(), new));
        Ok(())
    }

    fn end_edit(&mut self) -> Result<()> {
        let Some((name, new)) = self.edited.take() else {
            return Ok(());
        };
        self.flush()?;
        self.output = Writer::standard();
        let place = [&b"inplace::suffix"[..], b"INPLACE_SUFFIX"]
            .into_iter()
            .find_map(|name| {
                let mut globals = self.program.globals.iter();
                globals.position(|global| global.as_bytes() == name)
            });
        let mut suffix = self.edits.clone().unwrap_or_default();
        if let Some(place) = place {
            suffix = self.global_text(place).to_vec();
        }
        let move_all = || {
            if !suffix.is_empty() {
                std::fs::rename(path(&name), path(&[&name[..], &suffix].concat()))?;
            }
            std::fs::rename(path(&new), path(&name))
        };
        move_all().map_err(|err| {
            let name = String::from_utf8_lossy(&name);
            Stop::Error(format!(
                "inplace: cannot replace `{name}': {}",
                describe(&err)
            ))
        })
    }

    /// The next record of the files that the arguments name.
    fn next_record(&mut self) -> Result<Option<Rc<[u8]>>> {
        while !self.is_input_over {
            if self.input.is_none() && !self.open_next()? {
                self.is_input_over = true;
                break;
            }
            let separator = self.separator()?;
            let Some(input) = &mut self.input else {
                continue;
            };
            match input.record(&separator) {
                Ok(Some((record, end))) => {
                    self.globals[RT] = Cell::Value(Value::Text(end.into()));
                    for place in [NR, FNR] {
                        self.count_record(place);
                    }
                    return Ok(Some(record));
                }
                Ok(None) => self.close_input()?,
                Err(err) => {
                    let name = String::from_utf8_lossy(&self.global_text(FILENAME)).into_owned();
                    eprintln!("awk: error reading input file `{name}': {}", describe(&err));
                    self.status = 2;
                    self.input = None;
                }
            }
        }
        Ok(None)
    }

    fn count_record(&mut self, place: usize) {
        if let Cell::Value(value) = &mut self.globals[place] {
            *value = Value::Number(value.number() + 1.0);
        }
    }

    fn get_line(&mut self, target: Option<&Target>, source: &Source) -> Result<Value> {
        let (name, is_command) = match source {
            Source::Input => {
                let Some(record) = self.next_record()? else {
                    return Ok(Value::Number(0.0));
                };
                match target {
                    Some(target) => self.set(target, Value::Input(record))?,
                    None => self.set_line(record),
                }
                return Ok(Value::Number(1.0));
            }
            Source::File(name) => (name, false),
            Source::Command(name) => (name, true),
        };
        let name = self.evaluate(name)?;
        let name = self.text(&name).to_vec();
        if self.is_sandboxed {
            return error("redirection not allowed in sandbox mode");
        }
        if !self.readers.contains_key(&name) {
            self.export();
            if is_command {
                self.flush()?;
            }
            let reader = if is_command {
                Reader::run(&name)
            } else {
                Reader::open(&name)
            };
            match reader {
                Ok(reader) => {
                    self.readers.insert(name.clone(), reader);
                }
                Err(err) => {
                    self.globals[ERRNO] = Cell::Value(Value::text_of(describe(&err).as_bytes()));
                    return Ok(Value::Number(-1.0));
                }
            }
        }
        let separator = self.separator()?;
        let record = self
            .readers
            .get_mut(&name)
            .map(|reader| reader.record(&separator));
        let record = match record {
            Some(Ok(Some((record, end)))) => {
                self.globals[RT] = Cell::Value(Value::Text(end.into()));
                record
            }
            Some(Err(_)) => return Ok(Value::Number(-1.0)),
            _ => return Ok(Value::Number(0.0)),
        };
        match target {
            Some(target) => self.set(target, Value::Input(record))?,
            None => self.set_line(record),
        }
        Ok(Value::Number(1.0))
    }

    /// Writes to the standard output, or to where a redirection leads.
    fn write(&mut self, text: &[u8], redirect: Option<&Redirect>) -> Result<()> {
        let failed = |err: std::io::Error| Stop::Error(format!("write failed: {}", describe(&err)));
        let (name, kind) = match redirect {
            None => return self.output.write(text).map_err(stop_quietly),
            Some(Redirect::File(name)) => (name, streams::Target::File),
            Some(Redirect::Append(name)) => (name, streams::Target::Append),
            Some(Redirect::Pipe(name)) => (name, streams::Target::Command),
        };
        let name = self.evaluate(name)?;
        let name = self.text(&name).to_vec();
        if matches!(&*name, b"/dev/stdout" | b"-") {
            return self.output.write(text).map_err(stop_quietly);
        }
        if self.is_sandboxed {
            return error("redirection not allowed in sandbox mode");
        }
        if !self.writers.contains_key(&name) {
            if name.is_empty() {
                return error("expression for redirection has null string value");
            }
            self.flush()?;
            self.export();
            let writer = Writer::open(&name, &kind).map_err(|err| {
                let name = String::from_utf8_lossy(&name);
                Stop::Error(format!("cannot redirect to `{name}': {}", describe(&err)))
            })?;
            self.writers.insert(name.clone(), writer);
        }
        if let Some(writer) = self.writers.get_mut(&name) {
            let result = writer.write(text).and_then(|()| writer.end_print());
            if let Err(err) = result {
                if kind != streams::Target::Command {
                    return Err(failed(err));
                }
                let name = String::from_utf8_lossy(&name);
                let message = format!("print to \"{name}\" failed: {}", describe(&err));
                return Err(Stop::Error(message));
            }
        }
        Ok(())
    }

    fn print(&mut self, values: &[Expression], redirect: Option<&Redirect>) -> Result<()> {
        let mut text = Vec::new();
        if values.is_empty() {
            text.extend(&*self.whole_line());
        }
        for (index, value) in values.iter().enumerate() {
            let value = self.evaluate(value)?;
            if index > 0 {
                text.extend(&*self.global_text(OFS));
            }
            match &value {
                Value::Number(number) if *number != number.trunc() => {
                    text.extend(number_text(*number, &self.global_text(OFMT)));
                }
                _ => text.extend(&*value.bytes(b"%.6g")),
            }
        }
        match &self.globals[ORS] {
            Cell::Value(Value::Text(end) | Value::Input(end)) => text.extend(&**end),
            _ => text.extend(&*self.global_text(ORS)),
        }
        self.write(&text, redirect)
    }

    fn run_all(&mut self, statements: &[Statement]) -> Result<Flow> {
        for statement in statements {
            match self.run(statement)? {
                Flow::On => {}
                flow => return Ok(flow),
            }
        }
        Ok(Flow::On)
    }

    fn is_true(&mut self, condition: &Expression) -> Result<bool> {
        Ok(self.evaluate(condition)?.is_true())
    }

    fn run(&mut self, statement: &Statement) -> Result<Flow> {
        match statement {
            Statement::Expression(expression) => {
                self.evaluate(expression)?;
            }
            Statement::Print(values, redirect) => self.print(values, redirect.as_ref())?,
            Statement::Printf(arguments, redirect) => {
                let mut values = Vec::with_capacity(arguments.len());
                for argument in arguments {
                    values.push(self.evaluate(argument)?);
                }
                let text = self.format(&values)?;
                self.write(&text, redirect.as_ref())?;
            }
            Statement::If(condition, then, otherwise) => {
                if self.is_true(condition)? {
                    return self.run(then);
                }
                if let Some(otherwise) = otherwise {
                    return self.run(otherwise);
                }
            }
            Statement::While(condition, body) => {
                while self.is_true(condition)? {
                    match self.run(body)? {
                        Flow::Break => break,
                        flow @ Flow::Return(_) => return Ok(flow),
                        _ => {}
                    }
                }
            }
            Statement::Do(body, condition) => loop {
                match self.run(body)? {
                    Flow::Break => break,
                    flow @ Flow::Return(_) => return Ok(flow),
                    _ => {}
                }
                if !self.is_true(condition)? {
                    break;
                }
            },
            Statement::For(start, condition, step, body) => {
                if let Some(start) = start {
                    self.run(start)?;
                }
                loop {
                    if let Some(condition) = condition
                        && !self.is_true(condition)?
                    {
                        break;
                    }
                    match self.run(body)? {
                        Flow::Break => break,
                        flow @ Flow::Return(_) => return Ok(flow),
                        _ => {}
                    }
                    if let Some(step) = step {
                        self.run(step)?;
                    }
                }
            }
            Statement::ForIn(key, array, body) => {
                let array = self.array(array)?;
                let mut entries: Vec<_> = array.borrow().iter().cloned().collect();
                let how = match &self.globals[PROCINFO] {
                    Cell::Array(info) => info.borrow().get(b"sorted_in").map(|how| how.text(b"")),
                    Cell::Value(_) => None,
                };
                if let Some(how) = how {
                    self.order_by(&mut entries, &how)?;
                }
                for (text, _) in entries {
                    if !array.borrow().contains(&text) {
                        continue;
                    }
                    self.set_place(*key, Value::Input(text))?;
                    match self.run(body)? {
                        Flow::Break => break,
                        flow @ Flow::Return(_) => return Ok(flow),
                        _ => {}
                    }
                }
            }
            Statement::Switch(value, cases) => {
                let value = self.evaluate(value)?;
                let mut found = None;
                for (index, (case, _)) in cases.iter().enumerate() {
                    let is_match = match case {
                        None => false,
                        Some(pattern @ Expression::Regex(..)) => {
                            let text = self.text(&value);
                            self.pattern(pattern)?.is_match(&text)
                        }
                        Some(case) => {
                            let case = self.evaluate(case)?;
                            value.compare(&case, b"%.6g") == Some(Ordering::Equal)
                        }
                    };
                    if is_match {
                        found = Some(index);
                        break;
                    }
                }
                let default = || cases.iter().position(|(case, _)| case.is_none());
                if let Some(first) = found.or_else(default) {
                    for (_, statements) in &cases[first..] {
                        match self.run_all(statements)? {
                            Flow::On => {}
                            Flow::Break => break,
                            flow => return Ok(flow),
                        }
                    }
                }
            }
            Statement::Block(statements) => return self.run_all(statements),
            Statement::Next => return Err(Stop::Next),
            Statement::NextFile => return Err(Stop::NextFile),
            Statement::Exit(status) => {
                if let Some(status) = status {
                    self.status = self.evaluate(status)?.number() as i64 as u8;
                }
                return Err(Stop::Exit);
            }
            Statement::Return(value) => {
                let value = value
                    .as_ref()
                    .map(|value| self.evaluate(value))
                    .transpose()?;
                return Ok(Flow::Return(value.unwrap_or_default()));
            }
            Statement::Break => return Ok(Flow::Break),
            Statement::Continue => return Ok(Flow::Continue),
            Statement::Delete(place, index) => {
                let array = self.array(place)?;
                match index {
                    Some(index) => {
                        let key = self.key(index)?;
                        array.borrow_mut().remove(&key);
                    }
                    None => array.borrow_mut().clear(),
                }
            }
        }
        Ok(Flow::On)
    }

    fn is_selected(&mut self, index: usize, rule: &Rule) -> Result<bool> {
        match &rule.pattern {
            Pattern::Always => Ok(true),
            Pattern::When(condition) => self.is_true(condition),
            Pattern::Between(first, last) => {
                if !self.in_range[index] && !self.is_true(first)? {
                    return Ok(false);
                }
                self.in_range[index] = !self.is_true(last)?;
                Ok(true)
            }
        }
    }

    fn run_rules(&mut self, program: &Program) -> Result<()> {
        while let Some(record) = self.next_record()? {
            self.set_line(record);
            for (index, rule) in program.rules.iter().enumerate() {
                let mut run = || -> Result<()> {
                    if !self.is_selected(index, rule)? {
                        return Ok(());
                    }
                    match &rule.action {
                        Some(action) => self.run(action).map(drop),
                        None => self.print(&[], None),
                    }
                };
                match run() {
                    Ok(()) => {}
                    Err(Stop::Next) => break,
                    Err(Stop::NextFile) => {
                        self.close_input()?;
                        break;
                    }
                    Err(stop) => return Err(stop),
                }
            }
        }
        Ok(())
    }

    fn run_program(&mut self, program: &Program) -> Result<()> {
        let result = self.run_all(&program.begin).and_then(|_| {
            let needs_input = !program.rules.is_empty()
                || !program.end.is_empty()
                || !program.begin_file.is_empty()
                || !program.end_file.is_empty();
            if needs_input {
                self.run_rules(program)
            } else {
                Ok(())
            }
        });
        match result {
            Ok(()) | Err(Stop::Exit) => self.run_all(&program.end).map(drop),
            stop => stop,
        }
    }

    /// Runs everything, and gives the exit status.
    pub fn start(&mut self) -> u8 {
        let program = Rc::clone(&self.program);
        let result = self.run_program(&program);
        // Commands come first, because they may still have something to print.
        for (_, writer) in self.writers.drain() {
            writer.close();
        }
        let flushed = self.flush();
        for result in [result, flushed] {
            let message: Cow<'_, str> = match result {
                Err(Stop::Error(message)) => message.into(),
                Err(Stop::Next | Stop::NextFile) => "`next' used in BEGIN or END action".into(),
                _ => continue,
            };
            let number = |place| match &self.globals[place] {
                Cell::Value(value) => value.number(),
                Cell::Array(_) => 0.0,
            };
            let place = match number(FNR) > 0.0 {
                true => format!(
                    " (FILENAME={} FNR={})",
                    String::from_utf8_lossy(&self.global_text(FILENAME)),
                    number(FNR)
                ),
                false => String::new(),
            };
            eprintln!("awk: cmd. line:1:{place} fatal: {message}");
            self.status = 2;
        }
        for (_, reader) in self.readers.drain() {
            reader.close();
        }
        self.status
    }
}

/// The array that is an element of another one, which is added if there is none.
fn element_array(array: &RefCell<Array>, key: &[u8]) -> Result<Rc<RefCell<Array>>> {
    let mut array = array.borrow_mut();
    let element = array.element(key);
    match element {
        Value::Array(inside) => Ok(Rc::clone(inside)),
        Value::Empty => {
            let inside = Rc::default();
            *element = Value::Array(Rc::clone(&inside));
            Ok(inside)
        }
        _ => error("attempt to use a scalar value as array"),
    }
}

/// Ends like a program that knows nothing about closed pipes, or gives the message.
fn stop_quietly(err: std::io::Error) -> Stop {
    if err.kind() == std::io::ErrorKind::BrokenPipe {
        ristux_programs::end_with_reader();
        // SAFETY: These calls have no conditions.
        unsafe {
            libc::raise(libc::SIGPIPE);
        }
    }
    Stop::Error(format!("write failed: {}", describe(&err)))
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Empty => "unassigned",
        Value::Number(_) => "number",
        Value::Text(_) | Value::Grown(_) => "string",
        Value::Input(_) if value.is_number() => "strnum",
        Value::Input(_) => "string",
        Value::Array(_) => "array",
    }
}

/// Fields of fixed widths, such as `2 3:4 *`, where a number before `:` is skipped.
fn split_widths(line: &[u8], widths: &[u8]) -> Vec<Value> {
    let mut fields = Vec::new();
    let mut at = 0;
    let number = |text: &[u8]| String::from_utf8_lossy(text).parse::<usize>().unwrap_or(0);
    for width in widths
        .split(u8::is_ascii_whitespace)
        .filter(|width| !width.is_empty())
    {
        let (skipped, width) = match width.iter().position(|byte| *byte == b':') {
            Some(colon) => (number(&width[..colon]), &width[colon + 1..]),
            None => (0, width),
        };
        at += char_start(&line[at..], skipped);
        if at >= line.len() {
            break;
        }
        let len = match width {
            b"*" => line.len() - at,
            width => char_start(&line[at..], number(width)),
        };
        fields.push(Value::Input(line[at..at + len].into()));
        at += len;
    }
    fields
}

fn now() -> f64 {
    let time = SystemTime::now().duration_since(UNIX_EPOCH);
    time.map_or(0.0, |time| time.as_secs_f64())
}
