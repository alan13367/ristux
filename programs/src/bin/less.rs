//! Shows a text page by page. Also `more`, by its name.
//!
//! Without a terminal, it passes the text on, so that it can be in the middle of anything.

use std::{
    env,
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::fd::AsRawFd,
    process::{Command, ExitCode},
    sync::atomic::{AtomicBool, Ordering},
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
    format::width_of,
    path,
    regex::{self, Regex, Syntax},
};

const HELP: &str = "\
Usage: less [OPTION]... [FILE]...
Show files, or the standard input, page by page.

  -N  number the lines           -S  cut long lines off
  -i  search without upper case  -I  the same, always
  -R  colors                     -F  end at once if everything fits
  -X  leave the text there       -E, -e  end at the end
  +G  begin at the end           +NUM  begin at a line      +/TEXT  search first

Keys:
  space f PageDown, b PageUp     a page forward, back
  d, u                           half a page
  j Enter Down, k y Up           a line
  g Home, G End, NUM g           the start, the end, a line
  Right, Left                    sideways
  /TEXT, ?TEXT, n, N, &TEXT      search, again, the other way, only such lines
  :n, :p, q                      the next file, the one before, leave
";

const KNOWN: Known = Known {
    short: "NnSiIRrFXEeMmsgGQqKcCfuUwWaAdlpP:x:z:j:b:h:y:T:o:O:k:D:t:0",
    long: &[
        ("LINE-NUMBERS", 'N'),
        ("chop-long-lines", 'S'),
        ("ignore-case", 'i'),
        ("IGNORE-CASE", 'I'),
        ("RAW-CONTROL-CHARS", 'R'),
        ("raw-control-chars", 'r'),
        ("quit-if-one-screen", 'F'),
        ("no-init", 'X'),
        ("QUIT-AT-EOF", 'E'),
        ("quit-at-eof", 'e'),
        ("squeeze-blank-lines", 's'),
        ("tabs=", 'x'),
        ("help", '?'),
        ("version", 'v'),
        ("mouse", '0'),
        ("use-color", '0'),
        ("incsearch", '0'),
    ],
    stops_early: false,
};

static WAS_RESIZED: AtomicBool = AtomicBool::new(false);
static WAS_STOPPED: AtomicBool = AtomicBool::new(false);

extern "C" fn note(signal: libc::c_int) {
    let flag = if signal == libc::SIGWINCH {
        &WAS_RESIZED
    } else {
        &WAS_STOPPED
    };
    flag.store(true, Ordering::Relaxed);
}

/// The terminal, whose settings come back at the end.
struct Terminal {
    keys: File,
    old: libc::termios,
    /// Whether it shows another screen, which goes away at the end.
    is_apart: bool,
}

impl Terminal {
    fn open(is_apart: bool) -> io::Result<Self> {
        let keys = File::options().read(true).write(true).open("/dev/tty")?;
        // SAFETY: The structures are valid for all calls.
        let old = unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(keys.as_raw_fd(), &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            let handler = note as extern "C" fn(libc::c_int) as libc::sighandler_t;
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler;
            // Without SA_RESTART, waiting for a key ends.
            libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
            old
        };
        let terminal = Self {
            keys,
            old,
            is_apart,
        };
        terminal.enter();
        Ok(terminal)
    }

    fn enter(&self) {
        let mut raw = self.old;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: The structure is valid.
        unsafe { libc::tcsetattr(self.keys.as_raw_fd(), libc::TCSADRAIN, &raw) };
        if self.is_apart {
            print!("\x1b[?1049h\x1b[?1h\x1b=");
        }
    }

    fn leave(&self) {
        print!(
            "\r\x1b[K{}",
            if self.is_apart {
                "\x1b[?1l\x1b>\x1b[?1049l"
            } else {
                ""
            }
        );
        let _ = io::stdout().flush();
        // SAFETY: The structure is valid.
        unsafe { libc::tcsetattr(self.keys.as_raw_fd(), libc::TCSADRAIN, &self.old) };
    }

