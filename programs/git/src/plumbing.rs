//! The commands that scripts use to ask about names and objects.

use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use gix::{
    ObjectId,
    bstr::{BStr, ByteSlice},
    objs::Kind,
};

use crate::{
    commit::{Cleanup, tidy},
    names::quote,
    repository::{Git, Head},
    revisions::unknown,
    stop::{About, Result, Stop, fatal},
    wire::quoted,
    words::{Known, Style},
};

/// Prints all words of an answer in one line, for a shell, or each in its own.
struct Answers {
    for_shell: bool,
    is_first: bool,
}

impl Answers {
    fn say(&mut self, text: &str) {
        if self.for_shell {
            let hidden = text.strip_prefix('^');
            let sign = if hidden.is_some() { "^" } else { "" };
            print!("{sign}{} ", quoted(hidden.unwrap_or(text)));
        } else {
            println!("{text}");
        }
        self.is_first = false;
    }
}

/// How `rev-parse` shows a name.
#[derive(Clone, Copy, PartialEq)]
enum Shown {
    Id,
    /// As it was given.
    Symbolic,
    Full,
    Short,
}

/// A path as seen from the current directory, with `..` for each step up.
fn seen_from_here(git: &Git, path: &Path, is_absolute: Option<bool>) -> Result<String> {
    let whole = match path.canonicalize() {
        Ok(whole) => whole,
        // It does not have to be there.
        Err(_) => match (path.parent(), path.file_name()) {
            (Some(above), Some(name)) => above
                .canonicalize()
                .unwrap_or_else(|_| above.to_owned())
                .join(name),
            _ => path.to_owned(),
        },
    };
    let here = std::env::current_dir()?.canonicalize()?;
    if is_absolute == Some(true) {
        return Ok(whole.display().to_string());
    }
    let top = git
        .repo
        .workdir()
        .map(|top| top.canonicalize())
        .transpose()?;
    let own = git.repo.git_dir().canonicalize()?;
    for base in [Some(here.clone()), top, Some(own)].into_iter().flatten() {
        let (Ok(inside), Ok(deep)) = (whole.strip_prefix(&base), here.strip_prefix(&base)) else {
            continue;
        };
        let up = "../".repeat(deep.components().count());
        let text = format!("{up}{}", inside.display());
        let text = text.trim_end_matches('/');
        return Ok(if text.is_empty() {
            ".".into()
        } else {
            text.to_owned()
        });
    }
    Ok(whole.display().to_string())
}

/// The complete name of a reference, if a word is one.
pub fn full_name(git: &Git, word: &str) -> Option<String> {
    if matches!(word, "@{u}" | "@{upstream}")
        || word.ends_with("@{u}")
        || word.ends_with("@{upstream}")
    {
        let branch = word.split('@').next().filter(|name| !name.is_empty());
        let branch = match branch {
            Some(name) => name.to_owned(),
            None => git.branch().ok()??,
        };
        return git.upstream(&branch).map(|name| name.as_bstr().to_string());
    }
    if let Some(back) = word
        .strip_prefix("@{-")
        .and_then(|rest| rest.strip_suffix('}'))
    {
        let name = crate::switch::previous(git, back.parse().ok()?).ok()??;
        return full_name(git, &name);
    }
    if matches!(word, "HEAD" | "@") {
        return Some(match git.head().ok()? {
            Head::Branch(name, _) => format!("refs/heads/{name}"),
            Head::Detached(_) => "HEAD".into(),
        });
    }
    ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"]
        .iter()
        .map(|start| format!("{start}{word}"))
        .find(|name| git.reference(name).is_some())
}

/// The shortest name of a reference that still means only this one.
pub fn short_name(git: &Git, full: &str) -> String {
    let short = crate::fetch::short(full);
    let starts = ["refs/tags/", "refs/heads/", "refs/remotes/"];
    let is_other = |start: &&&str| {
        let other = format!("{start}{short}");
        other != full && git.reference(&other).is_some()
    };
    match starts.iter().find(is_other) {
        Some(_) => full.strip_prefix("refs/").unwrap_or(full).to_owned(),
        None => short.to_owned(),
    }
}

