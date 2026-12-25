//! Gives code colours. This knows words, texts, numbers, and comments, but no grammar.

const KEYWORD: &str = "35";
const TEXT: &str = "32";
const NUMBER: &str = "33";
const COMMENT: &str = "2";
const ADDED: &str = "32";
const REMOVED: &str = "31";
const PLACE: &str = "36";
const PLAIN: &str = "";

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
        names: &["sh", "bash", "shell", "zsh", "console", "make", "makefile"],
        keywords: &[
            "case", "do", "done", "elif", "else", "esac", "exit", "export", "fi", "for",
            "function", "if", "in", "local", "return", "then", "until", "while",
        ],
        comments: &["#"],
        has_blocks: false,
        quotes: "\"'",
    },
    Language {
        names: &["toml", "yaml", "yml", "ini", "conf"],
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

/// The lines of some code, each as pieces with their style.
pub fn lines(language: &str, code: &str) -> Vec<Vec<(String, &'static str)>> {
    let name = language.to_ascii_lowercase();
    let known = LANGUAGES.iter().find(|known| known.names.contains(&&*name));
    let mut is_in_comment = false;
    let code = code.lines().map(|line| line.replace('\t', "    "));
    code.map(|line| match (known, &*name) {
        (Some(known), _) => known.line(&line, &mut is_in_comment),
        (None, "diff" | "patch") => vec![(line.clone(), of_difference(&line))],
        _ => vec![(line, PLAIN)],
    })
    .collect()
}

fn of_difference(line: &str) -> &'static str {
    match line.as_bytes().first() {
        Some(b'+') => ADDED,
        Some(b'-') => REMOVED,
        Some(b'@') => PLACE,
        _ => PLAIN,
    }
}

impl Language {
    fn line(&self, line: &str, is_in_comment: &mut bool) -> Vec<(String, &'static str)> {
        let mut found: Vec<(String, &'static str)> = Vec::new();
        let mut add = |text: &str, style| match found.last_mut() {
            Some((last, old)) if *old == style => last.push_str(text),
            _ => found.push((text.into(), style)),
        };
        let mut rest = line;
        let mut before = ' ';
        while let Some(first) = rest.chars().next() {
            let is_word = |char: char| char.is_alphanumeric() || char == '_';
            // In a shell, `$#` and `a#b` are no comments.
            let is_comment =
                |mark: &&str| rest.starts_with(*mark) && !is_word(before) && before != '$';
            let (len, style) = if *is_in_comment || self.has_blocks && rest.starts_with("/*") {
                let end = rest.find("*/");
                *is_in_comment = end.is_none();
                (end.map_or(rest.len(), |end| end + 2), COMMENT)
            } else if self.comments.iter().any(|mark| is_comment(&mark)) {
                (rest.len(), COMMENT)
            } else if self.quotes.contains(first) {
                (end_of_text(rest, first), TEXT)
            } else if is_word(first) {
                let len = rest.find(|char| !is_word(char)).unwrap_or(rest.len());
                let style = match first.is_ascii_digit() {
                    true => NUMBER,
                    false if self.keywords.contains(&&rest[..len]) => KEYWORD,
                    false => PLAIN,
                };
                (len, style)
            } else {
                (first.len_utf8(), PLAIN)
            };
            add(&rest[..len], style);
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
