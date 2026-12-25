//! Shows what the system says about a command, a system call, or one of its parts.

use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, IsTerminal, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
    markdown::{self, Settings},
    path, terminal,
};

const KNOWN: Known = Known {
    short: "kP:h",
    long: &[("apropos", 'k'), ("pager=", 'P'), ("help", 'h')],
    stops_early: false,
};

const HELP: &str = "\
Usage: man [SECTION] TOPIC...
       man -k WORD
Show the documentation of this system. A TOPIC is a command, which shows its own help, a
system call, or one of the documents in /usr/share/doc/ristux. Without a TOPIC, list these.

  -k, --apropos        show where a word is in the documents
  -h, --help           show this help
";

const DOCUMENTS: &str = "/usr/share/doc/ristux";
const WIDEST: usize = 100;
/// As on Linux.
const NOT_FOUND: u8 = 16;

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(err) => {
            eprintln!("man: {err}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<u8, String> {
    let found = KNOWN.parse(args::all())?;
    let mut searches = false;
    for (letter, _) in found.options {
        match letter {
            'k' => searches = true,
            'P' => {}
            _ => {
                print!("{HELP}");
                return Ok(0);
            }
        }
    }
    let mut words: Vec<_> = found.rest.iter().map(|word| path(word)).collect();
    let is_section = |word: &Path| {
        let word = word.as_os_str().as_encoded_bytes();
        word.first().is_some_and(u8::is_ascii_digit) && word.len() <= 2
    };
    let mut section = None;
    if words.len() > 1 && is_section(&words[0]) {
        section = Some(words.remove(0));
    }
    if words.is_empty() {
        list_documents()?;
        return Ok(0);
    }
    let mut status = 0;
    for word in &words {
        let name = word.to_string_lossy();
        if searches {
            if !search(&name)? {
                eprintln!("{name}: nothing appropriate.");
                status = NOT_FOUND;
            }
            continue;
        }
        let wants_call = section
            .as_deref()
            .is_some_and(|section| section == Path::new("2"));
        match find(&name, wants_call)? {
            Some(text) => show(&text)?,
            None => {
                eprintln!("No manual entry for {name}");
                status = NOT_FOUND;
            }
        }
    }
    Ok(status)
}

fn show(text: &str) -> Result<(), String> {
    let result = match io::stdout().is_terminal() {
        true => terminal::page(text),
        false => io::stdout().write_all(text.as_bytes()),
    };
    result.map_err(|err| describe(&err))
}

/// The names of the documents, with what is in them.
fn documents() -> Result<Vec<(String, String)>, String> {
    let entries =
        fs::read_dir(DOCUMENTS).map_err(|err| format!("{DOCUMENTS}: {}", describe(&err)))?;
    let mut found = Vec::new();
    for place in entries.flatten().map(|entry| entry.path()) {
        if place.extension() == Some(OsStr::new("md"))
            && let Some(name) = place.file_stem()
            && let Ok(text) = fs::read_to_string(&place)
        {
            found.push((name.to_string_lossy().into_owned(), text));
        }
    }
    found.sort();
    Ok(found)
}

fn list_documents() -> Result<(), String> {
    println!("Which documentation do you want? 'man TOPIC' shows a command, or one of these:\n");
    for (name, text) in documents()? {
        let title = text.lines().find_map(|line| line.strip_prefix("# "));
        println!("  {name:12} {}", title.unwrap_or_default());
    }
    Ok(())
}

/// Shows the lines with a word, and in which part of a document they are.
fn search(word: &str) -> Result<bool, String> {
    let wanted = word.to_lowercase();
    let mut is_found = false;
    for (name, text) in documents()? {
        let mut part = "";
        for line in text.lines() {
            if line.starts_with('#') {
                part = line.trim_start_matches(['#', ' ']);
            }
            if line.to_lowercase().contains(&wanted) {
                println!("{name} ({part}): {}", line.trim());
                is_found = true;
            }
        }
    }
    Ok(is_found)
}

fn find(name: &str, wants_call: bool) -> Result<Option<String>, String> {
    let settings = || Settings {
        width: terminal::width().min(WIDEST),
        has_colors: io::stdout().is_terminal(),
    };
    if wants_call {
        return Ok(call(name)?.map(|text| markdown::show(&text, settings())));
    }
    if let Some(text) = help(name) {
        return Ok(Some(text));
    }
    let documents = documents()?;
    if let Some((_, text)) = documents.iter().find(|(other, _)| other == name) {
        return Ok(Some(markdown::show(text, settings())));
    }
    Ok(call(name)?.map(|text| markdown::show(&text, settings())))
}

/// What the table of system calls says about one.
fn call(name: &str) -> Result<Option<String>, String> {
    let documents = documents()?;
    let abi = documents.iter().find(|(name, _)| name == "abi");
    let line = abi.and_then(|(_, text)| text.lines().find_map(|line| of_call(line, name)));
    Ok(line.map(|(number, text)| {
        format!(
            "# {name}\n\nSystem call {number}. {text}\n\n`man abi` has the rules for all of them.\n"
        )
    }))
}

fn of_call<'a>(line: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let mut cells = line
        .strip_prefix("| ")?
        .strip_suffix(" |")?
        .splitn(3, " | ");
    let (number, names, text) = (cells.next()?, cells.next()?, cells.next()?);
    let is_number = number.bytes().all(|byte| byte.is_ascii_digit());
    let mut names = names.split(", ").map(|name| name.trim_matches('`'));
    (is_number && names.any(|other| other == name)).then_some((number, text))
}

/// What a command says about itself. It runs in a sandbox, because one that does not know the
/// option could do its work instead.
fn help(name: &str) -> Option<String> {
    let place = match name.contains('/') {
        true => PathBuf::from(name),
        false => {
            let path = env::var_os("PATH")?;
            let is_program = |place: &PathBuf| {
                let data = fs::metadata(place);
                data.is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
            };
            let found = env::split_paths(&path)
                .map(|dir| dir.join(name))
                .find(is_program);
            match found {
                Some(place) => place,
                None => return of_shell(name),
            }
        }
    };
    let run = |option: &str| {
        let mut command = Command::new("sandbox");
        command
            .args(["run", "--time=10", "--read"])
            .arg(&place)
            .arg("--");
        let output = command
            .arg(&place)
            .arg(option)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        (output.status.success() && !text.trim().is_empty()).then_some(text)
    };
    run("--help")
}

/// Commands that are part of the shell.
fn of_shell(name: &str) -> Option<String> {
    let mut command = Command::new("bash");
    command.args(["-c", "help -- \"$1\"", "man", name]);
    let output = command.stderr(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    (output.status.success() && !text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls() {
        let line = "| 74 | `fsync` | Saves the file | and more. |";
        assert_eq!(
            of_call(line, "fsync"),
            Some(("74", "Saves the file | and more."))
        );
        assert_eq!(of_call("| 0, 1 | `read` | x |", "read"), None);
        assert_eq!(of_call("| Name | `fsync` | x |", "fsync"), None);
    }
}
