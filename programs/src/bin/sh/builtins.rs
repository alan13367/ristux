//! The commands that are part of the shell.

use std::{io, rc::Rc, time::Duration};

use ristux_programs::{format::Spec, glob, path};

use crate::{
    control, declare, files,
    parse::{is_name, unescape},
    state::{EXTRAS, Extra, Flow, Run, SETTINGS, Setting, Shell, last_error, show, write_to},
    syntax::Assignment,
    test,
    usage::TEXTS,
    variables,
};

/// An argument of a command such as `declare`, which can be an assignment.
pub enum Item<'a> {
    Text(Vec<u8>),
    Assignment(&'a Assignment),
}

pub type Builtin = fn(&mut Shell, &[Vec<u8>], &[Item<'_>]) -> Run;

pub use test::{compare_files, compare_numbers};

pub const TABLE: &[(&str, Builtin)] = &[
    (".", control::source),
    (":", |_, _, _| Ok(0)),
    ("[", test::test),
    ("alias", alias),
    ("bg", control::bg),
    ("bind", |_, _, _| Ok(0)),
    ("break", control::break_),
    ("builtin", |_, _, _| Ok(0)),
    ("caller", control::caller),
    ("cd", files::cd),
    ("command", control::command),
    ("compgen", control::compgen),
    ("complete", |_, _, _| Ok(0)),
    ("compopt", |_, _, _| Ok(0)),
    ("continue", control::continue_),
    ("declare", declare::declare),
    ("dirs", files::dirs),
    ("disown", control::disown),
    ("echo", echo),
    ("enable", enable),
    ("eval", control::eval),
    ("exec", control::exec),
    ("exit", control::exit),
    ("export", declare::declare),
    ("false", |_, _, _| Ok(1)),
    ("fc", history),
    ("fg", control::fg),
    ("getopts", getopts),
    ("hash", control::hash),
    ("help", help),
    ("history", history),
    ("jobs", control::jobs),
    ("kill", control::kill),
    ("let", let_),
    ("local", declare::declare),
    ("logout", control::logout),
    ("mapfile", mapfile),
    ("popd", files::popd),
    ("printf", printf),
    ("pushd", files::pushd),
    ("pwd", files::pwd),
    ("read", read),
    ("readarray", mapfile),
    ("readonly", declare::declare),
    ("return", control::return_),
    ("set", set),
    ("shift", shift),
    ("shopt", shopt),
    ("source", control::source),
    ("suspend", control::suspend),
    ("test", test::test),
    ("times", control::times),
    ("trap", control::trap),
    ("true", |_, _, _| Ok(0)),
    ("type", control::type_),
    ("typeset", declare::declare),
    ("ulimit", files::ulimit),
    ("umask", files::umask),
    ("unalias", unalias),
    ("unset", declare::unset),
    ("wait", control::wait),
];

pub const KEYWORDS: &[&str] = &[
    "!", "[[", "]]", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while", "{", "}",
];

pub fn find(name: &[u8]) -> Option<Builtin> {
    let place = TABLE
        .binary_search_by(|entry| entry.0.as_bytes().cmp(name))
        .ok()?;
    Some(TABLE[place].1)
}

/// The options at the start of the arguments. Letters with `:` behind them have a value.
pub struct Options {
    pub found: Vec<(char, Vec<u8>)>,
    /// How many arguments they take, with the name of the command.
    pub len: usize,
}

impl Options {
    pub fn has(&self, letter: char) -> bool {
        self.found.iter().any(|(other, _)| *other == letter)
    }

    pub fn value(&self, letter: char) -> Option<&[u8]> {
        self.found
            .iter()
            .rev()
            .find(|(other, _)| *other == letter)
            .map(|(_, value)| value.as_slice())
    }
}

impl Shell {
    /// Writes an error of a command, and gives its status.
    pub fn error(&self, command: &[u8], message: &str) -> i32 {
        self.complain(&format!("{}: {message}", show(command)));
        1
    }

    /// Reads options. Wrong ones give an error, after which the status is 2.
    pub fn options(&self, words: &[Vec<u8>], known: &str) -> Run<Options> {
        let mut options = Options {
            found: Vec::new(),
            len: 1,
        };
        while let Some(word) = words.get(options.len) {
            if word.len() < 2 || word[0] != b'-' {
                break;
            }
            options.len += 1;
            if word == b"--" {
                break;
            }
            let mut rest = &word[1..];
            while let Some((letter, after)) = rest.split_first() {
                rest = after;
                let letter = char::from(*letter);
                let place = known.find(letter).filter(|_| letter != ':');
                let Some(place) = place else {
                    self.error(&words[0], &format!("-{letter}: invalid option"));
                    return Err(Flow::Discard(2));
                };
                let mut value = Vec::new();
                if known[place + 1..].starts_with(':') {
                    value = match rest.is_empty() {
                        false => std::mem::take(&mut rest).to_vec(),
                        true => {
                            let Some(next) = words.get(options.len) else {
                                self.error(
                                    &words[0],
                                    &format!("-{letter}: option requires an argument"),
                                );
                                return Err(Flow::Discard(2));
                            };
                            options.len += 1;
                            next.clone()
                        }
                    };
                }
                options.found.push((letter, value));
            }
        }
        Ok(options)
    }
}

fn echo(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let mut has_end = true;
    let mut has_escapes = shell.has(Extra::XpgEcho);
    let mut rest = &words[1..];
    while let [first, after @ ..] = rest {
        let is_option = first.len() > 1
            && first[0] == b'-'
            && first[1..].iter().all(|byte| b"neE".contains(byte));
        if !is_option {
            break;
        }
        for letter in &first[1..] {
            match letter {
                b'n' => has_end = false,
                b'e' => has_escapes = true,
                _ => has_escapes = false,
            }
        }
        rest = after;
    }
    let mut text = rest.join(&b' ');
    if has_escapes {
        let (changed, is_ended) = unescape(&text, true);
        text = changed;
        has_end &= !is_ended;
    }
    if has_end {
        text.push(b'\n');
    }
    Ok(shell.print(&text))
}

/// A number as `printf` reads it, and whether all of the text belongs to it.
fn whole_number(text: &[u8]) -> (i128, bool) {
    if let [b'\'' | b'"', rest @ ..] = text {
        let char = show(rest).chars().next();
        return (char.map_or(0, |char| char as i128), true);
    }
    let text = text.trim_ascii_start();
    let (is_negative, digits) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    let (base, digits) = match digits {
        [b'0', b'x' | b'X', rest @ ..] => (16, rest),
        [b'0', rest @ ..] if !rest.is_empty() => (8, rest),
        _ => (10, digits),
    };
    let len = digits
        .iter()
        .take_while(|byte| char::from(**byte).is_digit(base))
        .count();
    let value = digits[..len].iter().fold(0_i128, |value, byte| {
        let digit = char::from(*byte).to_digit(base).unwrap_or(0);
        value
            .saturating_mul(i128::from(base))
            .saturating_add(i128::from(digit))
    });
    let is_whole = len == digits.len() && (len > 0 || text.is_empty());
    (if is_negative { -value } else { value }, is_whole)
}

fn printf(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "v:")?;
    let Some(format) = words.get(options.len) else {
        write_to(2, b"printf: usage: printf [-v var] format [arguments]\n");
        return Ok(2);
    };
    let mut output = Vec::new();
    let mut arguments = words[options.len + 1..].iter();
    let mut status = 0;
    loop {
        let before = arguments.len();
        let is_ended = print_once(shell, format, &mut arguments, &mut output, &mut status);
        if is_ended || arguments.len() == 0 || arguments.len() == before {
            break;
        }
    }
    match options.value('v') {
        Some(name) if !is_name(name.split(|byte| *byte == b'[').next().unwrap_or(name)) => {
            shell.error(
                b"printf",
                &format!("`{}': not a valid identifier", show(name)),
            );
            return Ok(2);
        }
        Some(name) => shell.assign_target(name, output)?,
        None => status = status.max(shell.print(&output)),
    }
    Ok(status)
}

/// Widths count bytes here, unlike those of `awk`.
fn fill_bytes(spec: &Spec, text: &[u8]) -> Vec<u8> {
    let shown = spec.text(text);
    let own = String::from_utf8_lossy(&shown);
    let more = own
        .chars()
        .filter(|letter| !letter.is_ascii())
        .map(|letter| letter.len_utf8() - 1);
    let fewer: usize = more.sum();
    let width = spec.width.saturating_sub(fewer);
    Spec { width, ..*spec }.text(text)
}

/// Writes the arguments with the format once. Gives whether the output ends there.
fn print_once(
    shell: &mut Shell,
    format: &[u8],
    arguments: &mut std::slice::Iter<'_, Vec<u8>>,
    output: &mut Vec<u8>,
    status: &mut i32,
) -> bool {
    let mut at = 0;
    while let Some(byte) = format.get(at) {
        at += 1;
        if *byte == b'\\' {
            // The escape has at most ten bytes.
            let end = (at + 10).min(format.len());
            let len = escape_len(&format[at - 1..end]);
            output.extend(unescape(&format[at - 1..at - 1 + len], false).0);
            at += len - 1;
            continue;
        }
        if *byte != b'%' {
            output.push(*byte);
            continue;
        }
        let start = at - 1;
        let mut spec = Spec::default();
        // Digits have no groups in the usual locale.
        while format
            .get(at)
            .is_some_and(|flag| *flag == b'\'' || spec.set_flag(*flag))
        {
            at += 1;
        }
        let mut number = |shell: &mut Shell, at: &mut usize| -> Option<i128> {
            if format.get(*at) == Some(&b'*') {
                *at += 1;
                let text = arguments.next().map_or(&b""[..], Vec::as_slice);
                let (value, is_whole) = whole_number(text);
                if !is_whole {
                    *status = shell.error(b"printf", &format!("{}: invalid number", show(text)));
                }
                return Some(value);
            }
            let digits = format[*at..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            let value = show(&format[*at..*at + digits]).parse().ok();
            *at += digits;
            value
        };
        const MOST: i128 = 1 << 24;
        if let Some(width) = number(shell, &mut at) {
            spec.left |= width < 0;
            spec.width = width.abs().min(MOST) as usize;
        }
        if format.get(at) == Some(&b'.') {
            at += 1;
            let precision = number(shell, &mut at).unwrap_or(0);
            spec.precision = (precision >= 0).then_some(precision.min(MOST) as usize);
        }
        while format
            .get(at)
            .is_some_and(|letter| b"hlLqjzt".contains(letter))
            && format.get(at + 1).is_some_and(u8::is_ascii_alphabetic)
        {
            at += 1;
        }
        let Some(letter) = format.get(at) else {
            *status = shell.error(
                b"printf",
                &format!("`{}': missing format character", show(&format[start..])),
            );
            return true;
        };
        at += 1;
        if *letter == b'%' && at == start + 2 {
            output.push(b'%');
            continue;
        }
        let argument = match letter {
            b'(' => None,
            _ => arguments.next(),
        };
        let text = argument.map_or(&b""[..], Vec::as_slice);
        match letter {
            b's' => output.extend(fill_bytes(&spec, text)),
            // Without an argument it is the end of an empty text.
            b'c' => output.extend(spec.text(&text.first().copied().unwrap_or(0).to_ne_bytes())),
            b'b' => {
                let (text, is_ended) = unescape(&with_octal(text), true);
                output.extend(spec.text(&text));
                if is_ended {
                    return true;
                }
            }
            b'q' => output.extend(fill_bytes(&spec, &variables::quote(text))),
            b'Q' => {
                let len = spec
                    .precision
                    .map_or(text.len(), |most| most.min(text.len()));
                let whole = Spec {
                    precision: None,
                    ..spec
                };
                output.extend(fill_bytes(&whole, &variables::quote(&text[..len])));
            }
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' => {
                let (value, is_whole) = whole_number(text);
                if !is_whole {
                    *status = shell.error(b"printf", &format!("{}: invalid number", show(text)));
                }
                let most = if matches!(letter, b'd' | b'i') {
                    i64::MAX.into()
                } else {
                    u64::MAX.into()
                };
                if value > most || value < i64::MIN.into() {
                    shell.error(
                        b"printf",
                        &format!("warning: {}: Numerical result out of range", show(text)),
                    );
                }
                // As in C, negative numbers wrap around where only others can be shown.
                let value = match letter {
                    b'd' | b'i' => value.clamp(i64::MIN.into(), i64::MAX.into()),
                    _ if value < 0 => i128::from(value.max(i64::MIN.into()) as i64 as u64),
                    _ => value.min(u64::MAX.into()),
                };
                let letter = if *letter == b'i' { b'd' } else { *letter };
                output.extend(spec.integer(letter, value));
            }
            b'e' | b'E' | b'f' | b'F' | b'g' | b'G' | b'a' | b'A' => {
                let trimmed = show(text.trim_ascii()).into_owned();
                let value = match trimmed.parse::<f64>() {
                    Ok(value) => value,
                    Err(_) => {
                        let (value, is_whole) = whole_number(text);
                        if !is_whole {
                            *status = shell.error(b"printf", &format!("{trimmed}: invalid number"));
                        }
                        value as f64
                    }
                };
                output.extend(spec.float(*letter, value));
            }
            b'(' => {
                let end = format[at..]
                    .iter()
                    .position(|byte| *byte == b')')
                    .map(|end| at + end);
                let Some(end) = end.filter(|end| format.get(end + 1) == Some(&b'T')) else {
                    *status = shell.error(
                        b"printf",
                        &format!("`{}': invalid time format", show(&format[start..])),
                    );
                    return true;
                };
                let form = &format[at..end];
                let form = if form.is_empty() { b"%X" } else { form };
                at = end + 2;
                let now = || {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                    now.unwrap_or_default().as_secs() as i64
                };
                let time = match arguments.next().map(|text| whole_number(text).0) {
                    None | Some(-1) => now(),
                    Some(-2) => now(),
                    Some(time) => time.clamp(-1 << 40, 1 << 48) as i64,
                };
                let parts = shell.local_time(time);
                output.extend(spec.text(&ristux_programs::dates::format(form, time, &parts)));
            }
            _ => {
                let letter = char::from(*letter);
                *status = shell.error(b"printf", &format!("`{letter}': invalid format character"));
                return true;
            }
        }
    }
    false
}

/// `%b` also knows `\101`, where `echo` wants `\0101`.
fn with_octal(text: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(text.len());
    let mut bytes = text.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        result.push(byte);
        if byte != b'\\' {
            continue;
        }
        if let Some(b'1'..=b'7') = bytes.peek() {
            result.push(b'0');
        }
        result.extend(bytes.next());
    }
    result
}

