//! Reads the lines that somebody types.

use std::{
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
};

use ristux_programs::{glob, path};

use crate::{
    builtins,
    parse::{is_name, name_len},
    state::{Shell, show, write_to},
};

const USUAL_HISTORY: usize = 1000;

enum Key {
    /// The terminal has another size.
    Resized,
    Byte(u8),
    Backspace,
    Clear,
    Delete,
    DeleteToEnd,
    DeleteToStart,
    DeleteWord,
    DeleteNextWord,
    Down,
    End,
    Enter,
    Home,
    Interrupt,
    Left,
    NextWord,
    Paste,
    PreviousWord,
    Right,
    Search,
    Tab,
    Transpose,
    Up,
    Yank,
    /// The input has ended, or somebody pressed Ctrl+D.
    EndOfInput(bool),
    Unknown,
}

pub enum Line {
    Text(Vec<u8>),
    /// Ctrl+C was pressed.
    Cancelled,
    End,
}

/// The terminal while a line is typed, where each key arrives at once.
struct Terminal {
    old: libc::termios,
    /// What the signal for a new size did before, if this has changed it.
    old_action: Option<libc::sigaction>,
}

/// The call that waits for a key ends with the signal, which is all that is needed.
extern "C" fn wake(_: i32) {}

impl Terminal {
    fn enter() -> Option<Self> {
        // SAFETY: The structures are valid for the calls.
        unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut old) < 0 {
                return None;
            }
            let mut new = old;
            new.c_lflag &= !(libc::ISIG | libc::ICANON | libc::ECHO | libc::IEXTEN);
            new.c_iflag &= !(libc::ICRNL | libc::INLCR | libc::IXON);
            new.c_cc[libc::VMIN] = 1;
            new.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSADRAIN, &new) < 0 {
                return None;
            }
            // Pasted text comes between two marks.
            write_to(1, b"\x1b[?2004h");
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGWINCH, std::ptr::null(), &mut action);
            // A command of `trap` ends the call as well.
            let is_free = action.sa_sigaction == libc::SIG_DFL;
            if is_free {
                let mut new = action;
                new.sa_sigaction = wake as *const () as libc::sighandler_t;
                new.sa_flags = 0;
                libc::sigaction(libc::SIGWINCH, &new, std::ptr::null_mut());
            }
            Some(Self {
                old,
                old_action: is_free.then_some(action),
            })
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        write_to(1, b"\x1b[?2004l");
        // SAFETY: The structures are valid for the calls.
        unsafe {
            if let Some(action) = &self.old_action {
                libc::sigaction(libc::SIGWINCH, action, std::ptr::null_mut());
            }
            libc::tcsetattr(0, libc::TCSADRAIN, &self.old);
        }
    }
}

/// Reads a single byte: the rest may be input for the command that this line starts.
fn read_byte() -> Option<u8> {
    read_byte_until(|| false).flatten()
}

/// The same, but returns nothing if a signal has come and `is_over` says so.
fn read_byte_until(is_over: impl Fn() -> bool) -> Option<Option<u8>> {
    let mut byte = 0_u8;
    loop {
        // SAFETY: The address is valid for one byte.
        match unsafe { libc::read(0, (&raw mut byte).cast(), 1) } {
            1 => return Some(Some(byte)),
            0 => return Some(None),
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {
                if is_over() {
                    return None;
                }
            }
            _ => return Some(None),
        }
    }
}

/// Whether something was typed already, or comes within this time.
fn has_input(milliseconds: i32) -> bool {
    let mut wanted = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: The structure is valid for the call.
    unsafe { libc::poll(&mut wanted, 1, milliseconds) > 0 }
}

