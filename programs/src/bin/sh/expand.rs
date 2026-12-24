//! Turns words into what a command gets: replaces variables and commands, splits, and finds
//! files.

use std::{io::Read, os::fd::FromRawFd, os::unix::ffi::OsStringExt, rc::Rc};

use ristux_programs::{glob, path, regex::char_len};

use crate::{
    state::{Extra, Key, Run, Setting, Shell, c_string, last_error, show},
    syntax::{Anchor, Index, List, Name, Operation, Parameter, Part, RedirectKind, Word},
    variables::{self, Value, Variable},
};

/// A piece of a word whose parts were replaced.
#[derive(Clone, Debug)]
pub enum Piece {
    /// Text that was written there. Characters such as `*` have a meaning.
    Plain(Vec<u8>),
    /// The same for text from variables, which is also split.
    Split(Vec<u8>),
    /// Text that means only itself.
    Quoted(Vec<u8>),
    /// Between the elements of `$@`, or of `$*` if the flag is set.
    Break(bool),
}

/// One argument, and the pattern that it is for file names.
#[derive(Default)]
struct Field {
    text: Vec<u8>,
    pattern: Vec<u8>,
    exists: bool,
}

impl Field {
    fn push(&mut self, byte: u8) {
        self.text.push(byte);
        self.pattern.push(byte);
        self.exists = true;
    }
}

/// The values of a parameter.
enum Values {
    One(Option<Vec<u8>>),
    /// All of an array, whether they are joined between quotes.
    All(Vec<Vec<u8>>, bool),
}

/// A part of a word where braces can stand.
#[derive(Clone)]
enum Token {
    Byte(u8),
    Other(Part),
}

/// The places of the bytes where the characters begin, and the end.
fn char_places(text: &[u8]) -> Vec<usize> {
    let mut places = Vec::with_capacity(text.len() + 1);
    let mut at = 0;
    while at < text.len() {
        places.push(at);
        at += char_len(text, at).max(1);
    }
    places.push(text.len());
    places
}

/// Numbers or letters such as those of `{1..5}` or `{a..e..2}`.
fn sequence(text: &[u8]) -> Option<Vec<Vec<u8>>> {
    let text = std::str::from_utf8(text).ok()?;
    let parts: Vec<&str> = text.split("..").collect();
    let (first, last, step) = match parts[..] {
        [first, last] => (first, last, 1),
        [first, last, step] => (first, last, step.parse::<i64>().ok()?),
        _ => return None,
    };
    let step = step.unsigned_abs().max(1);
    let steps = |first: i64, last: i64| {
        let count = first.abs_diff(last) / step + 1;
        (0..count).map(move |index| {
            let distance = (index * step) as i64;
            if first <= last {
                first + distance
            } else {
                first - distance
            }
        })
    };
    if let (Ok(first_number), Ok(last_number)) = (first.parse::<i64>(), last.parse::<i64>()) {
        if first_number.abs_diff(last_number) / step > 50_000_000 {
            return None;
        }
        let has_zeros = |text: &str| {
            let digits = text.trim_start_matches('-');
            digits.len() > 1 && digits.starts_with('0')
        };
        let width = match has_zeros(first) || has_zeros(last) {
            true => first.len().max(last.len()),
            false => 0,
        };
        let numbers = steps(first_number, last_number);
        return Some(
            numbers
                .map(|number| format!("{number:0width$}").into_bytes())
                .collect(),
        );
    }
    let ([first], [last]) = (first.as_bytes(), last.as_bytes()) else {
        return None;
    };
    if !first.is_ascii_alphabetic() || !last.is_ascii_alphabetic() {
        return None;
    }
    Some(
        steps(i64::from(*first), i64::from(*last))
            .map(|byte| vec![byte as u8])
            .collect(),
    )
}

/// All words that a word with braces stands for.
fn braces(tokens: &[Token]) -> Vec<Vec<Token>> {
    let is =
        |at: usize, byte: u8| matches!(tokens.get(at), Some(Token::Byte(other)) if *other == byte);
    for start in 0..tokens.len() {
        if !is(start, b'{') {
            continue;
        }
        let mut depth = 0;
        let mut commas = vec![start];
        let mut end = None;
        for at in start + 1..tokens.len() {
            if is(at, b'{') {
                depth += 1;
            } else if is(at, b'}') {
                if depth == 0 {
                    end = Some(at);
                    break;
                }
                depth -= 1;
            } else if is(at, b',') && depth == 0 {
                commas.push(at);
            }
        }
        let Some(end) = end else {
            continue;
        };
        let mut choices = Vec::new();
        if commas.len() > 1 {
            commas.push(end);
            for pair in commas.windows(2) {
                choices.extend(braces(&tokens[pair[0] + 1..pair[1]]));
            }
        } else {
            let bytes = tokens[start + 1..end].iter().map(|token| match token {
                Token::Byte(byte) => Some(*byte),
                Token::Other(_) => None,
            });
            let Some(values) = bytes
                .collect::<Option<Vec<u8>>>()
                .and_then(|text| sequence(&text))
            else {
                continue;
            };
            choices.extend(
                values
                    .into_iter()
                    .map(|value| value.into_iter().map(Token::Byte).collect()),
            );
        }
        let ends = braces(&tokens[end + 1..]);
        let mut all = Vec::with_capacity(choices.len() * ends.len());
        for choice in &choices {
            for end in &ends {
                all.push([&tokens[..start], choice, end].concat());
            }
        }
        return all;
    }
    vec![tokens.to_vec()]
}

fn expand_braces(word: &Word) -> Vec<Vec<Part>> {
    let mut tokens = Vec::new();
    for part in &word.parts {
        match part {
            Part::Text(text) => tokens.extend(text.iter().copied().map(Token::Byte)),
            part => tokens.push(Token::Other(part.clone())),
        }
    }
    let join = |tokens: Vec<Token>| {
        let mut parts = Vec::new();
        for token in tokens {
            match (token, parts.last_mut()) {
                (Token::Byte(byte), Some(Part::Text(text))) => text.push(byte),
                (Token::Byte(byte), _) => parts.push(Part::Text(vec![byte])),
                (Token::Other(part), _) => parts.push(part),
            }
        }
        parts
    };
    braces(&tokens).into_iter().map(join).collect()
}

impl Shell {
    /// All arguments that a word stands for.
    pub fn fields(&mut self, word: &Word) -> Run<Vec<Vec<u8>>> {
        let mut fields = Vec::new();
        self.add_fields(word, &mut fields)?;
        Ok(fields)
    }

