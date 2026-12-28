//! Prints the lines that match a pattern.

use std::{
    collections::VecDeque,
    env, fs,
    io::{self, BufWriter, IsTerminal, Read, StdoutLock, Write},
    os::{
        fd::AsFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{FileTypeExt, MetadataExt},
        },
    },
    process::ExitCode,
};

use memchr::{memchr, memchr_iter, memrchr};
use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
    glob::{self, matches},
    path,
    regex::{self, Options, Regex, Span, Syntax},
};

const HELP: &str = "\
Usage: grep [OPTION]... PATTERNS [FILE]...
Print the lines of each FILE that match one of the PATTERNS, which are separated
by line ends. With -r, FILE can be a directory, and the current one if none is
given. Without -r, the standard input is read if no FILE is given, or for `-`.

Patterns:
  -E, --extended-regexp     extended regular expressions
  -F, --fixed-strings       plain text
  -G, --basic-regexp        basic regular expressions (the default)
  -P, --perl-regexp         regular expressions of Perl
  -e, --regexp=PATTERNS     use PATTERNS, also several times
  -f, --file=FILE           take patterns from FILE
  -i, --ignore-case         ignore the difference between a and A
  -w, --word-regexp         match only whole words
  -x, --line-regexp         match only whole lines
  -v, --invert-match        select the lines that do not match

Output:
  -c, --count               print only the number of selected lines per file
  -l, --files-with-matches  print only the names of files with selected lines
  -L, --files-without-match print only the names of files without any
  -o, --only-matching       print only the parts that match, each on a line
  -m, --max-count=NUM       stop after NUM selected lines per file
  -q, --quiet, --silent     print nothing, only set the exit status
  -s, --no-messages         do not complain about files that cannot be read
  -n, --line-number         print the number of the line
  -b, --byte-offset         print where the line begins in the file
  -H, --with-filename       print the name of the file with each line
  -h, --no-filename         never print names of files
      --label=NAME          use NAME for the standard input
  -T, --initial-tab         align the lines with a tab
  -Z, --null                end names of files with a zero byte
  -z, --null-data           lines end with a zero byte, not a line end
  -A, --after-context=NUM   print NUM lines after each selected one
  -B, --before-context=NUM  print NUM lines before each selected one
  -C, -NUM, --context=NUM   print NUM lines before and after
      --color[=WHEN]        show matches in color: always, never, or auto
      --group-separator=SEP  print SEP between parts that are apart, not --
      --no-group-separator  print nothing between them
      --line-buffered       write after every line

Files:
  -r, --recursive           search directories, without following links
  -R, --dereference-recursive  the same, but follow links
      --include=GLOB        search only files whose name matches GLOB
      --exclude=GLOB        skip files whose name matches GLOB
      --exclude-from=FILE   skip files that match a pattern in FILE
      --exclude-dir=GLOB    skip directories whose name matches GLOB
  -a, --text                treat binary files as text
  -I                        skip binary files
      --binary-files=TYPE   treat binary files as binary, text, or without-match
  -d, --directories=ACTION  read, recurse, or skip directories
  -D, --devices=ACTION      read or skip devices, pipes, and sockets

The exit status is 0 if a line was selected, 1 if none was, and 2 after an error.
";

const KNOWN: Known = Known {
    short: "0123456789A:B:C:D:EFGHILPRTUVZabcd:e:f:hilm:noqrsuvwxyz",
    long: &[
        ("extended-regexp", 'E'),
        ("fixed-strings", 'F'),
        ("basic-regexp", 'G'),
        ("perl-regexp", 'P'),
        ("regexp=", 'e'),
        ("file=", 'f'),
        ("ignore-case", 'i'),
        ("word-regexp", 'w'),
        ("line-regexp", 'x'),
        ("invert-match", 'v'),
        ("count", 'c'),
        ("files-with-matches", 'l'),
        ("files-without-match", 'L'),
        ("only-matching", 'o'),
        ("max-count=", 'm'),
        ("quiet", 'q'),
        ("silent", 'q'),
        ("no-messages", 's'),
        ("line-number", 'n'),
        ("byte-offset", 'b'),
        ("with-filename", 'H'),
        ("no-filename", 'h'),
        ("label=", 'N'),
        ("initial-tab", 'T'),
        ("null", 'Z'),
        ("null-data", 'z'),
        ("after-context=", 'A'),
        ("before-context=", 'B'),
        ("context=", 'C'),
        ("group-separator=", 'S'),
        ("no-group-separator", 'O'),
        ("no-ignore-case", 'j'),
        ("unix-byte-offsets", 'u'),
        ("color=?", 'K'),
        ("colour=?", 'K'),
        ("line-buffered", 'g'),
        ("recursive", 'r'),
        ("dereference-recursive", 'R'),
        ("include=", 'p'),
        ("exclude=", 'X'),
        ("exclude-from=", 'Y'),
        ("exclude-dir=", 'W'),
        ("text", 'a'),
        ("binary-files=", 't'),
        ("binary", 'U'),
        ("directories=", 'd'),
        ("devices=", 'D'),
        ("help", '?'),
        ("version", 'V'),
    ],
    stops_early: false,
};

