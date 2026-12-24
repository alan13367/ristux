//! `git grep`: finds lines in the files that Git knows, or in those of a commit.

use std::{
    io::Write,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
};
use ristux_programs::regex::{Options, Regex, Syntax};

use crate::{
    changes::{Filter, MODULE},
    index::Index,
    names::{quote, relative},
    options::wants_color,
    patch::{is_binary, lines_of},
    repository::Git,
    revisions::unknown,
    state::{State, Untracked},
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

const KNOWN: Known = Known {
    usage: "git grep [<options>] [-e] <pattern> [<rev>...] [[--] <path>...]

    --[no-]cached         search in index instead of in the work tree
    --no-index            find in contents not managed by git
    --index               opposite of --no-index
    --[no-]untracked      search in both tracked and untracked files
    --[no-]exclude-standard
                          ignore files specified via '.gitignore'
    --[no-]recurse-submodules
                          recursively search in each submodule

    -v, --[no-]invert-match
                          show non-matching lines
    -i, --[no-]ignore-case
                          case insensitive matching
    -w, --[no-]word-regexp
                          match patterns only at word boundaries
    -a, --[no-]text       process binary files as text
    -I                    don't match patterns in binary files
    --[no-]textconv       process binary files with textconv filters
    -r, --[no-]recursive  search in subdirectories (default)
    --max-depth <n>       descend at most <n> levels

    -E, --extended-regexp use extended POSIX regular expressions
    -G, --basic-regexp    use basic POSIX regular expressions (default)
    -F, --fixed-strings   interpret patterns as fixed strings
    -P, --perl-regexp     use Perl-compatible regular expressions

    -n, --[no-]line-number
                          show line numbers
    --[no-]column         show column number of first match
    -h                    don't show filenames
    -H                    show filenames
    --[no-]full-name      show filenames relative to top directory
    -l, --[no-]files-with-matches
                          show only filenames instead of matching lines
    --[no-]name-only      synonym for --files-with-matches
    -L, --[no-]files-without-match
                          show only the names of files without match
    -z, --[no-]null       print NUL after filenames
    -o, --[no-]only-matching
                          show only matching parts of a line
    -c, --[no-]count      show the number of matches instead of matching lines
    --[no-]color[=<when>] highlight matches
    --[no-]break          print empty line between matches from different files
    --[no-]heading        show filename only once above matches from same file

    -C, --[no-]context <n>
                          show <n> context lines before and after matches
    -B, --[no-]before-context <n>
                          show <n> context lines before matches
    -A, --[no-]after-context <n>
                          show <n> context lines after matches
    --[no-]threads <n>    use <n> worker threads
    -NUM                  shortcut for -C NUM
    -p, --[no-]show-function
                          show a line with the function name before matches
    -W, --[no-]function-context
                          show the surrounding function

    -f <file>             read patterns from file
    -e <pattern>          match <pattern>
    --and                 combine patterns specified with -e
    --[no-]or
    --[no-]not
    -q, --[no-]quiet      indicate hit with exit status without output
    --[no-]all-match      show only matches from files that match all patterns

    -O, --[no-]open-files-in-pager[=<pager>]
                          show matching files in the pager
    --[no-]ext-grep       allow calling of grep(1) (ignored by this build)
    -m, --[no-]max-count <n>
                          maximum number of results per file
",
    options: "/cached /index /untracked /exclude-standard /recurse-submodules v/invert-match \
              i/ignore-case w/word-regexp a/text I /textconv r/recursive /!max-depth= \
              E/!extended-regexp G/!basic-regexp F/!fixed-strings P/!perl-regexp n/line-number \
              /column h H /full-name l/files-with-matches /name-only L/files-without-match \
              z/null o/only-matching c/count /color? /break /heading C/context= \
              B/before-context= A/after-context= /threads= p/show-function W/function-context \
              f= e= /!and /or /not q/quiet /all-match O/open-files-in-pager? /ext-grep \
              m/max-count= #/number= /!open /!close",
    style: Style::Usual,
};

/// What a line has to have.
#[derive(Clone, Debug)]
enum Wanted {
    Pattern(usize),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Pattern(usize),
    And,
    Or,
    Not,
    Open,
    Close,
}

/// Reads `--or`, which binds less than `--and`. Patterns next to each other have one between.
fn read_or(parts: &mut &[Part]) -> Result<Wanted> {
    let mut left = read_and(parts)?;
    while let Some(part) = parts.first().filter(|part| **part != Part::Close) {
        if *part == Part::Or {
            *parts = &parts[1..];
        }
        left = Wanted::Or(Box::new(left), Box::new(read_and(parts)?));
    }
    Ok(left)
}

fn read_and(parts: &mut &[Part]) -> Result<Wanted> {
    let left = read_not(parts)?;
    if parts.first() != Some(&Part::And) {
        return Ok(left);
    }
    *parts = &parts[1..];
    if parts.is_empty() {
        return fatal("--and not followed by pattern expression");
    }
    Ok(Wanted::And(Box::new(left), Box::new(read_and(parts)?)))
}

fn read_not(parts: &mut &[Part]) -> Result<Wanted> {
    let Some((part, rest)) = parts.split_first() else {
        return fatal("not a pattern expression");
    };
    *parts = rest;
    match part {
        Part::Pattern(at) => Ok(Wanted::Pattern(*at)),
        Part::Not if parts.is_empty() => fatal("--not not followed by pattern expression"),
        Part::Not => Ok(Wanted::Not(Box::new(read_not(parts)?))),
        Part::Open => {
            let inner = read_or(parts)?;
            if parts.first() != Some(&Part::Close) {
                return fatal("unmatched ( for expression group");
            }
            *parts = &parts[1..];
            Ok(inner)
        }
        Part::And => fatal("--and not preceded by pattern expression"),
        _ => fatal("not a pattern expression"),
    }
}

/// How the lines are shown.
struct Look {
    is_inverted: bool,
    shows_names: bool,
    only_names: bool,
    only_others: bool,
    counts: bool,
    is_quiet: bool,
    only_matching: bool,
    line_numbers: bool,
    column: bool,
    with_null: bool,
    heading: bool,
    breaks: bool,
    before: usize,
    after: usize,
    function: bool,
    whole_function: bool,
    most: Option<usize>,
    all_match: bool,
    binary_as_text: bool,
    skips_binary: bool,
    color: bool,
}

/// The patterns, ready to use. Each thread has its own.
struct Matcher {
    regexes: Vec<Regex>,
    wanted: Wanted,
    /// The patterns that `--or` joins, for `--all-match`.
    choices: Vec<Wanted>,
    /// One of the patterns is enough, so that lines without any can be skipped quickly.
    is_plain: bool,
}

fn compile(patterns: &[BString], options: Options, wanted: &Wanted) -> Result<Matcher> {
    fn split(wanted: &Wanted, found: &mut Vec<Wanted>) {
        match wanted {
            Wanted::Or(one, other) => {
                split(one, found);
                split(other, found);
            }
            other => found.push(other.clone()),
        }
    }
    let mut regexes = Vec::new();
    for pattern in patterns {
        match Regex::new(pattern, options) {
            Ok(regex) => regexes.push(regex),
            Err(why) => return fatal(format!("command line, '{pattern}': {why}")),
        }
    }
    let mut choices = Vec::new();
    split(wanted, &mut choices);
    let is_plain = choices.iter().all(|one| matches!(one, Wanted::Pattern(_)))
        && !regexes.iter().any(Regex::is_slow);
    Ok(Matcher {
        regexes,
        wanted: wanted.clone(),
        choices,
        is_plain,
    })
}

impl Matcher {
    fn fits(&self, wanted: &Wanted, line: &[u8]) -> bool {
        match wanted {
            Wanted::Pattern(at) => self.regexes[*at].is_match(line),
            Wanted::Not(inner) => !self.fits(inner, line),
            Wanted::And(one, other) => self.fits(one, line) && self.fits(other, line),
            Wanted::Or(one, other) => self.fits(one, line) || self.fits(other, line),
        }
    }

    /// The places in a line that match, the leftmost first.
    fn places(&self, line: &[u8]) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        let mut at = 0;
        while at <= line.len() {
            let spans = self
                .regexes
                .iter()
                .filter_map(|regex| regex.find_at(line, at));
            let Some((start, end)) = spans.min_by_key(|span| (span.0, std::cmp::Reverse(span.1)))
            else {
                break;
            };
            if end > start {
                found.push((start, end));
            }
            at = end.max(start + 1);
        }
        found
    }

    /// The numbers of the lines that match, counted from 0.
    fn hits(&self, text: &[u8], lines: &[&[u8]], look: &Look) -> Vec<usize> {
        let most = look.most.unwrap_or(usize::MAX);
        let bare = |line: &[u8]| line.strip_suffix(b"\n").unwrap_or(line).len();
        if !self.is_plain || look.is_inverted {
            let fits = |line: &[u8]| self.fits(&self.wanted, &line[..bare(line)]);
            let all = lines.iter().enumerate();
            let hits = all.filter(|(_, line)| fits(line) != look.is_inverted);
            return hits.map(|(at, _)| at).take(most).collect();
        }
        let mut found = Vec::new();
        let base = text.as_ptr() as usize;
        let start_of = |at: usize| lines[at].as_ptr() as usize - base;
        let mut next: Vec<Option<usize>> = vec![Some(0); self.regexes.len()];
        let mut from = 0;
        while from < lines.len() && found.len() < most {
            // Looks through the whole rest of the text at once, for each pattern.
            let begin = start_of(from);
            for (regex, next) in self.regexes.iter().zip(&mut next) {
                if next.is_some_and(|at| at <= begin) {
                    *next = regex.find_at(text, begin).map(|span| span.0.max(begin) + 1);
                }
            }
            let Some(first) = next.iter().flatten().min() else {
                break;
            };
            let place = first - 1;
            let line = lines.partition_point(|line| line.as_ptr() as usize - base <= place) - 1;
            let line = line.max(from);
            if self.fits(&self.wanted, &lines[line][..bare(lines[line])]) {
                found.push(line);
            }
            from = line + 1;
        }
        found
    }
}