    pub fn add_fields(&mut self, word: &Word, fields: &mut Vec<Vec<u8>>) -> Run<()> {
        // Most words are only text.
        if let [Part::Text(text)] = word.parts.as_slice()
            && !word.has_braces
            && !glob::is_pattern(text, true)
        {
            fields.push(text.clone());
            return Ok(());
        }
        if word.has_braces && self.is(Setting::BraceExpand) {
            for parts in expand_braces(word) {
                self.add_part_fields(&parts, fields)?;
            }
            return Ok(());
        }
        self.add_part_fields(&word.parts, fields)
    }

    fn add_part_fields(&mut self, parts: &[Part], fields: &mut Vec<Vec<u8>>) -> Run<()> {
        let mut pieces = Vec::new();
        self.pieces(parts, false, false, &mut pieces)?;
        for field in self.split(pieces) {
            if self.is(Setting::NoGlob)
                || !glob::is_pattern(&field.pattern, self.has(Extra::ExtGlob))
            {
                fields.push(field.text);
                continue;
            }
            let found = self.files(&field.pattern);
            if !found.is_empty() {
                fields.extend(found);
            } else if self.has(Extra::FailGlob) {
                return Err(self.fail(&format!("no match: {}", show(&field.text))));
            } else if !self.has(Extra::NullGlob) {
                fields.push(field.text);
            }
        }
        Ok(())
    }

    fn split(&self, pieces: Vec<Piece>) -> Vec<Field> {
        let separators = self.separators();
        let mut fields = Vec::new();
        let mut field = Field::default();
        // Whether a blank ended the last field, so that another separator belongs to it.
        let mut after_blank = false;
        for piece in pieces {
            match piece {
                Piece::Plain(text) => {
                    after_blank &= text.is_empty();
                    for byte in text {
                        field.push(byte);
                    }
                }
                Piece::Quoted(text) => {
                    after_blank = false;
                    field.pattern.extend(glob::escape(&text));
                    field.text.extend(text);
                    field.exists = true;
                }
                Piece::Break(_) => {
                    after_blank = false;
                    if field.exists {
                        fields.push(std::mem::take(&mut field));
                    }
                }
                Piece::Split(text) => {
                    for byte in text {
                        if !separators.contains(&byte) {
                            after_blank = false;
                            field.push(byte);
                        } else if matches!(byte, b' ' | b'\t' | b'\n') {
                            if field.exists {
                                fields.push(std::mem::take(&mut field));
                                after_blank = true;
                            }
                        } else if after_blank {
                            after_blank = false;
                        } else {
                            field.exists = true;
                            fields.push(std::mem::take(&mut field));
                        }
                    }
                }
            }
        }
        if field.exists {
            fields.push(field);
        }
        fields
    }

    fn join(&self, pieces: Vec<Piece>, quote: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        let mut text = Vec::new();
        for piece in pieces {
            match piece {
                Piece::Plain(part) | Piece::Split(part) => text.extend(part),
                Piece::Quoted(part) => text.extend(quote(&part)),
                Piece::Break(true) => text.extend(self.separators().first()),
                Piece::Break(false) => text.push(b' '),
            }
        }
        text
    }

    fn parts_text(&mut self, parts: &[Part]) -> Run<Vec<u8>> {
        if let [Part::Text(text) | Part::Quoted(text)] = parts {
            return Ok(text.clone());
        }
        let mut pieces = Vec::new();
        self.pieces(parts, false, false, &mut pieces)?;
        Ok(self.join(pieces, <[u8]>::to_vec))
    }

    /// The word as a single text, which is not split.
    pub fn text(&mut self, word: &Word) -> Run<Vec<u8>> {
        self.parts_text(&word.parts)
    }

    /// The word as a pattern, where quoted text means only itself.
    pub fn pattern(&mut self, word: &Word) -> Run<Vec<u8>> {
        let mut pieces = Vec::new();
        self.pieces(&word.parts, false, false, &mut pieces)?;
        Ok(self.join(pieces, glob::escape))
    }

    /// The word as a regular expression, where quoted text means only itself.
    pub fn regex(&mut self, word: &Word) -> Run<Vec<u8>> {
        let mut pieces = Vec::new();
        self.pieces(&word.parts, false, false, &mut pieces)?;
        Ok(self.join(pieces, |text| {
            let mut quoted = Vec::new();
            for byte in text {
                if b"\\.[]{}()*+?^$|".contains(byte) {
                    quoted.push(b'\\');
                }
                quoted.push(*byte);
            }
            quoted
        }))
    }

    /// Calculates an expression.
    pub fn number(&mut self, word: &Word) -> Run<i64> {
        let text = self.arithmetic_text(&word.parts)?;
        self.calculate(&text)
    }

    fn arithmetic_text(&mut self, parts: &[Part]) -> Run<Vec<u8>> {
        self.parts_text(parts)
    }

    /// Replaces the parts of a word. In a word of an operation, such as in `${x:-a b}`, also
    /// the text that is written there is split.
    fn pieces(
        &mut self,
        parts: &[Part],
        in_quotes: bool,
        in_operation: bool,
        pieces: &mut Vec<Piece>,
    ) -> Run<()> {
        for part in parts {
            // What was replaced means only itself in quotes.
            let value = |text| match in_quotes {
                true => Piece::Quoted(text),
                false => Piece::Split(text),
            };
            match part {
                Part::Text(text) if in_quotes => pieces.push(Piece::Quoted(text.clone())),
                Part::Text(text) if in_operation => pieces.push(Piece::Split(text.clone())),
                Part::Text(text) => pieces.push(Piece::Plain(text.clone())),
                Part::Quoted(text) => pieces.push(Piece::Quoted(text.clone())),
                Part::DoubleQuoted(parts) => {
                    let start = pieces.len();
                    self.pieces(parts, true, in_operation, pieces)?;
                    // `"$@"` is nothing without arguments, but `""` is an empty one.
                    let is_all = |part: &Part| matches!(part, Part::Parameter(parameter) if parameter.is_all());
                    if pieces.len() == start && !parts.iter().any(is_all) {
                        pieces.push(Piece::Quoted(Vec::new()));
                    }
                }
                Part::Parameter(parameter) => self.parameter(parameter, in_quotes, pieces)?,
                Part::Command(list) => {
                    let output = self.output_of(list)?;
                    pieces.push(value(output));
                }
                Part::Arithmetic(parts) => {
                    let text = self.arithmetic_text(parts)?;
                    let number = self.calculate(&text)?;
                    pieces.push(value(number.to_string().into_bytes()));
                }
                Part::Process(list, is_output) => {
                    let name = self.process_file(list, *is_output)?;
                    pieces.push(Piece::Quoted(name));
                }
                Part::Home(name) => match self.home(name) {
                    Some(home) => pieces.push(Piece::Quoted(home)),
                    None => pieces.push(Piece::Plain([b"~", name.as_slice()].concat())),
                },
            }
        }
        Ok(())
    }

