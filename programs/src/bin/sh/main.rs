//! `sh` and `bash`: runs commands that somebody types, or those of a script.
//!
//! It understands the language of Bash. `parse` turns text into the tree of `syntax`, `run`
//! walks through that tree, and `expand` replaces variables and the like in words.
//! `docs/commands.md` says what differs.

mod arithmetic;
mod builtins;
mod control;
mod declare;
mod edit;
mod expand;
mod files;
mod jobs;
mod parse;
mod print;
mod run;
mod state;
mod syntax;
mod test;
mod usage;
mod variables;

use std::os::unix::ffi::OsStringExt;

use ristux_programs::{end_with_reader, path};

use edit::Line;
use parse::{Error, Parser};
use state::{EXTRAS, Extra, Flow, SETTINGS, Setting, Shell, show, write_to};

const USAGE: &str = "\
usage: bash [options] [file [arguments]]
       bash [options] -c commands [name [arguments]]

  -c           run the commands in the next argument
  -i           behave as if somebody types the commands
  -l, --login  read the profiles, as at a login
  -s           read commands from the standard input
  -o NAME      turn on an option of `set`; `+o NAME` turns it off
  -O NAME      turn on an option of `shopt`
  --norc       do not read ~/.bashrc
  --noprofile  do not read the profiles
  --rcfile F   read F instead of ~/.bashrc
  --version    show the version
";

#[derive(Default)]
struct Start {
    has_command: bool,
    reads_input: bool,
    is_interactive: bool,
    is_login: bool,
    skips_start_file: bool,
    skips_profiles: bool,
    start_file: Option<Vec<u8>>,
}

/// Reads the options, and gives how many arguments they take.
fn read_options(shell: &mut Shell, start: &mut Start, arguments: &[Vec<u8>]) -> Result<usize, i32> {
    let mut at = 0;
    while let Some(argument) = arguments.get(at) {
        let on = match argument.first() {
            Some(b'-') if argument.len() > 1 => true,
            Some(b'+') if argument.len() > 1 => false,
            Some(b'-') => return Ok(at + 1),
            _ => break,
        };
        at += 1;
        match argument.as_slice() {
            b"--" => break,
            b"--login" => start.is_login = true,
            b"--norc" => start.skips_start_file = true,
            b"--noprofile" => start.skips_profiles = true,
            b"--posix" => shell.set(Setting::Posix, true),
            b"--noediting" | b"--verbose" | b"--debugger" => {}
            b"--rcfile" | b"--init-file" => {
                start.start_file = arguments.get(at).cloned();
                at += 1;
            }
            b"--version" => {
                shell.print(b"ristux bash, version 5.2.0(1)-release (compatible)\n");
                return Err(0);
            }
            b"--help" => {
                shell.print(USAGE.as_bytes());
                return Err(0);
            }
            long if long.starts_with(b"--") => {
                write_to(
                    2,
                    format!(
                        "{}: {}: invalid option\n{USAGE}",
                        show(&shell.name),
                        show(long)
                    )
                    .as_bytes(),
                );
                return Err(2);
            }
            letters => {
                for letter in &letters[1..] {
                    match letter {
                        b'c' if on => start.has_command = true,
                        b's' if on => start.reads_input = true,
                        b'i' if on => start.is_interactive = true,
                        b'l' if on => start.is_login = true,
                        b'o' | b'O' => {
                            let name = arguments
                                .get(at)
                                .map(|name| show(name).into_owned())
                                .unwrap_or_default();
                            at += 1;
                            let setting = SETTINGS
                                .iter()
                                .find(|entry| *letter == b'o' && entry.1 == name);
                            let extra = EXTRAS
                                .iter()
                                .find(|entry| *letter == b'O' && entry.1 == name);
                            match (setting, extra) {
                                (Some((setting, ..)), _) => shell.set(*setting, on),
                                (_, Some((extra, ..))) => shell.set_extra(*extra, on),
                                _ => {
                                    let text = format!(
                                        "{}: {name}: invalid option name\n",
                                        show(&shell.name)
                                    );
                                    write_to(2, text.as_bytes());
                                    return Err(2);
                                }
                            }
                        }
                        letter => match SETTINGS
                            .iter()
                            .find(|entry| entry.2 == *letter && *letter != b' ')
                        {
                            Some((setting, ..)) => shell.set(*setting, on),
                            None => {
                                let sign = if on { '-' } else { '+' };
                                let letter = char::from(*letter);
                                let text = format!(
                                    "{}: {sign}{letter}: invalid option\n{USAGE}",
                                    show(&shell.name)
                                );
                                write_to(2, text.as_bytes());
                                return Err(2);
                            }
                        },
                    }
                }
            }
        }
    }
    Ok(at)
}