fn starts_function(line: &[u8]) -> bool {
    line.first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$'))
}

const SEPARATOR: &str = "\x1b[36m";
const MATCH: &str = "\x1b[1;31m";

struct Printer<'a> {
    look: &'a Look,
    name: BString,
    out: Vec<u8>,
}

impl Printer<'_> {
    fn sign(&mut self, sign: &str) {
        match self.look.color {
            true => self.out.extend(format!("{SEPARATOR}{sign}\x1b[m").bytes()),
            false => self.out.extend(sign.bytes()),
        }
    }

    fn sign_or_null(&mut self, sign: &str) {
        match self.look.with_null {
            true => self.out.push(0),
            false => self.sign(sign),
        }
    }

    fn name_and(&mut self, sign: &str) {
        let name = self.name.clone();
        self.out.extend_from_slice(&name);
        self.sign_or_null(sign);
    }

    /// What comes before a line. Lines that do not match have another sign.
    fn start(&mut self, line: usize, column: Option<usize>, sign: &str) {
        if self.look.shows_names && !self.look.heading {
            self.name_and(sign);
        }
        if self.look.line_numbers {
            self.out.extend((line + 1).to_string().bytes());
            self.sign_or_null(sign);
        }
        if let Some(column) = column.filter(|_| self.look.column) {
            self.out.extend((column + 1).to_string().bytes());
            self.sign_or_null(sign);
        }
    }
}

