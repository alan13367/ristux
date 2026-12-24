//! `git worktree`: several working trees of one repository, so that work on one branch does not
//! disturb work on another.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use gix::{
    ObjectId,
    bstr::{BStr, ByteSlice},
};
use ristux_programs::format::width_of;

use crate::{
    index::Index,
    names,
    repository::Git,
    revisions::title_and_body,
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

/// A directory with files of the repository.
pub struct Tree {
    /// The name of its directory in `.git/worktrees`. The main one has none.
    id: Option<String>,
    /// Where its own `HEAD` and index are.
    place: PathBuf,
    pub path: String,
    is_bare: bool,
}

/// Why a tree must stay, or an empty text.
type Lock = Option<String>;

impl Tree {
    fn all(git: &Git) -> Result<Vec<Self>> {
        let common = git.repo.common_dir().canonicalize()?;
        let is_bare = git.flag("core.bare", false);
        let above = common.parent().filter(|_| common.ends_with(".git"));
        let mut found = vec![Self {
            id: None,
            path: above.unwrap_or(&common).display().to_string(),
            place: common.clone(),
            is_bare,
        }];
        let Ok(places) = fs::read_dir(common.join("worktrees")) else {
            return Ok(found);
        };
        for place in places {
            let place = place?;
            let Ok(text) = fs::read_to_string(place.path().join("gitdir")) else {
                continue;
            };
            let path = text.trim_end();
            found.push(Self {
                id: Some(place.file_name().to_string_lossy().into_owned()),
                place: place.path(),
                path: path.strip_suffix("/.git").unwrap_or(path).to_owned(),
                is_bare: false,
            });
        }
        found[1..].sort_by(|one, other| one.path.cmp(&other.path));
        Ok(found)
    }

    fn read(&self, name: &str) -> Option<String> {
        let text = fs::read_to_string(self.place.join(name)).ok()?;
        Some(text.trim_end().to_owned())
    }

    /// Whether the tree is on a branch, or works on it with `rebase` or `bisect`.
    fn uses(&self, branch: &str) -> bool {
        let full = format!("refs/heads/{branch}");
        let is_it = |name: &str| self.read(name).as_deref() == Some(full.as_str());
        self.read("HEAD")
            .and_then(|head| head.strip_prefix("ref: ").map(|name| name == full))
            == Some(true)
            || is_it("rebase-merge/head-name")
            || is_it("rebase-apply/head-name")
            || self.read("BISECT_START").as_deref() == Some(branch)
    }

    fn lock(&self) -> Lock {
        self.id.as_ref().and_then(|_| self.read("locked"))
    }

    /// Why nothing is lost without what `.git` knows about the tree.
    fn is_gone(&self, expire: i64) -> bool {
        if self.id.is_none() || self.lock().is_some() || Path::new(&self.path).join(".git").exists()
        {
            return false;
        }
        is_older(&self.place, expire)
    }

    fn forget(&self) -> Result {
        if self.id.is_some() {
            fs::remove_dir_all(&self.place)
                .about(format!("failed to delete '{}'", self.place.display()))?;
        }
        // This works only for the last one.
        if let Some(above) = self.place.parent() {
            let _ = fs::remove_dir(above);
        }
        Ok(())
    }

    /// Finds the one that a word means: the end of its path, if only one ends so, or its path.
    fn find<'a>(all: &'a [Self], git: &Git, word: &str) -> Option<&'a Self> {
        let word = word.trim_end_matches('/');
        let ends = |tree: &&Self| {
            let rest = tree.path.strip_suffix(word);
            !word.is_empty() && rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
        };
        let mut fitting = all.iter().filter(ends);
        if let (Some(tree), None) = (fitting.next(), fitting.next()) {
            return Some(tree);
        }
        let path = whole(git, &path_from(git, word)).ok()?;
        all.iter().find(|tree| Path::new(&tree.path) == path)
    }
}

/// The working tree that a branch belongs to, also if it is the current one.
pub fn user_of(git: &Git, branch: &str) -> Result<Option<String>> {
    let mut all = Tree::all(git)?.into_iter();
    let found = all.find(|tree| !tree.is_bare && tree.uses(branch));
    Ok(found.map(|tree| tree.path))
}