/// `git rev-parse`
pub fn rev_parse(words: &[String]) -> Result {
    if words.first().is_some_and(|word| word == "--sq-quote") {
        let text: String = words[1..]
            .iter()
            .map(|word| format!(" {}", quoted(word)))
            .collect();
        println!("{text}");
        return Ok(());
    }
    let is_bare_question = |word: &String| word == "--parseopt";
    if words.first().is_some_and(is_bare_question) {
        return fatal("rev-parse --parseopt is not supported");
    }
    if words == ["--local-env-vars"] {
        println!(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES\nGIT_CONFIG\nGIT_CONFIG_PARAMETERS\n\
             GIT_CONFIG_COUNT\nGIT_OBJECT_DIRECTORY\nGIT_DIR\nGIT_WORK_TREE\nGIT_IMPLICIT_WORK_TREE\n\
             GIT_GRAFT_FILE\nGIT_INDEX_FILE\nGIT_NO_REPLACE_OBJECTS\nGIT_REPLACE_REF_BASE\n\
             GIT_PREFIX\nGIT_SHALLOW_FILE\nGIT_COMMON_DIR"
        );
        return Ok(());
    }
    let mut git = Git::open()?;
    let mut answers = Answers {
        for_shell: false,
        is_first: true,
    };
    let mut shown = Shown::Id;
    let mut short_len = None;
    let (mut verifies, mut is_quiet, mut is_negated) = (false, false, false);
    let (mut has_revs, mut has_others, mut has_flags, mut has_plain) = (true, true, true, true);
    let mut default: Option<String> = None;
    let mut is_absolute: Option<bool> = None;
    let mut found: Vec<String> = Vec::new();
    let mut words = words.iter();
    let mut is_after = false;
    let mut has_said = false;
    while let Some(word) = words.next() {
        if is_after {
            if has_others && has_plain {
                answers.say(word);
            }
            continue;
        }
        let (name, value) = match word.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (word.as_str(), None),
        };
        let mut show_id = |id: ObjectId, is_hidden: bool, name: Option<&str>| {
            let is_hidden = is_hidden != is_negated;
            let sign = if is_hidden { "^" } else { "" };
            let text = match (shown, name) {
                (Shown::Id, _) => match short_len {
                    None => id.to_string(),
                    Some(None) => git.short(id),
                    Some(Some(len)) => {
                        let text = id.to_string();
                        let least = git.short(id).len().max(len);
                        text[..least.min(40)].to_owned()
                    }
                },
                (Shown::Symbolic, Some(name)) => name.to_owned(),
                (_, Some(name)) => {
                    let full = full_name(&git, name);
                    match (shown, full) {
                        (_, None) => return,
                        (Shown::Full, Some(full)) => full,
                        (_, Some(full)) => short_name(&git, &full),
                    }
                }
                (_, None) => id.to_string(),
            };
            found.push(format!("{sign}{text}"));
        };
        match name {
            "--" => {
                is_after = true;
                if has_flags && has_others && !verifies {
                    answers.say("--");
                }
            }
            "--verify" => (verifies, has_flags, has_others) = (true, false, false),
            "-q" | "--quiet" => is_quiet = true,
            "--short" => {
                short_len = Some(
                    value
                        .and_then(|len| len.parse().ok())
                        .map(|len: usize| len.max(4)),
                );
                (verifies, has_flags, has_others) = (true, false, false);
            }
            "--sq" => answers.for_shell = true,
            "--not" => is_negated = !is_negated,
            "--symbolic" => shown = Shown::Symbolic,
            "--symbolic-full-name" => shown = Shown::Full,
            "--abbrev-ref" => shown = Shown::Short,
            "--revs-only" => has_others = false,
            "--no-revs" => has_revs = false,
            "--flags" => has_plain = false,
            "--no-flags" => has_flags = false,
            "--end-of-options" => {}
            "--default" => default = words.next().cloned(),
            "--prefix" => {
                if let Some(prefix) = words.next() {
                    git.prefix = prefix.as_str().into();
                }
            }
            "--all" | "--branches" | "--tags" | "--remotes" | "--glob" => {
                let start = match name {
                    "--branches" => "refs/heads/",
                    "--tags" => "refs/tags/",
                    "--remotes" => "refs/remotes/",
                    _ => "refs/",
                };
                let pattern = value.map(|value| {
                    let value = match value.starts_with("refs/") {
                        true => value.to_owned(),
                        false => format!("{start}{value}"),
                    };
                    if value.contains(['*', '?', '[']) {
                        value
                    } else {
                        format!("{value}/*")
                    }
                });
                let options = ristux_programs::glob::Options::default();
                for (full, id) in git.references(start)? {
                    let fits = pattern.as_ref().is_none_or(|pattern| {
                        ristux_programs::glob::matches(pattern.as_bytes(), full.as_bytes(), options)
                    });
                    if fits {
                        let name = if name == "--all" {
                            &full
                        } else {
                            &full[start.len()..]
                        };
                        show_id(id, false, Some(name));
                    }
                }
                default = None;
            }
            "--path-format" => is_absolute = Some(value == Some("absolute")),
            "--show-toplevel" => match git.repo.workdir().filter(|_| !is_in_git_dir(&git)) {
                Some(top) => answers.say(&top.canonicalize()?.display().to_string()),
                None => return fatal("this operation must be run in a work tree"),
            },
            "--git-dir" => {
                let env = std::env::var("GIT_DIR")
                    .ok()
                    .filter(|_| is_absolute.is_none());
                let own = git.repo.git_dir();
                let text = match env {
                    Some(text) => text,
                    None => {
                        // From below the top, only the whole path is given.
                        let near = seen_from_here(&git, own, is_absolute)?;
                        match near.starts_with("..") && is_absolute.is_none() {
                            true => seen_from_here(&git, own, Some(true))?,
                            false => near,
                        }
                    }
                };
                answers.say(&text);
            }
            "--absolute-git-dir" => {
                answers.say(&seen_from_here(&git, git.repo.git_dir(), Some(true))?);
            }
            "--git-common-dir" => {
                answers.say(&seen_from_here(&git, git.repo.common_dir(), is_absolute)?);
            }
            "--git-path" => {
                let Some(name) = words.next() else {
                    return fatal("--git-path requires an argument");
                };
                let own = [
                    "HEAD",
                    "index",
                    "ORIG_HEAD",
                    "FETCH_HEAD",
                    "MERGE_HEAD",
                    "logs/HEAD",
                ];
                let root = match own.contains(&name.as_str()) || name.starts_with("rebase-") {
                    true => git.repo.git_dir(),
                    false => git.repo.common_dir(),
                };
                let mut text = seen_from_here(&git, root, is_absolute)?;
                if text == "." {
                    text = name.clone();
                } else {
                    text += &format!("/{name}");
                }
                answers.say(&text);
            }
            "--show-prefix" => answers.say(&git.prefix.to_string()),
            "--show-cdup" => {
                let deep = git.prefix.iter().filter(|byte| **byte == b'/').count();
                answers.say(&"../".repeat(deep));
            }
            "--is-inside-work-tree" => {
                let is_inside = git.repo.workdir().is_some() && !is_in_git_dir(&git);
                answers.say(&is_inside.to_string());
            }
            "--is-inside-git-dir" => answers.say(&is_in_git_dir(&git).to_string()),
            "--is-bare-repository" => answers.say(&git.repo.workdir().is_none().to_string()),
            "--is-shallow-repository" => answers.say(&git.repo.is_shallow()?.to_string()),
            "--show-superproject-working-tree" => {
                if let Some(above) = superproject(&git)? {
                    answers.say(&above.display().to_string());
                }
            }
            "--shared-index-path" => {}
            "--show-object-format" => answers.say("sha1"),
            "--show-ref-format" => answers.say("files"),
            "--since" | "--after" | "--until" | "--before" if value.is_some() => {
                let time = crate::repository::time(value.unwrap_or_default());
                let option = if matches!(name, "--since" | "--after") {
                    "max"
                } else {
                    "min"
                };
                if has_flags || !verifies {
                    answers.say(&format!("--{option}-age={time}"));
                }
            }
            "--disambiguate" => {
                let start = value.unwrap_or_default().to_owned();
                if start.len() < 4 {
                    return fatal("--disambiguate= expects at least 4 digits");
                }
                for id in crate::keep::all_objects(&git)? {
                    if id.to_string().starts_with(&start) {
                        answers.say(&id.to_string());
                    }
                }
            }
            _ if word.starts_with('-') && word.len() > 1 => {
                if verifies {
                    if is_quiet {
                        return Err(Stop::Status(1));
                    }
                    return fatal("Needed a single revision");
                }
                // Options that choose commits belong to these.
                let is_shown = match chooses_commits(word) {
                    true => has_revs,
                    false => has_others,
                };
                // A number after `-n` belongs to it.
                let count = if word == "-n" { words.next() } else { None };
                if has_flags && is_shown {
                    answers.say(word);
                    if let Some(count) = count {
                        answers.say(count);
                    }
                }
            }
            _ => match git.read_tips(word)? {
                Some(mut tips) => {
                    // The end of a range comes first.
                    if word.contains("...") {
                        tips.reverse();
                    } else if word.contains("..") && tips.len() == 2 {
                        tips.swap(0, 1);
                    }
                    if has_revs {
                        for tip in tips {
                            show_id(tip.id, tip.is_hidden, Some(&tip.word));
                        }
                    }
                    default = None;
                }
                None if verifies && is_quiet => return Err(Stop::Status(1)),
                None if verifies => return fatal("Needed a single revision"),
                None if !has_others => break,
                None => {
                    if has_plain {
                        println_first(&mut answers, &mut found);
                        answers.say(word);
                    }
                    let is_file = git.repo.workdir().is_some()
                        && std::env::current_dir()?
                            .join(word)
                            .symlink_metadata()
                            .is_ok();
                    if !is_file {
                        return fatal(unknown(&git, word));
                    }
                }
            },
        }
        if !verifies {
            has_said |= !found.is_empty();
            println_first(&mut answers, &mut found);
        }
    }
    if let Some(word) = default.filter(|_| !has_said && found.is_empty()) {
        match git.find(&word) {
            Some(id) => found.push(id.to_string()),
            None if !verifies => return Ok(()),
            None => {}
        }
    }
    if verifies && found.len() != 1 {
        if is_quiet {
            return Err(Stop::Status(1));
        }
        if found.is_empty() && !answers.is_first {
            return Ok(());
        }
        return fatal("Needed a single revision");
    }
    println_first(&mut answers, &mut found);
    Ok(())
}