/// The lines to show, and what they are: `:` for a match, `-` for what is around it, and `=`
/// for the start of a function.
fn shown_lines(lines: &[&[u8]], hits: &[usize], look: &Look) -> Vec<(usize, char)> {
    let mut shown: Vec<(usize, char)> = Vec::new();
    let is_empty = |line: usize| lines[line].trim().is_empty();
    let is_start = |line: usize| starts_function(lines[line]);
    let mut next = 0;
    for (number, hit) in hits.iter().copied().enumerate() {
        let near = hit.saturating_sub(look.before).max(next);
        let start = (next..hit).rev().find(|line| is_start(*line));
        let mut from = near;
        if look.whole_function {
            // The comment above a function belongs to it.
            let first = if is_start(hit) { Some(hit) } else { start };
            from = match first {
                Some(first) => {
                    let above = (next..first)
                        .rev()
                        .take_while(|line| !is_empty(*line) && !is_start(*line));
                    above.last().unwrap_or(first).min(near)
                }
                None => next,
            };
        }
        let start = start.filter(|_| look.function || look.whole_function && !is_start(hit));
        if let Some(start) = start.filter(|start| *start < from) {
            shown.push((start, '='));
        }
        for line in from..hit {
            shown.push((line, if start == Some(line) { '=' } else { '-' }));
        }
        shown.push((hit, ':'));
        next = hit + 1;
        let later = hits.get(number + 1).copied().unwrap_or(lines.len());
        let mut is_inside = look.whole_function;
        while next < later {
            if is_inside {
                let after = (next..lines.len()).find(|line| !is_empty(*line));
                is_inside = after.is_some_and(|line| !is_start(line));
            }
            if !is_inside && next > hit + look.after {
                break;
            }
            shown.push((next, '-'));
            next += 1;
        }
    }
    shown
}