#[derive(Clone, Copy, Default, PartialEq)]
enum Show {
    #[default]
    Lines,
    Count,
    /// Names of files with, or without, selected lines.
    Names(bool),
    Nothing,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Binary {
    #[default]
    Binary,
    Text,
    Skip,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Directories {
    #[default]
    Read,
    Skip,
    Recurse,
}

#[derive(Default)]
struct Config {
    show: Show,
    invert: bool,
    only_matching: bool,
    max_count: Option<u64>,
    is_silent: bool,
    line_number: bool,
    byte_offset: bool,
    with_name: bool,
    never_name: bool,
    label: Option<Vec<u8>>,
    initial_tab: bool,
    null_after_name: bool,
    /// What lines end with.
    end: u8,
    before: usize,
    after: usize,
    has_context: bool,
    /// What is printed between parts that are apart.
    group_separator: Option<Vec<u8>>,
    color: bool,
    colors: Colors,
    /// The device and the number of the file that the output goes to.
    output_file: Option<(u64, u64)>,
    line_buffered: bool,
    follow: bool,
    binary: Binary,
    directories: Directories,
    skip_devices: Option<bool>,
    /// Patterns for names, and whether they include.
    names: Vec<(Vec<u8>, bool)>,
    exclude_dirs: Vec<Vec<u8>>,
}

/// The colors of `GREP_COLORS`.
struct Colors {
    selected: String,
    context: String,
    name: String,
    line: String,
    offset: String,
    separator: String,
    /// Whether the rest of the line is not cleared.
    keeps_line: bool,
}

impl Default for Colors {
    fn default() -> Self {
        Self {
            selected: String::from("01;31"),
            context: String::from("01;31"),
            name: String::from("35"),
            line: String::from("32"),
            offset: String::from("32"),
            separator: String::from("36"),
            keeps_line: false,
        }
    }
}

impl Colors {
    fn from_environment() -> Self {
        let mut colors = Self::default();
        if let Ok(color) = env::var("GREP_COLOR")
            && !color.is_empty()
        {
            eprintln!(
                "grep: warning: GREP_COLOR='{color}' is deprecated; use GREP_COLORS='mt={color}'"
            );
            (colors.selected, colors.context) = (color.clone(), color);
        }
        let all = env::var("GREP_COLORS").unwrap_or_default();
        for part in all.split(':') {
            let (name, color) = part.split_once('=').unwrap_or((part, ""));
            let place = match name {
                "mt" => {
                    colors.selected = color.into();
                    &mut colors.context
                }
                "ms" => &mut colors.selected,
                "mc" => &mut colors.context,
                "fn" => &mut colors.name,
                "ln" => &mut colors.line,
                "bn" => &mut colors.offset,
                "se" => &mut colors.separator,
                "ne" => {
                    colors.keeps_line = true;
                    continue;
                }
                _ => continue,
            };
            *place = color.into();
        }
        colors
    }
}

struct Matcher {
    regexes: Vec<Regex>,
    /// Whether a whole piece of a file can be searched at once.
    in_lines: bool,
}

impl Matcher {
    fn new(patterns: &[Vec<u8>], fixed: bool, mut options: Options) -> Result<Self, String> {
        let is_reference = |pair: &[u8]| pair[0] == b'\\' && (b'1'..=b'9').contains(&pair[1]);
        let is_separate = options.syntax == Syntax::Perl
            || !fixed
                && patterns
                    .iter()
                    .any(|text| text.windows(2).any(is_reference));
        let regexes = if is_separate {
            let build = |pattern: &Vec<u8>| Regex::new(pattern, options);
            patterns.iter().map(build).collect::<Result<Vec<_>, _>>()?
        } else if fixed {
            options.syntax = Syntax::Extended;
            let escaped: Vec<_> = patterns.iter().map(|text| protect(text)).collect();
            vec![Regex::new(&escaped.join(&b'|'), options)?]
        } else {
            let separator: &[u8] = match options.syntax {
                Syntax::Basic => b"\\|",
                _ => b"|",
            };
            // Errors such as open groups have to be found before the patterns are joined.
            if patterns.len() > 1 {
                for pattern in patterns {
                    Regex::new(pattern, options)?;
                }
            }
            vec![Regex::new(&patterns.join(separator), options)?]
        };
        let in_lines = options.in_lines && !regexes.iter().any(Regex::is_slow);
        Ok(Self { regexes, in_lines })
    }

    /// The first of the longest matches.
    fn find_at(&self, text: &[u8], start: usize) -> Option<Span> {
        let spans = self
            .regexes
            .iter()
            .filter_map(|regex| regex.find_at(text, start));
        spans.min_by_key(|(start, end)| (*start, usize::MAX - end))
    }
}

/// Protects the characters with a meaning in extended expressions.
fn protect(text: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(text.len());
    for byte in text {
        if b"\\.[]{}()*+?^$|".contains(byte) {
            escaped.push(b'\\');
        }
        escaped.push(*byte);
    }
    escaped
}

struct Grep {
    config: Config,
    matcher: Matcher,
    output: BufWriter<StdoutLock<'static>>,
    has_selected: bool,
    has_failed: bool,
    /// Whether some lines were printed, so that the next group needs a separator.
    has_printed: bool,
    /// What the last file was read into.
    buffer: Vec<u8>,
}

/// A piece of a file that is being searched.
struct Piece<'a> {
    name: &'a [u8],
    text: &'a [u8],
    /// Where the text begins in the file.
    offset: u64,
}

/// What is known about a file so far.
struct Progress {
    selected: u64,
    /// The number of the line at `counted`.
    line: u64,
    counted: usize,
    /// Up to here everything was printed that belongs to the context.
    printed: usize,
    /// How many lines still belong to the context of the last one.
    after_left: usize,
    is_binary: bool,
    /// Whether lines of this file that match were left out, because they are no text.
    has_hidden: bool,
    has_shown: bool,
    /// Whether lines were left out after the last printed one.
    has_gap: bool,
    /// Whether only the context of the last line is still wanted.
    is_last: bool,
    is_done: bool,
    /// Where the last line that is searched ends in the file.
    last_end: u64,
}

impl Grep {
    fn complain(&mut self, name: &[u8], message: &str) {
        self.has_failed = true;
        if !self.config.is_silent {
            let _ = self.output.flush();
            eprintln!("grep: {}: {message}", String::from_utf8_lossy(name));
        }
    }