/// How long the escape at the start of a text is.
fn escape_len(text: &[u8]) -> usize {
    let digits = |most: usize, base: u32| {
        let digits = text.get(2..).unwrap_or_default().iter().take(most);
        digits
            .take_while(|byte| char::from(**byte).is_digit(base))
            .count()
    };
    let len = match text.get(1) {
        None => 1,
        Some(b'0'..=b'7') => 2 + digits(2, 8),
        Some(b'x') => 2 + digits(2, 16),
        Some(b'u') => 2 + digits(4, 16),
        Some(b'U') => 2 + digits(8, 16),
        Some(b'c') => 3,
        Some(_) => 2,
    };
    len.min(text.len())
}

/// Reads from a file without taking more than wanted.
struct Reader {
    file: i32,
    /// Whether the place in the file can be set back.
    can_seek: bool,
    buffer: Vec<u8>,
    at: usize,
    end: Option<std::time::Instant>,
}

enum Input {
    Byte(u8),
    End,
    Late,
    /// A signal came.
    Interrupted,
}

impl Reader {
    fn new(file: i32, limit: Option<Duration>) -> Self {
        // SAFETY: This call has no conditions.
        let can_seek = unsafe { libc::lseek(file, 0, libc::SEEK_CUR) } >= 0;
        Self {
            file,
            can_seek,
            buffer: Vec::new(),
            at: 0,
            end: limit.map(|limit| std::time::Instant::now() + limit),
        }
    }