/// Lets all other working trees follow a branch to its new name.
pub fn rename_branch(git: &Git, old: &str, new: &str) -> Result {
    let own = git.repo.git_dir().canonicalize()?;
    let head = format!("ref: refs/heads/{old}");
    for tree in Tree::all(git)? {
        if tree.place.canonicalize()? != own && tree.read("HEAD").as_ref() == Some(&head) {
            let text = format!("ref: refs/heads/{new}\n");
            crate::moves::write_whole(&tree.place.join("HEAD"), text.as_bytes())?;
        }
    }
    Ok(())
}

/// Where a branch is in use, except for the current tree.
pub fn used_elsewhere(git: &Git, branch: &str) -> Result<Option<String>> {
    let own = git.repo.git_dir().canonicalize()?;
    let mut all = Tree::all(git)?.into_iter();
    let found = all.find(|tree| {
        !tree.is_bare && tree.place.canonicalize().ok().as_ref() != Some(&own) && tree.uses(branch)
    });
    Ok(found.map(|tree| tree.path))
}

fn is_older(place: &Path, expire: i64) -> bool {
    use std::os::unix::fs::MetadataExt;
    let facts = place.join("index").metadata();
    facts.map_or(true, |facts| facts.mtime() <= expire)
}

/// A path that was given in the current directory, as messages show it.
fn path_from(git: &Git, word: &str) -> PathBuf {
    match git.prefix.is_empty() {
        true => PathBuf::from(word),
        false => PathBuf::from(git.prefix.to_string()).join(word),
    }
}