    fn color(&mut self, color: fn(&Colors) -> &String, text: &[u8]) -> io::Result<()> {
        let color = color(&self.config.colors);
        if !self.config.color || text.is_empty() || color.is_empty() {
            return self.output.write_all(text);
        }
        let clear = match self.config.colors.keeps_line {
            true => "",
            false => "\x1b[K",
        };
        write!(self.output, "\x1b[{color}m{clear}")?;
        self.output.write_all(text)?;
        write!(self.output, "\x1b[m{clear}")
    }

    fn print_name(&mut self, name: &[u8], after: u8) -> io::Result<()> {
        self.color(|colors| &colors.name, name)?;
        match (self.config.null_after_name, after) {
            (true, _) => self.output.write_all(b"\0"),
            (false, b'\n') => self.output.write_all(b"\n"),
            (false, _) => self.color(|colors| &colors.separator, &[after]),
        }
    }

    /// Prints what comes before a line, or before a match with `-o`.
    fn print_head(
        &mut self,
        piece: &Piece<'_>,
        at: usize,
        progress: &mut Progress,
        separator: u8,
    ) -> io::Result<()> {
        if self.config.with_name {
            self.print_name(piece.name, separator)?;
        }
        if self.config.line_number {
            if at >= progress.counted {
                let between = &piece.text[progress.counted..at];
                progress.line += memchr_iter(self.config.end, between).count() as u64;
                progress.counted = at;
            }
            let width = if self.config.initial_tab { 2 } else { 0 };
            let number = format!("{:width$}", progress.line);
            self.color(|colors| &colors.line, number.as_bytes())?;
            self.color(|colors| &colors.separator, &[separator])?;
        }
        if self.config.byte_offset {
            let width = if self.config.initial_tab { 2 } else { 0 };
            let offset = format!("{:width$}", piece.offset + at as u64);
            self.color(|colors| &colors.offset, offset.as_bytes())?;
            self.color(|colors| &colors.separator, &[separator])?;
        }
        let has_head = self.config.with_name || self.config.line_number || self.config.byte_offset;
        if self.config.initial_tab && has_head {
            self.output.write_all(b"\t")?;
        }
        Ok(())
    }

    /// Prints a line, or with `-o` the matches in it.
    fn print_line(
        &mut self,
        piece: &Piece<'_>,
        (start, end): Span,
        is_selected: bool,
        progress: &mut Progress,
    ) -> io::Result<()> {
        progress.printed = end;
        progress.has_gap = false;
        let separator = if is_selected { b':' } else { b'-' };
        let line = &piece.text[start..end];
        let line = line.strip_suffix(&[self.config.end]).unwrap_or(line);
        let shows_matches = is_selected != self.config.invert;
        if self.config.only_matching {
            let mut at = 0;
            while shows_matches && !self.config.invert && at <= line.len() {
                let Some((from, to)) = self.matcher.find_at(line, at) else {
                    break;
                };
                if from == to {
                    at = to + regex::char_len(line, to);
                    continue;
                }
                at = to;
                self.print_head(piece, start + from, progress, separator)?;
                self.color(|colors| &colors.selected, &line[from..to])?;
                self.output.write_all(&[self.config.end])?;
            }
        } else {
            self.print_head(piece, start, progress, separator)?;
            let mut at = 0;
            while self.config.color && shows_matches {
                let Some((from, to)) = self.matcher.find_at(line, at) else {
                    break;
                };
                if from == to {
                    let next = (to + regex::char_len(line, to)).min(line.len());
                    if to >= line.len() {
                        break;
                    }
                    self.output.write_all(&line[at..next])?;
                    at = next;
                    continue;
                }
                self.output.write_all(&line[at..from])?;
                let color: fn(&Colors) -> &String = match is_selected {
                    true => |colors| &colors.selected,
                    false => |colors| &colors.context,
                };
                self.color(color, &line[from..to])?;
                at = to;
            }
            self.output.write_all(&line[at..])?;
            self.output.write_all(&[self.config.end])?;
        }
        if self.config.line_buffered {
            self.output.flush()?;
        }
        Ok(())
    }