    /// The directory that `~name` stands for.
    pub fn home(&mut self, name: &[u8]) -> Option<Vec<u8>> {
        let directory = |entry: *mut libc::passwd| {
            // SAFETY: The entry is valid until the next call, if there is one.
            unsafe {
                let entry = entry.as_ref()?;
                Some(std::ffi::CStr::from_ptr(entry.pw_dir).to_bytes().to_vec())
            }
        };
        match name {
            b"" => match self.variables.text("HOME") {
                Some(home) => Some(home.to_vec()),
                // SAFETY: This call has no conditions.
                None => directory(unsafe { libc::getpwuid(libc::getuid()) }),
            },
            b"+" => Some(self.directory.clone()),
            b"-" => self.variables.text("OLDPWD").map(<[u8]>::to_vec),
            _ => {
                let name = c_string(name);
                // SAFETY: The name is a valid string.
                directory(unsafe { libc::getpwnam(name.as_ptr()) })
            }
        }
    }

    /// Runs commands, and gives what they write.
    pub fn output_of(&mut self, list: &Rc<List>) -> Run<Vec<u8>> {
        // `$(<file)` needs no other process.
        if let [and_or] = list.as_slice()
            && and_or.rest.is_empty()
            && let [command] = and_or.first.commands.as_slice()
            && let crate::syntax::Kind::Simple(simple) = &command.kind
            && simple.arguments.is_empty()
            && simple.assignments.is_empty()
            && let [redirect] = command.redirects.as_slice()
            && let (None, RedirectKind::Read(name)) = (&redirect.file, &redirect.kind)
        {
            let name = self.text(name)?;
            return match std::fs::read(path(&name)) {
                Ok(text) => {
                    self.substituted = Some(0);
                    Ok(clean_output(text))
                }
                Err(err) => {
                    self.complain(&format!(
                        "{}: {}",
                        show(&name),
                        ristux_programs::describe(&err)
                    ));
                    self.substituted = Some(1);
                    Ok(Vec::new())
                }
            };
        }
        let (read, write) = self.pipe()?;
        let list = Rc::clone(list);
        let id = self.start(None, false, move |shell| {
            if !shell.has(Extra::InheritErrexit) {
                shell.set(Setting::ErrExit, false);
            }
            // SAFETY: The files were opened for this.
            unsafe {
                libc::dup2(write, 1);
                libc::close(write);
                libc::close(read);
            }
            shell.run_list(&list, true)
        })?;
        // SAFETY: The file belongs to this process, and nobody else closes it.
        let mut file = unsafe {
            libc::close(write);
            std::fs::File::from_raw_fd(read)
        };
        let mut output = Vec::new();
        let _ = file.read_to_end(&mut output);
        drop(file);
        let mut status = 0;
        // SAFETY: The address is valid for the result.
        while unsafe { libc::waitpid(id, &mut status, 0) } < 0 {
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
        let status = crate::jobs::exit_code(status);
        self.substituted = Some(status);
        self.status = status;
        Ok(clean_output(output))
    }

    /// Makes a pipe whose files are not in the way of numbers that scripts use.
    pub fn pipe(&mut self) -> Run<(i32, i32)> {
        let mut files = [0; 2];
        // SAFETY: The array has room for the result, and the files belong to this process.
        unsafe {
            if libc::pipe2(files.as_mut_ptr(), libc::O_CLOEXEC) < 0 {
                return Err(self.fail(&format!("cannot make pipe: {}", last_error())));
            }
            for file in &mut files {
                if *file < 10 {
                    let moved = libc::fcntl(*file, libc::F_DUPFD_CLOEXEC, 60);
                    if moved >= 0 {
                        libc::close(*file);
                        *file = moved;
                    }
                }
            }
        }
        Ok((files[0], files[1]))
    }

    /// Starts commands whose output, or input, is a file with this name.
    fn process_file(&mut self, list: &Rc<List>, is_output: bool) -> Run<Vec<u8>> {
        let (read, write) = self.pipe()?;
        let (own, other) = if is_output {
            (write, read)
        } else {
            (read, write)
        };
        let list = Rc::clone(list);
        let id = self.start(None, false, move |shell| {
            // SAFETY: The files were opened for this.
            unsafe {
                libc::dup2(other, if is_output { 0 } else { 1 });
                libc::close(own);
                libc::close(other);
            }
            shell.run_list(&list, true)
        })?;
        self.jobs.last = Some(id);
        // The command that gets the name has to inherit the file.
        // SAFETY: The files belong to this process.
        unsafe {
            libc::close(other);
            libc::fcntl(own, libc::F_SETFD, 0);
        }
        // Scripts see these names, which count down from 63 elsewhere.
        // SAFETY: Only a number without a file is taken.
        let own = unsafe {
            let is_free = |file: &i32| libc::fcntl(*file, libc::F_GETFD) < 0;
            match (10..64).rev().find(is_free) {
                Some(better) if libc::dup2(own, better) >= 0 => {
                    libc::close(own);
                    better
                }
                _ => own,
            }
        };
        self.substitutions.push(own);
        Ok(format!("/dev/fd/{own}").into_bytes())
    }

    fn special(&mut self, sign: u8) -> Option<Vec<u8>> {
        Some(match sign {
            b'#' => self.arguments.len().to_string().into_bytes(),
            b'?' => self.status.to_string().into_bytes(),
            b'-' => self.flags(),
            b'$' => self.process.to_string().into_bytes(),
            b'!' => return self.jobs.last.map(|id| id.to_string().into_bytes()),
            _ => return None,
        })
    }

    fn name_text(&self, name: &Name) -> String {
        match name {
            Name::Variable(name) => name.to_string(),
            Name::Position(number) => number.to_string(),
            Name::Special(sign) => char::from(*sign).to_string(),
        }
    }

    fn all_values(&mut self, name: &str) -> Vec<Vec<u8>> {
        match self.variable(name).map(|variable| &variable.value) {
            Some(Value::Text(text)) => vec![text.clone()],
            Some(Value::List(list)) => list.values().cloned().collect(),
            Some(Value::Map(map)) => map
                .sorted()
                .into_iter()
                .map(|(_, value)| value.clone())
                .collect(),
            Some(Value::Unset) | None => Vec::new(),
        }
    }

    /// The key that an index stands for.
    fn index_key(&mut self, name: &str, index: &Word) -> Run<Key> {
        let text = self.text(index)?;
        self.key(name, &text).map_err(|message| self.fail(&message))
    }

    /// The values of a parameter before its operation.
    fn values(&mut self, name: &Name, index: Option<&Index>) -> Run<Values> {
        Ok(match (name, index) {
            (Name::Special(sign @ (b'@' | b'*')), _) => {
                Values::All(self.arguments.clone(), *sign == b'*')
            }
            (Name::Special(sign), _) => Values::One(self.special(*sign)),
            (Name::Position(0), _) => Values::One(Some(self.name.clone())),
            (Name::Position(number), _) => Values::One(self.arguments.get(number - 1).cloned()),
            (Name::Variable(name), Some(Index::All)) => Values::All(self.all_values(name), false),
            (Name::Variable(name), Some(Index::Joined)) => Values::All(self.all_values(name), true),
            (Name::Variable(name), Some(Index::One(index))) => {
                let key = self.index_key(name, index)?;
                Values::One(self.element(name, &key))
            }
            (Name::Variable(name), None) => {
                let resolved = self.variables.resolve(name);
                if resolved.contains('[') {
                    // `declare -n` can also name an element.
                    return match self.target(resolved.as_bytes())? {
                        Some((name, Some(index))) if matches!(index.as_slice(), b"@" | b"*") => {
                            Ok(Values::All(self.all_values(&name), index == b"*"))
                        }
                        Some((name, Some(index))) => {
                            let key = self
                                .key(&name, &index)
                                .map_err(|message| self.fail(&message))?;
                            Ok(Values::One(self.element(&name, &key)))
                        }
                        _ => Ok(Values::One(None)),
                    };
                }
                Values::One(
                    self.variable(name)
                        .and_then(Variable::text)
                        .map(<[u8]>::to_vec),
                )
            }
        })
    }

    fn parameter(
        &mut self,
        parameter: &Parameter,
        in_quotes: bool,
        pieces: &mut Vec<Piece>,
    ) -> Run<()> {
        if parameter.is_indirect {
            let values = self.values(&parameter.name, parameter.index.as_ref())?;
            let name = match values {
                Values::One(value) => value,
                Values::All(values, _) => values.into_iter().next(),
            };
            let Some(name) = name.filter(|name| !name.is_empty()) else {
                let name = self.name_text(&parameter.name);
                if matches!(parameter.operation, Operation::Default(..)) {
                    let unset = Parameter {
                        is_indirect: false,
                        ..parameter.clone()
                    };
                    return self.parameter(&unset, in_quotes, pieces);
                }
                return Err(self.fail(&format!("{name}: invalid indirect expansion")));
            };
            // Whatever could stand in `${...}` can be the value.
            let word = crate::parse::Parser::new(Vec::new(), self.line)
                .arithmetic_word([b"${", name.as_slice(), b"}"].concat());
            let Some(Part::Parameter(target)) =
                word.ok().and_then(|word| word.parts.into_iter().next())
            else {
                return Err(self.fail(&format!("{}: invalid variable name", show(&name))));
            };
            let resolved = Parameter {
                operation: parameter.operation.clone(),
                ..*target
            };
            return self.parameter(&resolved, in_quotes, pieces);
        }
        match &parameter.operation {
            Operation::Bad(message) => return Err(self.fail(message)),
            Operation::Names(is_all) => {
                let prefix = self.name_text(&parameter.name);
                let names = self
                    .variables
                    .names()
                    .into_iter()
                    .filter(|name| name.starts_with(&prefix));
                let names = names.map(|name| name.as_bytes().to_vec()).collect();
                self.emit(Values::All(names, !is_all), in_quotes, pieces);
                return Ok(());
            }
            Operation::Keys(is_all) => {
                let name = self.name_text(&parameter.name);
                let keys = match self.variable(&name).map(|variable| &variable.value) {
                    Some(Value::Text(_)) => vec![b"0".to_vec()],
                    Some(Value::List(list)) => list
                        .keys()
                        .map(|key| key.to_string().into_bytes())
                        .collect(),
                    Some(Value::Map(map)) => map
                        .sorted()
                        .into_iter()
                        .map(|(key, _)| key.clone())
                        .collect(),
                    Some(Value::Unset) | None => Vec::new(),
                };
                self.emit(Values::All(keys, !is_all), in_quotes, pieces);
                return Ok(());
            }
            _ => {}
        }
        let values = self.values(&parameter.name, parameter.index.as_ref())?;
        if let Operation::Default(sign, checks_empty, word) = &parameter.operation {
            return self.default(
                parameter,
                values,
                *sign,
                *checks_empty,
                word,
                in_quotes,
                pieces,
            );
        }
        let is_unset = matches!(values, Values::One(None));
        if is_unset && self.is(Setting::NoUnset) {
            let name = self.name_text(&parameter.name);
            let name = match &parameter.index {
                Some(Index::One(index)) => format!("{name}[{}]", show(&index.source)),
                _ => name,
            };
            return Err(self.give_up(&format!("{name}: unbound variable")));
        }
        let values = match &parameter.operation {
            Operation::Length => {
                let len = match values {
                    Values::All(values, _) => values.len(),
                    Values::One(value) => char_places(&value.unwrap_or_default()).len() - 1,
                };
                Values::One(Some(len.to_string().into_bytes()))
            }
            Operation::Slice(offset, len) => self.slice(parameter, values, offset, len.as_ref())?,
            Operation::Transform(letter) => self.transform(parameter, values, *letter)?,
            Operation::Get => values,
            operation => {
                let mut change = self.change(operation)?;
                match values {
                    Values::One(value) => Values::One(value.map(&mut change)),
                    Values::All(values, is_joined) => {
                        Values::All(values.into_iter().map(change).collect(), is_joined)
                    }
                }
            }
        };
        self.emit(values, in_quotes, pieces);
        Ok(())
    }

    fn emit(&self, values: Values, in_quotes: bool, pieces: &mut Vec<Piece>) {
        match values {
            Values::One(value) if in_quotes => {
                pieces.push(Piece::Quoted(value.unwrap_or_default()))
            }
            Values::One(value) => pieces.extend(value.map(Piece::Split)),
            Values::All(values, true) if in_quotes => {
                let separator = self.separators().get(..1).unwrap_or_default();
                pieces.push(Piece::Quoted(values.join(separator)));
            }
            Values::All(values, is_joined) => {
                for (index, value) in values.into_iter().enumerate() {
                    if index > 0 {
                        pieces.push(Piece::Break(is_joined));
                    }
                    pieces.push(if in_quotes {
                        Piece::Quoted(value)
                    } else {
                        Piece::Split(value)
                    });
                }
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "these are the parts of one operation"
    )]
    fn default(
        &mut self,
        parameter: &Parameter,
        values: Values,
        sign: u8,
        checks_empty: bool,
        word: &Word,
        in_quotes: bool,
        pieces: &mut Vec<Piece>,
    ) -> Run<()> {
        let is_missing = match &values {
            Values::One(None) => true,
            Values::One(Some(value)) => checks_empty && value.is_empty(),
            Values::All(values, _) => {
                values.is_empty() || checks_empty && values.len() == 1 && values[0].is_empty()
            }
        };
        if sign == b'+' {
            return match is_missing {
                // `"${@+x}"` is nothing without arguments.
                true if in_quotes && !parameter.is_all() => {
                    pieces.push(Piece::Quoted(Vec::new()));
                    Ok(())
                }
                true => Ok(()),
                false => self.operand(word, in_quotes, pieces),
            };
        }
        if !is_missing {
            self.emit(values, in_quotes, pieces);
            return Ok(());
        }
        match sign {
            b'-' => self.operand(word, in_quotes, pieces),
            b'=' => {
                let Name::Variable(name) = &parameter.name else {
                    let name = self.name_text(&parameter.name);
                    return Err(self.fail(&format!("${name}: cannot assign in this way")));
                };
                let mut inside = Vec::new();
                self.pieces(&word.parts, in_quotes, false, &mut inside)?;
                let value = self.join(inside, <[u8]>::to_vec);
                let key = match &parameter.index {
                    Some(Index::One(index)) => Some(self.index_key(name, index)?),
                    _ => None,
                };
                let assigned = self.assign(name, key.as_ref(), value.clone(), false);
                assigned.map_err(|message| self.fail(&message))?;
                self.emit(Values::One(Some(value)), in_quotes, pieces);
                Ok(())
            }
            _ => {
                let text = self.text(word)?;
                let text = match text.is_empty() {
                    true if checks_empty => String::from("parameter null or not set"),
                    true => String::from("parameter not set"),
                    false => show(&text).into_owned(),
                };
                let name = self.name_text(&parameter.name);
                Err(self.give_up(&format!("{name}: {text}")))
            }
        }
    }

    /// The word behind a sign such as `:-`.
    fn operand(&mut self, word: &Word, in_quotes: bool, pieces: &mut Vec<Piece>) -> Run<()> {
        let start = pieces.len();
        self.pieces(&word.parts, in_quotes, true, pieces)?;
        if in_quotes && pieces.len() == start {
            pieces.push(Piece::Quoted(Vec::new()));
        }
        Ok(())
    }

    fn slice(
        &mut self,
        parameter: &Parameter,
        values: Values,
        offset: &Word,
        len: Option<&Word>,
    ) -> Run<Values> {
        let offset = self.number(offset)?;
        let len = len.map(|len| self.number(len)).transpose()?;
        // The first and the last place of `count` ones.
        let range = |count: i64, can_end_early: bool| {
            let start = if offset < 0 {
                count.saturating_add(offset)
            } else {
                offset
            };
            if start < 0 || start > count {
                return Ok(None);
            }
            let end = match len {
                None => count,
                Some(len) if len < 0 && can_end_early => count.saturating_add(len),
                Some(len) if len < 0 => return Err(len),
                Some(len) => start.saturating_add(len).min(count),
            };
            if end < start {
                return Err(len.unwrap_or(0));
            }
            Ok(Some((start as usize, end as usize)))
        };
        match values {
            Values::One(None) => Ok(Values::One(None)),
            Values::One(Some(value)) => {
                let places = char_places(&value);
                match range(places.len() as i64 - 1, true) {
                    Ok(Some((start, end))) => Ok(Values::One(Some(
                        value[places[start]..places[end]].to_vec(),
                    ))),
                    Ok(None) => Ok(Values::One(Some(Vec::new()))),
                    Err(len) => Err(self.fail(&format!("{len}: substring expression < 0"))),
                }
            }
            Values::All(mut values, is_joined) => {
                let list = match &parameter.name {
                    Name::Variable(name) => {
                        match self.variable(name).map(|variable| &variable.value) {
                            Some(Value::List(list)) => Some(list.clone()),
                            _ => None,
                        }
                    }
                    // The name of the shell is the one before the first.
                    _ => {
                        values.insert(0, self.name.clone());
                        None
                    }
                };
                // Arrays can have holes, and are cut by their keys.
                if let Some(list) = list {
                    let count = list.last_key_value().map_or(0, |(key, _)| key + 1);
                    let start = if offset < 0 {
                        count.saturating_add(offset)
                    } else {
                        offset
                    };
                    if start < 0 {
                        return Ok(Values::All(Vec::new(), is_joined));
                    }
                    let most = match len {
                        None => usize::MAX,
                        Some(len) => usize::try_from(len)
                            .map_err(|_| self.fail(&format!("{len}: substring expression < 0")))?,
                    };
                    let found = list
                        .range(start..)
                        .take(most)
                        .map(|(_, value)| value.clone());
                    return Ok(Values::All(found.collect(), is_joined));
                }
                match range(values.len() as i64, false) {
                    Ok(Some((start, end))) => {
                        Ok(Values::All(values[start..end].to_vec(), is_joined))
                    }
                    Ok(None) => Ok(Values::All(Vec::new(), is_joined)),
                    Err(len) => Err(self.fail(&format!("{len}: substring expression < 0"))),
                }
            }
        }
    }

    pub fn glob_options(&self, extended: bool) -> glob::Options {
        glob::Options {
            extended,
            ignore_case: self.has(Extra::NoCaseMatch),
            is_path: false,
        }
    }

    /// What an operation does to a single value.
    fn change(&mut self, operation: &Operation) -> Run<Box<dyn FnMut(Vec<u8>) -> Vec<u8>>> {
        let options = self.glob_options(self.has(Extra::ExtGlob));
        Ok(match operation {
            Operation::Remove(is_end, is_longest, pattern) => {
                let (is_end, is_longest) = (*is_end, *is_longest);
                let pattern = self.pattern(pattern)?;
                Box::new(move |value| remove(value, &pattern, is_end, is_longest, options))
            }
            Operation::Replace {
                pattern,
                new,
                all,
                anchor,
            } => {
                let (all, anchor) = (*all, *anchor);
                let pattern = self.pattern(pattern)?;
                let mut inside = Vec::new();
                if let Some(new) = new {
                    self.pieces(&new.parts, false, false, &mut inside)?;
                }
                // `&` stands for what was found, unless it is quoted.
                let keeps = !self.has(Extra::PatsubReplacement);
                let mut new = Vec::new();
                for piece in inside {
                    match piece {
                        Piece::Plain(text) | Piece::Split(text) => {
                            let mut bytes = text.into_iter();
                            while let Some(byte) = bytes.next() {
                                match byte {
                                    b'&' if !keeps => new.push(None),
                                    b'\\' if !keeps => match bytes.next() {
                                        Some(next @ (b'&' | b'\\')) => new.push(Some(next)),
                                        next => new.extend(
                                            [Some(b'\\')].into_iter().chain(next.map(Some)),
                                        ),
                                    },
                                    byte => new.push(Some(byte)),
                                }
                            }
                        }
                        Piece::Quoted(text) => new.extend(text.into_iter().map(Some)),
                        Piece::Break(_) => new.push(Some(b' ')),
                    }
                }
                Box::new(move |value| replace(&value, &pattern, &new, all, anchor, options))
            }
            Operation::Case(sign, all, pattern) => {
                let (sign, all) = (*sign, *all);
                let pattern = self.pattern(pattern)?;
                Box::new(move |value| change_case(&value, &pattern, sign, all, options))
            }
            _ => Box::new(|value| value),
        })
    }

    fn transform(&mut self, parameter: &Parameter, values: Values, letter: u8) -> Run<Values> {
        let name = self.name_text(&parameter.name);
        let letters = match &parameter.name {
            Name::Variable(name) => {
                let resolved = self.variables.resolve(name);
                self.variables
                    .get(&resolved)
                    .map(Variable::letters)
                    .unwrap_or_default()
            }
            _ => String::new(),
        };
        if letter == b'A' {
            let resolved = self.variables.resolve(&name);
            let Some(variable) = self.variable(&resolved).cloned() else {
                return Ok(Values::One(None));
            };
            let is_whole = parameter.index.is_some();
            let text = match &variable.value {
                Value::Text(text) if variable.letters().is_empty() => {
                    [name.as_bytes(), b"=", &variables::single_quote(text)].concat()
                }
                Value::Text(text) => {
                    let head = format!("declare -{} {name}=", variable.letters());
                    [head.as_bytes(), &variables::single_quote(text)].concat()
                }
                _ if is_whole => variables::declaration(&name, &variable)
                    .trim_ascii_end()
                    .to_vec(),
                _ => return Ok(Values::One(None)),
            };
            return Ok(Values::One(Some(text)));
        }
        if matches!(letter, b'K' | b'k') && matches!(values, Values::All(..)) {
            let entries: Vec<(Vec<u8>, Vec<u8>)> =
                match self.variable(&name).map(|variable| &variable.value) {
                    Some(Value::List(list)) => list
                        .iter()
                        .map(|(key, value)| (key.to_string().into_bytes(), value.clone()))
                        .collect(),
                    Some(Value::Map(map)) => map
                        .sorted()
                        .into_iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                    _ => Vec::new(),
                };
            if letter == b'k' {
                let all = entries
                    .into_iter()
                    .flat_map(|(key, value)| [key, value])
                    .collect();
                return Ok(Values::All(all, false));
            }
            let is_map = matches!(
                self.variables.get(&name).map(|old| &old.value),
                Some(Value::Map(_))
            );
            let pair = |(key, value): (Vec<u8>, Vec<u8>)| {
                [&key, &b" "[..], &variables::double_quote(&value)].concat()
            };
            let all: Vec<_> = entries.into_iter().map(pair).collect();
            let mut text = all.join(&b' ');
            if is_map {
                text.push(b' ');
            }
            return Ok(Values::One(Some(text)));
        }
        let change = |shell: &mut Self, value: Vec<u8>| -> Run<Vec<u8>> {
            Ok(match letter {
                b'Q' | b'K' | b'k' => {
                    let has_controls = value.iter().any(|byte| *byte < 32 || *byte == 127);
                    match has_controls {
                        true => variables::quote(&value),
                        false => variables::single_quote(&value),
                    }
                }
                b'E' => crate::parse::unescape(&value, false).0,
                b'P' => shell.prompt(&value)?,
                b'U' => show(&value).to_uppercase().into_bytes(),
                b'L' => show(&value).to_lowercase().into_bytes(),
                b'u' => change_case(&value, b"", b'^', false, glob::Options::default()),
                b'a' => letters.clone().into_bytes(),
                _ => {
                    return Err(shell.fail(&format!(
                        "${{{name}@{}}}: bad substitution",
                        char::from(letter)
                    )));
                }
            })
        };
        Ok(match values {
            Values::One(None) => Values::One(None),
            Values::One(Some(value)) => Values::One(Some(change(self, value)?)),
            Values::All(values, is_joined) => {
                let values = values.into_iter().map(|value| change(self, value));
                Values::All(values.collect::<Run<_>>()?, is_joined)
            }
        })
    }

    /// The files that a pattern stands for, in order.
    pub fn files(&self, pattern: &[u8]) -> Vec<Vec<u8>> {
        let mut found = Vec::new();
        let start = pattern.iter().take_while(|byte| **byte == b'/').count();
        self.add_files(vec![b'/'; start], &pattern[start..], &mut found);
        found.sort();
        if let Some(ignored) = self.variables.text("GLOBIGNORE") {
            let ignored: Vec<_> = ignored
                .split(|byte| *byte == b':')
                .filter(|part| !part.is_empty())
                .collect();
            let options = glob::Options {
                extended: self.has(Extra::ExtGlob),
                ignore_case: false,
                is_path: true,
            };
            found.retain(|name| {
                !ignored
                    .iter()
                    .any(|pattern| glob::matches(pattern, name, options))
            });
        }
        found
    }

    fn add_files(&self, before: Vec<u8>, pattern: &[u8], found: &mut Vec<Vec<u8>>) {
        let extended = self.has(Extra::ExtGlob);
        let end = pattern
            .iter()
            .position(|byte| *byte == b'/')
            .unwrap_or(pattern.len());
        let (part, rest) = pattern.split_at(end);
        let slashes = rest.iter().take_while(|byte| **byte == b'/').count();
        let is_last = slashes == rest.len();
        let after = &rest[slashes..];
        let exists = |name: &[u8]| std::fs::symlink_metadata(path(name)).is_ok();
        let is_directory =
            |name: &[u8]| std::fs::metadata(path(name)).is_ok_and(|meta| meta.is_dir());
        let go_on = |mut name: Vec<u8>, found: &mut Vec<Vec<u8>>| {
            if slashes > 0 && !is_directory(&name) {
                return;
            }
            name.extend(&rest[..slashes]);
            match is_last {
                true => found.push(name),
                false => self.add_files(name, after, found),
            }
        };
        if !glob::is_pattern(part, extended) {
            let name = [before.as_slice(), &glob::unescape(part)].concat();
            if part.is_empty() || exists(&name) {
                go_on(name, found);
            }
            return;
        }
        let directory = if before.is_empty() {
            b".".as_slice()
        } else {
            &before
        };
        if part == b"**" && self.has(Extra::GlobStar) {
            // Any number of directories, also none.
            match is_last && slashes == 0 {
                true if !before.is_empty() => found.push(before.clone()),
                true => {}
                false if is_last && !before.is_empty() => found.push(before.clone()),
                false if is_last => {}
                false => self.add_files(before.clone(), after, found),
            }
            self.add_all_below(&before, &rest[..slashes], is_last, after, found);
            return;
        }
        let options = glob::Options {
            extended,
            ignore_case: self.has(Extra::NoCaseGlob),
            is_path: false,
        };
        let Ok(entries) = std::fs::read_dir(path(directory)) else {
            return;
        };
        let shows_hidden =
            part.starts_with(b".") || part.starts_with(b"\\.") || self.has(Extra::DotGlob);
        for entry in entries.flatten() {
            let name = entry.file_name().into_vec();
            if (name.starts_with(b".") && !shows_hidden) || !glob::matches(part, &name, options) {
                continue;
            }
            go_on([before.as_slice(), &name].concat(), found);
        }
    }

    fn add_all_below(
        &self,
        before: &[u8],
        slashes: &[u8],
        is_last: bool,
        after: &[u8],
        found: &mut Vec<Vec<u8>>,
    ) {
        let directory = if before.is_empty() {
            b".".as_slice()
        } else {
            before
        };
        let Ok(entries) = std::fs::read_dir(path(directory)) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().into_vec();
            if name.starts_with(b".") && !self.has(Extra::DotGlob) {
                continue;
            }
            let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let mut full = [before, &name].concat();
            if !is_directory {
                if is_last && slashes.is_empty() {
                    found.push(full);
                }
                continue;
            }
            match is_last {
                true => found.push([full.as_slice(), slashes].concat()),
                false => self.add_files([full.as_slice(), slashes].concat(), after, found),
            }
            full.push(b'/');
            self.add_all_below(&full, slashes, is_last, after, found);
        }
    }

    /// Writes the prompt that a text such as `\u:\w\$ ` describes.
    pub fn prompt(&mut self, text: &[u8]) -> Run<Vec<u8>> {
        let mut result = Vec::new();
        let mut bytes = text.iter().copied().peekable();
        while let Some(byte) = bytes.next() {
            if byte != b'\\' {
                result.push(byte);
                continue;
            }
            let now = || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
            };
            let time = |format: &str| {
                let now = now().as_secs() as i64;
                ristux_programs::dates::format(
                    format.as_bytes(),
                    now,
                    &ristux_programs::dates::parts(now, false),
                )
            };
            let Some(letter) = bytes.next() else {
                result.push(b'\\');
                break;
            };
            match letter {
                b'u' => {
                    let user = self
                        .variables
                        .text("USER")
                        .or_else(|| self.variables.text("LOGNAME"));
                    result.extend(user.unwrap_or(b"?"));
                }
                b'h' | b'H' => {
                    let host = self.variables.text("HOSTNAME").unwrap_or_default();
                    let short = host.split(|byte| *byte == b'.').next().unwrap_or(host);
                    result.extend(if letter == b'h' { short } else { host });
                }
                b'w' | b'W' => {
                    let home = self.variables.text("HOME").unwrap_or_default();
                    let directory = shorten_home(&self.directory, home);
                    let last = directory
                        .iter()
                        .rposition(|byte| *byte == b'/')
                        .filter(|_| directory.len() > 1);
                    result.extend(match (letter, last) {
                        (b'W', Some(last)) => &directory[last + 1..],
                        _ => &directory,
                    });
                }
                b'$' => {
                    // SAFETY: This call has no conditions.
                    let is_root = unsafe { libc::geteuid() } == 0;
                    result.push(if is_root { b'#' } else { b'$' });
                }
                b'n' => result.push(b'\n'),
                b'r' => result.push(b'\r'),
                b'a' => result.push(7),
                b'e' => result.push(27),
                b'[' | b']' => {}
                b's' => result.extend(b"bash"),
                b'v' => result.extend(b"5.2"),
                b'V' => result.extend(b"5.2.0"),
                b'j' => result.extend(self.jobs.numbered().count().to_string().bytes()),
                b'!' | b'#' => result.extend((self.history.len() + 1).to_string().bytes()),
                b't' => result.extend(time("%H:%M:%S")),
                b'T' => result.extend(time("%I:%M:%S")),
                b'@' => result.extend(time("%I:%M %p")),
                b'A' => result.extend(time("%H:%M")),
                b'd' => result.extend(time("%a %b %d")),
                b'D' => {
                    let end = bytes
                        .by_ref()
                        .skip_while(|byte| *byte == b'{')
                        .take_while(|byte| *byte != b'}');
                    let format: Vec<u8> = end.collect();
                    let format = if format.is_empty() {
                        b"%X".to_vec()
                    } else {
                        format
                    };
                    result.extend(time(&show(&format)));
                }
                b'0'..=b'7' => {
                    let mut value = u32::from(letter - b'0');
                    for _ in 0..2 {
                        if let Some(digit) = bytes.next_if(|byte| (b'0'..=b'7').contains(byte)) {
                            value = value * 8 + u32::from(digit - b'0');
                        }
                    }
                    result.push(value as u8);
                }
                b'\\' => result.push(b'\\'),
                other => result.extend([b'\\', other]),
            }
        }
        if !self.has(Extra::PromptVars) || !result.iter().any(|byte| matches!(byte, b'$' | b'`')) {
            return Ok(result);
        }
        let status = self.status;
        let mut here = crate::parse::Parser::new(Vec::new(), self.line);
        let text = match here.quoted_word(result.clone()) {
            Ok(word) => self.text(&word)?,
            Err(_) => result,
        };
        self.status = status;
        Ok(text)
    }
}