/// The path from `/`, without links. Its last parts may be missing.
fn whole(git: &Git, path: &Path) -> Result<PathBuf> {
    let top = git.repo.workdir().filter(|_| !git.prefix.is_empty());
    let mut found = match top {
        Some(top) => top.canonicalize()?,
        None => std::env::current_dir()?,
    };
    for part in path.components() {
        match part {
            Component::RootDir => found = PathBuf::from("/"),
            Component::ParentDir => {
                found.pop();
            }
            Component::Normal(name) => {
                found.push(name);
                if let Ok(real) = found.canonicalize() {
                    found = real;
                }
            }
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Ok(found)
}

const USAGE: &str = "git worktree add [-f] [--detach] [--checkout] [--lock [--reason <string>]]
                        [--orphan] [(-b | -B) <new-branch>] <path> [<commit-ish>]
   or: git worktree list [-v | --porcelain [-z]]
   or: git worktree lock [--reason <string>] <worktree>
   or: git worktree move <worktree> <new-path>
   or: git worktree prune [-n] [-v] [--expire <expire>]
   or: git worktree remove [-f] <worktree>
   or: git worktree repair [<path>...]
   or: git worktree unlock <worktree>
";

const ALL: Known = Known {
    usage: USAGE,
    options: "",
    style: Style::Usual,
};

pub fn run(words: &[String]) -> Result {
    let Some((command, rest)) = words.split_first() else {
        return Err(ALL.wrong("need a subcommand"));
    };
    match command.as_str() {
        "add" => add(rest),
        "list" => list(rest),
        "lock" => lock(rest),
        "unlock" => unlock(rest),
        "move" => move_tree(rest),
        "remove" => remove(rest),
        "prune" => prune(rest),
        "repair" => repair(rest),
        word if word.starts_with('-') => ALL.read(words).map(|_| ()),
        other => Err(ALL.wrong(&format!("unknown subcommand: `{other}'"))),
    }
}

/// How often an option was given.
fn count(words: &Words, name: &str) -> usize {
    let given = words
        .options
        .iter()
        .rev()
        .filter(|given| given.name == name);
    given.take_while(|given| given.is_on).count()
}

fn check_new_path(git: &Git, all: &[Tree], path: &Path, force: usize, command: &str) -> Result {
    let real = whole(git, path)?;
    let is_empty = || {
        real.read_dir()
            .is_ok_and(|mut files| files.next().is_none())
    };
    if real.exists() && !is_empty() {
        return fatal(format!("'{}' already exists", path.display()));
    }
    let Some(old) = all.iter().find(|tree| Path::new(&tree.path) == real) else {
        return Ok(());
    };
    let is_locked = old.lock().is_some();
    if force > usize::from(is_locked) {
        return old.forget();
    }
    let path = path.display();
    fatal(match is_locked {
        true => format!(
            "'{path}' is a missing but locked worktree;\n\
             use '{command} -f -f' to override, or 'unlock' and 'prune' or 'remove' to clear"
        ),
        false => format!(
            "'{path}' is a missing but already registered worktree;\n\
             use '{command} -f' to override, or 'prune' or 'remove' to clear"
        ),
    })
}

const ADD: Known = Known {
    usage: "git worktree add [-f] [--detach] [--checkout] [--lock [--reason <string>]]
                        [--orphan] [(-b | -B) <new-branch>] <path> [<commit-ish>]

    -f, --[no-]force      checkout <branch> even if already checked out in other worktree
    -b <branch>           create a new branch
    -B <branch>           create or reset a branch
    --[no-]orphan         create unborn branch
    -d, --[no-]detach     detach HEAD at named commit
    --[no-]checkout       populate the new working tree
    --[no-]lock           keep the new working tree locked
    --[no-]reason <string>
                          reason for locking
    -q, --[no-]quiet      suppress progress reporting
    --[no-]track          set up tracking mode (see git-branch(1))
    --[no-]guess-remote   try to match the new branch name with a remote-tracking branch
",
    options: "f/force b= B= /orphan d/detach /checkout /lock /reason= q/quiet /track /guess-remote",
    style: Style::Usual,
};

/// A part of a path as part of the name of a reference.
fn as_name(text: &str) -> String {
    let mut name = String::new();
    for sign in text.chars() {
        let is_bad = sign.is_control() || " ~^:?*[\\".contains(sign);
        let is_double = sign == '.' && (name.is_empty() || name.ends_with('.'));
        let is_brace = sign == '{' && name.ends_with('@');
        name.push(if is_bad || is_double || is_brace {
            '-'
        } else {
            sign
        });
    }
    while let Some(start) = name.strip_suffix(".lock") {
        name = start.to_owned();
    }
    if name.ends_with('.') {
        name.pop();
        name.push('-');
    }
    name
}

fn add(words: &[String]) -> Result {
    let words = ADD.read(words)?;
    let git = Git::open()?;
    let (is_forced, is_quiet) = (words.has("force"), words.has("quiet"));
    let is_orphan = words.has("orphan");
    let mut is_detached = words.has("detach");
    let resets = words.value("B").is_some();
    let new = [words.value("b"), words.value("B")];
    if new.iter().flatten().count() + usize::from(is_detached) > 1 {
        return fatal("options '-b', '-B', and '--detach' cannot be used together");
    }
    let checks_out = words.state("checkout") != Some(false);
    let not_with = [
        (is_detached, "--detach"),
        (words.state("track").is_some(), "--track"),
        (!checks_out, "--no-checkout"),
    ];
    if let Some((_, other)) = not_with.iter().find(|(is_on, _)| *is_on && is_orphan) {
        return fatal(format!(
            "options '--orphan' and '{other}' cannot be used together"
        ));
    }
    if is_orphan && words.operands.len() == 2 {
        return fatal("option '--orphan' and commit-ish cannot be used together");
    }
    if words.value("reason").is_some() && !words.has("lock") {
        return fatal("the option '--reason' requires '--lock'");
    }
    let (word, start) = match &words.operands[..] {
        [path] => (path, None),
        [path, start] => (path, Some(start.as_str())),
        _ => return Err(ADD.wrong("")),
    };
    let path = path_from(&git, word);
    let base = whole(&git, &path)?
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut new = new.into_iter().flatten().next().map(str::to_owned);
    let mut start = match start {
        Some("-") => match crate::switch::previous(&git, 1)? {
            Some(name) => name,
            None => return fatal("invalid reference: @{-1}"),
        },
        Some(start) => start.to_owned(),
        None => "HEAD".to_owned(),
    };
    let branch = |name: &str| git.reference(&format!("refs/heads/{name}"));
    if let Some(name) = &new
        && resets
        && !is_forced
        && branch(name).is_some()
    {
        check_unused(&git, name)?;
    }
    let is_given = words.operands.len() == 2;
    if !is_given && new.is_none() && !is_detached {
        // The new directory gives the name.
        if branch(&base).is_some() && !is_orphan {
            start = base;
        } else {
            let guesses = words.state("guess-remote");
            let guesses = guesses.unwrap_or_else(|| git.flag("worktree.guessRemote", false));
            if guesses && let Some(remote) = crate::switch::guess(&git, &base)? {
                start = remote;
            }
            new = Some(base);
        }
    } else if is_given
        && new.is_none()
        && !is_detached
        && git.find(&start).is_none()
        && let Some(remote) = crate::switch::guess(&git, &start)?
    {
        new = Some(std::mem::replace(&mut start, remote));
    }
    let id = match git.find(&start) {
        _ if is_orphan => None,
        Some(id) => Some(git.peel(id)?),
        None => {
            if git.references("refs/heads/")?.is_empty() && start == "HEAD" {
                let place = match &new {
                    Some(name) => format!("-b {name} {}", path.display()),
                    None => path.display().to_string(),
                };
                git.hint(
                    "worktreeAddOrphan",
                    &format!(
                        "If you meant to create a worktree containing a new unborn branch\n\
                         (branch with no commits) for this repository, you can do so\n\
                         using the --orphan flag:\n\n    git worktree add --orphan {place}\n"
                    ),
                );
            }
            return fatal(format!("invalid reference: {start}"));
        }
    };
    let on_branch = match &new {
        Some(name) => Some(name.clone()),
        None => Some(start.clone()).filter(|name| !is_detached && branch(name).is_some()),
    };
    is_detached = on_branch.is_none();
    if !is_quiet {
        let old = new.as_deref().filter(|_| resets).and_then(branch);
        eprintln!(
            "Preparing worktree ({})",
            match (&new, &on_branch, old, id) {
                (Some(name), _, Some(old), _) =>
                    format!("resetting branch '{name}'; was at {}", git.short(old)),
                (Some(name), ..) => format!("new branch '{name}'"),
                (None, Some(name), ..) => format!("checking out '{name}'"),
                (.., id) => format!(
                    "detached HEAD {}",
                    id.map(|id| git.short(id)).unwrap_or_default()
                ),
            }
        );
    }
    let track = words.state("track");
    if track.is_some() && new.is_none() {
        return fatal("--[no-]track can only be used if a new branch is created");
    }
    if let Some(name) = new.as_ref().filter(|_| !is_orphan) {
        let mut words = Vec::new();
        words.extend(resets.then_some("--force"));
        words.extend(is_quiet.then_some("--quiet"));
        words.extend(track.map(|is_on| if is_on { "--track" } else { "--no-track" }));
        words.extend([name.as_str(), start.as_str()]);
        let words: Vec<String> = words.into_iter().map(str::to_owned).collect();
        crate::switch::branch(&words)?;
    }
    let all = Tree::all(&git)?;
    check_new_path(&git, &all, &path, count(&words, "force"), "add")?;
    if let Some(name) = on_branch.as_deref().filter(|_| !is_forced) {
        check_unused(&git, name)?;
    }
    let new = New {
        path,
        id,
        branch: on_branch.filter(|_| !is_detached),
        lock: words
            .has("lock")
            .then(|| words.value("reason").unwrap_or("added with --lock")),
        checks_out: checks_out && !is_orphan,
        is_quiet,
    };
    new.make(&git)
}

/// Refuses a branch that some working tree has, also the current one.
fn check_unused(git: &Git, name: &str) -> Result {
    match user_of(git, name)? {
        Some(path) => fatal(format!("'{name}' is already used by worktree at '{path}'")),
        None => Ok(()),
    }
}

struct New<'a> {
    path: PathBuf,
    id: Option<ObjectId>,
    branch: Option<String>,
    lock: Option<&'a str>,
    checks_out: bool,
    is_quiet: bool,
}

impl New<'_> {
    fn make(&self, git: &Git) -> Result {
        let real = whole(git, &self.path)?;
        let common = git.repo.common_dir().canonicalize()?;
        let trees = common.join("worktrees");
        fs::create_dir_all(&trees).about(format!(
            "could not create directory of '{}'",
            trees.display()
        ))?;
        let base = as_name(&real.file_name().unwrap_or_default().to_string_lossy());
        let mut place = trees.join(&base);
        let mut number = 0;
        while let Err(err) = fs::create_dir(&place) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err).about(format!(
                    "could not create directory of '{}'",
                    place.display()
                ));
            }
            number += 1;
            place = trees.join(format!("{base}{number}"));
        }
        let is_new = !real.exists();
        let made = self.fill(git, &real, &place);
        if made.is_err() {
            // Nothing half done stays behind.
            let _ = fs::remove_dir_all(&place);
            let _ = fs::remove_dir(&trees);
            if is_new {
                let _ = fs::remove_dir_all(&real);
            }
        }
        made?;
        let old = git.repo.object_hash().null().to_string();
        let new = self.id.map(|id| id.to_string()).unwrap_or_default();
        if self.checks_out && !Git::at(&real)?.hook("post-checkout", &[&old, &new, "1"], None)? {
            return Err(Stop::Status(1));
        }
        Ok(())
    }

    fn fill(&self, git: &Git, real: &Path, place: &Path) -> Result {
        // Others leave a locked tree alone.
        fs::write(place.join("locked"), "initializing\n")?;
        fs::create_dir_all(real).about(format!(
            "could not create leading directories of '{}'",
            real.display()
        ))?;
        fs::write(place.join("gitdir"), format!("{}/.git\n", real.display()))?;
        fs::write(real.join(".git"), format!("gitdir: {}\n", place.display()))?;
        fs::write(place.join("commondir"), "../..\n")?;
        fs::create_dir_all(place.join("refs"))?;
        let head = match (&self.branch, self.id) {
            (Some(name), _) => format!("ref: refs/heads/{name}\n"),
            (None, Some(id)) => format!("{id}\n"),
            (None, None) => return fatal("invalid reference: HEAD"),
        };
        fs::write(place.join("HEAD"), head)?;
        if git.flag("extensions.worktreeConfig", false) {
            for name in ["config.worktree", "info/sparse-checkout"] {
                let from = git.repo.git_dir().join(name);
                if from.exists() {
                    fs::create_dir_all(place.join("info"))?;
                    fs::copy(from, place.join(name))?;
                }
            }
        }
        let tree = Git::at(real)?;
        if let Some(id) = self.id {
            tree.log_move(id, "")?;
            if self.checks_out {
                let mut index = Index::read(&tree)?;
                tree.reset_to_tree(&mut index, Some(tree.tree_of(id)?))?;
                index.write(&tree)?;
                tree.write_own("ORIG_HEAD", format!("{id}\n"))?;
                if self.branch.is_some() {
                    tree.log_move(id, "reset: moving to HEAD")?;
                }
                if !self.is_quiet {
                    let commit = tree.read_commit(id)?;
                    let (title, _) = title_and_body(commit.message.as_bstr());
                    println!("HEAD is now at {} {title}", tree.short(id));
                }
            }
        }
        match self.lock {
            Some(why) => fs::write(place.join("locked"), as_line(why))?,
            None => fs::remove_file(place.join("locked"))?,
        }
        Ok(())
    }
}

