//! The texts of the desktop in the language of the user.
//!
//! Programs hold the English text, and `tr!` looks for it in the file of the language. What has no
//! translation stays in English, so a new text never breaks anything.

use std::{
    collections::HashMap,
    env,
    fmt::Display,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

pub struct Language {
    /// As in `LANG`.
    pub code: &'static str,
    /// What its speakers call it.
    pub name: &'static str,
    /// For `LANG`, with the country that most systems use.
    pub locale: &'static str,
    texts: &'static str,
}

/// English first, and then by name.
pub const LANGUAGES: [Language; 4] = [
    Language {
        code: "en",
        name: "English",
        locale: "en_US.UTF-8",
        texts: "",
    },
    Language {
        code: "de",
        name: "Deutsch",
        locale: "de_DE.UTF-8",
        texts: include_str!("../texts/de.txt"),
    },
    Language {
        code: "es",
        name: "Español",
        locale: "es_ES.UTF-8",
        texts: include_str!("../texts/es.txt"),
    },
    Language {
        code: "fr",
        name: "Français",
        locale: "fr_FR.UTF-8",
        texts: include_str!("../texts/fr.txt"),
    },
];

/// The first two letters of the language of the user, such as `es`.
pub fn code() -> Option<String> {
    if let Some(language) = chosen() {
        return Some(language.code.into());
    }
    let set = |name| env::var(name).ok().filter(|value| !value.is_empty());
    let value = set("LC_ALL")
        .or_else(|| set("LC_MESSAGES"))
        .or_else(|| set("LANG"))?;
    let code = value.split(['_', '.', '@']).next()?;
    (code.len() == 2).then(|| code.into())
}

/// The language of those who have not chosen one, from `/etc/locale.conf`.
pub fn of_system() -> &'static Language {
    let text = std::fs::read_to_string("/etc/locale.conf").unwrap_or_default();
    let value = text.lines().find_map(|line| line.strip_prefix("LANG="));
    let code = value.and_then(|value| value.get(..2));
    code.and_then(find).unwrap_or(&LANGUAGES[0])
}

pub fn find(code: &str) -> Option<&'static Language> {
    LANGUAGES.iter().find(|language| language.code == code)
}

impl Language {
    /// Each English line is followed by its translation, and an empty line ends the pair. `\n` is a
    /// line break, and lines with `#` are comments.
    fn pairs(&self) -> impl Iterator<Item = (&'static str, &'static str)> {
        let lines = self.texts.lines().filter(|line| !line.starts_with('#'));
        let mut lines = lines.filter(|line| !line.is_empty());
        std::iter::from_fn(move || Some((lines.next()?, lines.next()?)))
    }
}

type Texts = HashMap<String, String>;

fn read(language: &Language) -> Texts {
    let whole = |text: &str| text.replace("\\n", "\n");
    let pairs = language.pairs();
    pairs.map(|(from, to)| (whole(from), whole(to))).collect()
}

/// The place in `LANGUAGES` of what the settings say, `NOBODY` if they say nothing, and `UNREAD`
/// before the first text is needed.
static CHOSEN: AtomicUsize = AtomicUsize::new(UNREAD);
const NOBODY: usize = usize::MAX;
const UNREAD: usize = usize::MAX - 1;

fn number() -> usize {
    if CHOSEN.load(Ordering::Relaxed) == UNREAD {
        choose(ristux_settings::Desktop::read().language.as_deref());
    }
    CHOSEN.load(Ordering::Relaxed)
}

/// Uses the language from the settings from now on, also for what is on the screen when it is drawn
/// again. Without one, `LANG` counts.
pub fn choose(code: Option<&str>) {
    let number = code.and_then(|code| LANGUAGES.iter().position(|it| it.code == code));
    CHOSEN.store(number.unwrap_or(NOBODY), Ordering::Relaxed);
}

/// What the settings say, for the `LANG` of programs that get started.
pub fn chosen() -> Option<&'static Language> {
    LANGUAGES.get(number())
}

