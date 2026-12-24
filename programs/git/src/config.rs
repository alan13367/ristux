//! The settings, and `git config`.
//!
//! Files are changed line by line, so that comments and the order of others stay.

use std::{
    fs,
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{
    repository::Git,
    stop::{Result, Stop, error, fatal},
    words::{Known, Style, Words},
};

/// A setting, and where it is in its file.
#[derive(Debug, Clone, PartialEq)]
struct Setting {
    /// The name, whose first and last part are in small letters.
    name: String,
    /// Nothing for `name` without `=`, which means `true`.
    value: Option<String>,
    place: Range<usize>,
}

/// A section such as `[branch "main"]`, with the place of its first line.
#[derive(Debug, Clone, PartialEq)]
struct Section {
    name: String,
    head: Range<usize>,
    end: usize,
}

#[derive(Debug, Default)]
struct Parsed {
    settings: Vec<Setting>,
    sections: Vec<Section>,
}

/// Reads a section between brackets, as in `branch "main"`.
fn section_name(text: &str) -> Option<String> {
    let (name, rest) = match text.find([' ', '\t']) {
        Some(at) => (&text[..at], text[at..].trim()),
        None => (text, ""),
    };
    let is_plain = |sign: char| sign.is_ascii_alphanumeric() || "-.".contains(sign);
    if name.is_empty() || !name.chars().all(is_plain) {
        return None;
    }
    if rest.is_empty() {
        return Some(name.to_ascii_lowercase());
    }
    let inner = rest.strip_prefix('"')?.strip_suffix('"')?;
    let mut sub = String::new();
    let mut signs = inner.chars();
    while let Some(sign) = signs.next() {
        sub.push(if sign == '\\' { signs.next()? } else { sign });
    }
    Some(format!("{}.{sub}", name.to_ascii_lowercase()))
}

fn parse(text: &str, file: &str) -> Result<Parsed> {
    let mut parsed = Parsed::default();
    let mut at = 0;
    let bad = |at: usize| {
        let line = text[..at].matches('\n').count() + 1;
        fatal(format!("bad config line {line} in file {file}"))
    };
    while at < text.len() {
        let start = at;
        let line_end = |from: usize| {
            text[from..]
                .find('\n')
                .map_or(text.len(), |len| from + len + 1)
        };
        let line = text[start..line_end(start)].trim_start();
        let begin = line_end(start) - line.len();
        if line.trim_end().is_empty() || line.starts_with(['#', ';']) {
            at = line_end(start);
            continue;
        }
        if line.starts_with('[') {
            // A `]` can also be in the quoted part.
            let mut is_quoted = false;
            let end = line.char_indices().find(|(at, sign)| {
                let is_escaped = *at > 0 && line.as_bytes()[at - 1] == b'\\';
                if *sign == '"' && !is_escaped {
                    is_quoted = !is_quoted;
                }
                *sign == ']' && !is_quoted
            });
            let Some((end, _)) = end else {
                return bad(start);
            };
            let Some(name) = section_name(line[1..end].trim()) else {
                return bad(start);
            };
            if let Some(last) = parsed.sections.last_mut() {
                last.end = start;
            }
            let rest = begin + end + 1;
            let has_more = !text[rest..line_end(rest)].trim().is_empty();
            at = if has_more { rest } else { line_end(rest) };
            parsed.sections.push(Section {
                name,
                head: start..at,
                end: text.len(),
            });
            continue;
        }
        let Some(section) = parsed.sections.last() else {
            return bad(start);
        };
        let len = line.find(|sign: char| !sign.is_ascii_alphanumeric() && sign != '-');
        let len = len.unwrap_or(line.len());
        let key = line[..len].to_ascii_lowercase();
        if !key.starts_with(|sign: char| sign.is_ascii_alphabetic()) {
            return bad(start);
        }
        let rest = line[len..].trim_start_matches([' ', '\t']);
        let mut value = None;
        at = line_end(start);
        if let Some(rest) = rest.strip_prefix('=') {
            let from = begin + line.len() - rest.len();
            let Some((read, end)) = read_value(&text[from..]) else {
                return bad(start);
            };
            (value, at) = (Some(read), from + end);
        } else if !rest.trim_end().is_empty() && !rest.starts_with(['#', ';']) {
            return bad(start);
        }
        parsed.settings.push(Setting {
            name: format!("{}.{key}", section.name),
            value,
            place: start..at,
        });
    }
    Ok(parsed)
}

/// Reads a value up to the end of its line, with quotes and `\` at the ends of lines.
fn read_value(text: &str) -> Option<(String, usize)> {
    let mut value = String::new();
    let mut kept = 0;
    let mut is_quoted = false;
    let mut is_comment = false;
    let mut signs = text.char_indices();
    while let Some((at, sign)) = signs.next() {
        if sign == '\n' {
            value.truncate(kept);
            return (!is_quoted).then_some((value, at + 1));
        }
        if is_comment {
            continue;
        }
        match sign {
            '\\' => {
                value.push(match signs.next()?.1 {
                    '\n' => continue,
                    'n' => '\n',
                    't' => '\t',
                    'b' => '\u{8}',
                    sign @ ('"' | '\\') => sign,
                    _ => return None,
                });
                kept = value.len();
            }
            '"' => {
                is_quoted = !is_quoted;
                kept = value.len();
            }
            '#' | ';' if !is_quoted => is_comment = true,
            ' ' | '\t' | '\r' if !is_quoted => {
                if !value.is_empty() {
                    value.push(sign);
                }
            }
            sign => {
                value.push(sign);
                kept = value.len();
            }
        }
    }
    value.truncate(kept);
    (!is_quoted).then_some((value, text.len()))
}

/// Writes a value so that it is read as the same.
fn written(value: &str) -> String {
    let needs_quotes =
        value.starts_with(' ') || value.ends_with(' ') || value.contains(['#', ';', '\r']);
    let mut text = String::new();
    for sign in value.chars() {
        match sign {
            '\n' => text += "\\n",
            '\t' => text += "\\t",
            '"' | '\\' => {
                text.push('\\');
                text.push(sign);
            }
            sign => text.push(sign),
        }
    }
    if needs_quotes {
        format!("\"{text}\"")
    } else {
        text
    }
}

/// The first line of a section.
fn head_of(section: &str) -> String {
    match section.split_once('.') {
        Some((name, sub)) => {
            let sub = sub.replace('\\', "\\\\").replace('"', "\\\"");
            format!("[{name} \"{sub}\"]\n")
        }
        None => format!("[{section}]\n"),
    }
}

/// The name of a setting as it is compared, or what is wrong with it.
fn name_of(name: &str) -> Result<String> {
    let Some((section, key)) = name.rsplit_once('.') else {
        return Err(Stop::Error(
            format!("key does not contain a section: {name}"),
            2,
        ));
    };
    let is_key = |key: &str| {
        key.starts_with(|sign: char| sign.is_ascii_alphabetic())
            && key
                .chars()
                .all(|sign| sign.is_ascii_alphanumeric() || sign == '-')
    };
    if key.is_empty() {
        return Err(Stop::Error(
            format!("key does not contain variable name: {name}"),
            2,
        ));
    }
    let (first, sub) = match section.split_once('.') {
        Some((first, sub)) => (first, Some(sub)),
        None => (section, None),
    };
    let is_plain = |sign: char| sign.is_ascii_alphanumeric() || sign == '-';
    if !is_key(key) || first.is_empty() || !first.chars().all(is_plain) {
        return Err(Stop::Error(format!("invalid key: {name}"), 1));
    }
    let (first, key) = (first.to_ascii_lowercase(), key.to_ascii_lowercase());
    Ok(match sub {
        Some(sub) => format!("{first}.{sub}.{key}"),
        None => format!("{first}.{key}"),
    })
}

/// What happens to the values that are there.
#[derive(Clone, Copy, PartialEq)]
enum How {
    /// The only one is replaced. Several are an error.
    Set,
    ReplaceAll,
    Add,
}

/// A file with settings.
struct File {
    path: PathBuf,
    text: String,
    parsed: Parsed,
}

impl File {
    fn read(path: &Path) -> Result<Self> {
        let text = match fs::read(path) {
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(_) => String::new(),
        };
        let parsed = parse(&text, &path.display().to_string())?;
        Ok(Self {
            path: path.to_owned(),
            text,
            parsed,
        })
    }

    fn write(&self, text: &str) -> Result {
        if let Some(above) = self
            .path
            .parent()
            .filter(|above| !above.as_os_str().is_empty())
        {
            fs::create_dir_all(above)?;
        }
        // One that is a link stays one.
        let path = self.path.canonicalize().unwrap_or(self.path.clone());
        crate::moves::write_whole(&path, text.as_bytes())
    }

    fn matching(&self, name: &str, matches: &dyn Fn(&str) -> bool) -> Vec<&Setting> {
        let settings = self.parsed.settings.iter();
        settings
            .filter(|one| one.name == name && matches(one.value.as_deref().unwrap_or("true")))
            .collect()
    }

    /// Changes a setting. `shown` is the name with the letters that the user gave.
    fn set(&self, shown: &str, value: &str, how: How, matches: &dyn Fn(&str) -> bool) -> Result {
        let name = name_of(shown)?;
        let key = shown.rsplit('.').next().unwrap_or_default();
        let line = format!("\t{key} = {}\n", written(value));
        let known = self.matching(&name, matches);
        let mut text = self.text.clone();
        if how == How::Set && known.len() > 1 {
            eprintln!("warning: {name} has multiple values");
            return Err(Stop::Error(
                "cannot overwrite multiple values with a single value\n       Use a regexp, \
                 --add or --replace-all to change "
                    .to_owned()
                    + shown
                    + ".",
                5,
            ));
        }
        if let Some((last, more)) = known.split_last().filter(|_| how != How::Add) {
            text.replace_range(last.place.clone(), &line);
            for one in more.iter().rev() {
                text.replace_range(one.place.clone(), "");
            }
            return self.write(&text);
        }
        let section = name.rsplit_once('.').map_or("", |parts| parts.0);
        // It goes to the end of the last section with this name, but before empty lines.
        let found = self.parsed.sections.iter().rfind(|one| one.name == section);
        match found {
            Some(found) => {
                let settings = self.parsed.settings.iter();
                let inside = settings
                    .filter(|one| found.head.start < one.place.end && one.place.end <= found.end);
                let at = inside
                    .map(|one| one.place.end)
                    .max()
                    .unwrap_or(found.head.end);
                let start = if text[..at].ends_with('\n') || at == 0 {
                    ""
                } else {
                    "\n"
                };
                text.insert_str(at, &format!("{start}{line}"));
            }
            None => {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                let shown = shown.rsplit_once('.').map_or("", |parts| parts.0);
                text += &head_of(shown);
                text += &line;
            }
        }
        self.write(&text)
    }

    /// Removes settings. Sections that are empty then go, too.
    fn unset(&self, name: &str, all: bool, matches: &dyn Fn(&str) -> bool) -> Result {
        let name = name_of(name)?;
        let known = self.matching(&name, matches);
        if known.is_empty() {
            return Err(Stop::Status(5));
        }
        if known.len() > 1 && !all {
            eprintln!("warning: {name} has multiple values");
            return Err(Stop::Status(5));
        }
        let mut text = self.text.clone();
        for one in known.iter().rev() {
            text.replace_range(one.place.clone(), "");
        }
        let left = parse(&text, "")?;
        let section = name.rsplit_once('.').map_or("", |parts| parts.0);
        for found in left.sections.iter().rev().filter(|one| one.name == section) {
            if text[found.head.end..found.end].trim().is_empty() {
                text.replace_range(found.head.start..found.end, "");
            }
        }
        self.write(&text)
    }

    fn remove_section(&self, name: &str, new: Option<&str>) -> Result<bool> {
        let name = lower_section(name);
        let mut text = self.text.clone();
        let mut is_found = false;
        for found in self
            .parsed
            .sections
            .iter()
            .rev()
            .filter(|one| one.name == name)
        {
            is_found = true;
            match new {
                Some(new) => text.replace_range(found.head.clone(), &head_of(new)),
                None => text.replace_range(found.head.start..found.end, ""),
            }
        }
        if is_found {
            self.write(&text)?;
        }
        Ok(is_found)
    }
}

fn lower_section(name: &str) -> String {
    match name.split_once('.') {
        Some((first, sub)) => format!("{}.{sub}", first.to_ascii_lowercase()),
        None => name.to_ascii_lowercase(),
    }
}

impl Git {
    fn config_file(&self) -> PathBuf {
        self.repo.common_dir().join("config")
    }

    pub fn set_config(&self, name: &str, value: &str) -> Result {
        File::read(&self.config_file())?.set(name, value, How::ReplaceAll, &|_| true)
    }

    pub fn add_config(&self, name: &str, value: &str) -> Result {
        File::read(&self.config_file())?.set(name, value, How::Add, &|_| true)
    }

    pub fn unset_config(&self, name: &str) -> Result {
        match File::read(&self.config_file())?.unset(name, true, &|_| true) {
            Err(Stop::Status(5)) => Ok(()),
            result => result,
        }
    }

    pub fn remove_section(&self, section: &str, name: &str) -> Result {
        File::read(&self.config_file())?.remove_section(&format!("{section}.{name}"), None)?;
        Ok(())
    }

    pub fn rename_section(&self, old: &str, new: &str) -> Result<bool> {
        File::read(&self.config_file())?.remove_section(old, Some(new))
    }

    /// All values of a setting of this repository, in their order.
    pub fn own_values(&self, name: &str) -> Result<Vec<String>> {
        let file = File::read(&self.config_file())?;
        let found = file.matching(&name_of(name)?, &|_| true);
        Ok(found.iter().filter_map(|one| one.value.clone()).collect())
    }
}

const KNOWN: Known = Known {
    usage: "git config list [<file-option>] [<display-option>] [--includes]
   or: git config get [<file-option>] [<display-option>] [--includes] [--all] [--regexp] [--value=<value>] [--fixed-value] [--default=<default>] <name>
   or: git config set [<file-option>] [--type=<type>] [--all] [--value=<value>] [--fixed-value] <name> <value>
   or: git config unset [<file-option>] [--all] [--value=<value>] [--fixed-value] <name>
   or: git config rename-section [<file-option>] <old-name> <new-name>
   or: git config remove-section [<file-option>] <name>
   or: git config edit [<file-option>]
   or: git config [<file-option>] --get-colorbool <name> [<stdout-is-tty>]",
    options: "/global /system /local /worktree f/file= /blob= /get /get-all /get-regexp \
              /get-urlmatch /replace-all /add /unset /unset-all /rename-section /remove-section \
              l/list e/edit /get-color /get-colorbool t/type= /bool /int /bool-or-int \
              /bool-or-str /path /expiry-date z/null /name-only /show-origin /show-scope \
              /show-names /includes /default= /fixed-value /comment= /all /regexp /value= \
              /append",
    style: Style::Usual,
};

/// A setting with the file that it is from.
struct Found {
    name: String,
    value: Option<String>,
    scope: &'static str,
    origin: String,
}

fn home_files() -> Vec<PathBuf> {
    if let Some(path) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        return vec![path.into()];
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let own = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    vec![
        own.unwrap_or(home.join(".config")).join("git/config"),
        home.join(".gitconfig"),
    ]
}

fn read_into(
    path: &Path,
    shown: &str,
    scope: &'static str,
    depth: usize,
    found: &mut Vec<Found>,
) -> Result {
    if depth > 10 || !path.exists() {
        return Ok(());
    }
    for one in File::read(path)?.parsed.settings {
        let included = (one.name == "include.path")
            .then(|| one.value.clone())
            .flatten();
        found.push(Found {
            name: one.name,
            value: one.value,
            scope,
            origin: format!("file:{shown}"),
        });
        if let Some(name) = included {
            let place = match name.strip_prefix("~/") {
                Some(rest) => {
                    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest)
                }
                None => path.parent().unwrap_or(Path::new("")).join(name),
            };
            read_into(
                &place,
                &place.display().to_string(),
                scope,
                depth + 1,
                found,
            )?;
        }
    }
    Ok(())
}