/// Reads the rest of a key that sends more than one byte. Unknown ones are read to their end.
fn read_escape() -> Option<Key> {
    const PAUSE: i32 = 50;
    let next = || if has_input(PAUSE) { read_byte() } else { None };
    let first = next()?;
    match first {
        b'b' => return Some(Key::PreviousWord),
        b'f' => return Some(Key::NextWord),
        b'd' => return Some(Key::DeleteNextWord),
        8 | 127 => return Some(Key::DeleteWord),
        b'[' | b'O' => {}
        _ => return None,
    }
    let (mut number, mut modifier) = (0_usize, None);
    loop {
        let byte = next()?;
        match byte {
            b'0'..=b'9' => {
                let digits = modifier.as_mut().unwrap_or(&mut number);
                *digits = digits
                    .saturating_mul(10)
                    .saturating_add(usize::from(byte - b'0'));
                continue;
            }
            b';' => {
                modifier = Some(0);
                continue;
            }
            // More of these bytes belong to a key that is not known here.
            0x20..=0x3f => continue,
            _ => {}
        }
        // With Ctrl or Alt, the arrows go from word to word.
        let by_words = matches!(modifier, Some(3 | 5));
        return Some(match (byte, number) {
            (b'A', _) => Key::Up,
            (b'B', _) => Key::Down,
            (b'C', _) if by_words => Key::NextWord,
            (b'D', _) if by_words => Key::PreviousWord,
            (b'C', _) => Key::Right,
            (b'D', _) => Key::Left,
            (b'F', _) | (b'~', 4 | 8) => Key::End,
            (b'H', _) | (b'~', 1 | 7) => Key::Home,
            (b'~', 3) => Key::Delete,
            (b'~', 200) => Key::Paste,
            _ => return None,
        });
    }
}

/// The terminal has `columns` until now.
fn read_key(columns: usize) -> Key {
    let byte = match read_byte_until(|| columns_now() != columns) {
        Some(Some(byte)) => byte,
        Some(None) => return Key::EndOfInput(true),
        None => return Key::Resized,
    };
    match byte {
        b'\n' | b'\r' => Key::Enter,
        b'\t' => Key::Tab,
        0x08 | 0x7f => Key::Backspace,
        0x1b => read_escape().unwrap_or(Key::Unknown),
        0x01 => Key::Home,
        0x02 => Key::Left,
        0x03 => Key::Interrupt,
        0x04 => Key::EndOfInput(false),
        0x05 => Key::End,
        0x06 => Key::Right,
        0x0b => Key::DeleteToEnd,
        0x0c => Key::Clear,
        0x0e => Key::Down,
        0x10 => Key::Up,
        0x12 => Key::Search,
        0x14 => Key::Transpose,
        0x15 => Key::DeleteToStart,
        0x17 => Key::DeleteWord,
        0x19 => Key::Yank,
        byte if byte >= 0x20 => Key::Byte(byte),
        _ => Key::Unknown,
    }
}

fn columns_now() -> usize {
    ristux_programs::terminal::size(1).map_or(80, |(_, columns)| columns)
}

/// The line being typed, as it is on the screen. It may cover several rows.
struct View<'a> {
    prompt: &'a [u8],
    columns: usize,
    /// Row of the cursor, counted from the one with the end of the prompt.
    row: usize,
}

impl<'a> View<'a> {
    fn new(prompt: &'a [u8]) -> Self {
        // Only the last line of a prompt is drawn again.
        let start = prompt
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        Self {
            prompt: &prompt[start..],
            columns: columns_now(),
            row: 0,
        }
    }

    /// Row and column after some text of the line.
    fn position(&self, text: &[u8]) -> (usize, usize) {
        let (mut row, mut column) = (0, width(self.prompt));
        for (index, line) in text.split(|byte| *byte == b'\n').enumerate() {
            if index > 0 {
                row += column / self.columns + 1;
                column = 0;
            }
            column += width(line);
        }
        (row + column / self.columns, column % self.columns)
    }

    fn redraw(&mut self, line: &[u8], cursor: usize) {
        let mut output = Vec::new();
        move_cursor(&mut output, self.row, 'A');
        output.push(b'\r');
        output.extend(self.prompt);
        for byte in line {
            match byte {
                b'\n' => output.extend(b"\x1b[K\r\n"),
                byte => output.push(*byte),
            }
        }
        let end = self.position(line);
        // Terminals move to the next row only with the next character.
        if end.1 == 0 && !line.is_empty() && !line.ends_with(b"\n") {
            output.extend(b" \r");
        }
        output.extend(b"\x1b[J");
        let (row, column) = self.position(&line[..cursor]);
        if cursor < line.len() {
            move_cursor(&mut output, end.0 - row, 'A');
            output.push(b'\r');
            move_cursor(&mut output, column, 'C');
        }
        self.row = row;
        write_to(1, &output);
    }