/// Writes `~` for the home directory.
pub fn shorten_home(directory: &[u8], home: &[u8]) -> Vec<u8> {
    match directory.strip_prefix(home) {
        Some(rest) if home.len() > 1 && (rest.is_empty() || rest.starts_with(b"/")) => {
            [b"~", rest].concat()
        }
        _ => directory.to_vec(),
    }
}

/// Output of commands loses its last line ends, and zero bytes.
fn clean_output(mut text: Vec<u8>) -> Vec<u8> {
    text.retain(|byte| *byte != 0);
    let end = text
        .iter()
        .rposition(|byte| *byte != b'\n')
        .map_or(0, |last| last + 1);
    text.truncate(end);
    text
}

fn remove(
    value: Vec<u8>,
    pattern: &[u8],
    is_end: bool,
    is_longest: bool,
    options: glob::Options,
) -> Vec<u8> {
    if !glob::is_pattern(pattern, options.extended) && !options.ignore_case {
        let text = glob::unescape(pattern);
        return match is_end {
            true => value
                .strip_suffix(text.as_slice())
                .unwrap_or(&value)
                .to_vec(),
            false => value
                .strip_prefix(text.as_slice())
                .unwrap_or(&value)
                .to_vec(),
        };
    }
    let mut places = char_places(&value);
    // The shortest piece comes first.
    if is_end != is_longest {
        places.reverse();
    }
    for place in places {
        let (piece, rest) = match is_end {
            true => (&value[place..], &value[..place]),
            false => (&value[..place], &value[place..]),
        };
        if glob::matches(pattern, piece, options) {
            return rest.to_vec();
        }
    }
    value
}

