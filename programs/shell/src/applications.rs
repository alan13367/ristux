//! The programs that have a name and an icon, from the `.desktop` files that all desktops use.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Application {
    /// The name of its file, without the ending.
    pub id: String,
    pub name: String,
    pub comment: String,
    /// The command, with `%f` and the like for files.
    exec: String,
    pub icon: String,
    /// It needs a terminal to run in.
    pub needs_terminal: bool,
    /// Other words to find it by, in small letters.
    keywords: String,
    /// The kinds of files that it opens.
    kinds: Vec<String>,
    is_hidden: bool,
}

/// The first two letters of the language of the user, such as `es`.
fn language() -> Option<String> {
    let set = |name| env::var(name).ok().filter(|value| !value.is_empty());
    let value = set("LC_ALL")
        .or_else(|| set("LC_MESSAGES"))
        .or_else(|| set("LANG"))?;
    let language = value.split(['_', '.', '@']).next()?;
    (language.len() == 2).then(|| language.into())
}

impl Application {
    fn parse(id: &str, text: &str, language: Option<&str>) -> Option<Self> {
        let mut app = Self {
            id: id.into(),
            ..Self::default()
        };
        let mut is_entry = false;
        let mut is_application = true;
        // A name in the language of the user counts more than the one for all.
        let mut found = [false; 3];
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                is_entry = line == "[Desktop Entry]";
                continue;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| is_entry) else {
                continue;
            };
            let (key, value) = (key.trim_end(), unescaped(value.trim_start()));
            let (key, is_translated) = match key.split_once('[') {
                Some((key, rest)) if rest.strip_suffix(']') == language => (key, true),
                Some(_) => continue,
                None => (key, false),
            };
            let is_on = value == "true";
            let translated = [
                ("Name", &mut app.name),
                ("Comment", &mut app.comment),
                ("Keywords", &mut app.keywords),
            ];
            for ((name, place), found) in translated.into_iter().zip(&mut found) {
                if name == key && (is_translated || !*found) {
                    *found = is_translated;
                    place.clone_from(&value);
                }
            }
            match key {
                "Type" => is_application = value == "Application",
                "Exec" => app.exec = value,
                "Icon" => app.icon = value,
                "Terminal" => app.needs_terminal = is_on,
                "MimeType" => {
                    let kinds = value.split(';').filter(|kind| !kind.is_empty());
                    app.kinds = kinds.map(String::from).collect();
                }
                "NoDisplay" | "Hidden" => app.is_hidden |= is_on,
                _ => {}
            }
        }
        app.keywords = app.keywords.to_lowercase();
        (is_application && !app.name.is_empty() && !app.exec.is_empty()).then_some(app)
    }

    pub fn opens(&self, kind: &str) -> bool {
        self.kinds.iter().any(|known| known == kind)
    }

    /// The command that opens some files, or none.
    pub fn command(&self, files: &[PathBuf]) -> Vec<String> {
        let files = || files.iter().map(|file| file.to_string_lossy().into_owned());
        let mut command = Vec::new();
        for word in words(&self.exec) {
            match word.as_str() {
                "%f" | "%u" => command.extend(files().next()),
                "%F" | "%U" => command.extend(files()),
                // Old ones, and those for icons and names.
                "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
                word => command.push(word.replace("%%", "%")),
            }
        }
        if self.needs_terminal {
            let terminal = ["/bin/terminal", "-t", &self.name, "-e"];
            command.splice(0..0, terminal.map(String::from));
        }
        command
    }

    /// How well it fits to what somebody looks for. Smaller numbers are better.
    pub fn rank(&self, wanted: &str) -> Option<u32> {
        let name = self.name.to_lowercase();
        let starts_word = |text: &str| {
            let words = &mut text.split(|it: char| !it.is_alphanumeric());
            words.any(|word| word.starts_with(wanted))
        };
        match () {
            _ if name == wanted => Some(0),
            _ if name.starts_with(wanted) => Some(1),
            _ if starts_word(&name) || self.id.starts_with(wanted) => Some(2),
            _ if starts_word(&self.keywords) => Some(3),
            _ if name.contains(wanted) => Some(4),
            _ if starts_word(&self.comment.to_lowercase()) => Some(5),
            _ => None,
        }
    }
}