    fn line_end(&self, text: &[u8], start: usize) -> usize {
        memchr(self.config.end, &text[start..]).map_or(text.len(), |len| start + len + 1)
    }

    /// The first line from `start` on that has a match.
    fn next_match(&self, text: &[u8], start: usize) -> Option<Span> {
        if !self.matcher.in_lines {
            let mut start = start;
            while start < text.len() {
                let end = self.line_end(text, start);
                let line = &text[start..end];
                let line = line.strip_suffix(&[self.config.end]).unwrap_or(line);
                if self
                    .matcher
                    .regexes
                    .iter()
                    .any(|regex| regex.is_match(line))
                {
                    return Some((start, end));
                }
                start = end;
            }
            return None;
        }
        if start >= text.len() {
            return None;
        }
        let (at, _) = self.matcher.find_at(text, start)?;
        // There is no line after the last line end.
        if at == text.len() && text.ends_with(&[self.config.end]) {
            return None;
        }
        let line_start =
            memrchr(self.config.end, &text[start..at]).map_or(start, |at| start + at + 1);
        Some((line_start, self.line_end(text, at)))
    }

    /// Prints the lines before a selected one that belong to its context.
    fn print_before(
        &mut self,
        piece: &Piece<'_>,
        start: usize,
        progress: &mut Progress,
    ) -> io::Result<()> {
        let mut from = start;
        for _ in 0..self.config.before {
            if from <= progress.printed {
                break;
            }
            let before = &piece.text[progress.printed..from - 1];
            from = memrchr(self.config.end, before)
                .map_or(progress.printed, |at| progress.printed + at + 1);
        }
        let is_apart = from > progress.printed || progress.has_gap || !progress.has_shown;
        if self.config.has_context
            && is_apart
            && self.has_printed
            && let Some(separator) = self.config.group_separator.clone()
        {
            self.color(|colors| &colors.separator, &separator)?;
            self.output.write_all(b"\n")?;
        }
        while from < start {
            let end = self.line_end(piece.text, from);
            self.print_line(piece, (from, end), false, progress)?;
            from = end;
        }
        Ok(())
    }

    /// Prints the lines up to `end` that belong to the context of the last selected line.
    fn print_after(
        &mut self,
        piece: &Piece<'_>,
        end: usize,
        progress: &mut Progress,
    ) -> io::Result<()> {
        while progress.after_left > 0 && progress.printed < end {
            progress.after_left -= 1;
            let start = progress.printed;
            let line_end = self.line_end(piece.text, start);
            self.print_line(piece, (start, line_end), false, progress)?;
        }
        Ok(())
    }

    /// Searches the lines from `start` on.
    fn search_piece(
        &mut self,
        piece: &Piece<'_>,
        start: usize,
        progress: &mut Progress,
    ) -> io::Result<()> {
        let text = piece.text;
        if progress.is_last {
            return self.print_after(piece, text.len(), progress);
        }
        let mut at = start;
        let mut found = self.next_match(text, at);
        while at < text.len() {
            let line = match (self.config.invert, found) {
                (false, Some(line)) => line,
                (false, None) => break,
                (true, _) => {
                    let line = (at, self.line_end(text, at));
                    if found.is_some_and(|(start, _)| start == at) {
                        at = line.1;
                        found = self.next_match(text, at);
                        continue;
                    }
                    line
                }
            };
            progress.selected += 1;
            self.has_selected = true;
            match self.config.show {
                Show::Count => {}
                Show::Names(_) | Show::Nothing => {
                    progress.is_done = true;
                    return Ok(());
                }
                Show::Lines => {
                    let is_text = self.config.binary == Binary::Text
                        || !progress.is_binary && self.config.only_matching
                        || !progress.is_binary
                            && std::str::from_utf8(&text[line.0..line.1]).is_ok();
                    if progress.is_binary && !is_text {
                        progress.has_hidden = true;
                        progress.is_done = true;
                        return Ok(());
                    }
                    if is_text {
                        self.print_after(piece, line.0, progress)?;
                        self.print_before(piece, line.0, progress)?;
                        self.print_line(piece, line, true, progress)?;
                        progress.has_shown = true;
                        self.has_printed = true;
                        progress.after_left = self.config.after;
                    } else {
                        progress.has_hidden = true;
                    }
                }
            }
            at = line.1;
            if self
                .config
                .max_count
                .is_some_and(|max| progress.selected >= max)
            {
                progress.is_last = true;
                progress.last_end = piece.offset + at as u64;
                break;
            }
            if !self.config.invert {
                found = self.next_match(text, at);
            }
        }
        self.print_after(piece, text.len(), progress)?;
        progress.is_done = progress.is_last && progress.after_left == 0;
        Ok(())
    }