/// Whether an option is one of `git rev-list`.
fn chooses_commits(word: &str) -> bool {
    let whole = [
        "--all",
        "--bisect",
        "--dense",
        "--boundary",
        "--cherry",
        "--cherry-mark",
        "--cherry-pick",
        "--date-order",
        "--first-parent",
        "--header",
        "--left-right",
        "--merge",
        "--merges",
        "--no-merges",
        "--not",
        "--objects",
        "--parents",
        "--quiet",
        "--remove-empty",
        "--reverse",
        "--reflog",
        "--show-signature",
        "--simplify-by-decoration",
        "--sparse",
        "--tags",
        "--branches",
        "--remotes",
        "--timestamp",
        "--topo-order",
        "-n",
        "--unpacked",
        "--unsorted",
        "--walk-reflogs",
        "-g",
        "--children",
        "--no-walk",
    ];
    let starts = [
        "--max-count=",
        "--min-age=",
        "--max-age=",
        "--skip=",
        "--since=",
        "--until=",
        "--after=",
        "--before=",
        "--author=",
        "--committer=",
        "--grep=",
        "--encoding=",
        "--objects-edge",
        "--max-parents=",
        "--min-parents=",
        "--glob=",
        "--exclude=",
    ];
    let is_count = word[1..].bytes().all(|byte| byte.is_ascii_digit())
        || word
            .strip_prefix("-n")
            .is_some_and(|rest| rest.parse::<u32>().is_ok());
    is_count || whole.contains(&word) || starts.iter().any(|start| word.starts_with(start))
}

fn println_first(answers: &mut Answers, found: &mut Vec<String>) {
    for text in found.drain(..) {
        answers.say(&text);
    }
}

fn is_in_git_dir(git: &Git) -> bool {
    let here = std::env::current_dir().and_then(|here| here.canonicalize());
    let own = git.repo.git_dir().canonicalize();
    matches!((here, own), (Ok(here), Ok(own)) if here.starts_with(&own))
}

/// The working tree of the repository that this one is a part of.
fn superproject(git: &Git) -> Result<Option<PathBuf>> {
    let Some(top) = git.repo.workdir() else {
        return Ok(None);
    };
    let top = top.canonicalize()?;
    let Some(above) = top.parent() else {
        return Ok(None);
    };
    let Ok(outer) = gix::discover(above) else {
        return Ok(None);
    };
    let Some(outside) = outer
        .workdir()
        .map(|path| path.canonicalize())
        .transpose()?
    else {
        return Ok(None);
    };
    let Ok(inside) = top.strip_prefix(&outside) else {
        return Ok(None);
    };
    let index = outer.index_or_empty()?;
    let path = gix::path::into_bstr(inside)?;
    let entry = index.entry_by_path(path.as_ref());
    let is_part = entry.is_some_and(|entry| entry.mode == gix::index::entry::Mode::COMMIT);
    Ok(is_part.then_some(outside))
}

const CAT: Known = Known {
    usage: "git cat-file <type> <object>
   or: git cat-file (-e | -p) <object>
   or: git cat-file (-t | -s) [--allow-unknown-type] <object>
   or: git cat-file (--textconv | --filters)
                    [<rev>:<path|tree-ish> | --path=<path|tree-ish> <rev>]
   or: git cat-file (--batch | --batch-check | --batch-command) [--batch-all-objects]
                    [--buffer] [--follow-symlinks] [--unordered]
                    [--textconv | --filters] [-Z]

Check object existence or emit object contents
    -e                    check if <object> exists
    -p                    pretty-print <object> content

Emit [broken] object attributes
    -t                    show object type (one of 'blob', 'tree', 'commit', 'tag', ...)
    -s                    show object size
    --[no-]allow-unknown-type
                          allow -s and -t to work with broken/corrupt objects
    --[no-]use-mailmap    use mail map file
    --[no-]mailmap ...    alias of --use-mailmap

Batch objects requested on stdin (or --batch-all-objects)
    --batch[=<format>]    show full <object> or <rev> contents
    --batch-check[=<format>]
                          like --batch, but don't emit <contents>
    -Z                    stdin and stdout is NUL-terminated
    --batch-command[=<format>]
                          read commands from stdin
    --batch-all-objects   with --batch[-check]: ignores stdin, batches all known objects

Change or optimize batch output
    --[no-]buffer         buffer --batch output
    --[no-]follow-symlinks
                          follow in-tree symlinks
    --[no-]unordered      do not order objects before emitting them

Emit object (blob or tree) with conversion or filter (stand-alone, or with batch)
    --textconv            run textconv on object's content
    --filters             run filters on object's content
    --[no-]path blob|tree use a <path> for (--textconv | --filters); Not with 'batch'
",
    options: "e/!e p/!p t/!t s/!s /allow-unknown-type /use-mailmap /mailmap /batch? \
              /batch-check? /batch-command? /batch-all-objects z Z /buffer /follow-symlinks \
              /unordered /textconv /filters /path=",
    style: Style::Usual,
};

