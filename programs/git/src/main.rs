//! `git`, on the library gix. The words, the numbers, and the order of what it prints follow
//! Git 2.47, because people and agents read them, and scripts take them apart.

mod add;
mod changes;
mod combined;
mod commit;
mod config;
mod diff;
mod fetch;
mod files;
mod graph;
mod index;
mod init;
mod lines;
mod log;
mod merge;
mod meter;
mod moves;
mod names;
mod options;
mod pack;
mod patch;
mod pretty;
mod pull;
mod push;
mod rebase;
mod references;
mod remotes;
mod repository;
mod revisions;
mod sequence;
mod serve;
mod settings;
mod stash;
mod state;
mod status;
mod stop;
mod switch;
mod web;
mod wire;
mod words;

use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

use crate::stop::{Result, Stop};

/// The version of Git that this one follows.
pub const VERSION: &str = "2.47.3";

const USAGE: &str = "git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]
           [-p | --paginate | -P | --no-pager] [--bare] [--git-dir=<path>]
           [--work-tree=<path>] <command> [<args>]";

type Command = fn(&[String]) -> Result;

/// The commands, with a line about each for `git help`.
const COMMANDS: &[(&str, Command, &str)] = &[
    ("add", add::add, "Add file contents to the index"),
    ("branch", switch::branch, "List, create, or delete branches"),
    (
        "checkout",
        switch::checkout,
        "Switch branches or restore working tree files",
    ),
    (
        "cherry-pick",
        sequence::cherry_pick,
        "Apply the changes introduced by some existing commits",
    ),
    (
        "clean",
        add::clean,
        "Remove untracked files from the working tree",
    ),
    (
        "clone",
        init::clone,
        "Clone a repository into a new directory",
    ),
    ("commit", commit::run, "Record changes to the repository"),
    (
        "config",
        config::run,
        "Get and set repository or global options",
    ),
    (
        "credential",
        web::credential,
        "Retrieve and store user credentials",
    ),
    (
        "credential-store",
        web::credential_store,
        "Helper to store credentials on disk",
    ),
    (
        "describe",
        references::describe,
        "Give an object a human readable name based on an available ref",
    ),
    (
        "diff",
        diff::run,
        "Show changes between commits, commit and working tree, etc",
    ),
    (
        "fetch",
        fetch::run,
        "Download objects and refs from another repository",
    ),
    (
        "for-each-ref",
        references::for_each,
        "Output information on each ref",
    ),
    (
        "init",
        init::init,
        "Create an empty Git repository or reinitialize an existing one",
    ),
    ("log", log::log, "Show commit logs"),
    (
        "ls-remote",
        fetch::list,
        "List references in a remote repository",
    ),
    (
        "merge",
        merge::run,
        "Join two or more development histories together",
    ),
    (
        "merge-base",
        merge::base,
        "Find as good common ancestors as possible for a merge",
    ),
    (
        "mv",
        add::rename,
        "Move or rename a file, a directory, or a symlink",
    ),
    (
        "pull",
        pull::run,
        "Fetch from and integrate with another repository or a local branch",
    ),
    (
        "push",
        push::run,
        "Update remote refs along with associated objects",
    ),
    (
        "rebase",
        rebase::run,
        "Reapply commits on top of another base tip",
    ),
    (
        "receive-pack",
        serve::receive,
        "Receive what is pushed into the repository",
    ),
    ("reflog", references::reflog, "Manage reflog information"),
    ("remote", remotes::run, "Manage set of tracked repositories"),
    (
        "reset",
        add::reset,
        "Reset current HEAD to the specified state",
    ),
    ("restore", add::restore, "Restore working tree files"),
    ("rev-list", log::rev_list, "List commits, the newest first"),
    ("revert", sequence::revert, "Revert some existing commits"),
    (
        "rm",
        add::remove,
        "Remove files from the working tree and from the index",
    ),
    ("shortlog", log::shortlog, "Summarize the output of git log"),
    ("show", log::show, "Show various types of objects"),
    (
        "show-ref",
        references::show,
        "List references in a local repository",
    ),
    (
        "stash",
        stash::run,
        "Stash the changes in a dirty working directory away",
    ),
    ("status", status::run, "Show the working tree status"),
    ("switch", switch::switch, "Switch branches"),
    (
        "symbolic-ref",
        references::symbolic,
        "Read, modify and delete symbolic refs",
    ),
    ("tag", switch::tag, "Create, list, or delete a tag"),
    (
        "update-ref",
        references::update,
        "Update the object name stored in a ref safely",
    ),
    (
        "upload-pack",
        serve::upload,
        "Send objects packed back to git-fetch-pack",
    ),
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
    start(&command, words, &mut Vec::new())
}

/// Runs a command by its name, which can also be one that the settings define.
fn start(command: &str, words: Vec<String>, seen: &mut Vec<String>) -> Result {
    match COMMANDS.iter().find(|(name, ..)| *name == command) {
        Some((_, run, _)) => run(&words),
        None => {
            if let Some(text) = alias(command) {
                return start_alias(command, &text, words, seen);
            }
            eprintln!("git: '{command}' is not a git command. See 'git --help'.");
            let distance = |name: &str| names::distance(command, name);
            let least = COMMANDS.iter().map(|known| distance(known.0)).min();
            let least = least.filter(|least| *least < 6);
            let near = COMMANDS.iter().map(|known| known.0);
            let near: Vec<_> = near.filter(|name| Some(distance(name)) == least).collect();
            match near.len() {
                0 => {}
                1 => eprintln!("\nThe most similar command is\n\t{}", near[0]),
                _ => eprintln!("\nThe most similar commands are\n\t{}", near.join("\n\t")),
            }
            Err(Stop::Status(1))
        }
    }
}

/// What the settings say that a name stands for.
fn alias(name: &str) -> Option<String> {
    let key = format!("alias.{name}");
    match repository::Git::open() {
        Ok(git) => git.setting(&key),
        Err(_) => {
            let file = gix::config::File::from_globals().ok()?;
            Some(file.string(key.as_str())?.to_string())
        }
    }
}

fn start_alias(name: &str, text: &str, words: Vec<String>, seen: &mut Vec<String>) -> Result {
    if let Some(command) = text.strip_prefix('!') {
        let mut shell = std::process::Command::new("sh");
        shell
            .args(["-c", &format!("{command} \"$@\""), command])
            .args(words);
        if let Ok(git) = repository::Git::open() {
            shell.env("GIT_PREFIX", git.prefix.to_string());
            if let Some(top) = git.repo.workdir() {
                shell.current_dir(top);
            }
        }
        let status = shell.status()?;
        return match status.code() {
            Some(0) => Ok(()),
            code => Err(Stop::Status(code.unwrap_or(128) as u8)),
        };
    }
    if seen.iter().any(|known| known == name) {
        return stop::fatal(format!(
            "alias loop detected: expansion of '{}' does not terminate",
            seen[0]
        ));
    }
    seen.push(name.to_owned());
    let Some(mut all) = names::split_words(text) else {
        return stop::fatal(format!("bad alias.{name} string: unclosed quote"));
    };
    if all.is_empty() {
        return stop::fatal(format!("empty alias for {name}"));
    }
    let command = all.remove(0);
    all.extend(words);
    start(&command, all, seen)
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