    /// Shows a byte that was added at the end of the line.
    fn append(&mut self, line: &[u8]) {
        let mut output = line[line.len() - 1..].to_vec();
        let position = self.position(line);
        if position.1 == 0 {
            output.extend(b" \r");
        }
        self.row = position.0;
        write_to(1, &output);
    }

    /// Goes below the line, for other output.
    fn leave(&mut self, line: &[u8], cursor: usize) {
        if cursor < line.len() {
            self.redraw(line, line.len());
        }
        write_to(1, b"\r\n");
        self.row = 0;
    }
}

fn move_cursor(output: &mut Vec<u8>, count: usize, direction: char) {
    if count > 0 {
        output.extend(format!("\x1b[{count}{direction}").bytes());
    }
}

/// Whether a byte belongs to the character before it, in UTF-8.
fn is_continuation(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

/// Cells that a line takes on the screen.
fn width(text: &[u8]) -> usize {
    let mut rest = text;
    let mut width = 0;
    while let Some((byte, after)) = rest.split_first() {
        rest = after;
        if *byte == 0x1b && rest.first() == Some(&b'[') {
            // Colors take no space.
            let end = rest[1..]
                .iter()
                .position(|byte| (0x40..=0x7e).contains(byte));
            rest = end.map_or(&[], |end| &rest[end + 2..]);
        } else if *byte == 0x1b && rest.first() == Some(&b']') {
            // Neither do titles of windows.
            let end = rest.iter().position(|byte| *byte == 7);
            rest = end.map_or(&[], |end| &rest[end + 1..]);
        } else if *byte >= b' ' && !is_continuation(*byte) {
            width += 1;
        }
    }
    width
}

fn previous_char(line: &[u8], cursor: usize) -> usize {
    line[..cursor]
        .iter()
        .rposition(|byte| !is_continuation(*byte))
        .unwrap_or(0)
}

fn next_char(line: &[u8], cursor: usize) -> usize {
    let rest = line.get(cursor + 1..).unwrap_or_default();
    let more = rest.iter().take_while(|byte| is_continuation(**byte));
    (cursor + 1 + more.count()).min(line.len())
}

/// Where the word before the cursor begins. Words are parted by blanks, or by anything but
/// letters and digits.
fn previous_word(line: &[u8], cursor: usize, by_blanks: bool) -> usize {
    let is_part = |byte: &u8| match by_blanks {
        true => !byte.is_ascii_whitespace(),
        false => byte.is_ascii_alphanumeric() || *byte >= 128,
    };
    let end = line[..cursor].iter().rposition(is_part);
    end.and_then(|end| line[..end].iter().rposition(|byte| !is_part(byte)))
        .map_or(0, |before| before + 1)
}

fn next_word(line: &[u8], cursor: usize) -> usize {
    let is_part = |byte: &u8| byte.is_ascii_alphanumeric() || *byte >= 128;
    let rest = &line[cursor..];
    let start = rest.iter().position(is_part).unwrap_or(rest.len());
    let len = rest[start..].iter().position(|byte| !is_part(byte));
    len.map_or(line.len(), |len| cursor + start + len)
}

/// Copies a command to the serial log, for tests that started the kernel with `log=input`.
fn log_line(line: &[u8]) {
    let options = std::fs::read("/proc/cmdline").unwrap_or_default();
    let is_wanted = options
        .split(u8::is_ascii_whitespace)
        .any(|option| option == b"log=input");
    if line.is_empty() || !is_wanted {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open("/dev/serial") {
        let _ = file.write_all(&[b"TTY canonical line ready: ", line, b"\n"].concat());
    }
}

struct Completion {
    /// Where the text to complete begins.
    start: usize,
    /// What it could become, as it would be written.
    choices: Vec<Vec<u8>>,
    /// Whether each one is a directory.
    is_directory: bool,
}

/// Finds what the word before the cursor could become.
fn complete(shell: &mut Shell, line: &[u8]) -> Completion {
    let mut start = 0;
    let mut word = Vec::new();
    let mut quote = None;
    let mut is_command = true;
    let mut has_word = false;
    let mut at = 0;
    while let Some(byte) = line.get(at) {
        at += 1;
        match (byte, quote) {
            (b'\\', None | Some(b'"')) => {
                word.extend(line.get(at));
                at += 1;
                has_word = true;
            }
            (byte, Some(open)) if *byte == open => quote = None,
            (byte, Some(_)) => word.push(*byte),
            (b'\'' | b'"', None) => {
                quote = Some(*byte);
                has_word = true;
            }
            (
                b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'<' | b'>' | b'(' | b')' | b'`',
                None,
            ) => {
                let is_blank = matches!(byte, b' ' | b'\t');
                // After assignments and words such as `sudo`, a command still follows.
                let len = name_len(&word);
                let is_assignment = len > 0 && word.get(len) == Some(&b'=');
                let precedes = matches!(
                    word.as_slice(),
                    b"if"
                        | b"then"
                        | b"while"
                        | b"do"
                        | b"else"
                        | b"time"
                        | b"exec"
                        | b"command"
                        | b"xargs"
                        | b"!"
                );
                if !is_blank {
                    is_command = !matches!(byte, b'<' | b'>');
                } else if has_word || !word.is_empty() {
                    is_command = is_command && (is_assignment || precedes);
                }
                word.clear();
                has_word = false;
                start = at;
            }
            (byte, None) => word.push(*byte),
        }
    }
    let quoted = |text: &[u8]| {
        let mut result = Vec::new();
        for byte in text {
            let is_special = b" \t\n'\"\\$`&|;<>()*?[]{}!#".contains(byte);
            match quote {
                None if is_special => result.extend([b'\\', *byte]),
                _ => result.push(*byte),
            }
        }
        match quote {
            Some(quote) => [&[quote], result.as_slice()].concat(),
            None => result,
        }
    };
    if let Some(at) = word.iter().rposition(|byte| *byte == b'$')
        && quote != Some(b'\'')
        && (word.len() == at + 1 || is_name(&word[at + 1..]))
    {
        let names = shell
            .variables
            .names()
            .into_iter()
            .filter(|name| name.as_bytes().starts_with(&word[at + 1..]));
        let before = quoted(&word[..at]);
        return Completion {
            start,
            choices: names
                .map(|name| [&before, &b"$"[..], name.as_bytes()].concat())
                .collect(),
            is_directory: false,
        };
    }
    if is_command && !word.contains(&b'/') {
        let names = builtins::names_with(shell, &word);
        return Completion {
            start,
            choices: names.iter().map(|name| quoted(name)).collect(),
            is_directory: false,
        };
    }
    // The part after a `=` can be a file, too.
    let option = word
        .iter()
        .position(|byte| *byte == b'=')
        .filter(|_| word.starts_with(b"-"));
    let (before, name) = word.split_at(option.map_or(0, |at| at + 1));
    let slash = name.iter().rposition(|byte| *byte == b'/');
    let (directory, name) = name.split_at(slash.map_or(0, |slash| slash + 1));
    let real = match directory.strip_prefix(b"~") {
        Some(rest) => {
            let len = rest
                .iter()
                .position(|byte| *byte == b'/')
                .unwrap_or(rest.len());
            match shell.home(&rest[..len]) {
                Some(home) => [&home, &rest[len..]].concat(),
                None => directory.to_vec(),
            }
        }
        None => directory.to_vec(),
    };
    let mut files = shell.files(&[glob::escape(&real), glob::escape(name), b"*".to_vec()].concat());
    if is_command {
        files.retain(|file| {
            path(file)
                .metadata()
                .is_ok_and(|meta| meta.is_dir() || meta.mode() & 0o111 != 0)
        });
    }
    let choices = files.iter().map(|file| {
        let text = [before, directory, &file[real.len().min(file.len())..]].concat();
        // A `~` at the start has to keep its meaning.
        match text.strip_prefix(b"~") {
            Some(rest) if quote.is_none() => [b"~", quoted(rest).as_slice()].concat(),
            _ => quoted(&text),
        }
    });
    Completion {
        start,
        choices: choices.collect(),
        is_directory: files.len() == 1 && path(&files[0]).is_dir(),
    }
}

/// Shows names in columns, as `ls` does.
fn columns(names: &[Vec<u8>], total: usize) -> Vec<u8> {
    let widest = names.iter().map(|name| width(name)).max().unwrap_or(0) + 2;
    let count = (total / widest).max(1);
    let rows = names.len().div_ceil(count);
    let mut output = Vec::new();
    for row in 0..rows {
        for name in names.iter().skip(row).step_by(rows) {
            output.extend(name);
            output.extend(std::iter::repeat_n(b' ', widest - width(name)));
        }
        while output.last() == Some(&b' ') {
            output.pop();
        }
        output.extend(b"\r\n");
    }
    output
}

struct Editor<'a> {
    view: View<'a>,
    line: Vec<u8>,
    cursor: usize,
    /// What was deleted last.
    cut: Vec<u8>,
    was_tab: bool,
    /// Whether the screen does not show the last changes yet.
    is_stale: bool,
}

impl Editor<'_> {
    fn show(&mut self) {
        // What was typed or pasted already is shown together.
        self.is_stale = has_input(0);
        if !self.is_stale {
            self.view.redraw(&self.line, self.cursor);
        }
    }

    fn go_to(&mut self, cursor: usize) {
        self.cursor = cursor;
        self.show();
    }

    fn delete(&mut self, from: usize, to: usize, keeps: bool) {
        if from < to {
            let cut: Vec<u8> = self.line.drain(from..to).collect();
            if keeps {
                self.cut = cut;
            }
            self.go_to(from);
        }
    }

    fn replace(&mut self, line: Vec<u8>) {
        self.line = line;
        self.go_to(self.line.len());
    }

    fn insert(&mut self, text: &[u8]) {
        let was_stale = std::mem::take(&mut self.is_stale);
        self.line
            .splice(self.cursor..self.cursor, text.iter().copied());
        self.cursor += text.len();
        if self.cursor == self.line.len() && text.len() == 1 && !was_stale {
            self.view.append(&self.line);
        } else {
            self.view.redraw(&self.line, self.cursor);
        }
    }

    fn complete(&mut self, shell: &mut Shell) {
        let found = complete(shell, &self.line[..self.cursor]);
        let Some((first, rest)) = found.choices.split_first() else {
            return;
        };
        let common = rest.iter().fold(first.as_slice(), |common, choice| {
            let len = common
                .iter()
                .zip(choice)
                .take_while(|(left, right)| left == right)
                .count();
            &common[..len]
        });
        let mut new = common.to_vec();
        if rest.is_empty() {
            if let Some(quote) = new
                .first()
                .copied()
                .filter(|byte| matches!(byte, b'\'' | b'"'))
                && !found.is_directory
            {
                new.push(quote);
            }
            new.push(if found.is_directory { b'/' } else { b' ' });
        }
        if new.len() > self.cursor - found.start || rest.is_empty() {
            self.line
                .splice(found.start..self.cursor, new.iter().copied());
            self.cursor = found.start + new.len();
            self.view.redraw(&self.line, self.cursor);
            return;
        }
        if !self.was_tab && found.choices.len() > 100 {
            // Many are shown only when somebody insists.
            write_to(1, b"\x07");
            return;
        }
        self.view.leave(&self.line, self.cursor);
        let names = found.choices.iter().map(|choice| {
            let start = choice
                .iter()
                .rposition(|byte| *byte == b'/')
                .map_or(0, |slash| slash + 1);
            choice[start..].to_vec()
        });
        write_to(1, &columns(&names.collect::<Vec<_>>(), self.view.columns));
        self.view.redraw(&self.line, self.cursor);
    }

    /// Looks for older lines while something is typed. Gives the key that ended it.
    fn search(&mut self, history: &[Vec<u8>]) -> Option<Key> {
        let old = (self.line.clone(), self.cursor);
        let mut wanted: Vec<u8> = Vec::new();
        let mut place = history.len();
        let mut is_found = true;
        loop {
            let failed = if is_found { "" } else { "failed " };
            let prompt = format!("({failed}reverse-i-search)`{}': ", show(&wanted));
            let mut view = View::new(prompt.as_bytes());
            view.row = self.view.row;
            view.redraw(&self.line, self.line.len());
            self.view.row = view.row;
            let mut start = place;
            let key = read_key(self.view.columns);
            match key {
                Key::Byte(byte) => {
                    wanted.push(byte);
                    start = (place + 1).min(history.len());
                }
                Key::Backspace => {
                    wanted.truncate(previous_char(&wanted, wanted.len()));
                    start = history.len();
                }
                Key::Search => {}
                Key::Interrupt => {
                    (self.line, self.cursor) = old;
                    return Some(Key::Interrupt);
                }
                key => {
                    self.cursor = self.line.len();
                    self.view.redraw(&self.line, self.cursor);
                    return Some(key);
                }
            }
            let has = |line: &Vec<u8>| memchr::memmem::find(line, &wanted).is_some();
            let found = history[..start]
                .iter()
                .rposition(has)
                .filter(|_| !wanted.is_empty());
            is_found = found.is_some() || wanted.is_empty();
            if let Some(found) = found {
                place = found;
                self.line = history[found].clone();
            }
        }
    }
}