fn as_line(text: &str) -> String {
    match text.is_empty() || text.ends_with('\n') {
        true => text.to_owned(),
        false => format!("{text}\n"),
    }
}

fn least_age(words: &Words) -> Result<i64> {
    let Some(text) = words.value("expire") else {
        return Ok(i64::MAX);
    };
    match crate::keep::least_age(text) {
        Some(age) => Ok(crate::moves::now().0.saturating_sub_unsigned(age.as_secs())),
        None => fatal(format!("malformed expiration date '{text}'")),
    }
}

fn list(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git worktree list [-v | --porcelain [-z]]

    --[no-]porcelain      machine-readable output
    -v, --[no-]verbose    show extended annotations and reasons, if available
    --[no-]expire <expiry-date>
                          add 'prunable' annotation to worktrees older than <time>
    -z                    terminate records with a NUL character
",
        options: "/porcelain v/verbose /expire= z",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let (is_plain, tells_more) = (words.has("porcelain"), words.has("verbose"));
    if !words.operands.is_empty() {
        return Err(KNOWN.wrong(""));
    }
    if is_plain && tells_more {
        return fatal("options '--verbose' and '--porcelain' cannot be used together");
    }
    if words.has("z") && !is_plain {
        return fatal("the option '-z' requires '--porcelain'");
    }
    let expire = least_age(&words)?;
    let all = Tree::all(&git)?;
    let end = if words.has("z") { '\0' } else { '\n' };
    let missing = "gitdir file points to non-existent location";
    let head_of = |tree: &Tree| -> (Option<String>, Option<ObjectId>) {
        let head = tree.read("HEAD").unwrap_or_default();
        match head.strip_prefix("ref: ") {
            Some(name) => (Some(name.to_owned()), git.reference(name)),
            None => (None, ObjectId::from_hex(head.as_bytes()).ok()),
        }
    };
    let null = git.repo.object_hash().null();
    let short = |id: Option<ObjectId>| match id {
        Some(id) => git.short(id),
        None => null.to_string()[..7].to_owned(),
    };
    let widest = all
        .iter()
        .map(|tree| width_of(&tree.path))
        .max()
        .unwrap_or(0);
    let ids = all.iter().filter(|tree| !tree.is_bare);
    let longest = ids.map(|tree| short(head_of(tree).1).len()).max();
    let mut out = String::new();
    for tree in &all {
        let lock = tree.lock();
        let is_gone = tree.is_gone(expire);
        let (name, id) = head_of(tree);
        if is_plain {
            let mut say = |text: String| {
                out += &text;
                out.push(end);
            };
            say(format!("worktree {}", tree.path));
            if tree.is_bare {
                say("bare".into());
            } else {
                say(format!("HEAD {}", id.unwrap_or(null)));
                say(name.map_or("detached".into(), |name| format!("branch {name}")));
            }
            match lock.as_deref() {
                Some("") => say("locked".into()),
                Some(why) if end == '\0' => say(format!("locked {why}")),
                Some(why) => {
                    say(format!(
                        "locked {}",
                        names::quote(BStr::new(why), true, false)
                    ));
                }
                None => {}
            }
            if is_gone {
                say(format!("prunable {missing}"));
            }
            out.push(end);
            continue;
        }
        let gap = widest - width_of(&tree.path) + 2;
        out += &format!("{}{:gap$}", tree.path, "");
        if tree.is_bare {
            out += "(bare)";
        } else {
            out += &format!("{:<1$} ", short(id), longest.unwrap_or(7));
            out += &match &name {
                Some(name) => format!("[{}]", name.strip_prefix("refs/heads/").unwrap_or(name)),
                None => "(detached HEAD)".to_owned(),
            };
        }
        match lock.as_deref() {
            Some(why) if tells_more && !why.is_empty() => out += &format!("\n\tlocked: {why}"),
            Some(_) => out += " locked",
            None => {}
        }
        match (is_gone, tells_more) {
            (true, true) => out += &format!("\n\tprunable: {missing}"),
            (true, false) => out += " prunable",
            _ => {}
        }
        out.push('\n');
    }
    print!("{out}");
    Ok(())
}

