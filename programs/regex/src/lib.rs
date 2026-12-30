//! Regular expressions as `grep`, `sed`, `awk`, and others know them.
//!
//! The crate `regex-automata` does the work. It knows the syntax of Rust, prefers the first
//! alternative, and has no back references. So `syntax` reads the pattern, this file looks
//! for the longest match, as POSIX wants it, and `backtrack` does the rest.

mod backtrack;
mod syntax;

use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

use regex_automata::{
    Anchored, Input, MatchKind, hybrid,
    meta::{self, Regex as Automaton},
    util::{pool::Pool, syntax::Config},
};

pub use syntax::Syntax;

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub syntax: Syntax,
    pub ignore_case: bool,
    /// `^` and `$` also match at the lines inside.
    pub is_multi_line: bool,
    /// `\n`, `\t`, and the like mean these characters, also in brackets.
    pub has_escapes: bool,
    /// A backslash in brackets protects the next character, as in `awk`.
    pub escapes_in_brackets: bool,
    /// Only whole lines match.
    pub whole: bool,
    /// Only matches that have no letters next to them.
    pub word: bool,
    /// The text has several lines, and no match goes beyond one. Needs `is_multi_line`.
    pub in_lines: bool,
    /// Signs such as `*` and `)` are errors where they have no meaning, as in `sed`.
    pub is_strict: bool,
}

type LongestCache = Pool<hybrid::dfa::Cache, Box<dyn Fn() -> hybrid::dfa::Cache + Send + Sync>>;

/// Finds the end of the longest match that begins at a certain place.
struct Longest {
    dfa: hybrid::dfa::DFA,
    cache: LongestCache,
}

enum Engine {
    Automaton {
        regex: Box<Automaton>,
        /// Only for patterns where the first match can be shorter than others.
        longest: Option<Box<Longest>>,
        /// The pattern, which has to end with the text.
        source: String,
        until_end: OnceLock<Option<Automaton>>,
        ignore_case: bool,
        is_multi_line: bool,
    },
    Backtracking(backtrack::Program),
}

pub struct Regex {
    engine: Engine,
    groups: usize,
}

pub type Span = (usize, usize);

/// Whether a search took too long since the last call, so that its answer may be wrong.
pub fn gave_up() -> bool {
    backtrack::gave_up()
}

fn syntax_config(ignore_case: bool, is_multi_line: bool) -> Config {
    Config::new()
        .utf8(false)
        .unicode(!has_only_bytes())
        .case_insensitive(ignore_case)
        .multi_line(is_multi_line)
        .dot_matches_new_line(true)
}

fn build(source: &str, ignore_case: bool, is_multi_line: bool) -> Result<Automaton, String> {
    let config = meta::Config::new()
        .utf8_empty(false)
        .nfa_size_limit(Some(64 << 20));
    Automaton::builder()
        .configure(config)
        .syntax(syntax_config(ignore_case, is_multi_line))
        .build(source)
        .map_err(|err| match err.size_limit() {
            Some(_) => String::from("Regular expression too big"),
            None => String::from("Invalid regular expression"),
        })
}

impl Longest {
    fn new(source: &str, ignore_case: bool, is_multi_line: bool) -> Option<Self> {
        let thompson = regex_automata::nfa::thompson::Config::new().utf8(false);
        let config = hybrid::dfa::Config::new()
            .match_kind(MatchKind::All)
            .unicode_word_boundary(true)
            .skip_cache_capacity_check(true);
        let dfa = hybrid::dfa::DFA::builder()
            .configure(config)
            .thompson(thompson)
            .syntax(syntax_config(ignore_case, is_multi_line))
            .build(source)
            .ok()?;
        let cache = dfa.create_cache();
        let create: Box<dyn Fn() -> hybrid::dfa::Cache + Send + Sync> =
            Box::new(move || cache.clone());
        Some(Self {
            dfa,
            cache: Pool::new(create),
        })
    }