fn unescaped(value: &str) -> String {
    let mut text = String::new();
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => match characters.next() {
                Some('s') => text.push(' '),
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some('\\') => text.push('\\'),
                // The quotes of a command are looked at later.
                Some(other) => text.extend(['\\', other]),
                None => {}
            },
            _ => text.push(character),
        }
    }
    text
}

/// The words of a command. Quotes keep spaces, as the specification of these files says.
pub fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut is_quoted = false;
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        match character {
            '"' => {
                is_quoted = !is_quoted;
                word.get_or_insert_default();
            }
            '\\' => word.get_or_insert_default().extend(characters.next()),
            ' ' | '\t' if !is_quoted => words.extend(word.take()),
            _ => word.get_or_insert_default().push(character),
        }
    }
    words.extend(word);
    words
}

fn directories() -> Vec<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let own = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty());
    let own = own
        .map(PathBuf::from)
        .or_else(|| Some(home?.join(".local/share")));
    let all = ["/usr/share", "/usr/local/share"].map(PathBuf::from);
    let all = all.into_iter().chain(own);
    all.map(|directory| directory.join("applications"))
        .collect()
}

/// All that can be shown, in the order of their names.
pub fn all() -> Vec<Application> {
    let mut found = with_hidden();
    found.retain(|app| !app.is_hidden);
    found
}

/// Also those that only open files.
pub fn with_hidden() -> Vec<Application> {
    read(&directories(), language().as_deref())
}

fn read(directories: &[PathBuf], language: Option<&str>) -> Vec<Application> {
    // What the user has comes last, and is used instead of what everybody has.
    let mut found = BTreeMap::new();
    let entries = directories.iter().filter_map(|it| fs::read_dir(it).ok());
    for entry in entries.flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ending| ending != "desktop") {
            continue;
        }
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        let text = read_text(&path);
        if let Some(app) = Application::parse(&id, &text, language) {
            found.insert(app.id.clone(), app);
        }
    }
    let mut found: Vec<Application> = found.into_values().collect();
    found.sort_by_cached_key(|app| app.name.to_lowercase());
    found
}

fn read_text(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "[Desktop Entry]\nType=Application\nName=Text editor\nName[es]=Editor de texto\n\
        Name[de]=Texteditor\nExec=/bin/edit \"%%x\" a\\\\ b %f %i\nTerminal=true\nKeywords=Write;Notes;\n\
        [Desktop Action new]\nName=Other\n";

    #[test]
    fn files_are_understood() {
        let app = Application::parse("edit", TEXT, Some("es")).unwrap();
        assert_eq!(app.name, "Editor de texto");
        let command = app.command(&["/a b".into(), "/c".into()]);
        let expected = [
            "/bin/terminal",
            "-t",
            "Editor de texto",
            "-e",
            "/bin/edit",
            "%x",
            "a b",
            "/a b",
        ];
        assert_eq!(command, expected);
        let app = Application::parse("edit", TEXT, None).unwrap();
        assert_eq!(app.name, "Text editor");
        assert!(Application::parse("x", "[Desktop Entry]\nName=X\n", None).is_none());
        assert!(Application::parse("x", "Name=X\nExec=x\n", None).is_none());
    }

    #[test]
    fn the_best_one_is_first() {
        let app = Application::parse("edit", TEXT, None).unwrap();
        let ranks = ["text editor", "text", "edi", "notes", "itor", "zzz"].map(|it| app.rank(it));
        assert_eq!(ranks, [Some(0), Some(1), Some(2), Some(3), Some(4), None]);
    }

    #[test]
    fn words_may_have_quotes() {
        assert_eq!(words(r#"a "b c"d  "" e\ f"#), ["a", "b cd", "", "e f"]);
        assert!(words("  ").is_empty());
    }

    #[test]
    fn those_that_come_with_the_system_are_complete() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("applications");
        let found = read(std::slice::from_ref(&directory), None);
        assert_eq!(found.len(), fs::read_dir(directory).unwrap().count());
        for app in found {
            let icon = ristux_toolkit::drawing::shapes::icon(&app.icon);
            assert_eq!(icon, app.icon, "{}", app.id);
            assert!(!app.comment.is_empty() && app.exec.starts_with("/bin/"));
        }
    }
}