/// Looks through one file. Gives what is to be printed, and whether something was found.
fn search(matcher: &Matcher, look: &Look, name: BString, text: &[u8]) -> (Vec<u8>, bool) {
    let mut printer = Printer {
        look,
        name,
        out: Vec::new(),
    };
    let is_binary = !look.binary_as_text && is_binary(text);
    if is_binary && look.skips_binary {
        return (printer.out, false);
    }
    let lines = lines_of(text);
    let hits = matcher.hits(text, &lines, look);
    let mut is_hit = !hits.is_empty();
    if is_hit && look.all_match {
        // Each of the patterns has to be somewhere in the file.
        let bare = |line: &&[u8]| line.strip_suffix(b"\n").unwrap_or(line).to_vec();
        is_hit = matcher.choices.iter().all(|one| {
            let mut lines = lines.iter().map(bare);
            lines.any(|line| matcher.fits(one, &line))
        });
        if !is_hit {
            return (printer.out, false);
        }
    }
    if look.is_quiet {
        return (printer.out, is_hit);
    }
    if look.only_names || look.only_others {
        let is_shown = is_hit != look.only_others;
        if is_shown {
            printer.out.extend_from_slice(&printer.name);
            printer.out.push(if look.with_null { b'\0' } else { b'\n' });
        }
        return (printer.out, is_shown);
    }
    if !is_hit {
        return (printer.out, false);
    }
    if look.counts {
        if look.shows_names {
            printer.name_and(":");
        }
        printer.out.extend(format!("{}\n", hits.len()).bytes());
        return (printer.out, true);
    }
    if is_binary {
        let line = format!("Binary file {} matches\n", printer.name);
        return (line.into_bytes(), true);
    }
    let has_context = look.before > 0 || look.after > 0 || look.whole_function;
    let shown = shown_lines(&lines, &hits, look);
    if look.heading && look.shows_names {
        printer.out.extend_from_slice(&printer.name);
        printer.out.push(b'\n');
    }
    let mut last: Option<usize> = None;
    for (number, kind) in shown {
        if has_context && last.is_some_and(|last| number > last + 1) {
            printer.sign("--");
            printer.out.push(b'\n');
        }
        last = Some(number);
        let line = lines[number].strip_suffix(b"\n").unwrap_or(lines[number]);
        let sign = kind.to_string();
        let places = match kind {
            ':' if look.column || look.only_matching || look.color => matcher.places(line),
            _ => Vec::new(),
        };
        if look.only_matching {
            for (start, end) in places {
                printer.start(number, Some(start), &sign);
                match look.color {
                    true => {
                        printer.out.extend(MATCH.bytes());
                        printer.out.extend_from_slice(&line[start..end]);
                        printer.out.extend(b"\x1b[m");
                    }
                    false => printer.out.extend_from_slice(&line[start..end]),
                }
                printer.out.push(b'\n');
            }
            continue;
        }
        let first = places.first().map(|place| place.0);
        printer.start(number, first.or(Some(0)).filter(|_| kind == ':'), &sign);
        let mut at = 0;
        for (start, end) in places.into_iter().filter(|_| look.color) {
            printer.out.extend_from_slice(&line[at..start]);
            printer.out.extend(MATCH.bytes());
            printer.out.extend_from_slice(&line[start..end]);
            printer.out.extend(b"\x1b[m");
            at = end;
        }
        printer.out.extend_from_slice(&line[at..]);
        printer.out.push(b'\n');
    }
    (printer.out, true)
}

/// Where the text of a file comes from.
enum Text {
    File(std::path::PathBuf),
    Object(ObjectId),
}

struct Job {
    name: BString,
    text: Text,
}