/// The tree that a command is about, which cannot be the main one.
fn chosen<'a>(all: &'a [Tree], git: &Git, word: &str, wrong: &str) -> Result<&'a Tree> {
    match Tree::find(all, git, word) {
        None => fatal(format!("'{word}' is not a working tree")),
        Some(tree) if tree.id.is_none() => fatal(wrong),
        Some(tree) => Ok(tree),
    }
}

const NO_LOCK: &str = "The main working tree cannot be locked or unlocked";

fn lock(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git worktree lock [--reason <string>] <worktree>

    --[no-]reason <string>
                          reason for locking
",
        options: "/reason=",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let [word] = &words.operands[..] else {
        return Err(KNOWN.wrong(""));
    };
    let all = Tree::all(&git)?;
    let tree = chosen(&all, &git, word, NO_LOCK)?;
    match tree.lock().as_deref() {
        Some("") => return fatal(format!("'{word}' is already locked")),
        Some(why) => return fatal(format!("'{word}' is already locked, reason: {why}")),
        None => {}
    }
    let why = as_line(words.value("reason").unwrap_or_default());
    Ok(fs::write(tree.place.join("locked"), why)?)
}

fn unlock(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git worktree unlock <worktree>\n",
        options: "",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let [word] = &words.operands[..] else {
        return Err(KNOWN.wrong(""));
    };
    let all = Tree::all(&git)?;
    let tree = chosen(&all, &git, word, NO_LOCK)?;
    if tree.lock().is_none() {
        return fatal(format!("'{word}' is not locked"));
    }
    Ok(fs::remove_file(tree.place.join("locked"))?)
}