/// Runs a file if there is one. Problems in it do not end the shell.
fn run_start_file(shell: &mut Shell, file: &[u8]) {
    let Ok(text) = std::fs::read(path(file)) else {
        return;
    };
    if let Err(Flow::Exit(status)) = shell.read_file(&show(file), &text) {
        shell.end(Err(Flow::Exit(status)));
    }
}

fn run_profiles(shell: &mut Shell) {
    run_start_file(shell, b"/etc/profile");
    let home = shell.variables.text("HOME").unwrap_or_default().to_vec();
    for name in ["/.bash_profile", "/.bash_login", "/.profile"] {
        let file = [&home, name.as_bytes()].concat();
        if path(&file).is_file() {
            run_start_file(shell, &file);
            break;
        }
    }
}

/// Reads commands from the standard input, which they can read, too.
fn run_input(shell: &mut Shell) -> i32 {
    let mut line = 1;
    let mut text = Vec::new();
    let mut wanted: Option<(std::rc::Rc<[u8]>, bool)> = None;
    loop {
        let new = builtins::read_line(0);
        let is_end = new.is_none();
        if let Some(new) = &new {
            text.extend(new);
            text.push(b'\n');
            // Long texts behind a `<<` would be read again and again.
            if let Some((end, strips_tabs)) = &wanted {
                let start = if *strips_tabs {
                    new.iter().take_while(|byte| **byte == b'\t').count()
                } else {
                    0
                };
                if new[start..] != **end {
                    continue;
                }
            }
        }
        wanted = None;
        if !is_end {
            let mut parser = Parser::new(text.clone(), line);
            shell.set_up(&mut parser);
            parser.expect_more();
            if is_unfinished(&mut parser) {
                wanted = parser.wanted.take();
                continue;
            }
        }
        let lines = text.iter().filter(|byte| **byte == b'\n').count() as u32;
        match shell.run_lines(&std::mem::take(&mut text), line, "") {
            Ok(status) => shell.status = status,
            Err(Flow::Discard(status)) => shell.status = status,
            Err(flow) => shell.end(Err(flow)),
        }
        line += lines;
        if is_end {
            return shell.status;
        }
    }
}

fn is_unfinished(parser: &mut Parser) -> bool {
    loop {
        match parser.next() {
            Ok(Some(_)) => {}
            Ok(None) | Err(Error::Wrong(_)) => return false,
            Err(Error::Incomplete(_)) => return true,
        }
    }
}

/// Reads commands that somebody types, until the end.
fn run_interactive(shell: &mut Shell) -> i32 {
    edit::load_history(shell);
    loop {
        shell.report_jobs();
        if let Some(commands) = shell.variables.text("PROMPT_COMMAND").map(<[u8]>::to_vec) {
            let status = shell.status;
            let _ = shell.run_text(&commands, "trap");
            shell.status = status;
        }
        let mut text: Vec<u8> = Vec::new();
        let is_ready = loop {
            let name = if text.is_empty() { "PS1" } else { "PS2" };
            let prompt = shell.variables.text(name).unwrap_or_default().to_vec();
            let prompt = shell.prompt(&prompt).unwrap_or(prompt);
            match edit::read_line(shell, &prompt) {
                Line::Text(line) => {
                    text.extend(line);
                    text.push(b'\n');
                }
                Line::Cancelled => {
                    shell.status = 130;
                    break false;
                }
                Line::End if !text.is_empty() => break true,
                Line::End if shell.is(Setting::IgnoreEof) => {
                    write_to(2, b"Use \"exit\" to leave the shell.\n");
                }
                Line::End => match shell.run_text(b"exit", "") {
                    Err(Flow::Exit(status)) => return status,
                    _ => break false,
                },
            }
            let mut parser = shell.parser(text.clone(), 1);
            parser.expect_more();
            if !is_unfinished(&mut parser) {
                break true;
            }
        };
        if !is_ready {
            continue;
        }
        edit::remember(shell, text.trim_ascii_end());
        let was_warned = shell.warned_about_jobs;
        match shell.run_lines(&text, 1, "") {
            Ok(status) | Err(Flow::Discard(status)) => shell.status = status,
            Err(Flow::Exit(status)) => return status,
            Err(_) => {}
        }
        shell.conditions = 0;
        shell.loops = 0;
        shell.warned_about_jobs &= !was_warned;
        let _ = shell.run_pending();
    }
}

