//! Gives code colours. This knows words, texts, numbers, and comments, but no grammar.

/// What a piece of code is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Plain,
    Keyword,
    Text,
    Number,
    Comment,
    Added,
    Removed,
    /// Where a difference is.
    Place,
}

impl Kind {
    /// How terminals show it.
    fn style(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Keyword => "35",
            Self::Text | Self::Added => "32",
            Self::Number => "33",
            Self::Comment => "2",
            Self::Removed => "31",
            Self::Place => "36",
        }
    }
}

struct Language {
    names: &'static [&'static str],
    keywords: &'static [&'static str],
    /// What begins a comment until the end of the line.
    comments: &'static [&'static str],
    /// Whether `/*` begins one, too.
    has_blocks: bool,
    quotes: &'static str,
}

const LANGUAGES: [Language; 6] = [
    Language {
        names: &["rust", "rs"],
        keywords: &[
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
            "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super",
            "trait", "true", "type", "unsafe", "use", "where", "while",
        ],
        comments: &["//"],
        has_blocks: true,
        // A single quote is often a lifetime.
        quotes: "\"",
    },
    Language {
        names: &[
            "c",
            "h",
            "cpp",
            "c++",
            "java",
            "js",
            "javascript",
            "ts",
            "typescript",
            "go",
            "zig",
            "swift",
            "kotlin",
            "cs",
        ],
        keywords: &[
            "async",
            "auto",
            "await",
            "bool",
            "break",
            "case",
            "catch",
            "char",
            "class",
            "const",
            "continue",
            "default",
            "defer",
            "do",
            "double",
            "else",
            "enum",
            "export",
            "extends",
            "false",
            "float",
            "fn",
            "for",
            "func",
            "function",
            "if",
            "import",
            "int",
            "interface",
            "let",
            "long",
            "new",
            "nil",
            "null",
            "package",
            "private",
            "public",
            "return",
            "static",
            "struct",
            "switch",
            "this",
            "throw",
            "true",
            "try",
            "type",
            "typedef",
            "unsigned",
            "using",
            "var",
            "void",
            "while",
        ],
        comments: &["//"],
        has_blocks: true,
        quotes: "\"'`",
    },
    Language {
        names: &["python", "py"],
        keywords: &[
            "and", "as", "async", "await", "break", "class", "continue", "def", "del", "elif",
            "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in",
            "is", "lambda", "None", "not", "or", "pass", "raise", "return", "True", "try", "while",
            "with", "yield",
        ],
        comments: &["#"],
        has_blocks: false,
        quotes: "\"'",
    },
    Language {
        names: &[
            "sh", "bash", "shell", "zsh", "console", "make", "makefile", "mk",
        ],
        keywords: &[
            "case", "do", "done", "elif", "else", "esac", "exit", "export", "fi", "for",
            "function", "if", "in", "local", "return", "then", "until", "while",
        ],
        comments: &["#"],
        has_blocks: false,
        quotes: "\"'",
    },
    Language {
        names: &["toml", "yaml", "yml", "ini", "conf", "service", "desktop"],
        keywords: &["true", "false", "null"],
        comments: &["#", ";"],
        has_blocks: false,
        quotes: "\"'",
    },
    Language {
        names: &["json", "jsonc", "jsonl"],
        keywords: &["true", "false", "null"],
        comments: &["//"],
        has_blocks: false,
        quotes: "\"",
    },
];