    fn end(&self, text: &[u8], start: usize) -> Option<usize> {
        let input = Input::new(text).range(start..).anchored(Anchored::Yes);
        let mut cache = self.cache.get();
        // It gives up at other letters than those of English next to `\b`.
        let found = self.dfa.try_search_fwd(&mut cache, &input).ok()??;
        Some(found.offset())
    }
}

impl Regex {
    pub fn new(pattern: &[u8], options: Options) -> Result<Self, String> {
        let text = match has_only_bytes() {
            true => pattern.iter().map(|byte| char::from(*byte)).collect(),
            false => String::from_utf8_lossy(pattern),
        };
        let mut parsed = syntax::parse(&text, options)?;
        parsed.apply(options);
        Self::from_parsed(parsed, options)
    }

    fn from_parsed(parsed: syntax::Parsed, options: Options) -> Result<Self, String> {
        let groups = parsed.groups;
        if parsed.needs_backtracking {
            let engine = Engine::Backtracking(backtrack::Program::new(&parsed, options)?);
            return Ok(Self { engine, groups });
        }
        let source = parsed.to_source();
        let regex = build(&source, options.ignore_case, options.is_multi_line)?;
        let longest = if parsed.is_ambiguous && options.syntax != Syntax::Perl {
            Longest::new(&source, options.ignore_case, options.is_multi_line).map(Box::new)
        } else {
            None
        };
        Ok(Self {
            engine: Engine::Automaton {
                regex: Box::new(regex),
                longest,
                source,
                until_end: OnceLock::new(),
                ignore_case: options.ignore_case,
                is_multi_line: options.is_multi_line,
            },
            groups,
        })
    }

    /// Whether searches try one way after the other, and so should get short texts.
    pub fn is_slow(&self) -> bool {
        matches!(self.engine, Engine::Backtracking(_))
    }

    /// How many groups the pattern has.
    pub fn groups(&self) -> usize {
        self.groups
    }

    pub fn is_match(&self, text: &[u8]) -> bool {
        match &self.engine {
            Engine::Automaton { regex, .. } => regex.is_match(text),
            Engine::Backtracking(program) => program.find(text, 0).is_some(),
        }
    }

    /// The first match that begins at `start` or later, and of those the longest.
    pub fn find_at(&self, text: &[u8], start: usize) -> Option<Span> {
        match &self.engine {
            Engine::Automaton { regex, longest, .. } => {
                let found = regex.search(&Input::new(text).range(start..))?;
                let end = longest
                    .as_ref()
                    .and_then(|longest| longest.end(text, found.start()))
                    .unwrap_or(found.end());
                Some((found.start(), end.max(found.end())))
            }
            Engine::Backtracking(program) => program.find(text, start)?.first().copied()?,
        }
    }

    /// The same, together with the groups. The first entry is the whole match.
    pub fn captures_at(&self, text: &[u8], start: usize) -> Option<Vec<Option<Span>>> {
        if self.groups == 0 {
            return self.find_at(text, start).map(|span| vec![Some(span)]);
        }
        let Engine::Automaton {
            regex,
            longest,
            source,
            until_end,
            ignore_case,
            is_multi_line,
        } = &self.engine
        else {
            let Engine::Backtracking(program) = &self.engine else {
                return None;
            };
            return program.find(text, start);
        };
        let mut captures = regex.create_captures();
        regex.search_captures(&Input::new(text).range(start..), &mut captures);
        let found = captures.get_match()?;
        let end = longest
            .as_ref()
            .and_then(|longest| longest.end(text, found.start()))
            .filter(|end| *end > found.end());
        if let Some(end) = end {
            let until_end = until_end.get_or_init(|| {
                build(&format!("(?:{source})\\z"), *ignore_case, *is_multi_line).ok()
            });
            if let Some(regex) = until_end {
                let input = Input::new(&text[..end])
                    .range(found.start()..)
                    .anchored(Anchored::Yes);
                let mut longer = regex.create_captures();
                regex.search_captures(&input, &mut longer);
                if longer.is_match() {
                    captures = longer;
                }
            }
        }
        let spans = captures
            .iter()
            .map(|span| span.map(|span| (span.start, span.end)));
        Some(spans.collect())
    }
}