    /// Rows and columns.
    fn size(&self) -> (usize, usize) {
        // SAFETY: The structure has room for the answer.
        let size = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            libc::ioctl(self.keys.as_raw_fd(), libc::TIOCGWINSZ, &mut size);
            size
        };
        match (size.ws_row, size.ws_col) {
            (0, _) | (_, 0) => (24, 80),
            (rows, columns) => (rows.into(), columns.into()),
        }
    }

    /// Whether more bytes are there already, as after the first of an arrow key.
    fn has_more(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.keys.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: There is one structure.
        unsafe { libc::poll(&mut poll, 1, 50) > 0 }
    }

    fn byte(&mut self) -> Option<u8> {
        let mut byte = [0];
        match self.keys.read(&mut byte) {
            Ok(1) => Some(byte[0]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Some(0),
            _ => None,
        }
    }

    fn key(&mut self) -> Key {
        let Some(byte) = self.byte() else {
            return Key::End;
        };
        match byte {
            0 => Key::Nothing,
            0x1b if self.has_more() => {
                let mut text = String::new();
                while let Some(byte) = self.byte().filter(|byte| *byte != 0) {
                    text.push(char::from(byte));
                    if text.len() > 1 && (byte.is_ascii_alphabetic() || byte == b'~')
                        || !self.has_more()
                    {
                        break;
                    }
                }
                match text.as_str() {
                    "[A" | "OA" => Key::Char('k'),
                    "[B" | "OB" => Key::Char('j'),
                    "[C" | "OC" => Key::Right,
                    "[D" | "OD" => Key::Left,
                    "[5~" | "v" => Key::Char('b'),
                    "[6~" => Key::Char('f'),
                    "[H" | "[1~" | "OH" | "[7~" | "<" => Key::Char('g'),
                    "[F" | "[4~" | "OF" | "[8~" | ">" => Key::Char('G'),
                    _ => Key::Nothing,
                }
            }
            0x80.. => {
                let mut bytes = vec![byte];
                while str::from_utf8(&bytes).is_err() && bytes.len() < 4 {
                    bytes.extend(self.byte());
                }
                String::from_utf8_lossy(&bytes)
                    .chars()
                    .next()
                    .map_or(Key::Nothing, Key::Char)
            }
            byte => Key::Char(char::from(byte)),
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.leave();
    }
}

enum Key {
    Char(char),
    Left,
    Right,
    Nothing,
    End,
}

#[derive(Default)]
struct Options {
    has_numbers: bool,
    cuts: bool,
    ignores_case: bool,
    has_colors: bool,
    ends_if_small: bool,
    stays: bool,
    ends_at_end: bool,
    squeezes: bool,
    tab: usize,
}

/// A file, of which only as much is read as is needed.
struct Text {
    name: String,
    input: Option<Box<dyn Read>>,
    lines: Vec<Vec<u8>>,
    /// What comes after the last whole line.
    rest: Vec<u8>,
    squeezes: bool,
}

impl Text {
    fn new(name: String, input: Box<dyn Read>, squeezes: bool) -> Self {
        Self {
            name,
            input: Some(input),
            lines: Vec::new(),
            rest: Vec::new(),
            squeezes,
        }
    }

    fn add(&mut self, line: Vec<u8>) {
        if !(self.squeezes && line.is_empty() && self.lines.last().is_some_and(Vec::is_empty)) {
            self.lines.push(line);
        }
    }

    /// Reads until there is a line with this number. Tells whether there is.
    fn load(&mut self, number: usize) -> bool {
        let mut buffer = vec![0; 1 << 16];
        while self.lines.len() <= number {
            let Some(input) = &mut self.input else {
                return false;
            };
            match input.read(&mut buffer) {
                Ok(0) => {
                    self.input = None;
                    let rest = std::mem::take(&mut self.rest);
                    if !rest.is_empty() {
                        self.add(rest);
                    }
                }
                Ok(len) => {
                    self.rest.extend_from_slice(&buffer[..len]);
                    let data = std::mem::take(&mut self.rest);
                    let mut lines = data.split(|byte| *byte == b'\n').peekable();
                    while let Some(line) = lines.next() {
                        if lines.peek().is_none() {
                            self.rest = line.to_vec();
                        } else {
                            self.add(line.to_vec());
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    // Ctrl-C ends the wait for a slow command.
                    if WAS_STOPPED.swap(false, Ordering::Relaxed) {
                        self.input = None;
                    }
                }
                Err(_) => self.input = None,
            }
        }
        true
    }

    fn load_all(&mut self) {
        self.load(usize::MAX - 1);
    }
}

/// A piece of a line that takes room, or one that only sets a color.
enum Piece {
    Shown(String, usize),
    Color(String),
}

/// Takes a line apart into characters, with control characters made visible.
fn pieces(line: &[u8], options: &Options) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut column = 0;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    for chunk in line.utf8_chunks() {
        let text = chunk.valid();
        let mut chars = text.char_indices();
        while let Some((at, char)) = chars.next() {
            let before = column;
            let mut add = |text: String, width: usize| {
                column += width;
                pieces.push(Piece::Shown(text, width));
            };
            match char {
                '\t' => {
                    let width = options.tab - before % options.tab;
                    add(" ".repeat(width), width);
                }
                '\x1b' if options.has_colors => {
                    // Only colors; everything else could spoil the screen.
                    let rest = &text[at + 1..];
                    let len = rest.strip_prefix('[').map_or(0, |rest| {
                        rest.find(|char: char| !(char.is_ascii_digit() || ";:".contains(char)))
                            .map_or(0, |end| end + 2)
                    });
                    if len > 0 && rest[..len].ends_with(['m', 'K']) {
                        if rest[..len].ends_with('m') {
                            pieces.push(Piece::Color(text[at..at + 1 + len].to_owned()));
                        }
                        for _ in 0..len {
                            chars.next();
                        }
                    } else {
                        add("ESC".into(), 3);
                    }
                }
                '\x08' => {
                    // A letter over itself is bold, and one over a line is underlined, as in manuals.
                    let old = pieces.pop();
                    if let (Some(Piece::Shown(old, width)), Some((_, new))) = (old, chars.next()) {
                        column -= width;
                        let look = if old == "_" && new != '_' { 4 } else { 1 };
                        let char = if new == '_' { old } else { new.to_string() };
                        pieces.push(Piece::Color(format!("\x1b[{look}m")));
                        let width = width_of(&char);
                        column += width;
                        pieces.push(Piece::Shown(char, width));
                        pieces.push(Piece::Color("\x1b[22;24m".into()));
                    }
                }
                '\x1b' => add("ESC".into(), 3),
                char if char.is_control() => {
                    let code = u32::from(char);
                    let shown = if code < 32 {
                        format!("^{}", char::from(code as u8 + 64))
                    } else {
                        format!("<{code:02X}>")
                    };
                    let width = shown.len();
                    add(shown, width);
                }
                char => {
                    let text = char.to_string();
                    let width = width_of(&text);
                    add(text, width);
                }
            }
        }
        for byte in chunk.invalid() {
            column += 4;
            pieces.push(Piece::Shown(format!("<{byte:02X}>"), 4));
        }
    }
    pieces
}

/// The characters without colors, for searching.
fn plain(line: &[u8], options: &Options) -> String {
    let shown = |piece: Piece| match piece {
        Piece::Shown(text, _) => Some(text),
        Piece::Color(_) => None,
    };
    pieces(line, options)
        .into_iter()
        .filter_map(shown)
        .collect()
}

struct Pager {
    options: Options,
    terminal: Terminal,
    is_more: bool,
    texts: Vec<Text>,
    current: usize,
    /// The first line on the screen, and which of its rows is the first.
    top: (usize, usize),
    left: usize,
    rows: usize,
    columns: usize,
    pattern: Option<Regex>,
    is_backwards: bool,
    /// Only lines with this are shown.
    filter: Option<Regex>,
    message: String,
}

impl Pager {
    fn text(&mut self) -> &mut Text {
        &mut self.texts[self.current]
    }

    fn number_width(&self) -> usize {
        if self.options.has_numbers { 8 } else { 0 }
    }

    /// What a line looks like, in rows of the screen.
    fn show(&self, number: usize) -> Vec<String> {
        let line = &self.texts[self.current].lines[number];
        let room = self.columns.saturating_sub(self.number_width()).max(1);
        let pieces = pieces(line, &self.options);
        // Where the pattern was found, counted in shown bytes.
        let mut found = Vec::new();
        if let Some(pattern) = &self.pattern {
            let text = plain(line, &self.options);
            let mut start = 0;
            while let Some((from, to)) = pattern.find_at(text.as_bytes(), start) {
                found.push((from, to));
                start = to.max(from + 1);
                if start > text.len() {
                    break;
                }
            }
        }
        let mut rows = vec![String::new()];
        let (mut column, mut place, mut skipped) = (0, 0, 0);
        let mut color = String::new();
        let mut is_marked = false;
        for piece in pieces {
            match piece {
                Piece::Color(text) => {
                    if let Some(row) = rows.last_mut() {
                        *row += &text;
                    }
                    color = text;
                }
                Piece::Shown(text, width) => {
                    let marks = found.iter().any(|(from, to)| (*from..*to).contains(&place));
                    place += text.len();
                    if self.options.cuts && skipped < self.left {
                        skipped += width.max(1);
                        continue;
                    }
                    if column + width > room {
                        if self.options.cuts {
                            break;
                        }
                        if is_marked && let Some(row) = rows.last_mut() {
                            *row += "\x1b[27m";
                        }
                        is_marked = false;
                        if let Some(row) = rows.last_mut().filter(|_| !color.is_empty()) {
                            *row += "\x1b[m";
                        }
                        rows.push(color.clone());
                        column = 0;
                    }
                    if let Some(row) = rows.last_mut() {
                        if marks != is_marked {
                            *row += if marks { "\x1b[7m" } else { "\x1b[27m" };
                            is_marked = marks;
                        }
                        *row += &text;
                    }
                    column += width;
                }
            }
        }
        if let Some(row) = rows.last_mut() {
            if is_marked {
                *row += "\x1b[27m";
            }
            if !color.is_empty() {
                *row += "\x1b[m";
            }
        }
        if self.options.has_numbers {
            for (index, row) in rows.iter_mut().enumerate() {
                let label = if index == 0 {
                    format!("{:>7} ", number + 1)
                } else {
                    " ".repeat(8)
                };
                row.insert_str(0, &label);
            }
        }
        rows
    }

    fn is_hidden(&self, number: usize) -> bool {
        let line = &self.texts[self.current].lines[number];
        self.filter
            .as_ref()
            .is_some_and(|filter| !filter.is_match(plain(line, &self.options).as_bytes()))
    }

    /// The next line that is shown, from this one on.
    fn line_from(&mut self, mut number: usize) -> Option<usize> {
        while self.text().load(number) {
            if !self.is_hidden(number) {
                return Some(number);
            }
            number += 1;
        }
        None
    }

    fn line_before(&self, number: usize) -> Option<usize> {
        (0..number).rev().find(|number| !self.is_hidden(*number))
    }

    /// The rows from the top on, and whether there is more.
    fn page(&mut self) -> (Vec<String>, bool) {
        let mut page = Vec::new();
        let (mut number, mut skip) = self.top;
        while let Some(line) = self.line_from(number) {
            for row in self.show(line).into_iter().skip(skip) {
                if page.len() == self.rows {
                    return (page, true);
                }
                page.push(row);
            }
            (number, skip) = (line + 1, 0);
        }
        (page, false)
    }

    fn down(&mut self, count: usize) {
        for _ in 0..count {
            // The last page stays full.
            if !self.page().1 {
                return;
            }
            let Some(line) = self.line_from(self.top.0) else {
                return;
            };
            self.top.0 = line;
            if self.top.1 + 1 < self.show(line).len() {
                self.top.1 += 1;
            } else if let Some(next) = self.line_from(line + 1) {
                self.top = (next, 0);
            }
        }
    }

    fn up(&mut self, count: usize) {
        for _ in 0..count {
            if self.top.1 > 0 {
                self.top.1 -= 1;
            } else if let Some(line) = self.line_before(self.top.0) {
                self.top = (line, self.show(line).len() - 1);
            }
        }
    }

    fn to_end(&mut self) {
        self.text().load_all();
        self.top = (self.text().lines.len(), 0);
        self.up(self.rows);
    }

    fn to_line(&mut self, number: usize) {
        if let Some(line) = self.line_from(number) {
            self.top = (line, 0);
        } else {
            self.to_end();
        }
    }

    fn search(&mut self, is_backwards: bool, mut count: usize) {
        let Some(pattern) = self.pattern.take() else {
            self.message = "No previous regular expression".into();
            return;
        };
        let mut number = self.top.0;
        let found = loop {
            let next = match is_backwards {
                true => self.line_before(number),
                false => self.line_from(number + 1),
            };
            let Some(next) = next else {
                break None;
            };
            number = next;
            if pattern
                .is_match(plain(&self.texts[self.current].lines[number], &self.options).as_bytes())
            {
                count -= 1;
                if count == 0 {
                    break Some(number);
                }
            }
            if WAS_STOPPED.swap(false, Ordering::Relaxed) {
                break None;
            }
        };
        self.pattern = Some(pattern);
        match found {
            Some(number) => self.top = (number, 0),
            None => self.message = "Pattern not found".into(),
        }
    }

    fn draw(&mut self) {
        (self.rows, self.columns) = self.terminal.size();
        self.rows = self.rows.saturating_sub(1).max(1);
        let (page, has_more) = self.page();
        let mut screen = String::from("\x1b[?25l\x1b[H");
        for row in 0..self.rows {
            screen += page.get(row).map_or("\x1b[1m~\x1b[22m", String::as_str);
            screen += "\x1b[K\r\n";
        }
        let message = std::mem::take(&mut self.message);
        let text = &self.texts[self.current];
        screen += &match (message.is_empty(), has_more) {
            (false, _) => format!("\x1b[7m{message}\x1b[27m"),
            (_, false) => match self.texts.get(self.current + 1) {
                Some(next) => format!("\x1b[7m(END) - Next: {}\x1b[27m", next.name),
                None => String::from("\x1b[7m(END)\x1b[27m"),
            },
            _ if self.is_more => String::from("\x1b[7m--More--\x1b[27m"),
            _ if self.top == (0, 0) && !text.name.is_empty() => {
                format!("\x1b[7m{}\x1b[27m", text.name)
            }
            _ => String::from(":"),
        };
        screen += "\x1b[K\x1b[?25h";
        print!("{screen}");
        let _ = io::stdout().flush();
    }

    /// Asks for a line of text at the bottom.
    fn ask(&mut self, label: &str) -> Option<String> {
        let mut text = String::new();
        loop {
            print!("\r\x1b[K{label}{text}");
            let _ = io::stdout().flush();
            match self.terminal.key() {
                Key::Char('\n' | '\r') => return Some(text),
                Key::Char('\x7f' | '\x08') => {
                    if text.pop().is_none() {
                        return None;
                    }
                }
                Key::Char('\x15') => text.clear(),
                Key::Char('\x1b') | Key::End => return None,
                Key::Char(char) if !char.is_control() => text.push(char),
                Key::Nothing if WAS_STOPPED.swap(false, Ordering::Relaxed) => return None,
                _ => {}
            }
        }
    }

    fn compile(&mut self, text: &str) -> Option<Regex> {
        let ignores_case = self.options.ignores_case && !text.contains(char::is_uppercase);
        let options = regex::Options {
            syntax: Syntax::Extended,
            ignore_case: ignores_case,
            ..regex::Options::default()
        };
        match Regex::new(text.as_bytes(), options) {
            Ok(pattern) => Some(pattern),
            Err(err) => {
                self.message = err;
                None
            }
        }
    }

    fn set_pattern(&mut self, text: &str) -> bool {
        // An empty text means the last one.
        if !text.is_empty() {
            let Some(pattern) = self.compile(text) else {
                return false;
            };
            self.pattern = Some(pattern);
        }
        true
    }

    fn go_to_file(&mut self, index: Option<usize>) {
        match index.filter(|index| *index < self.texts.len()) {
            Some(index) => (self.current, self.top, self.left) = (index, (0, 0), 0),
            None => self.message = "No such file".into(),
        }
    }

    fn run(&mut self) {
        let mut number = String::new();
        loop {
            self.draw();
            if (self.options.ends_at_end || self.is_more)
                && !self.page().1
                && self.current + 1 == self.texts.len()
            {
                return;
            }
            let key = self.terminal.key();
            if WAS_RESIZED.swap(false, Ordering::Relaxed) {
                continue;
            }
            let count = number.parse::<usize>().ok();
            let many = count.unwrap_or(1).max(1);
            if let Key::Char(digit @ '0'..='9') = key {
                number.push(digit);
                self.message = format!(":{number}");
                continue;
            }
            number.clear();
            match key {
                Key::End | Key::Char('q' | 'Q') => return,
                Key::Char(' ' | 'f' | '\x06' | '\x16' | 'z') => {
                    let is_over = !self.page().1;
                    if is_over && self.current + 1 < self.texts.len() && self.is_more {
                        self.go_to_file(Some(self.current + 1));
                    } else {
                        self.down(count.unwrap_or(self.rows));
                    }
                }
                Key::Char('b' | '\x02' | 'w') => self.up(count.unwrap_or(self.rows)),
                Key::Char('d' | '\x04') => self.down(count.unwrap_or(self.rows / 2)),
                Key::Char('u' | '\x15') => self.up(count.unwrap_or(self.rows / 2)),
                Key::Char('j' | 'e' | '\n' | '\r' | '\x0e' | '\x05') => self.down(many),
                Key::Char('k' | 'y' | '\x10' | '\x19') => self.up(many),
                Key::Char('g' | '<') => self.to_line(count.unwrap_or(1).saturating_sub(1)),
                Key::Char('G' | '>') => match count {
                    Some(count) => self.to_line(count.saturating_sub(1)),
                    None => self.to_end(),
                },
                Key::Char('p' | '%') => {
                    self.text().load_all();
                    let line = self.text().lines.len() * count.unwrap_or(0).min(100) / 100;
                    self.to_line(line);
                }
                Key::Right => {
                    self.options.cuts = true;
                    self.left += self.columns / 2;
                }
                Key::Left => self.left = self.left.saturating_sub(self.columns / 2),
                Key::Char(sign @ ('/' | '?')) => {
                    if let Some(text) = self.ask(&sign.to_string())
                        && self.set_pattern(&text)
                    {
                        self.is_backwards = sign == '?';
                        self.search(self.is_backwards, many);
                    }
                }
                Key::Char('n') => self.search(self.is_backwards, many),
                Key::Char('N') => self.search(!self.is_backwards, many),
                Key::Char('&') => {
                    if let Some(text) = self.ask("&/") {
                        self.filter = if text.is_empty() {
                            None
                        } else {
                            self.compile(&text)
                        };
                        self.top = (0, 0);
                    }
                }
                Key::Char(':') => match self.terminal.key() {
                    Key::Char('n') => self.go_to_file(Some(self.current + 1)),
                    Key::Char('p') => self.go_to_file(self.current.checked_sub(1)),
                    Key::Char('q' | 'Q') => return,
                    _ => {}
                },
                Key::Char('-') => {
                    match self.terminal.key() {
                        Key::Char('N') => self.options.has_numbers ^= true,
                        Key::Char('S') => self.options.cuts ^= true,
                        Key::Char('i' | 'I') => self.options.ignores_case ^= true,
                        Key::Char('R') => self.options.has_colors ^= true,
                        _ => {}
                    }
                    self.left = 0;
                }
                Key::Char('=' | '\x07') => {
                    let (line, all) = (self.top.0 + 1, self.text().lines.len());
                    let sign = if self.text().input.is_some() { "+" } else { "" };
                    self.message = format!("{} line {line}/{all}{sign}", self.text().name);
                }
                Key::Char('!') => {
                    if let Some(command) = self.ask("!") {
                        self.terminal.leave();
                        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
                        let _ = Command::new(shell).arg("-c").arg(command).status();
                        print!("!done  (press a key)");
                        let _ = io::stdout().flush();
                        self.terminal.enter();
                        self.terminal.key();
                    }
                }
                Key::Char('h' | 'H') => {
                    print!("\x1b[H\x1b[J{}", HELP.replace('\n', "\r\n"));
                    let _ = io::stdout().flush();
                    self.terminal.key();
                }
                Key::Char(_) | Key::Nothing => {}
            }
            WAS_STOPPED.store(false, Ordering::Relaxed);
        }
    }
}

fn main() -> ExitCode {
    let own = env::args().next().unwrap_or_default();
    let is_more = own.rsplit('/').next() == Some("more");
    let own = if is_more { "more" } else { "less" };
    let mut words = args::all();
    // Options can be in the environment, with or without the dash.
    let given = env::var("LESS").unwrap_or_default();
    for word in given.split_whitespace().rev().filter(|_| !is_more) {
        words.insert(
            0,
            if word.starts_with('-') {
                word.into()
            } else {
                format!("-{word}").into()
            },
        );
    }
    let (firsts, words): (Vec<_>, Vec<_>) = words
        .into_iter()
        .partition(|word| word.starts_with(b"+") && word.len() > 1);
    let found = match KNOWN.parse(words) {
        Ok(found) => found,
        Err(message) => {
            eprintln!("{own}: {message}\nTry '{own} --help' for more information.");
            return ExitCode::FAILURE;
        }
    };
    let mut options = Options {
        tab: 8,
        stays: is_more,
        has_colors: is_more,
        ..Options::default()
    };
    for (letter, value) in found.options {
        match letter {
            'N' => options.has_numbers = true,
            'S' => options.cuts = true,
            'i' | 'I' => options.ignores_case = true,
            'R' | 'r' => options.has_colors = true,
            'F' => options.ends_if_small = true,
            'X' => options.stays = true,
            'E' | 'e' => options.ends_at_end = true,
            's' => options.squeezes = true,
            'x' => {
                let text = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
                options.tab = text.parse().ok().filter(|tab| *tab > 0).unwrap_or(8);
            }
            '?' => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            'v' => {
                println!("{own} (ristux) {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }
    let mut status = ExitCode::SUCCESS;
    if found.rest.is_empty() && io::stdin().is_terminal() {
        eprintln!("Missing filename (\"{own} --help\" for help)");
        return ExitCode::FAILURE;
    }
    let names = if found.rest.is_empty() {
        vec![b"-".to_vec()]
    } else {
        found.rest
    };
    let mut texts = Vec::new();
    for name in &names {
        let shown = String::from_utf8_lossy(name).into_owned();
        if name == b"-" {
            texts.push(Text::new(
                String::new(),
                Box::new(io::stdin()),
                options.squeezes,
            ));
            continue;
        }
        match File::open(path(name)) {
            Ok(file) if file.metadata().is_ok_and(|meta| meta.is_dir()) => {
                eprintln!(
                    "{}",
                    if is_more {
                        format!("\n*** {shown}: directory ***\n")
                    } else {
                        format!("{shown} is a directory")
                    }
                );
                status = ExitCode::FAILURE;
            }
            Ok(file) => texts.push(Text::new(shown, Box::new(file), options.squeezes)),
            Err(err) => {
                let shown = if is_more {
                    format!("more: cannot open {shown}")
                } else {
                    shown
                };
                eprintln!("{shown}: {}", describe(&err));
                status = ExitCode::FAILURE;
            }
        }
    }
    if texts.is_empty() {
        return status;
    }
    if !io::stdout().is_terminal() {
        end_with_reader();
        let mut out = io::stdout().lock();
        let has_titles = is_more && texts.len() > 1;
        for text in &mut texts {
            if has_titles {
                let line = ":".repeat(14);
                let _ = write!(out, "{line}\n{}\n{line}\n", text.name);
            }
            if let Some(input) = &mut text.input {
                let _ = io::copy(input, &mut out);
            }
        }
        return status;
    }
    if options.ends_if_small && texts.len() == 1 && ends_at_once(&mut texts[0], &options) {
        return status;
    }
    let terminal = match Terminal::open(!options.stays) {
        Ok(terminal) => terminal,
        Err(err) => {
            eprintln!("{own}: /dev/tty: {}", describe(&err));
            return ExitCode::FAILURE;
        }
    };
    let (rows, columns) = terminal.size();
    let mut pager = Pager {
        options,
        terminal,
        is_more,
        texts,
        current: 0,
        top: (0, 0),
        left: 0,
        rows: rows.saturating_sub(1).max(1),
        columns,
        pattern: None,
        is_backwards: false,
        filter: None,
        message: String::new(),
    };
    for first in firsts {
        let first = String::from_utf8_lossy(&first[1..]).into_owned();
        match (first.as_str(), first.strip_prefix('/')) {
            ("G", _) => pager.to_end(),
            (_, Some(text)) => {
                if pager.set_pattern(text) {
                    pager.search(false, 1);
                }
            }
            (text, _) => pager.to_line(
                text.trim_end_matches('g')
                    .parse::<usize>()
                    .unwrap_or(1)
                    .saturating_sub(1),
            ),
        }
    }
    pager.run();
    if pager.options.stays {
        println!();
    }
    status
}

/// With `-F`, writes a short text without waiting for keys.
fn ends_at_once(text: &mut Text, options: &Options) -> bool {
    // SAFETY: The structure has room for the answer.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        libc::ioctl(1, libc::TIOCGWINSZ, &mut size);
        size
    };
    let (rows, columns) = (
        usize::from(size.ws_row.max(2)),
        usize::from(size.ws_col.max(1)),
    );
    if text.load(rows) {
        return false;
    }
    let width = |line: &Vec<u8>| width_of(&plain(line, options)).div_ceil(columns).max(1);
    if text.lines.iter().map(width).sum::<usize>() >= rows {
        return false;
    }
    let mut out = io::stdout().lock();
    for line in &text.lines {
        let _ = out.write_all(line).and_then(|()| out.write_all(b"\n"));
    }
    true
}