/// Reads pasted text up to the mark at its end.
fn read_paste() -> Vec<u8> {
    const END: &[u8] = b"\x1b[201~";
    let mut text = Vec::new();
    while let Some(byte) = read_byte() {
        text.push(if byte == b'\r' { b'\n' } else { byte });
        if text.ends_with(END) {
            text.truncate(text.len() - END.len());
            break;
        }
    }
    text
}

pub fn read_line(shell: &mut Shell, prompt: &[u8]) -> Line {
    let Some(terminal) = Terminal::enter() else {
        write_to(2, prompt);
        return builtins::read_line(0).map_or(Line::End, Line::Text);
    };
    write_to(1, &show(prompt).replace('\n', "\r\n").into_bytes());
    let mut editor = Editor {
        view: View::new(prompt),
        line: Vec::new(),
        cursor: 0,
        cut: std::mem::take(&mut shell.cut),
        was_tab: false,
        is_stale: false,
    };
    let mut place = shell.history.len();
    let mut draft = Vec::new();
    let mut waiting = None;
    let result = loop {
        let columns = editor.view.columns;
        let key = waiting.take().unwrap_or_else(|| read_key(columns));
        // Also when no signal has told of it.
        let columns = columns_now();
        if columns != editor.view.columns {
            editor.view.columns = columns;
            editor.view.redraw(&editor.line, editor.cursor);
        }
        let is_tab = matches!(key, Key::Tab);
        let cursor = editor.cursor;
        match key {
            Key::Enter => {
                if editor.is_stale {
                    editor.view.redraw(&editor.line, editor.cursor);
                }
                editor.view.leave(&editor.line, cursor);
                break Line::Text(std::mem::take(&mut editor.line));
            }
            Key::Interrupt => {
                editor.view.redraw(&editor.line, editor.line.len());
                write_to(1, b"^C\r\n");
                break Line::Cancelled;
            }
            Key::EndOfInput(is_closed) if is_closed || editor.line.is_empty() => break Line::End,
            Key::EndOfInput(_) | Key::Delete => {
                editor.delete(cursor, next_char(&editor.line, cursor), false);
            }
            Key::Tab => editor.complete(shell),
            Key::Backspace => editor.delete(previous_char(&editor.line, cursor), cursor, false),
            Key::DeleteToEnd => editor.delete(cursor, editor.line.len(), true),
            Key::DeleteToStart => editor.delete(0, cursor, true),
            Key::DeleteWord => {
                editor.delete(previous_word(&editor.line, cursor, true), cursor, true)
            }
            Key::DeleteNextWord => editor.delete(cursor, next_word(&editor.line, cursor), true),
            Key::Yank => {
                let cut = editor.cut.clone();
                editor.insert(&cut);
            }
            Key::Transpose => {
                if cursor > 0 && editor.line.len() > 1 && editor.line.is_ascii() {
                    let end = cursor.min(editor.line.len() - 1).max(1);
                    editor.line.swap(end - 1, end);
                    editor.go_to(end + 1);
                }
            }
            Key::Clear => {
                write_to(1, b"\x1b[H\x1b[2J");
                editor.view.row = 0;
                editor.view.redraw(&editor.line, cursor);
            }
            Key::Left if cursor > 0 => editor.go_to(previous_char(&editor.line, cursor)),
            Key::Right if cursor < editor.line.len() => {
                editor.go_to(next_char(&editor.line, cursor))
            }
            Key::PreviousWord => editor.go_to(previous_word(&editor.line, cursor, false)),
            Key::NextWord => editor.go_to(next_word(&editor.line, cursor)),
            Key::Home => editor.go_to(0),
            Key::End => editor.go_to(editor.line.len()),
            Key::Up if place > 0 => {
                if place == shell.history.len() {
                    draft = editor.line.clone();
                }
                place -= 1;
                editor.replace(shell.history[place].clone());
            }
            Key::Down if place < shell.history.len() => {
                place += 1;
                editor.replace(shell.history.get(place).unwrap_or(&draft).clone());
            }
            Key::Search => waiting = editor.search(&shell.history),
            Key::Paste => {
                let text = read_paste();
                editor.insert(&text);
            }
            Key::Byte(byte) => editor.insert(&[byte]),
            Key::Left | Key::Right | Key::Up | Key::Down | Key::Unknown | Key::Resized => {}
        }
        editor.was_tab = is_tab;
    };
    shell.cut = editor.cut;
    drop(terminal);
    if let Line::Text(line) = &result {
        log_line(line);
    }
    result
}

