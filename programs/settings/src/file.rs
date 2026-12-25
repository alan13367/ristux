//! A text file with settings: sections in brackets, and lines with a name, `=`, and a value.
//!
//! ```text
//! # What stands after a hash is a comment.
//! [appearance]
//! accent = "#4c8dff"
//! ```
//!
//! People and programs write the same file, so changing a value keeps everything else as it is.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Something in a file that is not understood.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Problem {
    /// The first one is 1.
    pub line: usize,
    pub text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum Line {
    #[default]
    Other,
    Section(String),
    /// A name and its value.
    Value(String, String),
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    lines: Vec<(String, Line)>,
    pub problems: Vec<Problem>,
}

/// A value without its quotes and without a comment behind it.
fn value_of(text: &str) -> Result<String, &'static str> {
    let text = text.trim();
    let Some(rest) = text.strip_prefix('"') else {
        let end = text.find(" #").unwrap_or(text.len());
        return Ok(text[..end].trim_end().into());
    };
    let mut value = String::new();
    let mut characters = rest.chars();
    loop {
        match characters.next() {
            Some('"') => break,
            Some('\\') => match characters.next() {
                Some('n') => value.push('\n'),
                Some(character) => value.push(character),
                None => return Err("the quote does not end"),
            },
            Some(character) => value.push(character),
            None => return Err("the quote does not end"),
        }
    }
    match characters.as_str().trim_start() {
        "" => Ok(value),
        rest if rest.starts_with('#') => Ok(value),
        _ => Err("there is something behind the quote"),
    }
}

fn quoted(value: &str) -> String {
    let is_plain = |it: char| it.is_alphanumeric() || "-_./+".contains(it);
    if !value.is_empty() && value.chars().all(is_plain) {
        return value.into();
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", escaped.replace('\n', "\\n"))
}

fn understand(text: &str) -> Result<Line, &'static str> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('#') {
        return Ok(Line::Other);
    }
    if let Some(rest) = text.strip_prefix('[') {
        let name = rest.strip_suffix(']').ok_or("a `]` is missing")?;
        return Ok(Line::Section(name.trim().into()));
    }
    let (name, value) = text.split_once('=').ok_or("a `=` is missing")?;
    Ok(Line::Value(name.trim().into(), value_of(value)?))
}

impl Settings {
    pub fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for (number, text) in text.lines().enumerate() {
            let line = understand(text).unwrap_or_else(|problem| {
                settings.problems.push(Problem {
                    line: number + 1,
                    text: problem.into(),
                });
                Line::Other
            });
            settings.lines.push((text.into(), line));
        }
        settings
    }

    /// A file that is not there has no settings.
    pub fn read(path: &Path) -> io::Result<Self> {
        match fs::read(path) {
            Ok(bytes) => Ok(Self::parse(&String::from_utf8_lossy(&bytes))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    /// Writes all of it at once, so that nobody ever reads a half of it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".new{}", std::process::id()));
        let new = path.with_file_name(name);
        fs::write(&new, self.to_string())?;
        fs::rename(&new, path)
    }

    /// All values with their line, section, and name.
    pub fn values(&self) -> impl Iterator<Item = (usize, &str, &str, &str)> {
        let mut section = "";
        let lines = self.lines.iter().enumerate();
        lines.filter_map(move |(number, (_, line))| match line {
            Line::Section(name) => {
                section = name;
                None
            }
            Line::Value(name, value) => Some((number + 1, section, name.as_str(), value.as_str())),
            Line::Other => None,
        })
    }

    /// The last one counts if there are several.
    pub fn get(&self, section: &str, name: &str) -> Option<&str> {
        let found = self.values().filter(|it| (it.1, it.2) == (section, name));
        found.last().map(|(.., value)| value)
    }

    pub fn set(&mut self, section: &str, name: &str, value: &str) {
        let line = Line::Value(name.into(), value.into());
        let text = format!("{name} = {}", quoted(value));
        let found = self.values().filter(|it| (it.1, it.2) == (section, name));
        if let Some(number) = found.map(|(number, ..)| number).last() {
            self.lines[number - 1] = (text, line);
            return;
        }
        // Behind the last line of its section that says something.
        let mut current = "";
        let mut end = None;
        for (number, (_, line)) in self.lines.iter().enumerate() {
            if let Line::Section(name) = line {
                current = name;
            }
            if current == section && *line != Line::Other {
                end = Some(number + 1);
            }
        }
        let end = end.unwrap_or_else(|| {
            if self.lines.last().is_some_and(|(text, _)| !text.is_empty()) {
                self.lines.push((String::new(), Line::Other));
            }
            if !section.is_empty() {
                let head = Line::Section(section.into());
                self.lines.push((format!("[{section}]"), head));
            }
            self.lines.len()
        });
        self.lines.insert(end, (text, line));
    }

    /// Takes a value away, so that the usual one counts.
    pub fn remove(&mut self, section: &str, name: &str) {
        let found = self.values().filter(|it| (it.1, it.2) == (section, name));
        let numbers: Vec<usize> = found.map(|(number, ..)| number).collect();
        for number in numbers.into_iter().rev() {
            self.lines.remove(number - 1);
        }
    }
}

impl std::fmt::Display for Settings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut lines = self.lines.iter();
        lines.try_for_each(|(text, _)| writeln!(formatter, "{text}"))
    }
}