    fn next(&mut self) -> Input {
        if let Some(byte) = self.buffer.get(self.at) {
            self.at += 1;
            return Input::Byte(*byte);
        }
        if let Some(end) = self.end {
            let left = end.saturating_duration_since(std::time::Instant::now());
            let mut wanted = libc::pollfd {
                fd: self.file,
                events: libc::POLLIN,
                revents: 0,
            };
            let left = left.as_millis().min(i32::MAX as u128) as i32;
            // SAFETY: The structure is valid for the call.
            let count = unsafe { libc::poll(&mut wanted, 1, left) };
            if count <= 0 {
                return if count == 0 {
                    Input::Late
                } else {
                    Input::Interrupted
                };
            }
        }
        let mut buffer = [0_u8; 4096];
        let len = if self.can_seek { buffer.len() } else { 1 };
        // SAFETY: The address and the length belong to the buffer.
        let count = unsafe { libc::read(self.file, buffer.as_mut_ptr().cast(), len) };
        match count {
            0 => Input::End,
            count if count < 0 => match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => Input::Interrupted,
                _ => Input::End,
            },
            count => {
                self.buffer.clear();
                self.buffer.extend(&buffer[..count as usize]);
                self.at = 1;
                Input::Byte(self.buffer[0])
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let unused = self.buffer.len() - self.at;
        if self.can_seek && unused > 0 {
            // SAFETY: This call has no conditions.
            unsafe { libc::lseek(self.file, -(unused as libc::off_t), libc::SEEK_CUR) };
        }
    }
}

/// Reads one line, or nothing at the end.
pub fn read_line(file: i32) -> Option<Vec<u8>> {
    let mut reader = Reader::new(file, None);
    let mut line = Vec::new();
    loop {
        match reader.next() {
            Input::Byte(b'\n') => return Some(line),
            Input::Byte(byte) => line.push(byte),
            Input::Interrupted => {}
            Input::End | Input::Late => return (!line.is_empty()).then_some(line),
        }
    }
}

/// Changes how the terminal behaves while something is read.
struct Modes(i32, libc::termios);

impl Modes {
    fn set(file: i32, is_silent: bool, single: bool) -> Option<Self> {
        // SAFETY: The structures are valid for the calls.
        unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if !(is_silent || single) || libc::tcgetattr(file, &mut old) < 0 {
                return None;
            }
            let mut new = old;
            if is_silent {
                new.c_lflag &= !libc::ECHO;
            }
            if single {
                new.c_lflag &= !libc::ICANON;
                new.c_cc[libc::VMIN] = 1;
                new.c_cc[libc::VTIME] = 0;
            }
            libc::tcsetattr(file, libc::TCSADRAIN, &new);
            Some(Self(file, old))
        }
    }
}