/// The text in the language of the user. Usually through `tr!`.
pub fn translate(text: &'static str) -> &'static str {
    static FROM_LANG: OnceLock<usize> = OnceLock::new();
    static TEXTS: [OnceLock<Texts>; LANGUAGES.len()] = [const { OnceLock::new() }; LANGUAGES.len()];
    let number = match number() {
        NOBODY => *FROM_LANG.get_or_init(|| {
            let place = |code: String| LANGUAGES.iter().position(|it| it.code == code);
            code().and_then(place).unwrap_or(0)
        }),
        number => number,
    };
    let texts = TEXTS[number].get_or_init(|| read(&LANGUAGES[number]));
    texts.get(text).map_or(text, |it| it)
}

/// Puts values at the places `{}`, or `{0}` and `{1}` where a language needs another order.
pub fn fill(text: &str, values: &[&dyn Display]) -> String {
    let mut result = String::with_capacity(text.len() + 16);
    let mut rest = text;
    let mut next = 0;
    while let Some((before, after)) = rest.split_once('{') {
        result.push_str(before);
        let Some((place, after)) = after.split_once('}') else {
            result.push('{');
            rest = after;
            continue;
        };
        let number = place.parse().unwrap_or(next);
        next += 1;
        if let Some(value) = values.get(number) {
            result.push_str(&value.to_string());
        }
        rest = after;
    }
    result.push_str(rest);
    result
}

/// `tr!("Log out")` is the text in the language of the user, and `tr!("{} of {}", a, b)` a `String`
/// with values in it. Values that need a format of their own come as `format_args!`.
#[macro_export]
macro_rules! tr {
    ($text:literal) => {
        $crate::translate($text)
    };
    ($text:literal, $($value:expr),+ $(,)?) => {
        $crate::fill($crate::translate($text), &[$(&$value),+])
    };
}

/// Marks a text in a table, which `translate` gets when it is shown.
#[macro_export]
macro_rules! later {
    ($text:literal) => {
        $text
    };
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        path::Path,
    };

    use super::*;

    #[test]
    fn values_get_to_their_places() {
        assert_eq!(fill("{} of {}", &[&1, &"two"]), "1 of two");
        assert_eq!(fill("{1} von {0}", &[&1, &"two"]), "two von 1");
        assert_eq!(fill("no {end", &[&1]), "no {end");
        assert_eq!(fill("too many {} {}", &[&1]), "too many 1 ");
        // What is in a value is never a place.
        assert_eq!(fill("{} {}", &[&"{}", &2]), "{} 2");
    }

    #[test]
    fn a_language_can_be_chosen() {
        choose(Some("es"));
        assert_eq!(tr!("Cancel"), "Cancelar");
        assert_eq!(tr!("{} files", 3), "3 archivos");
        assert_eq!(code().as_deref(), Some("es"));
        choose(Some("en"));
        assert_eq!(tr!("Cancel"), "Cancel");
        choose(Some("xx"));
        assert!(chosen().is_none());
    }

    /// All literals after `tr!(` and `later!(` in the sources.
    fn marked(directory: &Path, found: &mut BTreeSet<String>) {
        for entry in fs::read_dir(directory).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if path.is_dir() {
                if name != "target" && name != "vendor" && name != "language" {
                    marked(&path, found);
                }
                continue;
            }
            if path.extension().is_none_or(|it| it != "rs") {
                continue;
            }
            let source = fs::read_to_string(&path).unwrap();
            for start in ["tr!(", "later!("] {
                for (at, _) in source.match_indices(start) {
                    // The end of another name, such as `include_str!(`.
                    if source[..at].ends_with(|it: char| it.is_alphanumeric() || it == '_') {
                        continue;
                    }
                    let rest = source[at + start.len()..].trim_start();
                    let rest = rest.strip_prefix('"').expect("a text comes first");
                    found.insert(literal(rest));
                }
            }
        }
    }

    /// Until the end of a literal, with line breaks as `\n`.
    fn literal(source: &str) -> String {
        let mut text = String::new();
        let mut characters = source.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                '"' => return text,
                '\\' => match characters.next().unwrap() {
                    'n' => text.push_str("\\n"),
                    '\n' => while characters.next_if(|it| it.is_whitespace()).is_some() {},
                    other => text.push(other),
                },
                other => text.push(other),
            }
        }
        panic!("a text has no end");
    }

    fn places(text: &str) -> usize {
        text.matches('{').count()
    }

    /// Prints what has to be written or taken out.
    #[test]
    fn every_language_has_all_texts() {
        let mut texts = BTreeSet::new();
        let programs = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        marked(&programs, &mut texts);
        assert!(!texts.is_empty());
        let mut is_complete = true;
        for language in &LANGUAGES[1..] {
            let mut pairs = BTreeMap::new();
            for (from, to) in language.pairs() {
                assert_eq!(places(from), places(to), "{}: {from}", language.code);
                let other = pairs.insert(from, to);
                assert!(other.is_none(), "{}: twice: {from}", language.code);
            }
            let missing = texts.iter().filter(|text| !pairs.contains_key(&***text));
            for text in missing {
                println!("{} has not: {text}", language.code);
                is_complete = false;
            }
            for text in pairs.keys().filter(|text| !texts.contains(**text)) {
                println!("{} has too much: {text}", language.code);
                is_complete = false;
            }
        }
        assert!(is_complete);
    }
}