fn check_lock(tree: &Tree, force: usize, command: &str) -> Result {
    let Some(why) = tree.lock().filter(|_| force < 2) else {
        return Ok(());
    };
    let why = match why.as_str() {
        "" => ";".to_owned(),
        why => format!(", lock reason: {why}"),
    };
    fatal(format!(
        "cannot {command} a locked working tree{why}\n\
         use '{command} -f -f' to override or unlock first"
    ))
}

/// Refuses a tree whose `.git` does not lead back here.
fn check_ties(tree: &Tree, command: &str) -> Result {
    let path = Path::new(&tree.path);
    let wrong = |why: String| {
        fatal(format!(
            "validation failed, cannot {command} working tree: {why}"
        ))
    };
    let link = path.join(".git");
    if !link.exists() {
        return match command == "remove" && !path.exists() {
            true => Ok(()),
            false => wrong(format!("'{}' does not exist", link.display())),
        };
    }
    let Some(leads_to) = link_of(&link) else {
        return wrong(format!(
            "'{}' is not a .git file, error code 1",
            link.display()
        ));
    };
    if leads_to.canonicalize().ok() != tree.place.canonicalize().ok() {
        return wrong(format!(
            "'{}' does not point back to '{}'",
            tree.path,
            tree.place.display()
        ));
    }
    Ok(())
}