/// Goes through all matches that do not overlap. Empty ones do not follow another match
/// directly, as in `sed` and `grep -o`.
pub struct Matches<'a> {
    regex: &'a Regex,
    text: &'a [u8],
    next: usize,
    last_end: Option<usize>,
}

impl Regex {
    pub fn matches<'a>(&'a self, text: &'a [u8]) -> Matches<'a> {
        Matches {
            regex: self,
            text,
            next: 0,
            last_end: None,
        }
    }
}

static HAS_ONLY_BYTES: AtomicBool = AtomicBool::new(false);

/// From now on, each byte is a character of its own.
pub fn use_bytes() {
    HAS_ONLY_BYTES.store(true, Ordering::Relaxed);
}

pub fn has_only_bytes() -> bool {
    HAS_ONLY_BYTES.load(Ordering::Relaxed)
}

/// Does what the environment says about characters. Without anything they are those of
/// UTF-8, also for users who never chose a language.
pub fn use_locale() {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().find_map(set);
    if locale.is_some_and(|locale| locale == "C" || locale == "POSIX") {
        use_bytes();
    }
}

/// The length of the character at a place, for steps over it.
pub fn char_len(text: &[u8], at: usize) -> usize {
    if has_only_bytes() {
        return 1;
    }
    let len = match text.get(at) {
        Some(0xc2..=0xdf) => 2,
        Some(0xe0..=0xef) => 3,
        Some(0xf0..=0xf4) => 4,
        _ => return 1,
    };
    let is_whole = text
        .get(at + 1..at + len)
        .is_some_and(|rest| rest.iter().all(|byte| byte & 0xc0 == 0x80));
    if is_whole { len } else { 1 }
}