/// Where the settings of the user are.
pub fn directory() -> PathBuf {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let config = set("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| {
        let home = PathBuf::from(set("HOME")?);
        Some(home.join(".config"))
    });
    config
        .unwrap_or_else(|| "/root/.config".into())
        .join("ristux")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# mine\n[one]\na = 1 # number\nb = \"x # y\" # text\n\n[two]\na = 2\nbad\n";

    #[test]
    fn values_are_found() {
        let settings = Settings::parse(TEXT);
        assert_eq!(settings.get("one", "a"), Some("1"));
        assert_eq!(settings.get("one", "b"), Some("x # y"));
        assert_eq!(settings.get("two", "a"), Some("2"));
        assert_eq!(settings.get("two", "b"), None);
        assert_eq!(settings.problems.len(), 1);
        assert_eq!(settings.problems[0].line, 8);
        assert_eq!(settings.to_string(), TEXT);
    }

    #[test]
    fn changes_keep_the_rest() {
        let mut settings = Settings::parse(TEXT);
        settings.set("one", "a", "3");
        settings.set("one", "c", "say \"hi\"");
        settings.set("three", "d", "#fff");
        settings.remove("two", "a");
        let expected = "# mine\n[one]\na = 3\nb = \"x # y\" # text\nc = \"say \\\"hi\\\"\"\n\n\
            [two]\nbad\n\n[three]\nd = \"#fff\"\n";
        assert_eq!(settings.to_string(), expected);
        let again = Settings::parse(expected);
        assert_eq!(again.get("one", "c"), Some("say \"hi\""));
        assert_eq!(again.get("three", "d"), Some("#fff"));
        let mut empty = Settings::default();
        empty.set("a", "b", "");
        assert_eq!(empty.to_string(), "[a]\nb = \"\"\n");
    }

    #[test]
    fn files_are_replaced_as_a_whole() {
        let directory =
            std::env::temp_dir().join(format!("ristux-settings-{}", std::process::id()));
        let path = directory.join("some/file.conf");
        assert!(Settings::read(&path).unwrap().lines.is_empty());
        Settings::parse(TEXT).save(&path).unwrap();
        assert_eq!(Settings::read(&path).unwrap().to_string(), TEXT);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::remove_file(&path).unwrap();
        let _ = fs::remove_dir(directory.join("some"));
        let _ = fs::remove_dir(directory);
    }
}
