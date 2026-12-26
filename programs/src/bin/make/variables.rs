//! Variables, and what `$` stands for.

use std::{collections::HashMap, fmt::Write, path::Path, process::Command, rc::Rc};

use crate::{Error, Make, Origin, Place, fail, files, words};

#[derive(Clone, Debug, Default)]
pub struct Variable {
    pub value: String,
    /// `:=`: its value is final, and `$` in it means nothing.
    pub is_simple: bool,
    pub origin: Origin,
    pub is_exported: Option<bool>,
    /// Where it was set, for messages.
    pub place: Option<Rc<Place>>,
}

/// Variables that only count for a target, or in a function.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub variables: HashMap<String, Variable>,
    /// Names of those that what a target needs does not get.
    pub private: Vec<String>,
}

impl Scope {
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let variable = Variable {
            value: value.into(),
            is_simple: true,
            origin: Origin::Automatic,
            is_exported: None,
            place: None,
        };
        self.variables.insert(name.into(), variable);
    }
}

/// `=`, `:=`, and so on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operator {
    Recursive,
    Simple,
    /// `:::=`: expanded now, and protected against a second time.
    Immediate,
    Append,
    IfUndefined,
    Shell,
}

#[derive(Clone, Debug)]
pub struct Assignment {
    pub name: String,
    pub operator: Operator,
    pub value: String,
    pub is_override: bool,
    pub is_exported: Option<bool>,
    pub is_private: bool,
}

const FUNCTIONS: [&str; 39] = [
    "abspath",
    "addprefix",
    "addsuffix",
    "and",
    "basename",
    "call",
    "dir",
    "error",
    "eval",
    "file",
    "filter",
    "filter-out",
    "findstring",
    "firstword",
    "flavor",
    "foreach",
    "guile",
    "if",
    "info",
    "intcmp",
    "join",
    "lastword",
    "let",
    "notdir",
    "or",
    "origin",
    "patsubst",
    "realpath",
    "shell",
    "sort",
    "strip",
    "subst",
    "suffix",
    "value",
    "warning",
    "wildcard",
    "word",
    "wordlist",
    "words",
];

/// The place of the bracket that closes the one before `at`.
fn closing(text: &[u8], at: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 1;
    for (index, byte) in text.iter().enumerate().skip(at) {
        if *byte == open {
            depth += 1;
        } else if *byte == close {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
        }
    }
    None
}

/// The arguments of a function: commas in brackets do not count.
fn arguments(text: &str, most: usize) -> Vec<&str> {
    let bytes = text.as_bytes();
    let (mut depth, mut start) = (0, 0);
    let mut found = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'(' | b'{' => depth += 1,
            b')' | b'}' => depth -= 1,
            b',' if depth == 0 && found.len() + 1 < most => {
                found.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    found.push(&text[start..]);
    found
}

/// The part that `%` stands for.
pub fn stem<'a>(pattern: &str, word: &'a str) -> Option<&'a str> {
    let Some((before, after)) = split_pattern(pattern) else {
        return (unprotect(pattern) == word).then_some("");
    };
    let rest = word.strip_prefix(&*before)?.strip_suffix(&*after)?;
    Some(rest)
}

fn unprotect(text: &str) -> String {
    text.replace("\\%", "%")
}

/// What is before and behind the first `%` that is not protected.
fn split_pattern(pattern: &str) -> Option<(String, String)> {
    let mut from = 0;
    while let Some(at) = pattern[from..].find('%') {
        let at = from + at;
        let marks = pattern[..at].bytes().rev().take_while(|it| *it == b'\\');
        if marks.count() % 2 == 0 {
            return Some((unprotect(&pattern[..at]), pattern[at + 1..].to_string()));
        }
        from = at + 1;
    }
    None
}

pub fn is_pattern(text: &str) -> bool {
    split_pattern(text).is_some()
}

/// Puts a stem into the place of `%`.
pub fn with_stem(pattern: &str, stem: &str) -> String {
    match split_pattern(pattern) {
        Some((before, after)) => format!("{before}{stem}{after}"),
        None => unprotect(pattern),
    }
}

