//! `git`, on the library gix. The words, the numbers, and the order of what it prints follow
//! Git 2.47, because people and agents read them, and scripts take them apart.

mod add;
mod am;
mod apply;
mod archive;
mod bisect;
mod blame;
mod bundle;
mod changes;
mod combine;
mod combined;
mod commit;
mod config;
mod crowd;
mod diff;
mod fetch;
mod files;
mod graph;
mod grep;
mod index;
mod init;
mod inside;
mod keep;
mod letter;
mod lines;
mod listing;
mod log;
mod mail;
mod merge;
mod meter;
mod moves;
mod names;
mod notes;
mod objects;
mod options;
mod pack;
mod patch;
mod plumbing;
mod pretty;
mod pull;
mod push;
mod raw;
mod rebase;
mod references;
mod remotes;
mod repository;
mod revisions;
mod sequence;
mod serve;
mod settings;
mod slide;
mod small;
mod spaces;
mod stash;
mod state;
mod status;
mod stop;
mod submodule;
mod switch;
mod trailers;
mod web;
mod wire;
mod words;
mod worktree;

use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

use crate::stop::{Result, Stop};

/// The version of Git that this one follows.
pub const VERSION: &str = "2.47.3";

const USAGE: &str = "git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]
           [--exec-path[=<path>]] [--html-path] [--man-path] [--info-path]
           [-p | --paginate | -P | --no-pager] [--no-replace-objects] [--no-lazy-fetch]
           [--no-optional-locks] [--no-advice] [--bare] [--git-dir=<path>]
           [--work-tree=<path>] [--namespace=<name>] [--config-env=<name>=<envvar>]
           <command> [<args>]";

/// What `git` alone shows of the commands.
const COMMON: &[(&str, &[&str])] = &[
    (
        "start a working area (see also: git help tutorial)",
        &["clone", "init"],
    ),
    (
        "work on the current change (see also: git help everyday)",
        &["add", "mv", "restore", "rm"],
    ),
    (
        "examine the history and state (see also: git help revisions)",
        &["bisect", "diff", "grep", "log", "show", "status"],
    ),
    (
        "grow, mark and tweak your common history",
        &[
            "branch", "commit", "merge", "rebase", "reset", "switch", "tag",
        ],
    ),
    (
        "collaborate (see also: git help workflows)",
        &["fetch", "pull", "push"],
    ),
];

type Command = fn(&[String]) -> Result;

