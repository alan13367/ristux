//! The programs that have a name and an icon, from the `.desktop` files that all desktops use.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
    rc::Rc,
};

use ristux_toolkit::{
    Element,
    drawing::{paint::Picture, pictures},
    icon, icon_picture,
};

/// Where the systems of the command `linux` are.
const SYSTEMS: &str = "/var/lib/linux";
/// The link to the one that is meant without a name.
const USUAL_SYSTEM: &str = "default";
/// As many as Linux follows.
const MOST_LINKS: usize = 40;
/// The best sizes of icons first. Making them smaller looks better than making them larger.
const ICON_SIZES: [&str; 7] = [
    "64x64", "48x48", "96x96", "128x128", "256x256", "32x32", "512x512",
];

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Application {
    /// The name of its file, without the ending.
    pub id: String,
    /// What its windows call themselves, if that is not the name of the file.
    pub window: String,
    pub name: String,
    pub comment: String,
    /// The command, with `%f` and the like for files.
    exec: String,
    icon: String,
    /// A file with an icon, for programs that do not use those of Ristux.
    picture: Option<PathBuf>,
    /// The system of `linux` that it belongs to.
    system: Option<String>,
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
                "StartupWMClass" => app.window = value,
                "Terminal" => app.needs_terminal = is_on,
                "MimeType" => {
                    let kinds = value.split(';').filter(|kind| !kind.is_empty());
                    app.kinds = kinds.map(String::from).collect();
                }
                "NoDisplay" | "Hidden" => app.is_hidden |= is_on,
                // Tools of another desktop, such as its settings.
                "OnlyShowIn" => app.is_hidden = true,
                _ => {}
            }
        }
        app.keywords = app.keywords.to_lowercase();
        (is_application && !app.name.is_empty() && !app.exec.is_empty()).then_some(app)
    }

    pub fn opens(&self, kind: &str) -> bool {
        self.kinds.iter().any(|known| known == kind)
    }

    /// Whether it is a program of Ristux, and not one for Linux.
    pub fn is_own(&self) -> bool {
        self.system.is_none()
    }

    pub fn icon<M>(&self, size: i32) -> Element<M> {
        match self.picture.as_deref().and_then(icon_file) {
            Some(picture) => icon_picture(picture, size),
            None => icon(&self.icon, size),
        }
    }

    /// The command that opens some files, or none. A program for Linux can use these files, and
    /// nothing beside them.
    pub fn command(&self, files: &[PathBuf]) -> Vec<String> {
        let names = files.iter().map(|file| file.to_string_lossy().into_owned());
        self.with(&names.collect::<Vec<_>>(), true)
    }

    /// The command that opens an address, such as that of a page.
    pub fn command_for_address(&self, address: &str) -> Vec<String> {
        self.with(&[address.into()], false)
    }

    fn with(&self, names: &[String], are_files: bool) -> Vec<String> {
        let files = || names.iter().cloned();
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
        if let Some(system) = &self.system {
            let mut start = ["/bin/linux", "run", "-s", system]
                .map(String::from)
                .to_vec();
            if are_files {
                start.extend(files().map(|file| format!("--write={file}")));
            }
            start.push("--".into());
            command.splice(0..0, start);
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

/// Reads each file only once.
fn icon_file(path: &Path) -> Option<Rc<Picture>> {
    thread_local! {
        static KNOWN: RefCell<BTreeMap<PathBuf, Option<Rc<Picture>>>> = RefCell::default();
    }
    KNOWN.with_borrow_mut(|known| {
        let read = || pictures::read(path).ok().map(Rc::new);
        known.entry(path.into()).or_insert_with(read).clone()
    })
}

/// Finds a file in a system for Linux. Links there mean files in the same system, also with paths
/// that begin with `/`.
fn file_in(root: &Path, path: &str) -> Option<PathBuf> {
    let mut found = root.to_path_buf();
    let mut rest: Vec<OsString> = parts(Path::new(path));
    let mut links = 0;
    while let Some(part) = rest.pop() {
        if part == ".." {
            if found != root {
                found.pop();
            }
            continue;
        }
        let next = found.join(part);
        match fs::read_link(&next) {
            Ok(target) => {
                links += 1;
                if links > MOST_LINKS {
                    return None;
                }
                if target.is_absolute() {
                    found = root.into();
                }
                rest.extend(parts(&target));
            }
            Err(_) => found = next,
        }
    }
    found.is_file().then_some(found)
}

/// The names in a path, with the last one first.
fn parts(path: &Path) -> Vec<OsString> {
    let parts = path.components().rev();
    let names = parts.filter(|part| matches!(part, Component::Normal(_) | Component::ParentDir));
    names.map(|part| part.as_os_str().into()).collect()
}

/// The file of an icon in a system for Linux.
fn icon_in(root: &Path, name: &str) -> Option<PathBuf> {
    let place = |path: String| file_in(root, &path);
    if name.contains('/') {
        return place(name.into());
    }
    let themes = ICON_SIZES.map(|size| format!("usr/share/icons/hicolor/{size}/apps/{name}.png"));
    let mut all = themes
        .into_iter()
        .chain([format!("usr/share/pixmaps/{name}.png")]);
    all.find_map(place)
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
    let language = language();
    let language = language.as_deref();
    let mut found = BTreeMap::new();
    for root in systems(Path::new(SYSTEMS)) {
        read_system(&root, language, &mut found);
    }
    read(&directories(), language, &mut found);
    let mut found: Vec<Application> = found.into_values().collect();
    found.sort_by_cached_key(|app| app.name.to_lowercase());
    found
}

/// The directories of the systems for Linux. The usual one is last, so its programs are used
/// instead of those with the same name in others.
fn systems(place: &Path) -> Vec<PathBuf> {
    let usual = place.join(USUAL_SYSTEM).canonicalize().ok();
    let entries = fs::read_dir(place).into_iter().flatten().flatten();
    let mut found: Vec<PathBuf> = entries
        .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.path().canonicalize().ok())
        .collect();
    found.sort_by_key(|path| (usual.as_ref() == Some(path), path.clone()));
    found
}

fn read_system(root: &Path, language: Option<&str>, all: &mut BTreeMap<String, Application>) {
    let mut found = BTreeMap::new();
    read(&[root.join("usr/share/applications")], language, &mut found);
    let name = root.file_name().unwrap_or_default().to_string_lossy();
    for app in found.values_mut() {
        app.system = Some(name.clone().into_owned());
        app.picture = icon_in(root, &app.icon);
    }
    all.append(&mut found);
}

fn read(
    directories: &[PathBuf],
    language: Option<&str>,
    found: &mut BTreeMap<String, Application>,
) {
    // What the user has comes last, and is used instead of what everybody has.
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
}

fn read_text(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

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
    fn programs_for_linux_run_in_their_system() {
        let place = env::temp_dir().join(format!("applications-{}", std::process::id()));
        for (system, name) in [("alpine", "Browser"), ("debian", "Other")] {
            let applications = place.join(system).join("usr/share/applications");
            fs::create_dir_all(&applications).unwrap();
            let text = format!("[Desktop Entry]\nName={name}\nExec=browse --new %u\nIcon=web\n");
            fs::write(applications.join("browse.desktop"), text).unwrap();
        }
        let icons = place.join("alpine/usr/share/icons/hicolor/48x48/apps");
        fs::create_dir_all(&icons).unwrap();
        fs::write(icons.join("web.png"), "").unwrap();
        let link = |target, name| symlink(target, icons.join(name)).unwrap();
        link("/etc/hosts", "out.png");
        link(
            "../../../../../../../../../../../../../../etc/hosts",
            "up.png",
        );
        link("circle.png", "circle.png");
        link("/usr/share/icons/hicolor/48x48/apps/web.png", "link.png");
        symlink("alpine", place.join(USUAL_SYSTEM)).unwrap();

        let roots = systems(&place);
        assert_eq!(roots.len(), 2);
        let mut found = BTreeMap::new();
        for root in &roots {
            read_system(root, None, &mut found);
        }
        let app = &found["browse"];
        assert_eq!(app.name, "Browser");
        assert!(!app.is_own() && app.picture.is_some());
        for name in ["out", "up", "circle", "none"] {
            assert_eq!(icon_in(&roots[1], name), None);
        }
        for name in ["link", "/usr/share/icons/hicolor/48x48/apps/link.png"] {
            assert_eq!(icon_in(&roots[1], name), app.picture);
        }
        let start = "/bin/linux run -s alpine";
        let all = |command: Vec<String>| command.join(" ");
        assert_eq!(all(app.command(&[])), format!("{start} -- browse --new"));
        assert_eq!(
            all(app.command(&["/a".into()])),
            format!("{start} --write=/a -- browse --new /a")
        );
        assert_eq!(
            all(app.command_for_address("https://a.b")),
            format!("{start} -- browse --new https://a.b")
        );
        fs::remove_dir_all(place).unwrap();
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
        let mut found = BTreeMap::new();
        read(std::slice::from_ref(&directory), None, &mut found);
        assert_eq!(found.len(), fs::read_dir(directory).unwrap().count());
        for app in found.into_values() {
            let icon = ristux_toolkit::drawing::shapes::icon(&app.icon);
            assert_eq!(icon, app.icon, "{}", app.id);
            assert!(!app.comment.is_empty() && app.exec.starts_with("/bin/"));
        }
    }
}