/// Knows one language.
#[derive(Clone, Copy)]
pub struct Highlighter(Option<&'static Language>);

impl Highlighter {
    /// By a name such as `rust`, or by the ending of a file such as `rs`.
    pub fn new(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        if matches!(&*name, "diff" | "patch") {
            return Some(Self(None));
        }
        let mut known = LANGUAGES.iter();
        let known = known.find(|known| known.names.contains(&&*name));
        known.map(|known| Self(Some(known)))
    }

    /// The pieces of a line with their lengths. A comment may have begun in a line before it.
    pub fn line(self, line: &str, is_in_comment: &mut bool) -> Vec<(usize, Kind)> {
        match self.0 {
            Some(language) => language.line(line, is_in_comment),
            None => vec![(line.len(), of_difference(line))],
        }
    }
}

/// The lines of some code, each as pieces with their style.
pub fn lines(language: &str, code: &str) -> Vec<Vec<(String, &'static str)>> {
    let known = Highlighter::new(language);
    let mut is_in_comment = false;
    let code = code.lines().map(|line| line.replace('\t', "    "));
    code.map(|line| {
        let Some(known) = known else {
            return vec![(line, "")];
        };
        let mut rest = &*line;
        let pieces = known.line(&line, &mut is_in_comment).into_iter();
        let pieces = pieces.map(|(len, kind)| {
            let (piece, after) = rest.split_at(len);
            rest = after;
            (piece.into(), kind.style())
        });
        pieces.collect()
    })
    .collect()
}

fn of_difference(line: &str) -> Kind {
    match line.as_bytes().first() {
        Some(b'+') => Kind::Added,
        Some(b'-') => Kind::Removed,
        Some(b'@') => Kind::Place,
        _ => Kind::Plain,
    }
}

impl Language {
    fn line(&self, line: &str, is_in_comment: &mut bool) -> Vec<(usize, Kind)> {
        let mut found: Vec<(usize, Kind)> = Vec::new();
        let mut add = |len: usize, kind| match found.last_mut() {
            Some((last, old)) if *old == kind => *last += len,
            _ => found.push((len, kind)),
        };
        let mut rest = line;
        let mut before = ' ';
        while let Some(first) = rest.chars().next() {
            let is_word = |char: char| char.is_alphanumeric() || char == '_';
            // In a shell, `$#` and `a#b` are no comments.
            let is_comment =
                |mark: &&str| rest.starts_with(*mark) && !is_word(before) && before != '$';
            let (len, kind) = if *is_in_comment || self.has_blocks && rest.starts_with("/*") {
                let end = rest.find("*/");
                *is_in_comment = end.is_none();
                (end.map_or(rest.len(), |end| end + 2), Kind::Comment)
            } else if self.comments.iter().any(|mark| is_comment(&mark)) {
                (rest.len(), Kind::Comment)
            } else if self.quotes.contains(first) {
                (end_of_text(rest, first), Kind::Text)
            } else if is_word(first) {
                let len = rest.find(|char| !is_word(char)).unwrap_or(rest.len());
                let kind = match first.is_ascii_digit() {
                    true => Kind::Number,
                    false if self.keywords.contains(&&rest[..len]) => Kind::Keyword,
                    false => Kind::Plain,
                };
                (len, kind)
            } else {
                (first.len_utf8(), Kind::Plain)
            };
            add(len, kind);
            before = rest[..len].chars().last().unwrap_or(' ');
            rest = &rest[len..];
        }
        found
    }
}

/// Where a text in quotes ends. One that goes on in the next line ends with this one.
fn end_of_text(text: &str, quote: char) -> usize {
    let mut is_escaped = false;
    for (at, char) in text.char_indices().skip(1) {
        match char {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            char if char == quote => return at + 1,
            _ => {}
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(language: &str, code: &str) -> String {
        let lines = lines(language, code);
        let line = |line: &Vec<(String, &str)>| {
            line.iter()
                .map(|(text, style)| format!("[{style}:{text}]"))
                .collect::<String>()
        };
        lines.iter().map(line).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn languages() {
        assert_eq!(
            shown("rust", "let x = \"a\\\"b\" + 0x1f; // c\n/* a\nb */ fn"),
            "[35:let][: x = ][32:\"a\\\"b\"][: + ][33:0x1f][:; ][2:// c]\n[2:/* a]\n[2:b */][: ][35:fn]"
        );
        assert_eq!(
            shown("sh", "echo $# a#b 'x' # y"),
            "[:echo $# a#b ][32:'x'][: ][2:# y]"
        );
        assert_eq!(shown("diff", "+a\n-b\n c"), "[32:+a]\n[31:-b]\n[: c]");
        assert_eq!(shown("other", "let x"), "[:let x]");
    }
}