fn look_of(git: Option<&Git>, words: &Words) -> Result<Look> {
    let has = |name: &str| words.has(name);
    let number = |name: &str| -> Result<Option<usize>> {
        let Some(text) = words.value(name) else {
            return Ok(None);
        };
        match text.parse() {
            Ok(number) => Ok(Some(number)),
            Err(_) => {
                let what = match name.len() {
                    1 => format!("switch `{name}' expects a numerical value"),
                    _ => format!("option `{name}' expects a numerical value"),
                };
                Err(Stop::Error(what, 129))
            }
        }
    };
    let context = number("number")?.or(number("context")?).unwrap_or(0);
    let flag = |name: &str| git.is_some_and(|git| git.flag(name, false));
    let asked = words.state("color").map(|is_on| match is_on {
        true => words.value("color"),
        false => Some("never"),
    });
    let color = match git {
        Some(git) => wants_color(git, asked, "color.grep")?,
        None => asked == Some(None) || asked == Some(Some("always")),
    };
    // Of `-h` and `-H`, the last one counts.
    let mut names = words.options.iter().rev();
    let names = names.find(|given| matches!(given.name, "h" | "H"));
    Ok(Look {
        is_inverted: has("invert-match"),
        shows_names: names.is_none_or(|given| given.name == "H"),
        only_names: has("files-with-matches") || has("name-only"),
        only_others: has("files-without-match"),
        counts: has("count"),
        is_quiet: has("quiet"),
        only_matching: has("only-matching"),
        line_numbers: words
            .state("line-number")
            .unwrap_or(flag("grep.lineNumber")),
        column: words.state("column").unwrap_or(flag("grep.column")),
        with_null: has("null"),
        heading: has("heading"),
        breaks: has("break"),
        before: number("before-context")?.unwrap_or(context),
        after: number("after-context")?.unwrap_or(context),
        function: has("show-function"),
        whole_function: has("function-context"),
        most: words.value("max-count").and_then(|text| text.parse().ok()),
        all_match: has("all-match"),
        binary_as_text: has("text"),
        skips_binary: has("I"),
        color,
    })
}

/// All files below a directory, without the repositories in it.
fn files_below(place: &Path, base: &BStr, found: &mut Vec<BString>) -> Result {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(place).about(format!("cannot read '{}'", place.display()))? {
        entries.push(entry?);
    }
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let mut path = base.to_owned();
        if !path.is_empty() && !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(&gix::path::into_bstr(Path::new(&name))?);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files_below(&entry.path(), path.as_bstr(), found)?;
        } else if kind.is_file() {
            found.push(path);
        }
    }
    Ok(())
}