impl Drop for Modes {
    fn drop(&mut self) {
        // SAFETY: The structure is valid for the call.
        unsafe { libc::tcsetattr(self.0, libc::TCSADRAIN, &self.1) };
    }
}

/// Splits a line for `read`, at most into `most` parts. The flags mark protected bytes.
fn split_line(line: &[(u8, bool)], separators: &[u8], most: usize) -> Vec<Vec<u8>> {
    let is_separator = |place: usize| {
        line.get(place)
            .is_some_and(|(byte, is_safe)| !is_safe && separators.contains(byte))
    };
    let is_blank =
        |place: usize| is_separator(place) && matches!(line[place].0, b' ' | b'\t' | b'\n');
    let text = |from: usize, to: usize| {
        line[from..to]
            .iter()
            .map(|(byte, _)| *byte)
            .collect::<Vec<u8>>()
    };
    let mut parts = Vec::new();
    let mut at = 0;
    while is_blank(at) {
        at += 1;
    }
    while at < line.len() {
        let start = at;
        while at < line.len() && !is_separator(at) {
            at += 1;
        }
        let end = at;
        while is_blank(at) {
            at += 1;
        }
        if is_separator(at) {
            at += 1;
            while is_blank(at) {
                at += 1;
            }
        }
        if parts.len() + 1 == most && at < line.len() {
            // The last one gets all that is left.
            let mut end = line.len();
            while end > start && is_blank(end - 1) {
                end -= 1;
            }
            parts.push(text(start, end));
            return parts;
        }
        parts.push(text(start, end));
    }
    parts
}