/// Where a file named `.git` leads.
fn link_of(file: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(file).ok()?;
    let path = Path::new(text.strip_prefix("gitdir: ")?.trim_end());
    Some(file.parent()?.join(path))
}

fn check_modules(tree: &Tree) -> Result {
    let modules = tree.place.join("modules").read_dir();
    let has_some = modules.is_ok_and(|mut modules| modules.next().is_some());
    let has_other = || -> Result<bool> {
        let inner = Git::at(Path::new(&tree.path))?;
        let index = Index::read(&inner)?;
        Ok(index.files.iter().any(|(path, entries)| {
            entries.iter().any(|entry| entry.mode == 0o160000)
                && inner
                    .path_of(path.as_bstr())
                    .is_ok_and(|path| path.join(".git").exists())
        }))
    };
    if has_some || Path::new(&tree.path).exists() && has_other()? {
        return fatal("working trees containing submodules cannot be moved or removed");
    }
    Ok(())
}

fn remove(words: &[String]) -> Result {
    use crate::state::{State, Untracked};
    const KNOWN: Known = Known {
        usage: "git worktree remove [-f] <worktree>

    -f, --[no-]force      force removal even if worktree is dirty or locked
",
        options: "f/force",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let [word] = &words.operands[..] else {
        return Err(KNOWN.wrong(""));
    };
    let force = count(&words, "force");
    let all = Tree::all(&git)?;
    let tree = chosen(
        &all,
        &git,
        word,
        &format!("'{word}' is a main working tree"),
    )?;
    check_lock(tree, force, "remove")?;
    check_ties(tree, "remove")?;
    let path = Path::new(&tree.path);
    if path.exists() {
        if force == 0 {
            check_modules(tree)?;
            let inner = Git::at(path)?;
            let state = State::read(&inner, Untracked::Normal, false, &[])?;
            if !state.is_clean() || !state.untracked.is_empty() {
                return fatal(format!(
                    "'{word}' contains modified or untracked files, use --force to delete it"
                ));
            }
        }
        fs::remove_dir_all(path).about(format!("failed to delete '{}'", tree.path))?;
    }
    tree.forget()
}

fn move_tree(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git worktree move <worktree> <new-path>

    -f, --[no-]force      force move even if worktree is dirty or locked
",
        options: "f/force",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let [word, target] = &words.operands[..] else {
        return Err(KNOWN.wrong(""));
    };
    let force = count(&words, "force");
    let all = Tree::all(&git)?;
    let tree = chosen(
        &all,
        &git,
        word,
        &format!("'{word}' is a main working tree"),
    )?;
    let mut path = path_from(&git, target);
    if whole(&git, &path)?.is_dir() {
        path.push(Path::new(&tree.path).file_name().unwrap_or_default());
    }
    check_new_path(&git, &all, &path, force, "move")?;
    check_modules(tree)?;
    check_lock(tree, force, "move")?;
    check_ties(tree, "move")?;
    let real = whole(&git, &path)?;
    fs::rename(&tree.path, &real).about(format!(
        "failed to move '{}' to '{}'",
        tree.path,
        path.display()
    ))?;
    let link = format!("{}/.git\n", real.display());
    Ok(fs::write(tree.place.join("gitdir"), link)?)
}

fn prune(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git worktree prune [-n] [-v] [--expire <expire>]

    -n, --[no-]dry-run    do not remove, show only
    -v, --[no-]verbose    report pruned working trees
    --[no-]expire <expiry-date>
                          expire working trees older than <time>
",
        options: "n/dry-run v/verbose /expire=",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    if !words.operands.is_empty() {
        return Err(KNOWN.wrong(""));
    }
    let shows = words.has("dry-run") || words.has("verbose");
    prune_trees(&git, least_age(&words)?, words.has("dry-run"), shows)
}

/// Forgets working trees that are not there any more.
pub fn prune_trees(git: &Git, expire: i64, is_test: bool, shows: bool) -> Result {
    let trees = git.repo.common_dir().canonicalize()?.join("worktrees");
    let Ok(places) = fs::read_dir(&trees) else {
        return Ok(());
    };
    let mut kept: Vec<(String, String)> = Vec::new();
    let mut gone = Vec::new();
    for place in places {
        let place = place?;
        let id = place.file_name().to_string_lossy().into_owned();
        let path = place.path();
        if !path.is_dir() {
            gone.push((id, "not a valid directory"));
            continue;
        }
        if path.join("locked").exists() {
            continue;
        }
        let link = path.join("gitdir");
        if !link.exists() {
            gone.push((id, "gitdir file does not exist"));
            continue;
        }
        let text = fs::read_to_string(&link).unwrap_or_default();
        match text.trim_end() {
            "" => gone.push((id, "invalid gitdir file")),
            link if !Path::new(link).exists() => {
                if is_older(&path, expire) {
                    gone.push((id, "gitdir file points to non-existent location"));
                }
            }
            link => kept.push((link.to_owned(), id)),
        }
    }
    kept.sort();
    for pair in kept.windows(2) {
        if pair[0].0 == pair[1].0 {
            gone.push((pair[1].1.clone(), "duplicate entry"));
        }
    }
    for (id, why) in gone {
        if shows {
            eprintln!("Removing worktrees/{id}: {why}");
        }
        if !is_test {
            let path = trees.join(&id);
            match path.is_dir() {
                true => fs::remove_dir_all(&path),
                false => fs::remove_file(&path),
            }
            .about(format!("failed to delete '{}'", path.display()))?;
        }
    }
    if !is_test {
        let _ = fs::remove_dir(&trees);
    }
    Ok(())
}

fn repair(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git worktree repair [<path>...]\n",
        options: "",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let mut is_wrong = false;
    let mut complain = |path: &Path, why: &str| {
        eprintln!("error: {why}: {}", path.display());
        is_wrong = true;
    };
    // First the files in the trees, if the repository moved, and then the other way, for trees
    // that were moved by hand.
    for tree in Tree::all(&git)?.iter().filter(|tree| tree.id.is_some()) {
        let path = Path::new(&tree.path);
        if !path.exists() {
            continue;
        }
        if !path.is_dir() {
            complain(path, "not a directory");
            continue;
        }
        let link = path.join(".git");
        if link.is_dir() {
            complain(path, ".git is not a file");
            continue;
        }
        let place = tree.place.canonicalize()?;
        let why = match link_of(&link).map(|leads_to| leads_to.canonicalize()) {
            Some(Ok(leads_to)) if leads_to == place => continue,
            Some(Ok(_)) => ".git file incorrect",
            _ => ".git file broken",
        };
        eprintln!("repair: {why}: {}", path.display());
        fs::write(&link, format!("gitdir: {}\n", place.display()))?;
    }
    let here = [".".to_owned()];
    let paths = match words.operands.is_empty() {
        true => &here[..],
        false => &words.operands,
    };
    let common = git.repo.common_dir().canonicalize()?;
    for word in paths {
        let path = whole(&git, &path_from(&git, word))?;
        if path.join(".git").canonicalize().ok().as_ref() == Some(&common) || path == common {
            continue;
        }
        let link = path.join(".git");
        if !path.exists() {
            complain(Path::new(word), "not a valid path");
            continue;
        }
        if link.is_dir() {
            complain(&link, "unable to locate repository; .git is not a file");
            continue;
        }
        let Some(leads_to) = link_of(&link) else {
            complain(&link, "unable to locate repository; .git file broken");
            continue;
        };
        // The repository can have moved as well.
        let known = leads_to
            .file_name()
            .map(|id| common.join("worktrees").join(id));
        let place = match leads_to.canonicalize() {
            Ok(place) => place,
            Err(_) => match known.filter(|place| place.is_dir()) {
                Some(place) => place,
                None => {
                    let why =
                        "unable to locate repository; .git file does not reference a repository";
                    complain(&link, why);
                    continue;
                }
            },
        };
        let back = place.join("gitdir");
        let wanted = link.display().to_string();
        let why = match fs::read_to_string(&back) {
            Ok(text) if text.trim_end() == wanted => continue,
            Ok(_) => "gitdir incorrect",
            Err(_) => "gitdir unreadable",
        };
        eprintln!("repair: {why}: {}", back.display());
        fs::write(&back, format!("{wanted}\n"))?;
    }
    match is_wrong {
        true => Err(Stop::Status(1)),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_trees() {
        assert_eq!(as_name("plain"), "plain");
        assert_eq!(as_name("a b:c"), "a-b-c");
        assert_eq!(as_name(".hidden"), "-hidden");
        assert_eq!(as_name("a..b"), "a.-b");
        assert_eq!(as_name("a.lock"), "a");
    }
}