/// `git grep`
pub fn run(words: &[String]) -> Result {
    // Brackets are words of their own among the options.
    let end = words
        .iter()
        .position(|word| word == "--")
        .unwrap_or(words.len());
    let has_pattern = words[..end]
        .iter()
        .any(|word| word.starts_with("-e") || word == "--not");
    let replaced = words
        .iter()
        .enumerate()
        .map(|(at, word)| match word.as_str() {
            "(" if has_pattern && at < end => "--open".to_owned(),
            ")" if has_pattern && at < end => "--close".into(),
            word => word.to_owned(),
        });
    let words = KNOWN.read(&replaced.collect::<Vec<_>>())?;
    let has = |name: &str| words.has(name);
    let git = Git::open();
    let has_index = words.state("index") != Some(false);
    if has_index && let Err(err) = git {
        return Err(err);
    }
    let git = git.ok();
    let mut operands = words.operands.clone();
    let mut count = words.before_dashes;
    let mut patterns: Vec<BString> = Vec::new();
    let mut parts: Vec<Part> = Vec::new();
    let mut add = |text: &[u8], parts: &mut Vec<Part>| {
        for line in text.split(|byte| *byte == b'\n') {
            parts.push(Part::Pattern(patterns.len()));
            patterns.push(line.into());
        }
    };
    for given in &words.options {
        let value = given.value.as_deref().unwrap_or_default();
        match given.name {
            "e" => add(value.as_bytes(), &mut parts),
            "f" => {
                let text = match value {
                    "-" => {
                        let mut text = Vec::new();
                        std::io::Read::read_to_end(&mut std::io::stdin(), &mut text)?;
                        text
                    }
                    value => std::fs::read(value).about(format!("cannot open '{value}'"))?,
                };
                add(text.strip_suffix(b"\n").unwrap_or(&text), &mut parts);
            }
            "and" => parts.push(Part::And),
            "or" => parts.push(Part::Or),
            "not" => parts.push(Part::Not),
            "open" => parts.push(Part::Open),
            "close" => parts.push(Part::Close),
            _ => {}
        }
    }
    if parts.is_empty() && !operands.is_empty() && count != Some(0) {
        let pattern = operands.remove(0);
        count = count.map(|count| count - 1);
        add(pattern.as_bytes(), &mut parts);
    }
    if parts.is_empty() {
        return fatal("no pattern given");
    }
    let mut rest = &parts[..];
    let wanted = read_or(&mut rest)?;
    if !rest.is_empty() {
        return fatal("incomplete pattern expression group");
    }
    let setting = |name: &str| git.as_ref().and_then(|git| git.setting(name));
    let kinds = [
        "extended-regexp",
        "basic-regexp",
        "fixed-strings",
        "perl-regexp",
    ];
    let asked = words
        .options
        .iter()
        .rfind(|given| kinds.contains(&given.name));
    let usual = match setting("grep.patternType").as_deref() {
        Some("extended") => "extended-regexp",
        Some("fixed") => "fixed-strings",
        Some("perl") => "perl-regexp",
        Some("basic") => "basic-regexp",
        _ if setting("grep.extendedRegexp").as_deref() == Some("true") => "extended-regexp",
        _ => "basic-regexp",
    };
    let kind = asked.map_or(usual, |given| given.name);
    if kind == "fixed-strings" {
        for pattern in &mut patterns {
            let mut escaped = BString::default();
            for byte in pattern.iter() {
                if b"\\.[]*^$".contains(byte) {
                    escaped.push(b'\\');
                }
                escaped.push(*byte);
            }
            *pattern = escaped;
        }
    }
    let options = Options {
        syntax: match kind {
            "extended-regexp" => Syntax::Extended,
            "perl-regexp" => Syntax::Perl,
            _ => Syntax::Basic,
        },
        ignore_case: has("ignore-case"),
        word: has("word-regexp"),
        is_multi_line: true,
        in_lines: true,
        ..Options::default()
    };
    // Wrong patterns are reported before anything is read.
    compile(&patterns, options, &wanted)?;
    let look = look_of(git.as_ref(), &words)?;
    let mut trees = Vec::new();
    let mut paths = Vec::new();
    for (at, word) in operands.iter().enumerate() {
        let is_before = count.is_none_or(|count| at < count);
        let found = match (&git, has_index && is_before && paths.is_empty()) {
            (Some(git), true) => git.find(word),
            _ => None,
        };
        match (found, &git) {
            (Some(id), _) => trees.push((word.clone(), id)),
            (None, Some(_)) if count.is_some() && is_before => {
                return fatal(format!("unable to resolve revision: {word}"));
            }
            (None, Some(git)) if count.is_none() && has_index => {
                let is_there = std::fs::symlink_metadata(word).is_ok();
                if !is_there && !word.contains(['*', '?', '[']) && !word.starts_with(':') {
                    return fatal(unknown(git, word));
                }
                paths.push(word.clone());
            }
            _ => paths.push(word.clone()),
        }
    }
    let depth = words
        .value("max-depth")
        .and_then(|depth| depth.parse::<i64>().ok());
    let depth = depth
        .filter(|depth| *depth >= 0)
        .map(|depth| depth as usize);
    let mut jobs: Vec<Job> = Vec::new();
    match &git {
        Some(git) if has_index => collect(git, &words, &trees, &paths, depth, &mut jobs)?,
        git => {
            let paths = if paths.is_empty() {
                vec![".".to_owned()]
            } else {
                paths
            };
            for path in &paths {
                let place = Path::new(path);
                let mut found = Vec::new();
                match place.is_dir() {
                    true => {
                        let base = if path == "." { "" } else { path };
                        files_below(place, base.trim_end_matches('/').into(), &mut found)?;
                    }
                    false => found.push(path.as_str().into()),
                }
                for name in found {
                    let file = gix::path::from_bstr(name.as_bstr())?.into_owned();
                    if has("exclude-standard")
                        && let Some(git) = git
                        && let Ok(inner) = git.name(&name.to_str_lossy())
                        && git.is_ignored(&[inner.as_bstr()])?[0]
                    {
                        continue;
                    }
                    jobs.push(Job {
                        name,
                        text: Text::File(file),
                    });
                }
            }
        }
    }
    let mut out = std::io::BufWriter::with_capacity(1 << 16, std::io::stdout().lock());
    let has_context = look.before > 0 || look.after > 0 || look.whole_function;
    let is_list = look.only_names || look.only_others || look.counts || look.is_quiet;
    let mut is_first = true;
    let mut is_hit = false;
    let mut print = |found: (Vec<u8>, bool)| -> Result<bool> {
        let (text, hit) = found;
        is_hit |= hit;
        if text.is_empty() {
            return Ok(hit && look.is_quiet);
        }
        if !is_first && !is_list {
            if look.breaks {
                out.write_all(b"\n")?;
            } else if has_context {
                match look.color {
                    true => writeln!(out, "{SEPARATOR}--\x1b[m")?,
                    false => out.write_all(b"--\n")?,
                }
            }
        }
        is_first = false;
        out.write_all(&text)?;
        Ok(false)
    };
    let is_files = jobs.iter().all(|job| matches!(job.text, Text::File(_)));
    if is_files {
        search_files(&jobs, &patterns, options, &wanted, &look, &mut print)?;
    } else if let Some(git) = &git {
        let matcher = compile(&patterns, options, &wanted)?;
        for job in jobs {
            let text = match &job.text {
                Text::File(path) => std::fs::read(path)?,
                Text::Object(id) => git.repo.find_object(*id)?.detach().data,
            };
            if print(search(&matcher, &look, job.name, &text))? {
                break;
            }
        }
    }
    out.flush()?;
    if is_hit { Ok(()) } else { Err(Stop::Status(1)) }
}