impl Iterator for Matches<'_> {
    type Item = Vec<Option<Span>>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.next <= self.text.len() {
            let spans = self.regex.captures_at(self.text, self.next)?;
            let (start, end) = (*spans.first()?)?;
            if start == end {
                self.next = end + char_len(self.text, end);
                if self.last_end == Some(end) {
                    continue;
                }
            } else {
                self.next = end;
            }
            self.last_end = Some(end);
            return Some(spans);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(syntax: Syntax) -> Options {
        Options {
            syntax,
            ..Options::default()
        }
    }

    /// The groups of the first match, with `-` for those that took no part.
    fn first(syntax: Syntax, pattern: &str, text: &str) -> String {
        let regex = match Regex::new(pattern.as_bytes(), options(syntax)) {
            Ok(regex) => regex,
            Err(err) => return err,
        };
        let Some(spans) = regex.captures_at(text.as_bytes(), 0) else {
            return String::from("none");
        };
        let part = |span: &Option<Span>| span.map_or("-", |(start, end)| &text[start..end]);
        spans.iter().map(part).collect::<Vec<_>>().join("|")
    }

    #[test]
    fn extended() {
        for (pattern, text, wanted) in [
            ("a|ab", "xabc", "ab"),
            ("(a|ab)(c|bcd)", "abcd", "abcd|a|bcd"),
            ("a?(ab)?", "ab", "ab|ab"),
            ("x*", "abc", ""),
            ("a{2,3}", "aaaa", "aaa"),
            ("a{,2}b", "aab", "aab"),
            ("a{", "a{", "a{"),
            ("a{x", "a{x", "a{x"),
            ("()b", "ab", "b|"),
            ("(a)(b)?", "ac", "a|a|-"),
            ("a**", "aa", "aa"),
            ("a*?", "aa", "aa"),
            ("[]x]+", "a]x", "]x"),
            ("[^]]", "]a", "a"),
            ("[[:digit:][:space:]]+", "a1 2b", "1 2"),
            ("[a-]+", "b-a", "-a"),
            (r"[\n]", r"\", r"\"),
            (r"(.)\1", "abccd", "cc|c"),
            (r"^(.*)-\1$", "ab-ab", "ab-ab|ab"),
            (r"\bfox\b", "a fox", "fox"),
            (r"\<b\w+", "ab bc", "bc"),
            (r"o\>", "foo o", "o"),
            ("é+", "caféé", "éé"),
            ("^b", "ab", "none"),
            ("a^b", "a^b", "none"),
            ("*a", "*a", "a"),
            ("(*a)", "*a", "a|a"),
            ("{1}a", "a", "a"),
            ("(a", "a", r"Unmatched ( or \("),
            ("a)", "a)", "a)"),
            (
                "[:a:]",
                "a",
                "character class syntax is [[:space:]], not [:space:]",
            ),
            ("[a", "a", "Unmatched [, [^, [:, [., or [="),
            (r"a\", "a", "Trailing backslash"),
            (r"a\1", "a", "Invalid back reference"),
            ("a{2,1}", "a", r"Invalid content of \{\}"),
            ("[[:nope:]]", "a", "Invalid character class name"),
            ("[b-a]", "a", "Invalid range end"),
        ] {
            assert_eq!(first(Syntax::Extended, pattern, text), wanted, "{pattern}");
        }
    }

    #[test]
    fn basic() {
        for (pattern, text, wanted) in [
            (r"a\|ab", "ab", "ab"),
            ("a+b", "aab a+b", "a+b"),
            (r"a\+b", "aab", "aab"),
            (r"a\{2\}", "aaa", "aa"),
            ("a{2}", "a{2}", "a{2}"),
            (r"\(a\)\1", "aa", "aa|a"),
            ("*a", "*a", "*a"),
            (r"\(*a\)", "*a", "*a|*a"),
            ("a^b$c", "a^b$c", "a^b$c"),
            (r"\(^a\)", "ba", "none"),
            (r"x\(a$\)", "xa", "xa|a"),
            ("^*", "*", "*"),
            (r"a\{1", "a", r"Unmatched \{"),
            (r"\(", "a", r"Unmatched ( or \("),
        ] {
            assert_eq!(first(Syntax::Basic, pattern, text), wanted, "{pattern}");
        }
    }

    #[test]
    fn perl() {
        for (pattern, text, wanted) in [
            (r"\d{3,}", "a1234", "1234"),
            ("a|ab", "ab", "a"),
            ("a.*?b", "aabab", "aab"),
            (r"(?<=status=)\d+", "status=200", "200"),
            (r"(?<!a)b", "abb", "b"),
            (r"took \K\d+", "took 12ms", "12"),
            ("^(?!.*INFO)", "x INFO", "none"),
            (r"a(?=b)", "ac ab", "a"),
            (r"(?i)ABC", "abc", "abc"),
            (r"(?<x>a)\k<x>", "aa", "aa|a"),
            (r"(\w)\1", "hello", "ll|l"),
            (r"[\d\s]+", "a1 2", "1 2"),
            (r"(?:ab)+c", "ababc", "ababc"),
            (r"a++b", "aab", "aab"),
            (r"\x41\t", "A\t", "A\t"),
            (r"\Aab\z", "ab", "ab"),
            (r"[^\w]", "a-", "-"),
        ] {
            assert_eq!(first(Syntax::Perl, pattern, text), wanted, "{pattern}");
        }
    }

    #[test]
    fn a_long_walk_stops_and_says_so() {
        // `((a+)+)\1$` tries every way of cutting the text, which costs more than the step limit.
        let regex = Regex::new(b"((a+)+)\\1$", options(Syntax::Extended)).expect("a valid pattern");
        assert!(regex.is_slow());
        // The `b` at the end keeps the pattern from matching, so all ways get tried.
        let mut text = vec![b'a'; 30];
        text.push(b'b');
        let started = std::time::Instant::now();
        regex.find_at(&text, 0);
        assert!(gave_up(), "the search stopped by its own limit");
        assert!(started.elapsed().as_secs() < 30);
        assert!(!gave_up(), "the flag is cleared after being read");
    }

    #[test]
    fn repeated_matches() {
        let regex = Regex::new(b"a*", options(Syntax::Extended));
        let regex = regex.expect("a valid pattern");
        let spans: Vec<_> = regex.matches(b"baac").map(|spans| spans[0]).collect();
        assert_eq!(spans, [Some((0, 0)), Some((1, 3)), Some((4, 4))]);
    }
}