/// The entries of a tree, one in each line.
pub fn tree_text(git: &Git, id: ObjectId) -> Result<Vec<u8>> {
    let tree = git.repo.find_tree(id)?;
    let mut out = Vec::new();
    for entry in tree.decode()?.entries {
        let mode = u32::from(entry.mode.value());
        let kind = kind_of_mode(mode);
        write!(out, "{mode:06o} {kind} {}\t", entry.oid)?;
        out.extend_from_slice(&quote(entry.filename, true, false));
        out.push(b'\n');
    }
    Ok(out)
}

pub fn kind_of_mode(mode: u32) -> &'static str {
    match mode {
        0o40000 => "tree",
        crate::changes::MODULE => "commit",
        _ => "blob",
    }
}

/// The formats of `--batch`, such as `%(objectname) %(objecttype)`.
fn describe_object(git: &Git, format: &str, id: ObjectId, rest: &str) -> Result<String> {
    let mut out = String::new();
    let mut left = format;
    while let Some(at) = left.find("%(") {
        out += &left[..at];
        let Some((name, after)) = left[at + 2..].split_once(')') else {
            break;
        };
        left = after;
        match name {
            "objectname" => out += &id.to_string(),
            "objecttype" => out += &git.kind(id)?.to_string(),
            "objectsize" => out += &git.repo.find_header(id)?.size().to_string(),
            "objectsize:disk" => out += &crate::keep::size_on_disk(git, id)?.to_string(),
            "deltabase" => out += &"0".repeat(40),
            "rest" => out += rest,
            other => return fatal(format!("unknown format element: {other}")),
        }
    }
    Ok(out + left)
}

/// `git cat-file`
pub fn cat_file(words: &[String]) -> Result {
    let words = CAT.read(words)?;
    let git = Git::open()?;
    let batch = ["batch", "batch-check", "batch-command"]
        .into_iter()
        .find(|name| words.has(name));
    if let Some(name) = batch {
        return batch_objects(&git, name, &words);
    }
    let mut out = io::stdout().lock();
    let modes = ["e", "p", "t", "s", "textconv", "filters"];
    let mode = modes.into_iter().find(|name| words.has(name));
    let (wanted, word) = match (mode, &words.operands[..]) {
        (Some(_), [word]) => (None, word),
        (None, [kind, word]) => (Some(kind), word),
        (Some(mode), []) => {
            eprintln!("fatal: <object> required with '-{mode}'\n");
            return Err(CAT.wrong(""));
        }
        _ => return Err(CAT.wrong("")),
    };
    // A complete name does not say whether the object is there.
    let whole = ObjectId::from_hex(word.as_bytes()).ok();
    let id = match (git.find(word), whole) {
        (Some(id), _) => id,
        (None, Some(_)) if mode == Some("e") => return Err(Stop::Status(1)),
        (None, Some(_)) if matches!(mode, Some("t" | "s")) => {
            return fatal("git cat-file: could not get object info");
        }
        _ => return fatal(format!("Not a valid object name {word}")),
    };
    let kind = git.kind(id)?;
    match mode {
        Some("e") => {}
        Some("t") => println!("{kind}"),
        Some("s") => println!("{}", git.repo.find_header(id)?.size()),
        Some("p") if kind == Kind::Tree => out.write_all(&tree_text(&git, id)?)?,
        Some("filters") => {
            let path = words
                .value("path")
                .or(word.split_once(':').map(|parts| parts.1));
            let Some(path) = path else {
                return fatal(format!(
                    "<object>:<path> required, only <object> '{word}' given"
                ));
            };
            out.write_all(&git.git_to_file(path.into(), id)?)?;
        }
        Some(_) => out.write_all(&git.repo.find_object(id)?.data)?,
        None => {
            let name = wanted.map_or("", String::as_str);
            let Ok(wanted) = Kind::from_bytes(name.as_bytes()) else {
                return fatal(format!("invalid object type \"{name}\""));
            };
            // A name can lead to what is asked for.
            let mut id = id;
            let mut kind = kind;
            if kind == Kind::Tag && wanted != Kind::Tag {
                id = git.peel(id)?;
                kind = git.kind(id)?;
            }
            if kind == Kind::Commit && wanted == Kind::Tree {
                id = git.tree_of(id)?;
                kind = Kind::Tree;
            }
            if kind != wanted {
                return fatal(format!("git cat-file {word}: bad file"));
            }
            out.write_all(&git.repo.find_object(id)?.data)?;
        }
    }
    Ok(())
}

fn batch_objects(git: &Git, name: &str, words: &crate::words::Words) -> Result {
    let given = words.value(name);
    let format = given
        .unwrap_or("%(objectname) %(objecttype) %(objectsize)")
        .to_owned();
    let splits = format.contains("%(rest)");
    let mut out = io::BufWriter::with_capacity(1 << 16, io::stdout().lock());
    let end = if words.has("Z") { b'\0' } else { b'\n' };
    let show = |word: &str, with_content: bool, out: &mut dyn Write| -> Result {
        let (word, rest) = match word.split_once([' ', '\t']).filter(|_| splits) {
            Some((word, rest)) => (word, rest.trim_start()),
            None => (word, ""),
        };
        let Some(id) = git.find(word) else {
            write!(out, "{word} missing")?;
            return Ok(out.write_all(&[end])?);
        };
        let line = describe_object(git, &format, id, rest)?;
        out.write_all(line.as_bytes())?;
        out.write_all(&[end])?;
        if with_content {
            out.write_all(&git.repo.find_object(id)?.data)?;
            out.write_all(&[end])?;
        }
        Ok(())
    };
    if words.has("batch-all-objects") {
        for id in crate::keep::all_objects(git)? {
            show(&id.to_string(), name == "batch", &mut out)?;
        }
        return Ok(out.flush()?);
    }
    let waits = words.has("buffer");
    let input_end = if words.has("Z") || words.has("z") {
        b'\0'
    } else {
        b'\n'
    };
    for line in io::stdin().lock().split(input_end) {
        let line = line?;
        let line = line.to_str_lossy();
        match name {
            "batch-command" => match line.split_once(' ').unwrap_or((&line, "")) {
                ("info", word) => show(word, false, &mut out)?,
                ("contents", word) => show(word, true, &mut out)?,
                ("flush", _) => out.flush()?,
                ("", _) => return fatal("empty command in input"),
                (other, _) => return fatal(format!("unknown command: '{other}'")),
            },
            name => show(&line, name == "batch", &mut out)?,
        }
        if !waits {
            out.flush()?;
        }
    }
    Ok(out.flush()?)
}