fn replace(
    value: &[u8],
    pattern: &[u8],
    new: &[Option<u8>],
    all: bool,
    anchor: Anchor,
    options: glob::Options,
) -> Vec<u8> {
    let mut result = Vec::with_capacity(value.len());
    let write = |found: &[u8], result: &mut Vec<u8>| {
        for byte in new {
            match byte {
                Some(byte) => result.push(*byte),
                None => result.extend(found),
            }
        }
    };
    if pattern.is_empty() {
        // Only the places at the start and at the end can be found by nothing.
        match anchor {
            Anchor::Start => write(b"", &mut result),
            Anchor::End | Anchor::Anywhere => {}
        }
        result.extend(value);
        if anchor == Anchor::End {
            write(b"", &mut result);
        }
        return result;
    }
    if !glob::is_pattern(pattern, options.extended)
        && !options.ignore_case
        && anchor == Anchor::Anywhere
    {
        let text = glob::unescape(pattern);
        let mut rest = value;
        while let Some(at) = memchr::memmem::find(rest, &text) {
            result.extend(&rest[..at]);
            write(&text, &mut result);
            rest = &rest[at + text.len()..];
            if !all {
                break;
            }
        }
        result.extend(rest);
        return result;
    }
    let places = char_places(value);
    if anchor == Anchor::End {
        for place in &places {
            if glob::matches(pattern, &value[*place..], options) {
                result.extend(&value[..*place]);
                write(&value[*place..], &mut result);
                return result;
            }
        }
        return value.to_vec();
    }
    // Without a `*` or the like, all matches have the same length.
    let is_fixed = !pattern.contains(&b'*')
        && !options.extended
        && !pattern.contains(&b'\\')
        && !pattern.contains(&b'[');
    let fixed = is_fixed.then(|| char_places(pattern).len() - 1);
    let mut index = 0;
    while index + 1 < places.len() {
        let start = places[index];
        let ends: Box<dyn Iterator<Item = usize>> = match fixed {
            Some(len) if index + len < places.len() => Box::new(std::iter::once(index + len)),
            Some(_) => Box::new(std::iter::empty()),
            None => Box::new((index + 1..places.len()).rev()),
        };
        let mut found = None;
        for end in ends {
            if glob::matches(pattern, &value[start..places[end]], options) {
                found = Some(end);
                break;
            }
        }
        if let Some(end) = found {
            write(&value[start..places[end]], &mut result);
            index = end;
            if !all || anchor == Anchor::Start {
                result.extend(&value[places[index]..]);
                return result;
            }
            continue;
        }
        if anchor == Anchor::Start {
            return value.to_vec();
        }
        result.extend(&value[start..places[index + 1]]);
        index += 1;
    }
    result
}

fn change_case(
    value: &[u8],
    pattern: &[u8],
    sign: u8,
    all: bool,
    options: glob::Options,
) -> Vec<u8> {
    let mut result = Vec::with_capacity(value.len());
    for (index, pair) in char_places(value).windows(2).enumerate() {
        let char = &value[pair[0]..pair[1]];
        let is_wanted =
            (all || index == 0) && (pattern.is_empty() || glob::matches(pattern, char, options));
        match std::str::from_utf8(char) {
            Ok(text) if is_wanted => {
                let is_upper = sign == b'^' || sign == b'~' && text.chars().all(char::is_lowercase);
                let new = if is_upper {
                    text.to_uppercase()
                } else {
                    text.to_lowercase()
                };
                result.extend(new.bytes());
            }
            _ => result.extend(char),
        }
    }
    result
}

impl Parameter {
    /// Whether it stands for any number of arguments, also none.
    fn is_all(&self) -> bool {
        let is_all =
            matches!(self.name, Name::Special(b'@')) || matches!(self.index, Some(Index::All));
        is_all && !matches!(self.operation, Operation::Length)
            || matches!(
                self.operation,
                Operation::Keys(true) | Operation::Names(true)
            )
    }
}