fn read(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "ra:d:n:N:p:st:u:ei:")?;
    let number = |letter| {
        options
            .value(letter)
            .map(|text| show(text).parse::<usize>())
    };
    let (count, exact) = match (number('n'), number('N')) {
        (_, Some(Ok(count))) => (Some(count), true),
        (Some(Ok(count)), None) => (Some(count), false),
        (None, None) => (None, false),
        _ => return Ok(shell.error(b"read", "invalid number")),
    };
    let limit = match options.value('t').map(|text| show(text).parse::<f64>()) {
        None => None,
        Some(Ok(seconds)) if (0.0..1e9).contains(&seconds) => {
            Some(Duration::from_secs_f64(seconds))
        }
        Some(_) => return Ok(shell.error(b"read", "invalid timeout specification")),
    };
    let file = match options.value('u').map(|text| show(text).parse::<i32>()) {
        None => 0,
        Some(Ok(file)) if file >= 0 => file,
        Some(_) => return Ok(shell.error(b"read", "invalid file descriptor specification")),
    };
    let end = match options.value('d') {
        None => b'\n',
        Some(text) => text.first().copied().unwrap_or(0),
    };
    let names = &words[options.len..];
    if let Some(name) = names.iter().find(|name| {
        !is_name(
            &name[..name
                .iter()
                .position(|byte| *byte == b'[')
                .unwrap_or(name.len())],
        )
    }) {
        return Ok(shell.error(
            b"read",
            &format!("`{}': not a valid identifier", show(name)),
        ));
    }
    // SAFETY: This call has no conditions.
    let is_terminal = unsafe { libc::isatty(file) } == 1;
    if let (true, Some(prompt)) = (is_terminal, options.value('p')) {
        write_to(2, prompt);
    }
    let modes = Modes::set(file, options.has('s'), count.is_some() || end != b'\n');
    let mut reader = Reader::new(file, limit);
    if limit == Some(Duration::ZERO) {
        let mut wanted = libc::pollfd {
            fd: file,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: The structure is valid for the call.
        return Ok(i32::from(unsafe { libc::poll(&mut wanted, 1, 0) } != 1));
    }
    let mut line: Vec<(u8, bool)> = Vec::new();
    let mut chars = 0;
    let mut status = 0;
    let mut is_escaped = false;
    while count.is_none_or(|count| chars < count) {
        let byte = match reader.next() {
            Input::Byte(byte) => byte,
            Input::End => {
                status = 1;
                break;
            }
            Input::Late => {
                status = 142;
                break;
            }
            Input::Interrupted => {
                shell.run_pending()?;
                continue;
            }
        };
        if is_escaped {
            is_escaped = false;
            if byte != b'\n' {
                line.push((byte, true));
                chars += 1;
            }
            continue;
        }
        if byte == end && !exact {
            break;
        }
        if byte == b'\\' && !options.has('r') {
            is_escaped = true;
            continue;
        }
        if byte == 0 {
            continue;
        }
        line.push((byte, false));
        // A character can have several bytes.
        let start = line
            .iter()
            .rposition(|(byte, _)| byte & 0xc0 != 0x80)
            .unwrap_or(0);
        let last: Vec<u8> = line[start..].iter().map(|(byte, _)| *byte).collect();
        chars += usize::from(std::str::from_utf8(&last).is_ok() || last.len() >= 4);
    }
    drop(reader);
    drop(modes);
    let separators = if exact {
        Vec::new()
    } else {
        shell.separators().to_vec()
    };
    let whole = |line: &[(u8, bool)]| line.iter().map(|(byte, _)| *byte).collect::<Vec<u8>>();
    if let Some(name) = options.value('a') {
        let parts = split_line(&line, &separators, usize::MAX);
        shell.set_list(&show(name), parts)?;
        return Ok(status);
    }
    if names.is_empty() {
        shell.set_text("REPLY", &whole(&line))?;
        return Ok(status);
    }
    let mut parts = match exact {
        true => vec![whole(&line)],
        false => split_line(&line, &separators, names.len()),
    }
    .into_iter();
    for name in names {
        shell.assign_target(name, parts.next().unwrap_or_default())?;
    }
    Ok(status)
}

fn mapfile(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "td:n:s:O:u:C:c:")?;
    let number = |letter: char, usual: usize| match options.value(letter) {
        None => Ok(usual),
        Some(text) => show(text).parse::<usize>().map_err(|_| {
            shell.error(&words[0], &format!("{}: invalid number", show(text)));
            Flow::Discard(1)
        }),
    };
    let most = number('n', 0)?;
    let skipped = number('s', 0)?;
    let first = number('O', 0)?;
    let file = number('u', 0)? as i32;
    let every = number('c', 5000)?.max(1);
    let end = match options.value('d') {
        None => b'\n',
        Some(text) => text.first().copied().unwrap_or(0),
    };
    let name = words
        .get(options.len)
        .map_or(&b"MAPFILE"[..], Vec::as_slice);
    if !is_name(name) {
        return Ok(shell.error(
            &words[0],
            &format!("`{}': not a valid identifier", show(name)),
        ));
    }
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut seen = 0;
    let mut reader = Reader::new(file, None);
    // Nobody else reads the rest, unless there is a limit.
    if most == 0 {
        reader.can_seek = true;
    }
    loop {
        if most > 0 && lines.len() == most {
            break;
        }
        let input = reader.next();
        let is_end = matches!(input, Input::End | Input::Late);
        match input {
            Input::Byte(byte) => {
                line.push(byte);
                if byte != end {
                    continue;
                }
                if options.has('t') {
                    line.pop();
                }
            }
            Input::Interrupted => {
                shell.run_pending()?;
                continue;
            }
            Input::End | Input::Late if line.is_empty() => break,
            Input::End | Input::Late => {}
        }
        seen += 1;
        if seen > skipped {
            lines.push(std::mem::take(&mut line));
        }
        line.clear();
        if is_end {
            break;
        }
    }
    drop(reader);
    let name = show(name).into_owned();
    if !options.has('O') {
        shell.set_list(&name, Vec::new())?;
    }
    for (index, line) in lines.into_iter().enumerate() {
        if let Some(command) = options.value('C')
            && (index + 1) % every == 0
        {
            let place = (first + index).to_string();
            let words = [
                command,
                b" ",
                place.as_bytes(),
                b" ",
                &variables::quote(&line),
            ];
            shell.run_text(&words.concat(), "mapfile")?;
        }
        let key = crate::state::Key::Number((first + index) as i64);
        shell
            .assign(&name, Some(&key), line, false)
            .map_err(|message| shell.fail(&message))?;
    }
    Ok(0)
}