/// Reads the script with this name, which is also looked for in `PATH`.
fn read_script(shell: &mut Shell, name: &[u8]) -> Result<Vec<u8>, i32> {
    let mut file = name.to_vec();
    if !name.contains(&b'/') && !path(name).exists() {
        file = shell.files_named(name).into_iter().next().unwrap_or(file);
    }
    let complain = |message: &str| {
        write_to(
            2,
            format!("{}: {}: {message}\n", show(&shell.name), show(name)).as_bytes(),
        );
    };
    match std::fs::read(path(&file)) {
        Ok(text) => {
            let first = text.split(|byte| *byte == b'\n').next().unwrap_or_default();
            if first.contains(&0) {
                complain("cannot execute binary file");
                return Err(126);
            }
            Ok(text)
        }
        Err(err) => {
            complain(&ristux_programs::describe(&err));
            Err(if err.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            })
        }
    }
}

fn main() {
    end_with_reader();
    let mut arguments = std::env::args_os().map(OsStringExt::into_vec);
    let name = arguments.next().unwrap_or_else(|| b"bash".to_vec());
    let arguments: Vec<Vec<u8>> = arguments.collect();
    let is_sh = name.trim_ascii_start().ends_with(b"sh") && !name.ends_with(b"bash");
    let mut start = Start {
        is_login: name.starts_with(b"-"),
        ..Start::default()
    };
    let mut shell = Shell::new(name);
    shell.set(Setting::Posix, is_sh);
    let used = match read_options(&mut shell, &mut start, &arguments) {
        Ok(used) => used,
        Err(status) => std::process::exit(status),
    };
    let mut rest = arguments[used..].to_vec();
    let command = match start.has_command {
        true if rest.is_empty() => {
            write_to(
                2,
                format!("{}: -c: option requires an argument\n", show(&shell.name)).as_bytes(),
            );
            std::process::exit(2);
        }
        true => Some(rest.remove(0)),
        false => None,
    };
    let script = match command.is_none() && !start.reads_input && !rest.is_empty() {
        true => Some(rest.remove(0)),
        false => None,
    };
    if command.is_some() && !rest.is_empty() {
        shell.name = rest.remove(0);
    }
    shell.arguments = rest;
    // SAFETY: This call has no conditions.
    let is_typed = || unsafe { libc::isatty(0) == 1 && libc::isatty(2) == 1 };
    shell.is_interactive =
        start.is_interactive || command.is_none() && script.is_none() && is_typed();
    shell.is_command = command.is_some();
    if let Some(command) = &command {
        shell.source = "environment".into();
        let _ = shell.set_text("BASH_EXECUTION_STRING", command);
    }
    if shell.is(Setting::Posix) && shell.variables.text("POSIXLY_CORRECT").is_none() {
        let _ = shell.set_text("POSIXLY_CORRECT", b"y");
    }
    shell.is_login = start.is_login;
    shell.set_extra(Extra::LoginShell, start.is_login);
    shell.start_signals();
    if shell.is_interactive {
        shell.set_extra(Extra::ExpandAliases, true);
        shell.set(Setting::Emacs, true);
        shell.set(Setting::History, true);
        // Users see who and where they are, and root sees a `#`.
        for (name, prompt) in [("PS1", &b"\\u@\\h:\\w\\$ "[..]), ("PS2", b"> ")] {
            if shell.variables.text(name).is_none() {
                let _ = shell.set_text(name, prompt);
            }
        }
        shell.start_job_control();
    }
    if start.is_login && !start.skips_profiles {
        let _ = shell.run_text(b"cd 2>/dev/null", "");
        run_profiles(&mut shell);
    } else if shell.is_interactive && !start.skips_start_file {
        let home = shell.variables.text("HOME").unwrap_or_default();
        let usual = [home, b"/.bashrc"].concat();
        let file = match is_sh {
            true => shell.variables.text("ENV").map(<[u8]>::to_vec),
            false => Some(start.start_file.unwrap_or(usual)),
        };
        if let Some(file) = file {
            run_start_file(&mut shell, &file);
        }
    } else if !shell.is_interactive
        && !is_sh
        && let Some(file) = shell.variables.text("BASH_ENV").map(<[u8]>::to_vec)
    {
        run_start_file(&mut shell, &file);
    }
    shell.status = 0;
    let result = if let Some(command) = command {
        shell.run_lines(&command, 1, "-c")
    } else if let Some(name) = script {
        match read_script(&mut shell, &name) {
            Ok(text) => {
                shell.source = show(&name).into();
                shell.name = name;
                shell.run_lines(&text, 1, "")
            }
            Err(status) => Ok(status),
        }
    } else if shell.is_interactive {
        Ok(run_interactive(&mut shell))
    } else {
        Ok(run_input(&mut shell))
    };
    shell.end(result);
}