pub fn patsubst(from: &str, to: &str, text: &str) -> String {
    let all = words(text).map(|word| match stem(from, word) {
        Some(stem) if is_pattern(from) => with_stem(to, stem),
        Some(_) => to.to_string(),
        None => word.to_string(),
    });
    all.collect::<Vec<_>>().join(" ")
}

/// `dir/` of `dir/file`, or `./`.
pub fn directory(word: &str) -> &str {
    word.rfind('/').map_or("./", |at| &word[..=at])
}

pub fn file_name(word: &str) -> &str {
    word.rfind('/').map_or(word, |at| &word[at + 1..])
}

fn suffix(word: &str) -> &str {
    let start = word.rfind('/').map_or(0, |at| at + 1);
    word[start..]
        .rfind('.')
        .map_or("", |at| &word[start + at..])
}

fn each(text: &str, change: impl Fn(&str) -> String) -> String {
    let all = words(text).map(change).filter(|word| !word.is_empty());
    all.collect::<Vec<_>>().join(" ")
}

fn absolute(word: &str) -> String {
    let whole = if word.starts_with('/') {
        word.to_string()
    } else {
        let here = std::env::current_dir().unwrap_or_default();
        format!("{}/{word}", here.display())
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in whole.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

impl Make {
    pub fn find(&self, name: &str) -> Option<&Variable> {
        let mut scopes = self.scopes.iter().rev();
        let own = scopes.find_map(|scope| scope.variables.get(name));
        own.or_else(|| self.variables.get(name))
    }

    /// The value of a variable, with everything in it that `$` stands for.
    pub fn value(&mut self, name: &str) -> Result<String, Error> {
        let Some(variable) = self.find(name) else {
            return self.special(name);
        };
        if variable.is_simple {
            return Ok(variable.value.clone());
        }
        if self.expanding.iter().any(|it| it == name) {
            let text = format!("Recursive variable '{name}' references itself (eventually)");
            return Err(self.wrong(&text));
        }
        let text = variable.value.clone();
        self.expanding.push(name.into());
        let value = self.expand(&text);
        self.expanding.pop();
        value
    }

    fn special(&mut self, name: &str) -> Result<String, Error> {
        if name == ".VARIABLES" {
            let mut names: Vec<&str> = self.variables.keys().map(|it| &**it).collect();
            names.sort_unstable();
            return Ok(names.join(" "));
        }
        // `$(@D)` and the like: the directories or names of an automatic one.
        let mut parts = name.chars();
        if let (Some(sign), Some(part @ ('D' | 'F')), None) =
            (parts.next(), parts.next(), parts.next())
            && "@<^+?*%|".contains(sign)
        {
            let all = self.value(&sign.to_string())?;
            return Ok(each(&all, |word| match part {
                'F' => file_name(word).into(),
                _ => {
                    let directory = directory(word);
                    match directory.trim_end_matches('/') {
                        "" => "/".into(),
                        directory => directory.into(),
                    }
                }
            }));
        }
        if self.options.warns_undefined && !name.is_empty() {
            eprintln!("{}: warning: undefined variable '{name}'", self.place);
        }
        Ok(String::new())
    }

    pub fn expand(&mut self, text: &str) -> Result<String, Error> {
        let mut result = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            result.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            let Some(sign) = rest.chars().next() else {
                result.push('$');
                break;
            };
            match sign {
                '$' => {
                    result.push('$');
                    rest = &rest[1..];
                }
                '(' | '{' => {
                    let close = if sign == '(' { b')' } else { b'}' };
                    let Some(end) = closing(rest.as_bytes(), 1, sign as u8, close) else {
                        return Err(self.wrong("unterminated variable reference"));
                    };
                    let inner = &rest[1..end];
                    result.push_str(&self.reference(inner)?);
                    rest = &rest[end + 1..];
                }
                ' ' | '\t' | '\n' => {}
                sign => {
                    result.push_str(&self.value(sign.encode_utf8(&mut [0; 4]))?);
                    rest = &rest[sign.len_utf8()..];
                }
            }
        }
        result.push_str(rest);
        Ok(result)
    }

    fn reference(&mut self, inner: &str) -> Result<String, Error> {
        let trimmed = inner.trim_start();
        let end = trimmed.find(|it: char| it.is_whitespace() || it == ',');
        if let Some(end) = end
            && FUNCTIONS.contains(&&trimmed[..end])
            && !trimmed[end..].starts_with(',')
        {
            return self.function(&trimmed[..end], trimmed[end..].trim_start());
        }
        // `$(name:.c=.o)`; both sides can have variables, and so can the name.
        let bytes = inner.as_bytes();
        let mut depth = 0;
        let colon = bytes.iter().position(|byte| {
            match byte {
                b'(' | b'{' => depth += 1,
                b')' | b'}' => depth -= 1,
                _ => {}
            }
            *byte == b':' && depth == 0
        });
        if let Some(colon) = colon
            && let Some((from, to)) = split_equal(&inner[colon + 1..])
        {
            let name = self.expand(&inner[..colon])?;
            let (from, to) = (self.expand(from)?, self.expand(to)?);
            let value = self.value(&name)?;
            return Ok(if is_pattern(&from) {
                patsubst(&from, &to, &value)
            } else {
                each(&value, |word| match word.strip_suffix(&*from) {
                    Some(start) => format!("{start}{to}"),
                    None => word.into(),
                })
            });
        }
        let name = if inner.contains('$') {
            self.expand(inner)?
        } else {
            inner.into()
        };
        self.value(&name)
    }

    fn number(&self, text: &str, function: &str, which: &str) -> Result<usize, Error> {
        text.trim().parse().map_err(|_| {
            self.wrong(&format!(
                "non-numeric {which} argument to '{function}' function: '{text}'"
            ))
        })
    }

    fn function(&mut self, name: &str, text: &str) -> Result<String, Error> {
        // These decide themselves which arguments they look at.
        match name {
            "if" => {
                let all = arguments(text, 3);
                let is_so = !self.expand(all[0].trim())?.is_empty();
                let part = if is_so { all.get(1) } else { all.get(2) };
                return part.map_or(Ok(String::new()), |part| self.expand(part));
            }
            "or" | "and" => {
                let mut last = String::new();
                for part in arguments(text, usize::MAX) {
                    last = self.expand(part.trim())?;
                    if last.is_empty() != (name == "or") {
                        return Ok(last);
                    }
                }
                return Ok(last);
            }
            "foreach" => {
                let all = arguments(text, 3);
                let [name, list, body] = all[..] else {
                    return Err(self.too_few(name, all.len()));
                };
                let name = self.expand(name.trim())?;
                let list = self.expand(list)?;
                let mut parts = Vec::new();
                for word in words(&list) {
                    self.scopes.push(Scope::default());
                    if let Some(scope) = self.scopes.last_mut() {
                        scope.set(&name, word);
                    }
                    let part = self.expand(body);
                    self.scopes.pop();
                    parts.push(part?);
                }
                return Ok(parts.join(" "));
            }
            "let" => {
                let all = arguments(text, 3);
                let [names, list, body] = all[..] else {
                    return Err(self.too_few(name, all.len()));
                };
                let (names, list) = (self.expand(names)?, self.expand(list)?);
                let names: Vec<&str> = words(&names).collect();
                let mut rest = list.trim();
                let mut scope = Scope::default();
                for (index, name) in names.iter().enumerate() {
                    if index + 1 == names.len() {
                        scope.set(name, rest);
                    } else {
                        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                        scope.set(name, &rest[..end]);
                        rest = rest[end..].trim_start();
                    }
                }
                self.scopes.push(scope);
                let result = self.expand(body);
                self.scopes.pop();
                return result;
            }
            "call" => return self.call(text),
            "intcmp" => {
                let all = arguments(text, 5);
                if all.len() < 2 {
                    return Err(self.too_few(name, all.len()));
                }
                let (left, right) = (self.expand(all[0])?, self.expand(all[1])?);
                let number = |it: &str| it.trim().parse::<i128>();
                let (Ok(a), Ok(b)) = (number(&left), number(&right)) else {
                    let which = if number(&left).is_err() {
                        "first"
                    } else {
                        "second"
                    };
                    let text = format!("non-numeric {which} argument to 'intcmp' function");
                    return Err(self.wrong(&text));
                };
                if all.len() == 2 {
                    return Ok(if a == b { a.to_string() } else { String::new() });
                }
                let part = match a.cmp(&b) {
                    std::cmp::Ordering::Less => all.get(2),
                    std::cmp::Ordering::Equal => all.get(3),
                    std::cmp::Ordering::Greater => all.get(4).or(all.get(3)),
                };
                return part.map_or(Ok(String::new()), |part| self.expand(part));
            }
            _ => {}
        }
        let (least, most) = match name {
            "subst" | "patsubst" | "wordlist" => (3, 3),
            "filter" | "filter-out" | "findstring" | "word" | "join" | "addprefix"
            | "addsuffix" => (2, 2),
            "file" => (1, 2),
            _ => (1, 1),
        };
        let parts = arguments(text, most);
        if parts.len() < least {
            return Err(self.too_few(name, parts.len()));
        }
        let mut all = Vec::new();
        for part in &parts {
            all.push(self.expand(part)?);
        }
        let first = all[0].clone();
        let second = all.get(1).cloned().unwrap_or_default();
        Ok(match name {
            "subst" if first.is_empty() => all[2].clone() + &second,
            "subst" => all[2].replace(&first, &second),
            "patsubst" => patsubst(first.trim(), second.trim(), &all[2]),
            "strip" => words(&first).collect::<Vec<_>>().join(" "),
            "findstring" if second.contains(&first) => first,
            "findstring" => String::new(),
            "filter" | "filter-out" => {
                let patterns: Vec<&str> = words(&first).collect();
                let is_wanted = |word: &&str| {
                    let fits = patterns.iter().any(|it| stem(it, word).is_some());
                    fits == (name == "filter")
                };
                words(&second)
                    .filter(is_wanted)
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            "sort" => {
                let mut all: Vec<&str> = words(&first).collect();
                all.sort_unstable();
                all.dedup();
                all.join(" ")
            }
            "word" => {
                let number = self.number(&first, name, "first")?;
                if number == 0 {
                    let text = "first argument to 'word' function must be greater than 0";
                    return Err(self.wrong(text));
                }
                words(&second).nth(number - 1).unwrap_or_default().into()
            }
            "wordlist" => {
                let start = self.number(&first, name, "first")?;
                let end = self.number(&second, name, "second")?;
                if start == 0 {
                    let text = "invalid first argument to 'wordlist' function: '0'";
                    return Err(self.wrong(text));
                }
                let part = words(&all[2]).skip(start - 1);
                part.take((end + 1).saturating_sub(start))
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            "words" => words(&first).count().to_string(),
            "firstword" => words(&first).next().unwrap_or_default().into(),
            "lastword" => words(&first).last().unwrap_or_default().into(),
            "dir" => each(&first, |word| directory(word).into()),
            "notdir" => each(&first, |word| file_name(word).into()),
            "suffix" => each(&first, |word| suffix(word).into()),
            "basename" => each(&first, |word| {
                word[..word.len() - suffix(word).len()].into()
            }),
            "addprefix" => each(&second, |word| format!("{first}{word}")),
            "addsuffix" => each(&second, |word| format!("{word}{first}")),
            "join" => {
                let (mut left, mut right) = (words(&first), words(&second));
                let mut all = Vec::new();
                loop {
                    match (left.next(), right.next()) {
                        (None, None) => break,
                        (a, b) => {
                            all.push(format!(
                                "{}{}",
                                a.unwrap_or_default(),
                                b.unwrap_or_default()
                            ));
                        }
                    }
                }
                all.join(" ")
            }
            "wildcard" => {
                let found = words(&first).flat_map(files::find);
                found.collect::<Vec<_>>().join(" ")
            }
            "realpath" => each(&first, |word| {
                let path = Path::new(word).canonicalize();
                path.map(|it| it.to_string_lossy().into_owned())
                    .unwrap_or_default()
            }),
            "abspath" => each(&first, absolute),
            "error" => {
                return Err(self.wrong(&first));
            }
            "warning" => {
                eprintln!("{}: {first}", self.here());
                String::new()
            }
            "info" => {
                println!("{first}");
                String::new()
            }
            "origin" => {
                let variable = self.find(&first);
                let origin = variable.map_or("undefined", |it| it.origin.name());
                origin.into()
            }
            "flavor" => {
                let flavor = self.find(&first).map(|it| it.is_simple);
                let name = match flavor {
                    None => "undefined",
                    Some(true) => "simple",
                    Some(false) => "recursive",
                };
                name.into()
            }
            "value" => {
                let variable = self.find(&first);
                variable.map_or_else(String::new, |it| it.value.clone())
            }
            "eval" => {
                let place = self.place.clone();
                self.read_text(&first, place)?;
                String::new()
            }
            "shell" => self.shell(&first)?,
            "file" => self.file(first.trim(), parts.get(1).map(|_| second))?,
            _ => String::new(),
        })
    }

    fn too_few(&self, name: &str, count: usize) -> Error {
        self.wrong(&format!(
            "insufficient number of arguments ({count}) to function '{name}'"
        ))
    }

    fn call(&mut self, text: &str) -> Result<String, Error> {
        let mut all = Vec::new();
        for part in arguments(text, usize::MAX) {
            all.push(self.expand(part)?);
        }
        let name = all[0].trim().to_string();
        if FUNCTIONS.contains(&&*name) {
            // The arguments are final, so nothing in them counts again.
            let quoted: Vec<String> = all[1..].iter().map(|it| it.replace('$', "$$")).collect();
            return self.function(&name, &quoted.join(","));
        }
        let mut scope = Scope::default();
        // Those of an outer call must not be seen.
        for index in all.len()..10 {
            scope.set(&index.to_string(), "");
        }
        for (index, value) in all.iter().enumerate() {
            let value = if index == 0 { &name } else { value };
            scope.set(&index.to_string(), &**value);
        }
        let Some(variable) = self.find(&name) else {
            return Ok(String::new());
        };
        let (body, is_simple) = (variable.value.clone(), variable.is_simple);
        if is_simple {
            return Ok(body);
        }
        if self.scopes.len() > 2000 {
            return Err(self.wrong("too many calls inside of each other"));
        }
        self.scopes.push(scope);
        // It may call itself.
        let result = self.expand(&body);
        self.scopes.pop();
        result
    }

    /// The output of a command, with spaces instead of line ends.
    pub fn shell(&mut self, command: &str) -> Result<String, Error> {
        let shell = self.value("SHELL")?;
        let mut process = Command::new(&shell);
        // As it is here already: asking for all variables would run this again.
        process
            .arg("-c")
            .arg(command)
            .stderr(std::process::Stdio::inherit());
        let output = match process.output() {
            Ok(output) => output,
            Err(error) => {
                eprintln!("make: {shell}: {error}");
                self.set_plain(".SHELLSTATUS", "127");
                return Ok(String::new());
            }
        };
        let status = output.status.code().unwrap_or(128);
        self.set_plain(".SHELLSTATUS", &status.to_string());
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(text
            .trim_end_matches('\n')
            .replace("\r\n", " ")
            .replace('\n', " "))
    }

    fn file(&mut self, target: &str, text: Option<String>) -> Result<String, Error> {
        let (mode, name) = match target {
            it if it.starts_with(">>") => (">>", &it[2..]),
            it if it.starts_with('>') => (">", &it[1..]),
            it if it.starts_with('<') => ("<", &it[1..]),
            _ => return Err(self.wrong(&format!("file: invalid file operation: {target}"))),
        };
        let name = name.trim();
        if mode == "<" {
            let text = std::fs::read(name).unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            return Ok(text.strip_suffix('\n').unwrap_or(&text).into());
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true);
        options.append(mode == ">>").truncate(mode == ">");
        let mut text = text.unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        let result = options
            .open(name)
            .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()));
        match result {
            Ok(()) => Ok(String::new()),
            Err(error) => Err(self.wrong(&format!("open: {name}: {}", crate::reason(&error)))),
        }
    }

    pub fn set_plain(&mut self, name: &str, value: &str) {
        let variable = Variable {
            value: value.into(),
            is_simple: true,
            origin: Origin::Default,
            is_exported: None,
            place: None,
        };
        self.variables.insert(name.into(), variable);
    }

    /// Does what an assignment says, for everything or in the last scope.
    pub fn assign(&mut self, it: &Assignment, origin: Origin, is_local: bool) -> Result<(), Error> {
        let origin = if it.is_override {
            Origin::Override
        } else {
            origin
        };
        let old = if is_local {
            let own = self
                .scopes
                .last()
                .and_then(|it2| it2.variables.get(&it.name));
            own.cloned().or_else(|| self.find(&it.name).cloned())
        } else {
            self.variables.get(&it.name).cloned()
        };
        // What the user has said on the command line is stronger than the file.
        if let Some(old) = &old
            && old.origin.is_stronger(origin)
        {
            if it.is_exported.is_some() && !is_local {
                self.set_exported(&it.name, it.is_exported);
            }
            return Ok(());
        }
        let is_exported = it
            .is_exported
            .or(old.as_ref().and_then(|it| it.is_exported));
        let place = Some(Rc::new(self.place.clone()));
        let new = |value: String, is_simple| Variable {
            value,
            is_simple,
            origin,
            is_exported,
            place: place.clone(),
        };
        let variable = match it.operator {
            Operator::Recursive => new(it.value.clone(), false),
            Operator::Simple => new(self.expand(&it.value)?, true),
            Operator::Immediate => new(self.expand(&it.value)?.replace('$', "$$"), false),
            Operator::IfUndefined => {
                if old.is_some() {
                    return Ok(());
                }
                new(it.value.clone(), false)
            }
            Operator::Shell => {
                let command = self.expand(&it.value)?;
                new(self.shell(&command)?, false)
            }
            Operator::Append => match old {
                None => new(it.value.clone(), false),
                Some(mut old) => {
                    let more = if old.is_simple {
                        self.expand(&it.value)?
                    } else {
                        it.value.clone()
                    };
                    if !old.value.is_empty() && !more.is_empty() {
                        old.value.push(' ');
                    }
                    let _ = write!(old.value, "{more}");
                    new(old.value, old.is_simple)
                }
            },
        };
        if is_local {
            if let Some(scope) = self.scopes.last_mut() {
                scope.variables.insert(it.name.clone(), variable);
            }
        } else {
            self.variables.insert(it.name.clone(), variable);
        }
        Ok(())
    }

    pub fn set_exported(&mut self, name: &str, is_exported: Option<bool>) {
        let origin = Origin::File;
        let variable = self.variables.entry(name.into()).or_insert(Variable {
            origin,
            ..Variable::default()
        });
        variable.is_exported = is_exported;
    }

    pub fn wrong(&self, text: &str) -> Error {
        fail(format!("{}: *** {text}.  Stop.", self.here()))
    }

    /// The place for messages: that of the variable whose value is worked out, or the line.
    fn here(&self) -> Place {
        let variable = self.expanding.last().and_then(|name| self.find(name));
        let place = variable.and_then(|it| it.place.as_deref());
        place.unwrap_or(&self.place).clone()
    }
}

/// `from=to`, with an equal sign that is not in brackets.
fn split_equal(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0;
    let at = text.bytes().position(|byte| {
        match byte {
            b'(' | b'{' => depth += 1,
            b')' | b'}' => depth -= 1,
            _ => {}
        }
        byte == b'=' && depth == 0
    })?;
    Some((&text[..at], &text[at + 1..]))
}

/// Finds `NAME := value`. The name still has its variables.
pub fn assignment(line: &str) -> Option<(&str, Operator, &str)> {
    let bytes = line.as_bytes();
    let mut depth = 0;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'(' | b'{' => depth += 1,
            b')' | b'}' => depth -= 1,
            b'#' if depth == 0 => return None,
            b'=' if depth == 0 => {
                return Some((&line[..at], Operator::Recursive, &line[at + 1..]));
            }
            _ if depth > 0 => {}
            b':' => {
                let colons = bytes[at..].iter().take_while(|it| **it == b':').count();
                if bytes.get(at + colons) != Some(&b'=') {
                    return None;
                }
                let operator = match colons {
                    1 | 2 => Operator::Simple,
                    3 => Operator::Immediate,
                    _ => return None,
                };
                return Some((&line[..at], operator, &line[at + colons + 1..]));
            }
            sign @ (b'+' | b'?' | b'!') if bytes.get(at + 1) == Some(&b'=') => {
                let operator = match sign {
                    b'+' => Operator::Append,
                    b'?' => Operator::IfUndefined,
                    _ => Operator::Shell,
                };
                return Some((&line[..at], operator, &line[at + 2..]));
            }
            _ => {}
        }
        at += 1;
    }
    None
}

impl std::fmt::Display for Place {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            0 => formatter.write_str(&self.file),
            line => write!(formatter, "{}:{line}", self.file),
        }
    }
}