/// Looks through files with all CPUs, and prints what they have in the order of the files.
fn search_files(
    jobs: &[Job],
    patterns: &[BString],
    options: Options,
    wanted: &Wanted,
    look: &Look,
    print: &mut dyn FnMut((Vec<u8>, bool)) -> Result<bool>,
) -> Result {
    type Found = Option<std::result::Result<(Vec<u8>, bool), String>>;
    let one = |matcher: &Matcher, job: &Job| -> std::result::Result<(Vec<u8>, bool), String> {
        let Text::File(path) = &job.text else {
            return Ok((Vec::new(), false));
        };
        match std::fs::read(path) {
            Ok(text) => Ok(search(matcher, look, job.name.clone(), &text)),
            Err(err) => {
                let why = ristux_programs::describe(&err);
                Err(format!("failed to read '{}': {why}", path.display()))
            }
        }
    };
    let count = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    if count == 1 || jobs.len() < 32 {
        let matcher = compile(patterns, options, wanted)?;
        for job in jobs {
            match one(&matcher, job) {
                Ok(found) => {
                    if print(found)? {
                        return Ok(());
                    }
                }
                Err(why) => eprintln!("error: {why}"),
            }
        }
        return Ok(());
    }
    // Large lists are done in steps, so that not everything is in memory at once.
    for jobs in jobs.chunks(4096) {
        let results: Vec<Mutex<Found>> = jobs.iter().map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..count {
                scope.spawn(|| {
                    let Ok(matcher) = compile(patterns, options, wanted) else {
                        return;
                    };
                    loop {
                        let from = next.fetch_add(16, Ordering::Relaxed);
                        if from >= jobs.len() {
                            return;
                        }
                        for at in from..(from + 16).min(jobs.len()) {
                            let found = one(&matcher, &jobs[at]);
                            if let Ok(mut result) = results[at].lock() {
                                *result = Some(found);
                            }
                        }
                    }
                });
            }
        });
        for result in results {
            match result.into_inner().unwrap_or_default() {
                Some(Ok(found)) => {
                    if print(found)? {
                        return Ok(());
                    }
                }
                Some(Err(why)) => eprintln!("error: {why}"),
                None => return fatal("a thread ended early"),
            }
        }
    }
    Ok(())
}