/// The settings of all files, or of one of them.
fn collect(words: &Words, git: Option<&Git>) -> Result<Vec<Found>> {
    let mut found = Vec::new();
    if let Some((path, scope)) = chosen(words, git)? {
        let shown = path.display().to_string();
        let is_asked = words.has("file");
        if is_asked && !path.exists() {
            return fatal(format!(
                "unable to read config file '{shown}': No such file or directory"
            ));
        }
        read_into(&path, &shown, scope, 0, &mut found)?;
        return Ok(found);
    }
    if std::env::var_os("GIT_CONFIG_NOSYSTEM").is_none() {
        read_into(
            Path::new("/etc/gitconfig"),
            "/etc/gitconfig",
            "system",
            0,
            &mut found,
        )?;
    }
    for path in home_files() {
        read_into(&path, &path.display().to_string(), "global", 0, &mut found)?;
    }
    if let Some(git) = git {
        let path = git.config_file();
        // As seen from the top, where Git goes first.
        let shown = match (git.repo.workdir(), git.repo.common_dir().parent()) {
            (Some(top), Some(above)) if top.canonicalize().ok() == above.canonicalize().ok() => {
                ".git/config".into()
            }
            _ => path.display().to_string(),
        };
        read_into(&path, &shown, "local", 0, &mut found)?;
        read_into(
            &git.own("config.worktree"),
            ".git/config.worktree",
            "worktree",
            0,
            &mut found,
        )?;
    }
    let count = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|count| count.parse().ok());
    for at in 0..count.unwrap_or(0usize) {
        let var = |what: &str| std::env::var(format!("GIT_CONFIG_{what}_{at}"));
        if let (Ok(name), Ok(value)) = (var("KEY"), var("VALUE")) {
            found.push(Found {
                name: name_of(&name)?,
                value: Some(value),
                scope: "command",
                origin: "command line:".into(),
            });
        }
    }
    Ok(found)
}