fn alias(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let line = |name: &[u8], value: &[u8]| {
        [
            b"alias ",
            name,
            b"=",
            &variables::single_quote(value),
            b"\n",
        ]
        .concat()
    };
    let rest = match words.get(1) {
        Some(first) if first == b"-p" || first == b"--" => &words[2..],
        _ => &words[1..],
    };
    if rest.is_empty() {
        let mut all: Vec<_> = shell.aliases.iter().collect();
        all.sort();
        let text: Vec<_> = all
            .into_iter()
            .map(|(name, value)| line(name, value))
            .collect();
        return Ok(shell.print(&text.concat()));
    }
    let mut status = 0;
    for word in rest {
        match word
            .iter()
            .position(|byte| *byte == b'=')
            .filter(|at| *at > 0)
        {
            Some(at)
                if word[..at]
                    .iter()
                    .any(|byte| b" \t\n/$`'\"\\|&;()<>".contains(byte)) =>
            {
                let message = format!("`{}': invalid alias name", show(&word[..at]));
                status = shell.error(b"alias", &message);
            }
            Some(at) => {
                Rc::make_mut(&mut shell.aliases)
                    .insert(word[..at].to_vec(), word[at + 1..].to_vec());
            }
            None => match shell.aliases.get(word) {
                Some(value) => {
                    let text = line(word, value);
                    shell.print(&text);
                }
                None => status = shell.error(b"alias", &format!("{}: not found", show(word))),
            },
        }
    }
    Ok(status)
}

fn unalias(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "a")?;
    if options.has('a') {
        shell.aliases = Rc::default();
    }
    let mut status = 0;
    for name in &words[options.len..] {
        if Rc::make_mut(&mut shell.aliases).remove(name).is_none() {
            status = shell.error(b"unalias", &format!("{}: not found", show(name)));
        }
    }
    Ok(status)
}

fn let_(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    if words.len() < 2 {
        return Ok(shell.error(b"let", "expression expected"));
    }
    let mut value = 0;
    for word in &words[1..] {
        value = shell.calculate(word)?;
    }
    Ok(i32::from(value == 0))
}

fn shift(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let count = match words.get(1) {
        None => 1,
        Some(text) => match show(text).parse::<usize>() {
            Ok(count) => count,
            Err(_) => {
                return Ok(shell.error(
                    b"shift",
                    &format!("{}: numeric argument required", show(text)),
                ));
            }
        },
    };
    if count > shell.arguments.len() {
        return Ok(1);
    }
    shell.arguments.drain(..count);
    Ok(0)
}

fn getopts(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let [_, known, name, rest @ ..] = words else {
        shell.error(b"getopts", "usage: getopts optstring name [arg ...]");
        return Ok(2);
    };
    let arguments = if rest.is_empty() {
        shell.arguments.clone()
    } else {
        rest.to_vec()
    };
    let is_quiet = known.first() == Some(&b':');
    let shows_errors = !is_quiet && shell.variables.text("OPTERR") != Some(b"0");
    // Somebody may have set `OPTIND` in another way.
    let index = show(shell.variables.text("OPTIND").unwrap_or_default())
        .parse()
        .unwrap_or(1);
    let mut at = if index == shell.option_place.0 {
        shell.option_place.1
    } else {
        0
    };
    let mut index = index.max(1) as usize;
    let finish = |shell: &mut Shell,
                  index: usize,
                  at: usize,
                  letter: &[u8],
                  value: Option<&[u8]>,
                  status: i32| {
        match value {
            Some(value) => shell.set_text("OPTARG", value)?,
            None => shell.variables.remove("OPTARG"),
        }
        shell.set_text("OPTIND", index.to_string().as_bytes())?;
        shell.option_place = (index as i64, at);
        shell.set_text(&show(name), letter)?;
        Ok(status)
    };
    let argument = arguments.get(index - 1).map_or(&b""[..], Vec::as_slice);
    if at == 0 {
        if argument == b"--" {
            return finish(shell, index + 1, 0, b"?", None, 1);
        }
        if argument.len() < 2 || argument[0] != b'-' {
            return finish(shell, index, 0, b"?", None, 1);
        }
        at = 1;
    }
    let letter = argument.get(at).copied().unwrap_or(b'?');
    at += 1;
    let place = known
        .iter()
        .position(|other| *other == letter)
        .filter(|_| letter != b':');
    let is_end = at >= argument.len();
    let Some(place) = place else {
        if is_end {
            (index, at) = (index + 1, 0);
        }
        if shows_errors {
            let text = format!(
                "{}: illegal option -- {}\n",
                show(&shell.name),
                char::from(letter)
            );
            write_to(2, text.as_bytes());
        }
        let value = [letter];
        return finish(shell, index, at, b"?", is_quiet.then_some(&value), 0);
    };
    if known.get(place + 1) != Some(&b':') {
        if is_end {
            (index, at) = (index + 1, 0);
        }
        return finish(shell, index, at, &[letter], None, 0);
    }
    if !is_end {
        return finish(shell, index + 1, 0, &[letter], Some(&argument[at..]), 0);
    }
    match arguments.get(index) {
        Some(value) => finish(shell, index + 2, 0, &[letter], Some(value), 0),
        None if is_quiet => finish(shell, index + 1, 0, b":", Some(&[letter]), 0),
        None => {
            if shows_errors {
                let text = format!(
                    "{}: option requires an argument -- {}\n",
                    show(&shell.name),
                    char::from(letter)
                );
                write_to(2, text.as_bytes());
            }
            finish(shell, index + 1, 0, b"?", None, 0)
        }
    }
}

