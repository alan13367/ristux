//! `notify-send`: shows a message at the corner of the screen, with the options that it has on
//! other systems.

use std::{env, process::ExitCode};

use ristux_shell::notices::Notice;

const HELP: &str = "\
Usage: notify-send [OPTION]... TITLE [TEXT]
Show a message at the corner of the screen.

  -u, --urgency=LEVEL      low, normal, or critical, which stays until it is clicked
  -t, --expire-time=TIME   how long it can be seen, in milliseconds
  -i, --icon=ICON          the name of an icon
  -a, --app-name=NAME, -c, --category=TYPE, -h, --hint=TYPE:NAME:VALUE, and -e,
  --transient              are accepted, and change nothing
      --help               display this help and exit
      --version            output version information and exit
";

/// Reads the arguments, or returns what is wrong with them.
fn read(arguments: impl IntoIterator<Item = String>) -> Result<Notice, String> {
    let mut notice = Notice::default();
    let mut words: Vec<String> = Vec::new();
    let mut arguments = arguments.into_iter();
    let mut has_options = true;
    while let Some(argument) = arguments.next() {
        if !has_options || !argument.starts_with('-') || argument == "-" {
            words.push(argument);
            continue;
        }
        if argument == "--" {
            has_options = false;
            continue;
        }
        let (name, mut value) = match argument.strip_prefix("--") {
            Some(long) => match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            },
            None => {
                let end = argument[1..]
                    .chars()
                    .next()
                    .map_or(1, |it| 1 + it.len_utf8());
                let (name, value) = argument.split_at(end);
                (&name[1..], (!value.is_empty()).then(|| value.to_string()))
            }
        };
        if matches!(name, "e" | "transient") {
            continue;
        }
        let known = [
            "u",
            "urgency",
            "t",
            "expire-time",
            "i",
            "icon",
            "a",
            "app-name",
            "c",
            "category",
            "h",
            "hint",
        ];
        if !known.contains(&name) {
            return Err(format!("unknown option {argument}"));
        }
        if value.is_none() {
            value = arguments.next();
        }
        let value = value.ok_or(format!("missing argument for {argument}"))?;
        match name {
            "u" | "urgency" => match &*value {
                "low" | "normal" => notice.is_critical = false,
                "critical" => notice.is_critical = true,
                _ => return Err(format!("unknown urgency {value}: low, normal, or critical")),
            },
            "t" | "expire-time" => {
                let millis = value.parse();
                notice.millis = Some(millis.map_err(|_| format!("cannot read the time {value}"))?);
            }
            "i" | "icon" => notice.icon = value,
            _ => {}
        }
    }
    let mut words = words.into_iter();
    notice.title = words
        .next()
        .filter(|it| !it.is_empty())
        .ok_or("no title specified")?;
    notice.body = words.next().unwrap_or_default();
    match words.next() {
        Some(_) => Err("invalid number of options".into()),
        None => Ok(notice),
    }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        Some("--help" | "-?") => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-v") => {
            println!("notify-send (ristux) {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let sent = read(arguments).and_then(|it| it.send().map_err(|error| error.to_string()));
    match sent {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("notify-send: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_those_of_other_systems() {
        let read = |words: &str| read(words.split(' ').map(String::from));
        let notice = read("-u critical -t 100 --icon=check Title Text").unwrap();
        assert!(notice.is_critical && notice.millis == Some(100));
        let words = (&*notice.icon, &*notice.title, &*notice.body);
        assert_eq!(words, ("check", "Title", "Text"));
        assert_eq!(read("-ulow -a me -- -Title").unwrap().title, "-Title");
        for wrong in ["-u high x", "-t soon x", "--what x", "a b c", "-i", ""] {
            assert!(read(wrong).is_err(), "{wrong}");
        }
    }
}