/// The commands, with a line about each for `git help`.
const COMMANDS: &[(&str, Command, &str)] = &[
    ("add", add::add, "Add file contents to the index"),
    ("am", am::run, "Apply a series of patches from a mailbox"),
    (
        "annotate",
        blame::annotate,
        "Annotate file lines with commit information",
    ),
    (
        "apply",
        apply::run,
        "Apply a patch to files and/or to the index",
    ),
    (
        "archive",
        archive::run,
        "Create an archive of files from a named tree",
    ),
    (
        "bisect",
        bisect::run,
        "Use binary search to find the commit that introduced a bug",
    ),
    (
        "blame",
        blame::run,
        "Show what revision and author last modified each line of a file",
    ),
    ("branch", switch::branch, "List, create, or delete branches"),
    (
        "cat-file",
        plumbing::cat_file,
        "Provide contents or details of repository objects",
    ),
    (
        "check-attr",
        listing::check_attr,
        "Display gitattributes information",
    ),
    (
        "check-ignore",
        listing::check_ignore,
        "Debug gitignore / exclude files",
    ),
    (
        "check-ref-format",
        plumbing::check_ref_format,
        "Ensures that a reference name is well formed",
    ),
    (
        "checkout",
        switch::checkout,
        "Switch branches or restore working tree files",
    ),
    (
        "cherry",
        plumbing::cherry,
        "Find commits yet to be applied to upstream",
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
        "commit-tree",
        listing::commit_tree,
        "Create a new commit object",
    ),
    (
        "config",
        config::run,
        "Get and set repository or global options",
    ),
    (
        "count-objects",
        plumbing::count_objects,
        "Count unpacked number of objects and their disk consumption",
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
        "diff-files",
        raw::diff_files,
        "Compares files in the working tree and the index",
    ),
    (
        "diff-index",
        raw::diff_index,
        "Compare a tree to the working tree or index",
    ),
    (
        "diff-tree",
        raw::diff_tree,
        "Compares the content and mode of blobs found via two tree objects",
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
        "format-patch",
        mail::format,
        "Prepare patches for e-mail submission",
    ),
    (
        "fsck",
        keep::fsck,
        "Verifies the connectivity and validity of the objects in the database",
    ),
    (
        "gc",
        keep::gc,
        "Cleanup unnecessary files and optimize the local repository",
    ),
    (
        "get-tar-commit-id",
        archive::commit_of,
        "Extract commit ID from an archive",
    ),
    ("grep", grep::run, "Print lines matching a pattern"),
    (
        "hash-object",
        plumbing::hash_object,
        "Compute object ID and optionally create an object from a file",
    ),
    (
        "init",
        init::init,
        "Create an empty Git repository or reinitialize an existing one",
    ),
    ("log", log::log, "Show commit logs"),
    (
        "ls-files",
        listing::ls_files,
        "Show information about files in the index and the working tree",
    ),
    (
        "ls-remote",
        fetch::list,
        "List references in a remote repository",
    ),
    (
        "ls-tree",
        listing::ls_tree,
        "List the contents of a tree object",
    ),
    (
        "mailinfo",
        letter::info_command,
        "Extracts patch and authorship from a single e-mail message",
    ),
    (
        "mailsplit",
        letter::split_command,
        "Simple UNIX mbox splitter program",
    ),
    (
        "maintenance",
        keep::maintenance,
        "Run tasks to optimize Git repository data",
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
        "mktree",
        listing::make_tree,
        "Build a tree-object from ls-tree formatted text",
    ),
    (
        "mv",
        add::rename,
        "Move or rename a file, a directory, or a symlink",
    ),
    (
        "name-rev",
        plumbing::name_rev,
        "Find symbolic names for given revs",
    ),
    (
        "pack-refs",
        keep::pack_refs,
        "Pack heads and tags for efficient repository access",
    ),
    (
        "patch-id",
        plumbing::patch_id,
        "Compute unique ID for a patch",
    ),
    ("notes", notes::run, "Add or inspect object notes"),
    (
        "prune",
        keep::prune,
        "Prune all unreachable objects from the object database",
    ),
    (
        "prune-packed",
        keep::prune_packed_objects,
        "Remove extra objects that are already in pack files",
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
        "read-tree",
        listing::read_tree,
        "Reads tree information into the index",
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
        "repack",
        keep::repack_objects,
        "Pack unpacked objects in a repository",
    ),
    (
        "reset",
        add::reset,
        "Reset current HEAD to the specified state",
    ),
    ("restore", add::restore, "Restore working tree files"),
    ("rev-list", log::rev_list, "List commits, the newest first"),
    (
        "rev-parse",
        plumbing::rev_parse,
        "Pick out and massage parameters",
    ),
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
    (
        "stripspace",
        plumbing::strip_space,
        "Remove unnecessary whitespace",
    ),
    ("bundle", bundle::run, "Move objects and refs by archive"),
    ("hook", small::hook, "Run git hooks"),
    (
        "interpret-trailers",
        small::interpret_trailers,
        "Add or parse structured information in commit messages",
    ),
    ("merge-file", combine::file, "Run a three-way file merge"),
    (
        "merge-tree",
        combine::tree,
        "Perform merge without touching index or working tree",
    ),
    (
        "mktag",
        small::make_tag,
        "Creates a tag object with extra validation",
    ),
    (
        "replace",
        small::replace,
        "Create, list, delete refs to replace objects",
    ),
    (
        "request-pull",
        small::request_pull,
        "Generates a summary of pending changes",
    ),
    (
        "unpack-file",
        small::unpack_file,
        "Creates a temporary file with a blob's contents",
    ),
    (
        "submodule",
        submodule::run,
        "Initialize, update or inspect submodules",
    ),
    ("switch", switch::switch, "Switch branches"),
    (
        "symbolic-ref",
        references::symbolic,
        "Read, modify and delete symbolic refs",
    ),
    ("tag", switch::tag, "Create, list, or delete a tag"),
    (
        "update-index",
        listing::update_index,
        "Register file contents in the working tree to the index",
    ),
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
    ("var", plumbing::var, "Show a Git logical variable"),
    (
        "verify-pack",
        keep::verify_pack,
        "Validate packed Git archive files",
    ),
    (
        "whatchanged",
        raw::whatchanged,
        "Show logs with differences each commit introduces",
    ),
    (
        "write-tree",
        listing::write_tree,
        "Create a tree object from the current index",
    ),
    ("worktree", worktree::run, "Manage multiple working trees"),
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
    println!("usage: {USAGE}\n\nThese are common Git commands used in various situations:\n");
    for (title, names) in COMMON {
        println!("{title}");
        for (name, _, about) in COMMANDS.iter().filter(|known| names.contains(&known.0)) {
            println!("   {name:<9} {about}");
        }
        println!();
    }
    println!(
        "'git help -a' and 'git help -g' list available subcommands and some\n\
         concept guides. See 'git help <command>' or 'git help <concept>'\n\
         to read about a specific subcommand or concept.\n\
         See 'git help git' for an overview of the system."
    );
}