fn set(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    if words.len() == 1 {
        let mut text = Vec::new();
        shell.refresh_all();
        for name in shell.variables.names() {
            let Some(variable) = shell.variables.exact(&name) else {
                continue;
            };
            let value = match &variable.value {
                variables::Value::Unset => continue,
                variables::Value::Text(value) => {
                    let is_plain = |byte: &u8| {
                        byte.is_ascii_alphanumeric() || b"%+-./:=@_,".contains(byte) || *byte >= 128
                    };
                    match value.iter().all(is_plain) {
                        true => value.clone(),
                        false if value.iter().any(|byte| *byte < 32) => variables::quote(value),
                        false => variables::single_quote(value),
                    }
                }
                value => variables::value_text(value),
            };
            text.extend([name.as_bytes(), b"=", &value, b"\n"].concat());
        }
        let mut names: Vec<_> = shell.functions.keys().cloned().collect();
        names.sort();
        for name in names {
            text.extend(crate::print::function(&name, &shell.functions[&name].0).bytes());
        }
        return Ok(shell.print(&text));
    }
    let mut at = 1;
    while let Some(word) = words.get(at) {
        let on = match word.first() {
            Some(b'-') => true,
            Some(b'+') if word.len() > 1 => false,
            _ => break,
        };
        at += 1;
        if word == b"--" {
            shell.arguments = words[at..].to_vec();
            return Ok(0);
        }
        if word == b"-" {
            shell.set(Setting::XTrace, false);
            shell.set(Setting::Verbose, false);
            if at < words.len() {
                shell.arguments = words[at..].to_vec();
            }
            return Ok(0);
        }
        for letter in &word[1..] {
            if *letter == b'o' {
                let Some(name) = words.get(at) else {
                    print_settings(shell, on);
                    continue;
                };
                at += 1;
                match SETTINGS.iter().find(|entry| entry.1.as_bytes() == name) {
                    Some((setting, ..)) => shell.set(*setting, on),
                    None => {
                        shell.error(b"set", &format!("{}: invalid option name", show(name)));
                        return Ok(2);
                    }
                }
                continue;
            }
            match SETTINGS
                .iter()
                .find(|entry| entry.2 == *letter && entry.2 != b' ')
            {
                Some((setting, ..)) => shell.set(*setting, on),
                None => {
                    shell.error(
                        b"set",
                        &format!(
                            "{}{}: invalid option",
                            char::from(word[0]),
                            char::from(*letter)
                        ),
                    );
                    return Ok(2);
                }
            }
        }
    }
    if at < words.len() {
        shell.arguments = words[at..].to_vec();
    }
    Ok(0)
}

fn print_settings(shell: &Shell, as_table: bool) {
    let mut text = String::new();
    for (setting, name, _) in SETTINGS {
        let on = shell.is(*setting);
        text += &match as_table {
            true => format!("{name:<15}\t{}\n", if on { "on" } else { "off" }),
            false => format!("set {}o {name}\n", if on { '-' } else { '+' }),
        };
    }
    shell.print(text.as_bytes());
}