/// The file that the options name.
fn chosen(words: &Words, git: Option<&Git>) -> Result<Option<(PathBuf, &'static str)>> {
    if let Some(path) = words.value("file") {
        return Ok(Some((path.into(), "command")));
    }
    if words.has("global") {
        let files = home_files();
        let found = files.iter().rfind(|path| path.exists()).or(files.last());
        return match found {
            Some(path) => Ok(Some((path.clone(), "global"))),
            None => fatal("$HOME not set"),
        };
    }
    if words.has("system") {
        return Ok(Some(("/etc/gitconfig".into(), "system")));
    }
    if words.has("local") || words.has("worktree") {
        return match git {
            Some(git) => Ok(Some((git.config_file(), "local"))),
            None => fatal("--local can only be used inside a git repository"),
        };
    }
    Ok(None)
}

/// Brings a value into the form of a type.
fn typed(value: Option<&str>, kind: Option<&str>, name: &str, origin: &str) -> Result<String> {
    let text = value.unwrap_or("true");
    let is_true = ["true", "yes", "on"]
        .iter()
        .any(|word| text.eq_ignore_ascii_case(word));
    let is_false = text.is_empty()
        || ["false", "no", "off"]
            .iter()
            .any(|word| text.eq_ignore_ascii_case(word));
    let number = || {
        let (digits, factor) = match text.chars().last()?.to_ascii_lowercase() {
            'k' => (&text[..text.len() - 1], 1 << 10),
            'm' => (&text[..text.len() - 1], 1 << 20),
            'g' => (&text[..text.len() - 1], 1 << 30),
            _ => (text, 1),
        };
        digits.parse::<i64>().ok()?.checked_mul(factor)
    };
    let place = match origin.strip_prefix("file:") {
        Some(file) => format!(" in file {file}"),
        None => String::new(),
    };
    Ok(match kind {
        Some("bool") => match (is_true, is_false, number()) {
            (true, ..) => "true".into(),
            (_, true, _) => "false".into(),
            (.., Some(number)) => (number != 0).to_string(),
            _ => return fatal(format!("bad boolean config value '{text}' for '{name}'")),
        },
        Some("int") => match number() {
            Some(number) => number.to_string(),
            None => {
                return fatal(format!(
                    "bad numeric config value '{text}' for '{name}'{place}: invalid unit"
                ));
            }
        },
        Some("bool-or-int") => match number() {
            Some(number) => number.to_string(),
            None if is_true => "true".into(),
            None if is_false => "false".into(),
            None => {
                return fatal(format!(
                    "bad numeric config value '{text}' for '{name}'{place}: invalid unit"
                ));
            }
        },
        Some("path") => match text.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
            None => text.to_owned(),
        },
        Some("color") => match crate::pretty::color_code(text) {
            Some(code) => code,
            None => return fatal(format!("cannot parse color '{text}'")),
        },
        _ => value.unwrap_or("").to_owned(),
    })
}

