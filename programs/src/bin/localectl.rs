//! Shows and sets the language of the system and the layout of the keyboard, like the `localectl` of
//! systemd.

use std::{
    fs, io,
    process::{Command, ExitCode},
};

use ristux_language::LANGUAGES;
use ristux_programs::{
    args::{self, Known},
    describe,
};

const KNOWN: Known = Known {
    short: "h",
    long: &[
        ("no-pager", 'n'),
        ("no-ask-password", 'n'),
        ("no-convert", 'n'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

const HELP: &str = "\
localectl [OPTIONS...] COMMAND ...

Query or change system locale and keyboard settings.

Commands:
  status                   Show current locale settings
  set-locale LOCALE...     Set system locale
  list-locales             Show known locales
  set-keymap MAP           Set console keyboard mapping
  list-keymaps             Show known virtual console keyboard mappings

Options:
  -h --help                Show this help message
     --version             Show package version
     --no-pager            Do not pipe output into a pager
     --no-convert          Ignored: there is only one keyboard mapping
";

const FILE: &str = "/etc/locale.conf";

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let found = KNOWN.parse(args::all())?;
    for (letter, _) in &found.options {
        match letter {
            'h' => {
                print!("{HELP}");
                return Ok(());
            }
            'V' => {
                println!("localectl (Ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => {}
        }
    }
    let words = found.rest.iter().map(|word| String::from_utf8_lossy(word));
    let words: Vec<_> = words.collect();
    let words: Vec<&str> = words.iter().map(|word| &**word).collect();
    match &words[..] {
        [] | ["status"] => {
            status();
            Ok(())
        }
        ["set-locale"] => Err("Too few arguments.".into()),
        ["set-locale", values @ ..] => set_locale(values),
        ["list-locales"] => {
            println!("C.UTF-8");
            for language in &LANGUAGES {
                println!("{}", language.locale);
            }
            Ok(())
        }
        ["set-keymap", name] => load_keys(&[name]).map(|_| ()),
        ["list-keymaps"] => {
            for name in keymaps(&load_keys(&[])?) {
                println!("{name}");
            }
            Ok(())
        }
        ["set-keymap", ..] => Err("Too few or too many arguments.".into()),
        [command, ..] => Err(format!("Unknown command verb '{command}'.")),
    }
}

fn status() {
    let text = fs::read_to_string(FILE).unwrap_or_default();
    let mut lines = text.lines().filter(|line| line.contains('='));
    println!("System Locale: {}", lines.next().unwrap_or("LANG=C.UTF-8"));
    for line in lines {
        println!("               {line}");
    }
    let keymap = load_keys(&[]).ok();
    let keymap = keymap.as_deref().and_then(|text| text.lines().next());
    println!("    VC Keymap: {}", keymap.unwrap_or("(unset)"));
}

/// What `loadkeys` says, whose first line is the name of the layout that is used.
fn load_keys(words: &[&str]) -> Result<String> {
    let output = Command::new("/bin/loadkeys").args(words).output();
    let output = output.map_err(|error| format!("loadkeys: {}", describe(&error)))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(String::from_utf8_lossy(&output.stderr).trim().into())
}

/// The names after `There are:`.
fn keymaps(text: &str) -> Vec<&str> {
    let names = text.split_once("There are:").map_or("", |(_, names)| names);
    let mut names: Vec<&str> = names.split_whitespace().collect();
    names.sort_unstable();
    names
}

/// `es_ES.UTF-8` and the like. There is nothing but UTF-8.
fn is_locale(value: &str) -> bool {
    if matches!(value, "C" | "POSIX" | "C.UTF-8") {
        return true;
    }
    let Some(name) = value.strip_suffix(".UTF-8").or(value.strip_suffix(".utf8")) else {
        return false;
    };
    let (language, country) = name.split_once('_').unwrap_or((name, "XX"));
    matches!(language.len(), 2 | 3)
        && language.bytes().all(|it| it.is_ascii_lowercase())
        && country.len() == 2
        && country.bytes().all(|it| it.is_ascii_uppercase())
}

fn set_locale(values: &[&str]) -> Result<()> {
    let mut text = String::new();
    for value in values {
        // A value without a name is for `LANG`.
        let (name, value) = value.split_once('=').unwrap_or(("LANG", value));
        let is_name = matches!(name, "LANG" | "LANGUAGE")
            || name.strip_prefix("LC_").is_some_and(|name| {
                name != "ALL" && name.bytes().all(|it| it.is_ascii_uppercase())
            });
        if !is_name {
            return Err(format!("Failed to parse locale assignment: {name}={value}"));
        }
        if !value.is_empty() && !is_locale(value) {
            return Err(format!(
                "Failed to issue method call: Invalid Locale data: {value}"
            ));
        }
        if !value.is_empty() {
            text.push_str(&format!("{name}={value}\n"));
        }
    }
    replace(text.as_bytes()).map_err(|error| format!("{FILE}: {}", describe(&error)))
}

/// Nobody sees half of the file.
fn replace(text: &[u8]) -> io::Result<()> {
    let new = format!("{FILE}.new");
    fs::write(&new, text)?;
    fs::rename(&new, FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locales_are_known_by_their_form() {
        for good in ["C", "C.UTF-8", "es_ES.UTF-8", "de.UTF-8", "pt_BR.utf8"] {
            assert!(is_locale(good), "{good}");
        }
        for bad in ["", "es", "es_ES", "ES_es.UTF-8", "../x.UTF-8", "a b.UTF-8"] {
            assert!(!is_locale(bad), "{bad}");
        }
        assert!(LANGUAGES.iter().all(|language| is_locale(language.locale)));
    }

    #[test]
    fn keymaps_come_from_loadkeys() {
        assert_eq!(keymaps("es\nThere are: us es\n   de\n"), ["de", "es", "us"]);
        assert!(keymaps("").is_empty());
    }
}