fn shopt(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "supqo")?;
    let names = &words[options.len..];
    let change = match (options.has('s'), options.has('u')) {
        (true, true) => {
            return Ok(shell.error(
                b"shopt",
                "cannot set and unset shell options simultaneously",
            ));
        }
        (true, false) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
    };
    let line = |name: &str, on: bool| match (options.has('p'), options.has('o')) {
        (true, true) => format!("set {}o {name}\n", if on { '-' } else { '+' }),
        (true, false) => format!("shopt -{} {name}\n", if on { 's' } else { 'u' }),
        _ => format!("{name:<15}\t{}\n", if on { "on" } else { "off" }),
    };
    let mut text = String::new();
    if names.is_empty() {
        let extras = EXTRAS.iter().map(|entry| (entry.1, shell.has(entry.0)));
        let settings = SETTINGS.iter().map(|entry| (entry.1, shell.is(entry.0)));
        let all: Vec<_> = if options.has('o') {
            settings.collect()
        } else {
            extras.collect()
        };
        for (name, on) in all {
            if change.is_none_or(|wanted| wanted == on) {
                text += &line(name, on);
            }
        }
        return Ok(if options.has('q') {
            0
        } else {
            shell.print(text.as_bytes())
        });
    }
    let mut status = 0;
    for name in names {
        let name = show(name);
        let setting = SETTINGS
            .iter()
            .find(|entry| options.has('o') && entry.1 == name);
        let extra = EXTRAS
            .iter()
            .find(|entry| !options.has('o') && entry.1 == name);
        let on = match (setting, extra) {
            (Some((setting, ..)), _) => shell.is(*setting),
            (_, Some((extra, ..))) => shell.has(*extra),
            _ => {
                status = shell.error(b"shopt", &format!("{name}: invalid shell option name"));
                continue;
            }
        };
        match change {
            Some(on) => {
                if let Some((setting, ..)) = setting {
                    shell.set(*setting, on);
                } else if let Some((extra, ..)) = extra {
                    shell.set_extra(*extra, on);
                }
            }
            None => {
                status |= i32::from(!on);
                text += &line(&name, on);
            }
        }
    }
    if !options.has('q') {
        shell.print(text.as_bytes());
    }
    Ok(status)
}

fn enable(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    if let Some(name) = words[1..]
        .iter()
        .find(|word| !word.starts_with(b"-") && find(word).is_none())
    {
        return Ok(shell.error(b"enable", &format!("{}: not a shell builtin", show(name))));
    }
    if words.len() > 1 && words[1] != b"-a" && words[1] != b"-p" {
        return Ok(match words[1].starts_with(b"-") {
            true => shell.error(b"enable", "commands of the shell cannot be turned off"),
            false => 0,
        });
    }
    let text: String = TABLE
        .iter()
        .map(|entry| format!("enable {}\n", entry.0))
        .collect();
    Ok(shell.print(text.as_bytes()))
}

fn help(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "dms")?;
    let names = &words[options.len..];
    if !names.is_empty() {
        let mut status = 1;
        for name in names {
            let is_it = |text: &&(&str, &str, &str)| text.0.as_bytes() == name;
            if let Some((name, args, text)) = TEXTS.iter().find(is_it) {
                let usage = format!("{name} {args}");
                let text = format!("{name}: {}\n    {text}\n", usage.trim_end());
                status = shell.print(text.as_bytes());
            }
        }
        if status != 0 {
            let name = show(&names[names.len() - 1]);
            let hint =
                format!("no help topics match `{name}'.  Try `help help' or `man -k {name}'.");
            shell.error(b"help", &hint);
        }
        return Ok(status);
    }
    let mut text = String::from("These commands are part of the shell:\n");
    for names in TABLE.chunks(8) {
        let names: Vec<_> = names
            .iter()
            .map(|entry| format!("{:<9}", entry.0))
            .collect();
        text += &format!("  {}\n", names.join(" ").trim_end());
    }
    Ok(shell.print(text.as_bytes()))
}

fn history(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "cawrnlps")?;
    if options.has('c') {
        shell.history.clear();
        return Ok(0);
    }
    if options.has('a') || options.has('w') {
        crate::edit::save_history(shell);
        return Ok(0);
    }
    if options.has('r') || options.has('n') || options.has('s') || options.has('p') {
        return Ok(0);
    }
    let count = words
        .get(options.len)
        .and_then(|text| show(text).parse::<usize>().ok());
    let count = count.unwrap_or(if words[0] == b"fc" { 16 } else { usize::MAX });
    let start = shell.history.len().saturating_sub(count);
    let mut text = Vec::new();
    for (index, line) in shell.history.iter().enumerate().skip(start) {
        text.extend(format!("{:5}  ", index + 1).bytes());
        text.extend(line);
        text.push(b'\n');
    }
    Ok(shell.print(&text))
}

/// Names that begin with a text, for `compgen` and the Tab key.
pub fn names_with(shell: &Shell, start: &[u8]) -> Vec<Vec<u8>> {
    let builtins = TABLE
        .iter()
        .map(|entry| entry.0)
        .chain(KEYWORDS.iter().copied());
    let mut names: Vec<Vec<u8>> = builtins.map(|name| name.as_bytes().to_vec()).collect();
    names.extend(shell.functions.keys().map(|name| name.as_bytes().to_vec()));
    names.extend(shell.aliases.keys().cloned());
    let search = shell.variables.text("PATH").unwrap_or_default();
    for directory in search.split(|byte| *byte == b':') {
        let pattern = [
            &glob::escape(directory),
            &b"/"[..],
            &glob::escape(start),
            b"*",
        ]
        .concat();
        for file in shell.files(&pattern) {
            use std::os::unix::fs::PermissionsExt;
            let is_program = std::fs::metadata(path(&file))
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
            if is_program {
                let name = file.rsplit(|byte| *byte == b'/').next().unwrap_or_default();
                names.push(name.to_vec());
            }
        }
    }
    names.retain(|name| name.starts_with(start));
    names.sort();
    names.dedup();
    names
}

/// The error of the last call of the system, for a command.
pub fn failed(shell: &Shell, command: &[u8], what: &[u8]) -> i32 {
    let message = last_error();
    shell.error(command, &format!("{}: {message}", show(what)))
}
