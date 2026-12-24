//! `git`, on the library gix. The words, the numbers, and the order of what it prints follow
//! Git 2.47, because people and agents read them, and scripts take them apart.

mod changes;
mod combined;
mod diff;
mod graph;
mod lines;
mod log;
mod names;
mod options;
mod patch;
mod pretty;
mod repository;
mod revisions;
mod state;
mod status;
mod stop;
mod words;

use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

use crate::stop::{Result, Stop};

/// The version of Git that this one follows.
const VERSION: &str = "2.47.3";

const USAGE: &str = "git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]
           [-p | --paginate | -P | --no-pager] [--bare] [--git-dir=<path>]
           [--work-tree=<path>] <command> [<args>]";

type Command = fn(&[String]) -> Result;

/// The commands, with a line about each for `git help`.
const COMMANDS: &[(&str, Command, &str)] = &[
    (
        "diff",
        diff::run,
        "Show changes between commits, commit and working tree, etc",
    ),
    ("log", log::log, "Show commit logs"),
    ("rev-list", log::rev_list, "List commits, the newest first"),
    ("shortlog", log::shortlog, "Summarize the output of git log"),
    ("show", log::show, "Show various types of objects"),
    ("status", status::run, "Show the working tree status"),
];

/// Sets a variable for this program and for those that it starts.
fn set(name: &str, value: &str) {
    // SAFETY: Nothing has started another thread yet.
    unsafe { env::set_var(name, value) };
}

fn wrong_usage(message: &str) -> Result {
    eprintln!("{message}\nusage: {USAGE}");
    Err(Stop::Status(129))
}

/// Adds a setting for this program and for those that it starts, as `-c` does.
fn add_setting(setting: &str) -> Result {
    let (name, value) = setting.split_once('=').unwrap_or((setting, "true"));
    if !name.contains('.') {
        eprintln!("error: key does not contain a section: {name}");
        return stop::fatal("unable to parse command-line config");
    }
    let count = env::var("GIT_CONFIG_COUNT").ok();
    let count: usize = count.and_then(|count| count.parse().ok()).unwrap_or(0);
    set(&format!("GIT_CONFIG_KEY_{count}"), name);
    set(&format!("GIT_CONFIG_VALUE_{count}"), value);
    set("GIT_CONFIG_COUNT", &(count + 1).to_string());
    Ok(())
}

fn help() {
    println!("usage: {USAGE}\n\nThese are the commands:\n");
    for (name, _, about) in COMMANDS {
        println!("   {name:<14} {about}");
    }
}

fn run(words: Vec<String>) -> Result {
    let mut words = words.into_iter();
    let command = loop {
        let Some(word) = words.next() else {
            help();
            return Err(Stop::Status(1));
        };
        let (name, attached) = match word.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_owned())),
            _ => (word.as_str(), None),
        };
        match name {
            "-C" => {
                let Some(path) = words.next() else {
                    return wrong_usage("no directory given for '-C' option");
                };
                if !path.is_empty()
                    && let Err(err) = env::set_current_dir(&path)
                {
                    let why = ristux_programs::describe(&err);
                    return stop::fatal(format!("cannot change to '{path}': {why}"));
                }
            }
            "-c" => match words.next() {
                Some(setting) => add_setting(&setting)?,
                None => return wrong_usage("-c expects a configuration string"),
            },
            "--git-dir" | "--work-tree" | "--namespace" => {
                let Some(value) = attached.or_else(|| words.next()) else {
                    return wrong_usage(&format!("no directory given for '{name}' option"));
                };
                let variable = name[2..].replace('-', "_").to_uppercase();
                set(&format!("GIT_{variable}"), &value);
            }
            "--bare" => set("GIT_DIR", "."),
            "--no-pager" | "-P" => set("GIT_PAGER", "cat"),
            // Output is never put into a pager without being asked, and these change nothing.
            "--paginate"
            | "-p"
            | "--no-optional-locks"
            | "--no-replace-objects"
            | "--literal-pathspecs"
            | "--no-lazy-fetch"
            | "--no-advice" => {}
            "--version" | "-v" => break String::from("version"),
            "--help" | "-h" => break String::from("help"),
            _ if word.starts_with('-') => {
                return wrong_usage(&format!("unknown option: {word}"));
            }
            _ => break word,
        }
    };
    let words: Vec<String> = words.collect();
    match command.as_str() {
        "version" => {
            println!("git version {VERSION}");
            return Ok(());
        }
        "help" => {
            help();
            return Ok(());
        }
        _ => {}
    }
    match COMMANDS.iter().find(|(name, ..)| *name == command) {
        Some((_, run, _)) => run(&words),
        None => {
            eprintln!("git: '{command}' is not a git command. See 'git --help'.");
            let is_near = |name: &&str| names::distance(name, &command) <= 2;
            let near: Vec<_> = COMMANDS.iter().map(|command| command.0).collect();
            let near: Vec<_> = near.into_iter().filter(is_near).collect();
            match near.len() {
                0 => {}
                1 => eprintln!("\nThe most similar command is\n\t{}", near[0]),
                _ => eprintln!("\nThe most similar commands are\n\t{}", near.join("\n\t")),
            }
            Err(Stop::Status(1))
        }
    }
}

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    let words = env::args_os().skip(1);
    let words = words.map(|word| word.to_string_lossy().into_owned());
    let result = run(words.collect());
    let _ = io::stdout().flush();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(stop) => ExitCode::from(stop.report()),
    }
}