fn history_file(shell: &Shell) -> Option<Vec<u8>> {
    let named = shell.variables.text("HISTFILE").map(<[u8]>::to_vec);
    named.filter(|name| !name.is_empty())
}

fn history_size(shell: &Shell, name: &str) -> usize {
    shell
        .variables
        .text(name)
        .and_then(|size| show(size).parse().ok())
        .unwrap_or(USUAL_HISTORY)
}

/// Reads the lines that were typed in earlier shells.
pub fn load_history(shell: &mut Shell) {
    if shell.variables.exact("HISTFILE").is_none() {
        let Some(home) = shell.variables.text("HOME") else {
            return;
        };
        let file = [home, b"/.bash_history"].concat();
        let _ = shell.set_text("HISTFILE", &file);
    }
    let Some(text) = history_file(shell).and_then(|file| std::fs::read(path(&file)).ok()) else {
        return;
    };
    let lines: Vec<_> = text
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .collect();
    let start = lines.len().saturating_sub(history_size(shell, "HISTSIZE"));
    shell.history = lines[start..].iter().map(|line| line.to_vec()).collect();
    shell.saved_history = shell.history.len();
}

/// Adds a line that was typed.
pub fn remember(shell: &mut Shell, line: &[u8]) {
    let control = shell
        .variables
        .text("HISTCONTROL")
        .map(|text| show(text).into_owned())
        .unwrap_or_default();
    let has = |names: [&str; 2]| control.split(':').any(|part| names.contains(&part));
    let is_hidden = line.starts_with(b" ") && has(["ignorespace", "ignoreboth"]);
    let is_same = shell.history.last().is_some_and(|last| last == line);
    if line.trim_ascii().is_empty() || is_hidden || is_same {
        return;
    }
    shell.history.push(line.to_vec());
    let most = history_size(shell, "HISTSIZE");
    if shell.history.len() > most {
        let surplus = shell.history.len() - most;
        shell.history.drain(..surplus);
        shell.saved_history = shell.saved_history.saturating_sub(surplus);
    }
    // At once, because a computer can be turned off at any time.
    save_history(shell);
}

/// Adds the new lines to the file.
pub fn save_history(shell: &mut Shell) {
    let Some(file) = history_file(shell) else {
        return;
    };
    let new = &shell.history[shell.saved_history.min(shell.history.len())..];
    let mut text = Vec::new();
    for line in new {
        // One with several lines would be read as several ones.
        text.extend(
            line.iter()
                .map(|byte| if *byte == b'\n' { b' ' } else { *byte }),
        );
        text.push(b'\n');
    }
    let opened = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path(&file));
    if opened
        .and_then(|mut opened| opened.write_all(&text))
        .is_ok()
    {
        shell.saved_history = shell.history.len();
    }
    // From time to time, the oldest lines are removed.
    let most = history_size(shell, "HISTFILESIZE");
    const USUAL_LINE: u64 = 200;
    if path(&file)
        .metadata()
        .is_ok_and(|meta| meta.len() > most as u64 * USUAL_LINE)
        && let Ok(old) = std::fs::read(path(&file))
    {
        let lines: Vec<_> = old.split_inclusive(|byte| *byte == b'\n').collect();
        let start = lines.len().saturating_sub(most);
        let _ = std::fs::write(path(&file), lines[start..].concat());
    }
}