    fn search(&mut self, name: &[u8], input: &mut dyn Read, is_file: bool) -> io::Result<()> {
        /// More than this is only needed for very long lines.
        const MOST: usize = 1 << 22;
        let mut buffer = std::mem::take(&mut self.buffer);
        let result = self.search_with(&mut buffer, name, input, is_file);
        if buffer.len() <= MOST {
            self.buffer = buffer;
        }
        result
    }

    /// The buffer can have something of the last file in it, because clearing it would take longer than
    /// searching a small one.
    fn search_with(
        &mut self,
        buffer: &mut Vec<u8>,
        name: &[u8],
        input: &mut dyn Read,
        is_file: bool,
    ) -> io::Result<()> {
        const PIECE: usize = 1 << 18;
        // How much of the buffer belongs to this file.
        let mut filled = 0;
        // The lines before this place were searched, and are kept only for the context.
        let mut searched = 0;
        let mut offset = 0;
        let mut progress = Progress {
            selected: 0,
            line: 1,
            counted: 0,
            printed: 0,
            after_left: 0,
            is_binary: false,
            has_hidden: false,
            has_shown: false,
            has_gap: false,
            is_last: self.config.max_count == Some(0),
            is_done: self.config.max_count == Some(0),
            last_end: 0,
        };
        while !progress.is_done {
            if !is_file {
                self.output.flush()?;
            }
            let before = filled;
            let room = before + PIECE.max(before);
            if buffer.len() < room {
                buffer.resize(room, 0);
            }
            let len = loop {
                match input.read(&mut buffer[before..room]) {
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    result => break result,
                }
            };
            let len = match len {
                Ok(len) => len,
                Err(err) => {
                    self.complain(name, &describe(&err));
                    break;
                }
            };
            filled = before + len;
            if self.config.end == b'\n' && !progress.is_binary {
                progress.is_binary = memchr(0, &buffer[before..filled]).is_some();
                if progress.is_binary && self.config.binary == Binary::Skip {
                    return Ok(());
                }
            }
            // Zero bytes end lines, too, where lines are not printed.
            if progress.is_binary && self.config.binary == Binary::Binary {
                for byte in &mut buffer[before..filled] {
                    if *byte == 0 {
                        *byte = b'\n';
                    }
                }
            }
            let is_end = len == 0;
            let end = if is_end {
                filled
            } else {
                match memrchr(self.config.end, &buffer[before..filled]) {
                    Some(at) => before + at + 1,
                    None => continue,
                }
            };
            let piece = Piece {
                name,
                text: &buffer[..end],
                offset,
            };
            self.search_piece(&piece, searched, &mut progress)?;
            if is_end {
                break;
            }
            // Keeps the lines that can still belong to the context of the next one.
            let mut keep = end;
            for _ in 0..self.config.before {
                if keep <= progress.printed {
                    break;
                }
                keep = memrchr(self.config.end, &buffer[..keep - 1]).map_or(0, |at| at + 1);
            }
            let keep = keep.max(progress.printed.min(end));
            if self.config.line_number && keep > progress.counted {
                let between = &buffer[progress.counted..keep];
                progress.line += memchr_iter(self.config.end, between).count() as u64;
                progress.counted = keep;
            }
            // Lines were counted beyond the context only if they were printed, too.
            let gone = keep.min(if self.config.line_number {
                progress.counted
            } else {
                keep
            });
            buffer.copy_within(gone..filled, 0);
            filled -= gone;
            offset += gone as u64;
            searched = end - gone;
            progress.counted = progress.counted.saturating_sub(gone);
            progress.has_gap |= gone > progress.printed;
            progress.printed = progress.printed.saturating_sub(gone);
        }
        // Others may want to read what follows.
        let unread = (offset + filled as u64).saturating_sub(progress.last_end);
        if name == self.input_name() && progress.is_last && unread > 0 {
            // SAFETY: The call only moves the place where the input is read.
            unsafe { libc::lseek(0, -(unread as i64), libc::SEEK_CUR) };
        }
        if progress.has_hidden && self.config.binary == Binary::Binary {
            self.output.flush()?;
            eprintln!(
                "grep: {}: binary file matches",
                String::from_utf8_lossy(name)
            );
        }
        match self.config.show {
            Show::Count => {
                if self.config.with_name {
                    self.print_name(name, b':')?;
                }
                writeln!(self.output, "{}", progress.selected)?;
            }
            Show::Names(wanted) if wanted == (progress.selected > 0) => {
                self.print_name(name, b'\n')?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether a file or directory is left out because of its name.
    fn is_excluded(&self, name: &[u8], is_directory: bool) -> bool {
        let options = glob::Options::default();
        let base = name
            .rsplit(|byte| *byte == b'/')
            .find(|part| !part.is_empty())
            .unwrap_or(name);
        let fits =
            |pattern: &[u8]| matches(pattern, base, options) || matches(pattern, name, options);
        if is_directory {
            let patterns = &self.config.exclude_dirs;
            return patterns
                .iter()
                .any(|pattern| fits(pattern.strip_suffix(b"/").unwrap_or(pattern)));
        }
        // The last pattern that fits decides, and otherwise the first one.
        let last = self
            .config
            .names
            .iter()
            .rev()
            .find(|(pattern, _)| fits(pattern));
        match last {
            Some((_, includes)) => !includes,
            None => self
                .config
                .names
                .first()
                .is_some_and(|(_, includes)| *includes),
        }
    }

    fn input_name(&self) -> &[u8] {
        let label = self.config.label.as_deref();
        label.unwrap_or(b"(standard input)")
    }

    /// Whether lines would be added to the file that is read, without an end.
    fn is_output(&mut self, name: &[u8], info: &fs::Metadata) -> bool {
        let is_same = self.config.output_file == Some((info.dev(), info.ino()))
            && self.config.show == Show::Lines
            && self.config.max_count.is_none_or(|max| max > 1);
        if is_same {
            self.complain(name, "input file is also the output");
        }
        is_same
    }

    fn search_input(&mut self) -> io::Result<()> {
        let name = self.input_name().to_vec();
        if self.config.output_file.is_some()
            && let Ok(input) = io::stdin().as_fd().try_clone_to_owned()
            && let Ok(info) = fs::File::from(input).metadata()
            && self.is_output(&name, &info)
        {
            return Ok(());
        }
        self.search(&name, &mut io::stdin().lock(), false)
    }

    /// `kind` is there if a directory has said it already.
    fn search_path(
        &mut self,
        name: &[u8],
        is_given: bool,
        kind: Option<fs::FileType>,
    ) -> io::Result<()> {
        let place = path(name);
        let mut info = None;
        // To compare the file with the output, more is needed.
        if kind.is_none() || self.config.output_file.is_some() {
            let result = if is_given || self.config.follow {
                fs::metadata(&place)
            } else {
                fs::symlink_metadata(&place)
            };
            match result {
                Ok(found) => info = Some(found),
                Err(err) => {
                    self.complain(name, &describe(&err));
                    return Ok(());
                }
            }
        }
        let known = info.as_ref().map(fs::Metadata::file_type).or(kind);
        let Some(kind) = known else {
            return Ok(());
        };
        if self.is_excluded(name, kind.is_dir()) {
            return Ok(());
        }
        if kind.is_dir() {
            match self.config.directories {
                Directories::Skip => {}
                Directories::Read => {
                    // Not an error, as nothing was asked that cannot be done.
                    let had_failed = self.has_failed;
                    self.complain(name, "Is a directory");
                    self.has_failed = had_failed || !self.has_selected;
                }
                Directories::Recurse => return self.search_directory(name),
            }
            return Ok(());
        }
        let is_device =
            kind.is_char_device() || kind.is_block_device() || kind.is_fifo() || kind.is_socket();
        if kind.is_symlink() || is_device && self.config.skip_devices.unwrap_or(!is_given) {
            return Ok(());
        }
        if info.is_some_and(|info| self.is_output(name, &info)) {
            return Ok(());
        }
        let mut file = match fs::File::open(&place) {
            Ok(file) => file,
            Err(err) => {
                self.complain(name, &describe(&err));
                return Ok(());
            }
        };
        self.search(name, &mut file, kind.is_file())
    }

    fn search_directory(&mut self, name: &[u8]) -> io::Result<()> {
        self.config.with_name = !self.config.never_name;
        let mut open = vec![VecDeque::from([(name.to_vec(), None)])];
        // The directories above, to notice links that lead back.
        let mut above: Vec<(u64, u64)> = Vec::new();
        while let Some(names) = open.last_mut() {
            let Some((name, kind)) = names.pop_front() else {
                open.pop();
                above.pop();
                continue;
            };
            let is_directory = match self.config.follow {
                _ if open.len() == 1 => true,
                true => fs::metadata(path(&name)).is_ok_and(|info| info.is_dir()),
                false => kind.is_some_and(|kind: fs::FileType| kind.is_dir()),
            };
            if !is_directory {
                self.search_path(&name, false, kind)?;
                if self.config.show == Show::Nothing && self.has_selected {
                    return Ok(());
                }
                continue;
            }
            if open.len() > 1 && self.is_excluded(&name, true) {
                continue;
            }
            let place = path(if name.is_empty() { b"." } else { &name });
            let id = fs::metadata(&place)
                .map(|info| (info.dev(), info.ino()))
                .unwrap_or_default();
            if above.contains(&id) {
                eprintln!(
                    "grep: {}: warning: recursive directory loop",
                    String::from_utf8_lossy(&name)
                );
                continue;
            }
            let entries =
                match fs::read_dir(&place).and_then(Iterator::collect::<io::Result<Vec<_>>>) {
                    Ok(entries) => entries,
                    Err(err) => {
                        self.complain(&name, &describe(&err));
                        continue;
                    }
                };
            let mut names: Vec<_> = entries
                .iter()
                .map(|entry| {
                    // A link has to be followed first.
                    let kind = match self.config.follow {
                        true => None,
                        false => entry.file_type().ok(),
                    };
                    let entry = entry.file_name();
                    if name.is_empty() {
                        return (entry.into_vec(), kind);
                    }
                    let separator: &[u8] = if name.ends_with(b"/") { b"" } else { b"/" };
                    ([&name, separator, entry.as_bytes()].concat(), kind)
                })
                .collect();
            names.sort_by(|one, other| one.0.cmp(&other.0));
            above.push(id);
            open.push(names.into());
        }
        Ok(())
    }
}

fn number(text: &[u8], what: &str) -> Result<usize, String> {
    let text = String::from_utf8_lossy(text);
    let is_number = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if !is_number {
        return Err(format!("{text}: invalid {what}"));
    }
    Ok(text.parse().unwrap_or(usize::MAX))
}

fn choice<T: Copy>(option: &str, text: &[u8], known: &[(&str, T)]) -> Result<T, String> {
    let found = known.iter().find(|(name, _)| name.as_bytes() == text);
    found.map(|(_, value)| *value).ok_or_else(|| {
        format!(
            "invalid argument '{}' for '--{option}'",
            String::from_utf8_lossy(text)
        )
    })
}

fn read_lines(name: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut text = Vec::new();
    let result = match name {
        b"-" => io::stdin().read_to_end(&mut text),
        _ => fs::File::open(path(name)).and_then(|mut file| file.read_to_end(&mut text)),
    };
    result.map_err(|err| format!("{}: {}", String::from_utf8_lossy(name), describe(&err)))?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let text = text.strip_suffix(b"\n").unwrap_or(&text);
    Ok(text
        .split(|byte| *byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect())
}

fn run() -> Result<ExitCode, String> {
    let found = KNOWN.parse(args::all()).map_err(|err| {
        format!("{err}\nUsage: grep [OPTION]... PATTERNS [FILE]...\nTry 'grep --help' for more information.")
    })?;
    let called = env::args_os().next().unwrap_or_default();
    let called = called
        .as_bytes()
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or_default();
    let mut syntax = if called == b"egrep" {
        Syntax::Extended
    } else {
        Syntax::Basic
    };
    let mut fixed = called == b"fgrep";
    let mut patterns: Option<Vec<Vec<u8>>> = None;
    let mut config = Config {
        end: b'\n',
        ..Config::default()
    };
    let mut options = Options::default();
    let mut kinds = Vec::new();
    let mut with_name = None;
    let (mut before, mut after, mut context) = (None, None, None);
    let mut separator = Some(b"--".to_vec());
    let mut digits: Option<usize> = None;
    let mut is_recursive = false;
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        if !letter.is_ascii_digit() {
            digits = None;
        }
        if matches!(letter, 'E' | 'F' | 'G' | 'P') {
            kinds.push(letter);
        }
        match letter {
            'E' => (syntax, fixed) = (Syntax::Extended, false),
            'F' => fixed = true,
            'G' => (syntax, fixed) = (Syntax::Basic, false),
            'P' => (syntax, fixed) = (Syntax::Perl, false),
            'e' => {
                let lines = value.split(|byte| *byte == b'\n').map(<[u8]>::to_vec);
                patterns.get_or_insert_default().extend(lines);
            }
            'f' => patterns.get_or_insert_default().extend(read_lines(&value)?),
            'i' | 'y' => options.ignore_case = true,
            'j' => options.ignore_case = false,
            'w' => options.word = true,
            'x' => options.whole = true,
            'v' => config.invert = true,
            'c' => config.show = Show::Count,
            'l' => config.show = Show::Names(true),
            'L' => config.show = Show::Names(false),
            'q' => config.show = Show::Nothing,
            'o' => config.only_matching = true,
            // As in GNU `grep`, a negative number means no limit.
            'm' if value.starts_with(b"-") => config.max_count = None,
            'm' => config.max_count = Some(number(&value, "max count")? as u64),
            's' => config.is_silent = true,
            'n' => config.line_number = true,
            'b' => config.byte_offset = true,
            'H' => with_name = Some(true),
            'h' => with_name = Some(false),
            'N' => config.label = Some(value),
            'T' => config.initial_tab = true,
            'Z' => config.null_after_name = true,
            'z' => config.end = 0,
            'A' => after = Some(number(&value, "context length argument")?),
            'B' => before = Some(number(&value, "context length argument")?),
            'C' => context = Some(number(&value, "context length argument")?),
            'S' => separator = Some(value),
            'O' => separator = None,
            '0'..='9' => {
                let digit = letter as usize - '0' as usize;
                let so_far = digits.unwrap_or(0).saturating_mul(10).saturating_add(digit);
                digits = Some(so_far);
                context = digits;
            }
            'K' => {
                let is_dumb = env::var_os("TERM").is_none_or(|term| term == "dumb");
                let auto = io::stdout().is_terminal() && !is_dumb;
                let known = [
                    ("always", true),
                    ("never", false),
                    ("auto", auto),
                    ("", auto),
                ];
                config.color = choice("color", &value, &known)?;
            }
            'g' => config.line_buffered = true,
            'r' | 'R' => {
                config.directories = Directories::Recurse;
                config.follow = letter == 'R';
                is_recursive = true;
            }
            'p' => config.names.push((value, true)),
            'X' => config.names.push((value, false)),
            'Y' => {
                let lines = read_lines(&value)?
                    .into_iter()
                    .filter(|line| !line.is_empty());
                config.names.extend(lines.map(|line| (line, false)));
            }
            'W' => config.exclude_dirs.push(value),
            'a' => config.binary = Binary::Text,
            'I' => config.binary = Binary::Skip,
            't' => {
                let known = [
                    ("binary", Binary::Binary),
                    ("text", Binary::Text),
                    ("without-match", Binary::Skip),
                ];
                config.binary = choice("binary-files", &value, &known)?;
            }
            'd' => {
                let known = [
                    ("read", Directories::Read),
                    ("recurse", Directories::Recurse),
                    ("skip", Directories::Skip),
                ];
                config.directories = choice("directories", &value, &known)?;
                is_recursive = config.directories == Directories::Recurse;
            }
            'D' => {
                config.skip_devices = Some(choice(
                    "devices",
                    &value,
                    &[("read", false), ("skip", true)],
                )?)
            }
            '?' => {
                print!("{HELP}");
                return Ok(ExitCode::SUCCESS);
            }
            'V' => {
                println!(
                    "grep (ristux) {}, compatible with GNU grep 3.11",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(ExitCode::SUCCESS);
            }
            _ => {}
        }
    }
    let mut files = found.rest;
    let patterns = match patterns {
        Some(patterns) => patterns,
        None if files.is_empty() => {
            return Err(String::from(
                "no pattern given\nUsage: grep [OPTION]... PATTERNS [FILE]...\nTry 'grep --help' for more information.",
            ));
        }
        None => files
            .remove(0)
            .split(|byte| *byte == b'\n')
            .map(<[u8]>::to_vec)
            .collect(),
    };
    config.before = before.or(context).unwrap_or(0);
    config.after = after.or(context).unwrap_or(0);
    config.has_context = before.or(after).or(context).is_some();
    config.group_separator = separator;
    // The last one counts, except for expressions of Perl.
    if kinds.contains(&'P') && kinds.iter().any(|kind| *kind != 'P') {
        return Err(String::from("conflicting matchers specified"));
    }
    if syntax == Syntax::Perl && patterns.len() > 1 {
        return Err(String::from("the -P option only supports a single pattern"));
    }
    if config.color {
        config.colors = Colors::from_environment();
    }
    if let Ok(output) = io::stdout().as_fd().try_clone_to_owned()
        && let Ok(info) = fs::File::from(output).metadata()
        && info.is_file()
    {
        config.output_file = Some((info.dev(), info.ino()));
    }
    if syntax == Syntax::Extended && !fixed {
        for pattern in &patterns {
            let sign = pattern.iter().find(|byte| **byte != b'(' && **byte != b'^');
            if let Some(sign @ (b'*' | b'+' | b'?')) = sign {
                eprintln!(
                    "grep: warning: {} at start of expression",
                    char::from(*sign)
                );
            }
        }
    }
    // Directories turn it on, too.
    config.with_name = with_name.unwrap_or(files.len() > 1);
    config.never_name = with_name == Some(false);
    options.syntax = syntax;
    options.is_multi_line = config.end == b'\n';
    options.in_lines = config.end == b'\n';
    let matcher = if patterns.is_empty() {
        Matcher {
            regexes: Vec::new(),
            in_lines: false,
        }
    } else {
        Matcher::new(&patterns, fixed, options)?
    };
    let mut grep = Grep {
        config,
        matcher,
        output: BufWriter::with_capacity(1 << 16, io::stdout().lock()),
        has_selected: false,
        has_failed: false,
        has_printed: false,
        buffer: Vec::new(),
    };
    let result = if files.is_empty() && is_recursive {
        grep.search_directory(b"")
    } else if files.is_empty() {
        grep.search_input()
    } else {
        files.iter().try_for_each(|name| {
            if grep.config.show == Show::Nothing && grep.has_selected {
                return Ok(());
            }
            match name.as_slice() {
                b"-" => grep.search_input(),
                _ => grep.search_path(name, true, None),
            }
        })
    };
    let result = result.and_then(|()| grep.output.flush());
    if let Err(err) = result {
        return Err(format!("write error: {}", describe(&err)));
    }
    if regex::gave_up() {
        eprintln!("grep: the search took too long for some lines, which may be missing");
        grep.has_failed = true;
    }
    let is_quiet = grep.config.show == Show::Nothing;
    Ok(match (grep.has_selected, grep.has_failed) {
        (true, true) if is_quiet => ExitCode::SUCCESS,
        (_, true) => ExitCode::from(2),
        (true, false) => ExitCode::SUCCESS,
        (false, false) => ExitCode::FAILURE,
    })
}

fn main() -> ExitCode {
    end_with_reader();
    regex::use_locale();
    run().unwrap_or_else(|err| {
        eprintln!("grep: {err}");
        ExitCode::from(2)
    })
}