/// Whether the content of an object of this kind is as it has to be.
fn check_object(kind: Kind, data: &[u8]) -> std::result::Result<(), &'static str> {
    match kind {
        Kind::Blob => Ok(()),
        Kind::Tree => match gix::objs::TreeRef::from_bytes(data, gix::hash::Kind::Sha1) {
            Ok(_) => Ok(()),
            Err(_) => Err("badTree: cannot be parsed as a tree"),
        },
        Kind::Commit if !data.starts_with(b"tree ") => {
            Err("missingTree: invalid format - expected 'tree' line")
        }
        Kind::Commit => match gix::objs::CommitRef::from_bytes(data, gix::hash::Kind::Sha1) {
            Ok(_) => Ok(()),
            Err(_) => Err("missingAuthor: invalid format - expected 'author' line"),
        },
        Kind::Tag if !data.starts_with(b"object ") => {
            Err("missingObject: invalid format - expected 'object' line")
        }
        Kind::Tag => match gix::objs::TagRef::from_bytes(data, gix::hash::Kind::Sha1) {
            Ok(_) => Ok(()),
            Err(_) => Err("missingTagEntry: invalid format - expected 'tag' line"),
        },
    }
}

/// `git hash-object`
pub fn hash_object(words: &[String]) -> Result {
    let known = Known {
        usage: "git hash-object [-t <type>] [-w] [--path=<file> | --no-filters]
                       [--stdin [--literally]] [--] <file>...
   or: git hash-object [-t <type>] [-w] --stdin-paths [--no-filters]

    -t <type>             object type
    -w                    write the object into the object database
    --[no-]stdin          read the object from stdin
    --[no-]stdin-paths    read file names from stdin
    --no-filters          store file as is without filters
    --filters             opposite of --no-filters
    --[no-]literally      just hash any random garbage to create corrupt objects for debugging Git
    --[no-]path <file>    process file as it were from this path
",
        options: "t= w /stdin /stdin-paths /filters /literally /path=",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open();
    let kind_name = words.value("t").unwrap_or("blob");
    let kind = Kind::from_bytes(kind_name.as_bytes());
    if kind.is_err() && !words.has("literally") {
        return fatal(format!("invalid object type \"{kind_name}\""));
    }
    if words.has("stdin-paths") && words.has("stdin") {
        return Err(known.wrong("Can't use --stdin-paths with --stdin"));
    }
    let hash = |data: Vec<u8>, path: Option<&str>| -> Result {
        let mut data = data;
        if let (Some(path), Ok(git), Ok(Kind::Blob)) = (path, &git, &kind)
            && words.state("filters") != Some(false)
            && let Ok(name) = git.name(path)
        {
            data = git.file_to_git(name.as_bstr(), data)?;
        }
        if let (Ok(kind), false) = (&kind, words.has("literally"))
            && let Err(why) = check_object(*kind, &data)
        {
            eprintln!("error: object fails fsck: {why}");
            return fatal("refusing to create malformed object");
        }
        let id = match (&kind, &git) {
            (Ok(kind), Ok(git)) if words.has("w") => git.write_raw(*kind, &data)?,
            (_, Err(_)) if words.has("w") => return Git::open().map(|_| ()),
            _ => {
                let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
                hasher.update(format!("{kind_name} {}\0", data.len()).as_bytes());
                hasher.update(&data);
                match hasher.try_finalize() {
                    Ok(id) => id,
                    Err(err) => return fatal(err.to_string()),
                }
            }
        };
        println!("{id}");
        Ok(())
    };
    let hash_file = |path: &str| -> Result {
        let data = std::fs::read(path).about(format!("could not open '{path}' for reading"))?;
        hash(data, Some(words.value("path").unwrap_or(path)))
    };
    if words.has("stdin") {
        let mut data = Vec::new();
        io::stdin().read_to_end(&mut data)?;
        hash(data, words.value("path"))?;
    }
    for path in &words.operands {
        hash_file(path)?;
    }
    if words.has("stdin-paths") {
        for line in io::stdin().lines() {
            hash_file(&line?)?;
        }
    }
    Ok(())
}

/// `git var`
pub fn var(words: &[String]) -> Result {
    let usage = || {
        eprintln!("usage: git var (-l | <variable>)");
        Err(Stop::Status(129))
    };
    let [word] = words else {
        return usage();
    };
    let git = Git::open();
    let setting = |name: &str| crate::settings::Settings::here().get(name);
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let value = |name: &str| -> Result<Option<String>> {
        Ok(match name {
            "GIT_AUTHOR_IDENT" | "GIT_COMMITTER_IDENT" => {
                let role = name.trim_start_matches("GIT_").trim_end_matches("_IDENT");
                let git = match &git {
                    Ok(git) => git,
                    Err(_) => return Git::open().map(|_| None),
                };
                let person = git.person(role)?;
                let (time, zone) = (person.time, person.zone);
                Some(format!(
                    "{} <{}> {time} {zone:+05}",
                    person.name, person.email
                ))
            }
            "GIT_EDITOR" | "GIT_SEQUENCE_EDITOR" => {
                let is_dumb = env("TERM").is_none_or(|term| term == "dumb");
                let own = if name == "GIT_SEQUENCE_EDITOR" {
                    env(name).or_else(|| setting("sequence.editor"))
                } else {
                    None
                };
                own.or_else(|| env("GIT_EDITOR"))
                    .or_else(|| setting("core.editor"))
                    .or_else(|| env("VISUAL").filter(|_| !is_dumb))
                    .or_else(|| env("EDITOR"))
                    .or_else(|| (!is_dumb).then(|| "vi".into()))
            }
            "GIT_PAGER" => {
                let own = env("GIT_PAGER").or_else(|| setting("core.pager"));
                Some(own.or_else(|| env("PAGER")).unwrap_or("less".into()))
            }
            "GIT_DEFAULT_BRANCH" => Some(setting("init.defaultBranch").unwrap_or("master".into())),
            "GIT_SHELL_PATH" => Some("/bin/sh".into()),
            _ => None,
        })
    };
    let names = [
        "GIT_COMMITTER_IDENT",
        "GIT_AUTHOR_IDENT",
        "GIT_EDITOR",
        "GIT_SEQUENCE_EDITOR",
        "GIT_PAGER",
        "GIT_DEFAULT_BRANCH",
        "GIT_SHELL_PATH",
    ];
    if word == "-l" {
        crate::config::run(&["--list".into()])?;
        for name in names {
            if let Some(value) = value(name)? {
                println!("{name}={value}");
            }
        }
        return Ok(());
    }
    if !names.contains(&word.as_str()) {
        return usage();
    }
    match value(word)? {
        Some(value) => println!("{value}"),
        None => return Err(Stop::Status(1)),
    }
    Ok(())
}

/// `git check-ref-format`
pub fn check_ref_format(words: &[String]) -> Result {
    let usage = "git check-ref-format [--normalize] [<options>] <refname>
   or: git check-ref-format --branch <branchname-shorthand>";
    if let [option, name] = words
        && option == "--branch"
    {
        let found = match name
            .strip_prefix("@{-")
            .and_then(|rest| rest.strip_suffix('}'))
        {
            Some(back) => match (Git::open(), back.parse()) {
                (Ok(git), Ok(back)) => crate::switch::previous(&git, back)?,
                _ => None,
            },
            None => Some(name.clone()),
        };
        return match found.filter(|name| crate::switch::is_branch_name(name)) {
            Some(name) => {
                println!("{name}");
                Ok(())
            }
            None => fatal(format!("'{name}' is not a valid branch name")),
        };
    }
    let mut normalizes = false;
    let mut allows_one = false;
    let mut allows_pattern = false;
    let mut name = None;
    for word in words {
        match word.as_str() {
            "--normalize" | "--print" => normalizes = true,
            "--allow-onelevel" => allows_one = true,
            "--no-allow-onelevel" => allows_one = false,
            "--refspec-pattern" => allows_pattern = true,
            word if word.starts_with('-') || name.is_some() => {
                eprintln!("usage: {usage}");
                return Err(Stop::Status(129));
            }
            word => name = Some(word.to_owned()),
        }
    }
    let Some(mut name) = name else {
        eprintln!("usage: {usage}");
        return Err(Stop::Status(129));
    };
    if normalizes {
        let parts: Vec<&str> = name.split('/').filter(|part| !part.is_empty()).collect();
        name = parts.join("/");
    }
    let checked = if allows_pattern {
        name.replacen('*', "x", 1)
    } else {
        name.clone()
    };
    let is_fine = (allows_one || name.contains('/'))
        && gix::validate::reference::name_partial(BStr::new(&checked)).is_ok();
    if !is_fine {
        return Err(Stop::Status(1));
    }
    if normalizes {
        println!("{name}");
    }
    Ok(())
}

/// `git stripspace`
pub fn strip_space(words: &[String]) -> Result {
    let known = Known {
        usage: "git stripspace [-s | --strip-comments]
   or: git stripspace [-c | --comment-lines]

    -s, --strip-comments  skip and remove all lines starting with comment character
    -c, --comment-lines   prepend comment character and space to each line
",
        options: "s/!strip-comments c/!comment-lines",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    if words.has("comment-lines") {
        for line in text.lines() {
            println!("{}", format!("# {line}").trim_end());
        }
        return Ok(());
    }
    let cleanup = match words.has("strip-comments") {
        true => Cleanup::Strip,
        false => Cleanup::Whitespace,
    };
    print!("{}", tidy(&text, cleanup));
    Ok(())
}

/// The names that commits get from the references that lead to them.
pub struct Names {
    found: HashMap<ObjectId, Named>,
}

#[derive(Clone)]
struct Named {
    tip: String,
    /// The time of the tag or commit.
    time: i64,
    steps: usize,
    distance: usize,
    is_tag: bool,
}

/// What going to another parent than the first costs.
const ASIDE: usize = 65535;

impl Named {
    fn effort(&self) -> usize {
        self.distance + if self.steps > 0 { ASIDE } else { 0 }
    }

    /// Whether another name is better than this one.
    fn is_worse(&self, new: &Self) -> bool {
        if self.is_tag && new.is_tag {
            return self.effort() > new.effort();
        }
        if self.is_tag != new.is_tag {
            return new.is_tag;
        }
        (new.effort(), new.time) < (self.effort(), self.time)
    }

    fn text(&self) -> String {
        match self.steps {
            0 => self.tip.clone(),
            steps => format!("{}~{steps}", self.tip.trim_end_matches("^0")),
        }
    }
}

impl Names {
    /// Names what is reached from references that `fits` accepts, back to a time.
    pub fn read(git: &Git, show: impl Fn(&str) -> Option<String>, since: i64) -> Result<Self> {
        let mut names = Self {
            found: HashMap::new(),
        };
        let mut tips = Vec::new();
        for (full, id) in git.references("refs/")? {
            let Some(name) = show(&full) else {
                continue;
            };
            let commit = git.peel(id)?;
            if git.kind(commit)? != Kind::Commit {
                continue;
            }
            let is_object = commit != id;
            let time = match is_object {
                true => crate::references::time_of(git, id, "taggerdate").unwrap_or(0),
                false => git.info(commit)?.time,
            };
            let is_tag = full.starts_with("refs/tags/");
            let tip = if is_object { format!("{name}^0") } else { name };
            tips.push((!is_tag, time, tip, commit));
        }
        tips.sort_by(|one, other| (one.0, one.1).cmp(&(other.0, other.1)));
        for (is_other, time, tip, commit) in tips {
            let start = Named {
                tip,
                time,
                steps: 0,
                distance: 0,
                is_tag: !is_other,
            };
            names.go(git, commit, start, since)?;
        }
        Ok(names)
    }

    fn go(&mut self, git: &Git, id: ObjectId, start: Named, since: i64) -> Result {
        let mut left = vec![(id, start)];
        while let Some((id, name)) = left.pop() {
            let is_better = self
                .found
                .get(&id)
                .is_none_or(|known| known.is_worse(&name));
            if !is_better {
                continue;
            }
            let info = git.info(id)?;
            if info.time < since {
                continue;
            }
            for (at, parent) in info.parents.iter().enumerate().rev() {
                if !git.repo.has_object(*parent) {
                    continue;
                }
                let next = match at {
                    0 => Named {
                        steps: name.steps + 1,
                        distance: name.distance + 1,
                        ..name.clone()
                    },
                    at => Named {
                        tip: match name.steps {
                            0 => format!("{}^{}", name.tip.trim_end_matches("^0"), at + 1),
                            steps => {
                                let tip = name.tip.trim_end_matches("^0");
                                format!("{tip}~{steps}^{}", at + 1)
                            }
                        },
                        steps: 0,
                        distance: name.distance + ASIDE,
                        ..name.clone()
                    },
                };
                left.push((*parent, next));
            }
            self.found.insert(id, name);
        }
        Ok(())
    }

    pub fn of(&self, id: ObjectId) -> Option<String> {
        self.found.get(&id).map(Named::text)
    }
}

/// `git name-rev`
pub fn name_rev(words: &[String]) -> Result {
    let known = Known {
        usage: "git name-rev [<options>] <commit>...
   or: git name-rev [<options>] --all
   or: git name-rev [<options>] --annotate-stdin

    --[no-]name-only      print only ref-based names (no object names)
    --[no-]tags           only use tags to name the commits
    --[no-]refs <pattern> only use refs matching <pattern>
    --[no-]exclude <pattern>
                          ignore refs matching <pattern>
    --[no-]all            list all commits reachable from all refs
    --[no-]annotate-stdin annotate text from stdin
    --[no-]undefined      allow to print `undefined` names (default)
    --[no-]always         show abbreviated commit object as fallback
",
        options: "/name-only /tags /refs= /exclude= /all /stdin /annotate-stdin /undefined /always",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let only_names = words.has("name-only");
    let only_tags = words.has("tags");
    let options = ristux_programs::glob::Options::default();
    let matches = |pattern: &str, name: &str| {
        // A pattern fits any end of a name that begins after a `/`.
        let starts = std::iter::once(0).chain(name.match_indices('/').map(|(at, _)| at + 1));
        let mut ends = starts.map(|at| &name[at..]);
        ends.any(|end| ristux_programs::glob::matches(pattern.as_bytes(), end.as_bytes(), options))
    };
    let patterns: Vec<&str> = words.values("refs").collect();
    let excluded: Vec<&str> = words.values("exclude").collect();
    let show = |full: &str| -> Option<String> {
        let is_wanted = (!only_tags || full.starts_with("refs/tags/"))
            && (patterns.is_empty() || patterns.iter().any(|pattern| matches(pattern, full)))
            && !excluded.iter().any(|pattern| matches(pattern, full));
        if !is_wanted {
            return None;
        }
        let short = full
            .strip_prefix("refs/heads/")
            .or_else(|| full.strip_prefix("refs/"));
        let short = short.unwrap_or(full);
        Some(
            match short
                .strip_prefix("tags/")
                .filter(|_| only_names && only_tags)
            {
                Some(tag) => tag.to_owned(),
                None => short.to_owned(),
            },
        )
    };
    let mut asked = Vec::new();
    for word in &words.operands {
        match git.find(word) {
            Some(id) => asked.push((word.clone(), git.peel(id)?)),
            None => eprintln!("Could not get sha1 for {word}. Skipping."),
        }
    }
    let mut since = i64::MIN;
    if !words.has("all") && !words.has("annotate-stdin") && !words.has("stdin") {
        let times = asked
            .iter()
            .filter_map(|one| Some(git.info(one.1).ok()?.time));
        // Clocks can be wrong by a day.
        since = times.min().map_or(0, |time| time - 86400);
    }
    let names = Names::read(&git, show, since)?;
    if words.has("annotate-stdin") || words.has("stdin") {
        for line in io::stdin().lock().lines() {
            let line = line?;
            let mut out = String::new();
            let mut run = String::new();
            for sign in line.chars().chain(['\n']) {
                if sign.is_ascii_hexdigit() {
                    run.push(sign);
                    continue;
                }
                let name = match run.len() == 40 {
                    true => ObjectId::from_hex(run.as_bytes())
                        .ok()
                        .and_then(|id| names.of(id)),
                    false => None,
                };
                match name {
                    Some(name) if only_names => out += &name,
                    Some(name) => out += &format!("{run} ({name})"),
                    None => out += &run,
                }
                run.clear();
                out.push(sign);
            }
            print!("{out}");
        }
        return Ok(());
    }
    let print = |word: &str, id: ObjectId| -> Result {
        let name = match names.of(id) {
            Some(name) => name,
            None if words.has("always") => git.short(id),
            None if words.state("undefined") == Some(false) => {
                return fatal(format!("cannot describe '{id}'"));
            }
            None => "undefined".into(),
        };
        match only_names {
            true => println!("{name}"),
            false => println!("{word} {name}"),
        }
        Ok(())
    };
    if words.has("all") {
        let mut all: Vec<ObjectId> = names.found.keys().copied().collect();
        all.sort();
        for id in all {
            print(&id.to_string(), id)?;
        }
    }
    for (word, id) in &asked {
        print(word, *id)?;
    }
    Ok(())
}

/// What a patch does, apart from where: a sum over the lines that change.
pub fn patch_sum(patch: &[u8], is_stable: bool) -> Option<ObjectId> {
    let hash = |text: &[u8]| {
        let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
        hasher.update(text);
        hasher.try_finalize().ok()
    };
    let mut sum = [0u8; 20];
    let mut text: Vec<u8> = Vec::new();
    let mut has_any = false;
    let mut add = |text: &mut Vec<u8>| -> Option<()> {
        // Each file counts on its own, so that their order does not matter.
        let id = hash(text)?;
        let mut carry = 0u16;
        for (byte, other) in sum.iter_mut().zip(id.as_bytes()) {
            carry += u16::from(*byte) + u16::from(*other);
            *byte = carry as u8;
            carry >>= 8;
        }
        text.clear();
        Some(())
    };
    let push = |text: &mut Vec<u8>, line: &[u8]| {
        text.extend(line.iter().filter(|byte| !byte.is_ascii_whitespace()));
    };
    let (mut old, mut new) = (0usize, 0usize);
    for line in patch.lines_with_terminator() {
        if old == 0 && new == 0 {
            if line.starts_with(b"index ") {
                continue;
            }
            if let Some(rest) = line.strip_prefix(b"@@ -") {
                let rest = rest.to_str_lossy();
                let count = |range: &str| match range.split_once(',') {
                    Some((_, count)) => count.parse().unwrap_or(0),
                    None => 1,
                };
                let mut ranges = rest.split(' ');
                old = count(ranges.next().unwrap_or(""));
                new = count(ranges.next().unwrap_or("").trim_start_matches('+'));
                continue;
            }
            if line.starts_with(b"diff ") {
                if has_any && is_stable {
                    add(&mut text)?;
                }
                has_any = true;
                push(&mut text, line);
                continue;
            }
            if has_any {
                push(&mut text, line);
            }
            continue;
        }
        match line.first() {
            Some(b'-') => old = old.saturating_sub(1),
            Some(b'+') => new = new.saturating_sub(1),
            Some(b'\\') => continue,
            _ => (old, new) = (old.saturating_sub(1), new.saturating_sub(1)),
        }
        push(&mut text, line);
    }
    if !has_any {
        return None;
    }
    add(&mut text)?;
    Some(ObjectId::from_bytes_or_panic(&sum))
}

/// `git patch-id`
pub fn patch_id(words: &[String]) -> Result {
    let is_stable = words.iter().any(|word| word == "--stable");
    let mut input = Vec::new();
    io::stdin().read_to_end(&mut input)?;
    let mut commit = ObjectId::null(gix::hash::Kind::Sha1);
    let mut patch: Vec<u8> = Vec::new();
    let show = |patch: &mut Vec<u8>, commit: ObjectId| {
        if let Some(id) = patch_sum(patch, is_stable) {
            println!("{id} {commit}");
        }
        patch.clear();
    };
    for line in input.lines_with_terminator() {
        let start = line
            .strip_prefix(b"commit ")
            .or_else(|| line.strip_prefix(b"From "));
        let start = start.unwrap_or(line);
        let id = start.get(..40).and_then(|id| ObjectId::from_hex(id).ok());
        match id.filter(|_| start.get(40).is_none_or(u8::is_ascii_whitespace)) {
            Some(id) => {
                show(&mut patch, commit);
                commit = id;
            }
            None => patch.extend_from_slice(line),
        }
    }
    show(&mut patch, commit);
    Ok(())
}

/// `git cherry`
pub fn cherry(words: &[String]) -> Result {
    let known = Known {
        usage: "git cherry [-v] [<upstream> [<head> [<limit>]]]

    --[no-]abbrev[=<n>]   use <n> digits to display object names
    -v, --[no-]verbose    be verbose
",
        options: "/abbrev? v/verbose",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let upstream = match words.operands.first() {
        Some(word) => word.clone(),
        None => match full_name(&git, "@{u}") {
            Some(name) => name,
            None => {
                eprintln!(
                    "Could not find a tracked remote branch, please specify <upstream> manually."
                );
                return Err(known.wrong(""));
            }
        },
    };
    let head = words.operands.get(1).map_or("HEAD", String::as_str);
    let resolve = |word: &str| match git.find(word) {
        Some(id) => git.peel(id),
        None => fatal(format!("unknown commit {word}")),
    };
    let (up, head) = (resolve(&upstream)?, resolve(head)?);
    let limit = words
        .operands
        .get(2)
        .map(|word| resolve(word))
        .transpose()?;
    let list = |tip: ObjectId, hidden: Vec<ObjectId>| -> Result<Vec<ObjectId>> {
        let mut all = crate::changes::Filter::new(&git, &[])?;
        let mut walk = crate::revisions::Walk::new(&git, &mut all)?;
        walk.start(&[tip], &hidden)?;
        let mut found = Vec::new();
        while let Some(reached) = walk.next()? {
            if reached.parents.len() < 2 && git.info(reached.id)?.parents.len() < 2 {
                found.push(reached.id);
            }
        }
        Ok(found)
    };
    let sum = |id: ObjectId| -> Result<Option<ObjectId>> { git.sum_of(id) };
    let mut theirs = Vec::new();
    for id in list(up, vec![head])? {
        theirs.extend(sum(id)?);
    }
    let mut hidden = vec![up];
    hidden.extend(limit);
    for id in list(head, hidden)?.into_iter().rev() {
        let sign = if sum(id)?.is_some_and(|sum| theirs.contains(&sum)) {
            '-'
        } else {
            '+'
        };
        let shown = match words.options.iter().rfind(|one| one.name == "abbrev") {
            Some(given) if given.is_on => {
                match given.value.as_ref().and_then(|len| len.parse().ok()) {
                    Some(len) => id.to_hex_with_len(len).to_string(),
                    None => git.short(id),
                }
            }
            _ => id.to_string(),
        };
        match words.has("verbose") {
            true => {
                let commit = git.read_commit(id)?;
                let (title, _) = crate::revisions::title_and_body(commit.message.as_bstr());
                println!("{sign} {shown} {title}");
            }
            false => println!("{sign} {shown}"),
        }
    }
    Ok(())
}

impl Git {
    /// The sum over what a commit changes, to find the same change elsewhere.
    pub fn sum_of(&self, id: ObjectId) -> Result<Option<ObjectId>> {
        let info = self.info(id)?;
        let old = match info.parents.first() {
            Some(parent) => Some(self.tree_of(*parent)?),
            None => None,
        };
        let mut all = crate::changes::Filter::new(self, &[])?;
        let (old, new) = (
            crate::changes::Source::Tree(old),
            crate::changes::Source::Tree(Some(info.tree)),
        );
        let pairs = self.compare(old, new, &mut all)?;
        let shape = crate::patch::Shape {
            patch: true,
            full_index: true,
            ..crate::patch::Shape::default()
        };
        let mut out = Vec::new();
        self.show(&pairs, &shape, 0, &mut out)?;
        Ok(patch_sum(&out, true))
    }
}

/// `git count-objects`
pub fn count_objects(words: &[String]) -> Result {
    let known = Known {
        usage: "git count-objects [-v] [-H | --human-readable]

    -v, --[no-]verbose    be verbose
    -H, --[no-]human-readable
                          print sizes in human readable format
",
        options: "v/verbose H/human-readable",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let place = git.repo.common_dir().join("objects");
    let (mut count, mut size, mut packable) = (0u64, 0u64, 0u64);
    let packed = crate::keep::packed_objects(&git)?;
    for (id, path) in crate::keep::loose_objects(&place)? {
        count += 1;
        size += path.metadata().map_or(0, |facts| facts.blocks() * 512);
        packable += u64::from(packed.contains(&id));
    }
    let human = |bytes: u64| {
        let units = [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")];
        match units.into_iter().find(|unit| bytes > unit.0) {
            Some((unit, name)) => format!("{:.2} {name}", bytes as f64 / unit as f64),
            None => format!("{bytes} bytes"),
        }
    };
    let is_human = words.has("human-readable");
    if !words.has("verbose") {
        match is_human {
            true => println!("{count} objects, {}", human(size)),
            false => println!("{count} objects, {} kilobytes", size / 1024),
        }
        return Ok(());
    }
    let (mut packs, mut pack_size, mut in_pack) = (0u64, 0u64, 0u64);
    for path in crate::keep::packs(&git)? {
        packs += 1;
        pack_size += path.metadata()?.len();
        let index = path.with_extension("idx");
        pack_size += index.metadata()?.len();
        in_pack +=
            u64::from(gix_pack::index::File::at(&index, gix::hash::Kind::Sha1)?.num_objects());
    }
    let show = |bytes: u64| {
        if is_human {
            human(bytes)
        } else {
            (bytes / 1024).to_string()
        }
    };
    println!(
        "count: {count}\nsize: {}\nin-pack: {in_pack}\npacks: {packs}",
        show(size)
    );
    println!("size-pack: {}\nprune-packable: {packable}", show(pack_size));
    println!("garbage: 0\nsize-garbage: {}", show(0));
    Ok(())
}