/// `git help`, which shows how a command is used. There are no manuals.
fn help_about(words: &[String]) -> Result {
    match words.first().map(String::as_str) {
        None => help(),
        Some("-a" | "--all") => {
            println!("These are all commands:\n");
            for (name, _, about) in COMMANDS {
                println!("   {name:<16} {about}");
            }
        }
        Some("git") => println!("usage: {USAGE}"),
        Some(name) => {
            let Some((_, command, about)) = COMMANDS.iter().find(|known| known.0 == name) else {
                return stop::fatal(format!("no manual entry for git-{name}"));
            };
            println!("git-{name} - {about}\n");
            return match command(&["-h".into()]) {
                Err(Stop::Status(129)) => Ok(()),
                other => other,
            };
        }
    }
    Ok(())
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
            "--exec-path" => {
                if attached.is_none() {
                    // All commands are in this program.
                    let own = env::current_exe()?;
                    let dir = own.parent().unwrap_or(std::path::Path::new("/"));
                    println!("{}", dir.display());
                    return Ok(());
                }
            }
            "--config-env" => {
                let value = attached.or_else(|| words.next()).unwrap_or_default();
                let Some((name, variable)) = value.split_once('=') else {
                    return stop::fatal(format!("invalid config format: {value}"));
                };
                match env::var(variable) {
                    Ok(value) => add_setting(&format!("{name}={value}"))?,
                    Err(_) => {
                        return stop::fatal(format!(
                            "missing environment variable '{variable}' for configuration '{name}'"
                        ));
                    }
                }
            }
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
        "help" => return help_about(&words),
        _ => {}
    }
    start(&command, words, &mut Vec::new())
}

/// The commands that also work without a repository.
const ANYWHERE: [&str; 25] = [
    "apply",
    "archive",
    "bundle",
    "check-ref-format",
    "clone",
    "config",
    "diff",
    "get-tar-commit-id",
    "grep",
    "hash-object",
    "index-pack",
    "init",
    "interpret-trailers",
    "ls-remote",
    "mailinfo",
    "mailsplit",
    "merge-file",
    "patch-id",
    "receive-pack",
    "rev-parse",
    "shortlog",
    "stripspace",
    "submodule",
    "upload-pack",
    "var",
];

/// Looks for a repository, without reading it.
fn may_have_repository() -> bool {
    let is_one = |place: &std::path::Path| {
        place.join(".git").exists() || place.join("HEAD").exists() && place.join("objects").exists()
    };
    env::var_os("GIT_DIR").is_some()
        || env::current_dir().is_ok_and(|here| here.ancestors().any(is_one))
}

/// Runs a command by its name, which can also be one that the settings define.
fn start(command: &str, words: Vec<String>, seen: &mut Vec<String>) -> Result {
    match COMMANDS.iter().find(|(name, ..)| *name == command) {
        Some((_, run, _)) => {
            // Without a repository, that matters more than wrong options.
            let asks = matches!(words.first().map(String::as_str), Some("-h" | "--help"));
            if !asks && !ANYWHERE.contains(&command) && !may_have_repository() {
                repository::Git::open()?;
            }
            run(&words)
        }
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
    let mut words: Vec<String> = words.collect();
    // `git-upload-pack` and the like, which other computers ask for.
    let name = env::args_os().next().unwrap_or_default();
    let name = std::path::Path::new(&name).file_name().unwrap_or_default();
    if let Some(command) = name.to_str().and_then(|name| name.strip_prefix("git-")) {
        words.insert(0, command.to_owned());
    }
    let result = run(words);
    let _ = io::stdout().flush();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(stop) => ExitCode::from(stop.report()),
    }
}