pub fn run(words: &[String]) -> Result {
    let mut words = KNOWN.read(words)?;
    let git = Git::open().ok();
    let git = git.as_ref();
    // The newer way has a command as the first word.
    let mut action = [
        "list",
        "get",
        "get-all",
        "get-regexp",
        "add",
        "replace-all",
        "unset",
        "unset-all",
        "rename-section",
        "remove-section",
        "edit",
        "get-colorbool",
        "get-color",
    ]
    .into_iter()
    .find(|name| words.has(name));
    let commands = [
        "list",
        "get",
        "set",
        "unset",
        "rename-section",
        "remove-section",
        "edit",
    ];
    let first = words.operands.first().cloned().unwrap_or_default();
    if action.is_none()
        && let Some(name) = commands.into_iter().find(|name| **name == first)
    {
        words.operands.remove(0);
        action = Some(match name {
            "get" if words.has("regexp") => "get-regexp",
            "get" if words.has("all") => "get-all",
            "set" if words.has("append") => "add",
            "set" if words.has("all") => "replace-all",
            "unset" if words.has("all") => "unset-all",
            name => name,
        });
    }
    let count = words.operands.len();
    let action = match (action, count) {
        (Some(action), _) => action,
        (None, 0) => return Err(KNOWN.wrong("no action specified")),
        (None, 1) => "get",
        (None, _) => "set",
    };
    let kinds = ["bool", "int", "bool-or-int", "path"];
    let kind = words.value("type").map(str::to_owned);
    let kind = kind.or_else(|| {
        kinds
            .iter()
            .find(|kind| words.has(kind))
            .map(|kind| kind.to_string())
    });
    let operand = |at: usize| words.operands.get(at).map(String::as_str);
    // The last word can say which values are meant.
    let pattern_at = |at: usize| words.value("value").or(operand(at));
    let matcher = |pattern: Option<&str>| -> Result<Box<dyn Fn(&str) -> bool>> {
        let Some(pattern) = pattern.map(str::to_owned) else {
            return Ok(Box::new(|_| true));
        };
        if words.has("fixed-value") {
            return Ok(Box::new(move |value| value == pattern));
        }
        let (is_negated, text) = match pattern.strip_prefix('!') {
            Some(text) => (true, text),
            None => (false, pattern.as_str()),
        };
        let regex = crate::repository::extended_pattern(text, false)?;
        Ok(Box::new(move |value| {
            regex.is_match(value.as_bytes()) != is_negated
        }))
    };
    let end = if words.has("null") { '\0' } else { '\n' };
    let mut out = Vec::new();
    let show = |out: &mut Vec<u8>, one: &Found, with_name: bool| -> Result {
        if words.has("show-scope") {
            write!(
                out,
                "{}{}",
                one.scope,
                if end == '\0' { '\0' } else { '\t' }
            )?;
        }
        if words.has("show-origin") {
            write!(
                out,
                "{}{}",
                one.origin,
                if end == '\0' { '\0' } else { '\t' }
            )?;
        }
        if words.has("name-only") {
            write!(out, "{}{end}", one.name)?;
            return Ok(());
        }
        let value = typed(
            one.value.as_deref(),
            kind.as_deref(),
            &one.name,
            &one.origin,
        )?;
        if with_name {
            let between = match (action, end) {
                (_, '\0') => '\n',
                ("list", _) => '=',
                _ => ' ',
            };
            write!(out, "{}", one.name)?;
            if one.value.is_some() || kind.is_some() {
                write!(out, "{between}")?;
            }
        }
        write!(out, "{value}{end}")?;
        Ok(())
    };
    let target = || -> Result<File> {
        match (chosen(&words, git)?, git) {
            (Some((path, _)), _) => File::read(&path),
            (None, Some(git)) => File::read(&git.config_file()),
            (None, None) => fatal("not in a git directory"),
        }
    };
    match action {
        "list" => {
            for one in collect(&words, git)? {
                show(&mut out, &one, true)?;
            }
        }
        "get" | "get-all" => {
            let Some(name) = operand(0) else {
                return Err(KNOWN.wrong("wrong number of arguments, should be from 1 to 2"));
            };
            let name = match name_of(name) {
                Ok(name) => name,
                Err(Stop::Error(message, _)) => return error(message),
                Err(why) => return Err(why),
            };
            let matches = matcher(pattern_at(1))?;
            let mut found = collect(&words, git)?;
            found.retain(|one| one.name == name && matches(one.value.as_deref().unwrap_or("true")));
            if found.is_empty() {
                if let Some(default) = words.value("default") {
                    let value = typed(Some(default), kind.as_deref(), &name, "")?;
                    print!("{value}{end}");
                    return Ok(());
                }
                return Err(Stop::Status(1));
            }
            let start = if action == "get" { found.len() - 1 } else { 0 };
            for one in &found[start..] {
                show(&mut out, one, words.has("show-names"))?;
            }
        }
        "get-regexp" => {
            let pattern = operand(0).unwrap_or_default();
            let regex = crate::repository::extended_pattern(pattern, false)?;
            let matches = matcher(pattern_at(1))?;
            let mut is_found = false;
            for one in collect(&words, git)? {
                if regex.is_match(one.name.as_bytes())
                    && matches(one.value.as_deref().unwrap_or("true"))
                {
                    is_found = true;
                    show(&mut out, &one, true)?;
                }
            }
            if !is_found {
                return Err(Stop::Status(1));
            }
        }
        "set" | "add" | "replace-all" => {
            let (Some(name), Some(value)) = (operand(0), operand(1)) else {
                return Err(KNOWN.wrong("wrong number of arguments, should be 2"));
            };
            let how = match action {
                "add" => How::Add,
                "replace-all" => How::ReplaceAll,
                _ => How::Set,
            };
            let value = match kind.as_deref() {
                Some("color") | None => value.to_owned(),
                kind => typed(Some(value), kind, name, "")?,
            };
            let matches = matcher(pattern_at(2))?;
            target()?.set(name, &value, how, &matches)?;
        }
        "unset" | "unset-all" => {
            let Some(name) = operand(0) else {
                return Err(KNOWN.wrong("wrong number of arguments, should be from 1 to 2"));
            };
            let matches = matcher(pattern_at(1))?;
            target()?.unset(name, action == "unset-all", &matches)?;
        }
        "rename-section" | "remove-section" => {
            let Some(name) = operand(0) else {
                return Err(KNOWN.wrong("wrong number of arguments"));
            };
            let new = match action {
                "rename-section" => match operand(1) {
                    Some(new) => Some(new),
                    None => return Err(KNOWN.wrong("wrong number of arguments, should be 2")),
                },
                _ => None,
            };
            if !target()?.remove_section(name, new)? {
                return fatal(format!("no such section: {name}"));
            }
        }
        "edit" => {
            let file = target()?;
            if !file.path.exists() {
                file.write("")?;
            }
            match git {
                Some(git) => git.edit(&file.path)?,
                None => return fatal("not in a git directory"),
            }
        }
        "get-colorbool" => {
            let name = operand(0).unwrap_or_default();
            let is_on = match git.and_then(|git| git.setting(name).or(git.setting("color.ui"))) {
                Some(value) if value == "always" => true,
                Some(value) if value == "never" || value == "false" => false,
                _ => operand(1) == Some("true"),
            };
            println!("{is_on}");
            return if is_on { Ok(()) } else { Err(Stop::Status(1)) };
        }
        _ => {
            let name = operand(0).unwrap_or_default();
            let value = git.and_then(|git| git.setting(name));
            let value = value.or(operand(1).map(str::to_owned)).unwrap_or_default();
            write!(
                out,
                "{}",
                crate::pretty::color_code(&value).unwrap_or_default()
            )?;
        }
    }
    std::io::stdout().write_all(&out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(text: &str) -> Vec<(String, Option<String>)> {
        let settings = parse(text, "x").unwrap().settings;
        settings
            .into_iter()
            .map(|one| (one.name, one.value))
            .collect()
    }

    #[test]
    fn files_are_read() {
        let text = "[Core]\n\tBare = false ; no\n\tflag\n[branch \"Ma.in\"] merge = \"a # b\"  \n\
                    # note\n\tlong = one \\\n two\n\ttab = a\\tb\n";
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(
            values(text),
            [
                ("core.bare".into(), some("false")),
                ("core.flag".into(), None),
                ("branch.Ma.in.merge".into(), some("a # b")),
                ("branch.Ma.in.long".into(), some("one  two")),
                ("branch.Ma.in.tab".into(), some("a\tb")),
            ]
        );
        assert!(parse("x = 1\n", "x").is_err());
        assert!(parse("[a\n", "x").is_err());
    }

    #[test]
    fn values_are_written() {
        for value in ["plain", " space", "a#b", "q\"q\\", "new\nline", ""] {
            let text = format!("[a]\n\tb = {}\n", written(value));
            assert_eq!(values(&text), [("a.b".into(), Some(value.to_owned()))]);
        }
        assert_eq!(head_of("a.b \"c\""), "[a \"b \\\"c\\\"\"]\n");
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(name_of("User.Name").unwrap(), "user.name");
        assert_eq!(name_of("Branch.A.b.Merge").unwrap(), "branch.A.b.merge");
        assert!(name_of("user").is_err());
        assert!(name_of("user.1x").is_err());
    }
}