/// The files to look through in a repository.
fn collect(
    git: &Git,
    words: &Words,
    trees: &[(String, ObjectId)],
    paths: &[String],
    depth: Option<usize>,
    jobs: &mut Vec<Job>,
) -> Result {
    let is_full = words.has("full-name") || git.flag("grep.fullName", false);
    let mut patterns = git.patterns(paths)?;
    if paths.is_empty() && !git.prefix.is_empty() {
        let mut here = BString::from(":(top)");
        here.extend_from_slice(&git.prefix);
        patterns.push(here);
    }
    let mut filter = Filter::new(git, &patterns)?;
    let shown = |path: &BStr| {
        let name = match is_full {
            true => path.to_owned(),
            false => relative(path, git.prefix.as_bstr()),
        };
        match words.has("null") {
            true => name,
            false => quote(name.as_bstr(), git.flag("core.quotePath", true), false),
        }
    };
    let is_near = |path: &BStr| {
        depth.is_none_or(|depth| {
            let inner = path.strip_prefix(git.prefix.as_slice()).unwrap_or(path);
            inner.find_iter("/").count() <= depth
        })
    };
    let is_file = |mode: u32| mode & 0o170000 == 0o100000;
    if !trees.is_empty() {
        if words.has("cached") || words.has("untracked") {
            return fatal("--cached or --untracked cannot be used with revs");
        }
        for (word, id) in trees {
            if git.is_blob(*id) {
                jobs.push(Job {
                    name: word.as_str().into(),
                    text: Text::Object(*id),
                });
                continue;
            }
            for (path, (mode, id)) in git.files_of(Some(git.tree_of(*id)?))? {
                let path = path.as_bstr();
                if !is_file(mode) || !filter.includes(path) || !is_near(path) {
                    continue;
                }
                // The name of a tree such as `HEAD:src` goes on with the path in it.
                let sign = if word.contains(':') { "/" } else { ":" };
                let sign = if word.ends_with([':', '/']) { "" } else { sign };
                jobs.push(Job {
                    name: format!("{word}{sign}{}", shown(path)).into(),
                    text: Text::Object(id),
                });
            }
        }
        return Ok(());
    }
    let is_cached = words.has("cached");
    let mut all: Vec<(BString, Option<ObjectId>)> = Vec::new();
    for (path, entries) in &Index::read(git)?.files {
        let entry = &entries[0];
        if !is_file(entry.mode) || entry.mode == MODULE || entry.is_intent && is_cached {
            continue;
        }
        let from_index = is_cached || entry.is_assumed || entry.is_skipped;
        all.push((path.clone(), from_index.then_some(entry.id)));
    }
    if words.has("untracked") {
        let with_ignored = words.state("exclude-standard") == Some(false);
        let state = State::read(git, Untracked::All, with_ignored, &[])?;
        for path in state.untracked.into_iter().chain(state.ignored) {
            match path.strip_suffix(b"/") {
                Some(dir) => {
                    let mut inside = Vec::new();
                    git.files_in(dir.as_bstr(), &mut inside)?;
                    all.extend(inside.into_iter().map(|path| (path, None)));
                }
                None => all.push((path, None)),
            }
        }
        all.sort();
    }
    for (path, id) in all {
        let path = path.as_bstr();
        if !filter.includes(path) || !is_near(path) {
            continue;
        }
        let text = match id {
            Some(id) => Text::Object(id),
            None => {
                let place = git.path_of(path)?;
                // Files that are gone are passed over.
                if !place.symlink_metadata().is_ok_and(|it| it.is_file()) {
                    continue;
                }
                Text::File(place)
            }
        };
        jobs.push(Job {
            name: shown(path),
            text,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(parts: &[Part]) -> String {
        fn text(wanted: &Wanted) -> String {
            match wanted {
                Wanted::Pattern(at) => at.to_string(),
                Wanted::Not(inner) => format!("!{}", text(inner)),
                Wanted::And(one, other) => format!("({}&{})", text(one), text(other)),
                Wanted::Or(one, other) => format!("({}|{})", text(one), text(other)),
            }
        }
        text(&read_or(&mut &*parts).unwrap())
    }

    #[test]
    fn and_binds_more_than_or() {
        use Part::*;
        assert_eq!(
            read(&[Pattern(0), Pattern(1), And, Pattern(2)]),
            "(0|(1&2))"
        );
        assert_eq!(read(&[Not, Pattern(0), Or, Pattern(1)]), "(!0|1)");
        let group = [Pattern(0), And, Open, Pattern(1), Or, Pattern(2), Close];
        assert_eq!(read(&group), "(0&(1|2))");
    }

    #[test]
    fn lines_are_found_with_several_patterns() {
        let options = Options {
            is_multi_line: true,
            in_lines: true,
            ..Options::default()
        };
        let wanted = Wanted::Or(Box::new(Wanted::Pattern(0)), Box::new(Wanted::Pattern(1)));
        let matcher = compile(&["^b".into(), "d$".into()], options, &wanted).unwrap();
        let look = look_of(None, &Words::default()).unwrap();
        let text = b"abc\nbcd\nxx\nd\nb\nend";
        assert_eq!(matcher.hits(text, &lines_of(text), &look), [1, 3, 4, 5]);
    }
}
