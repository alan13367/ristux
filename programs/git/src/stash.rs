//! `git stash`, which puts changes aside.

use std::io::Write;

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    changes::Filter,
    index::Index,
    merge::{Favor, Labels},
    options::with_diff_options,
    patch::Shape,
    repository::{Git, Head},
    revisions::title_and_body,
    state::{State, Untracked},
    stop::{Result, Stop, error, fatal},
    words::{Known, Style},
};

const USAGE: &str = "git stash list [<log-options>]
   or: git stash show [-u | --include-untracked | --only-untracked] [<diff-options>] [<stash>]
   or: git stash drop [-q | --quiet] [<stash>]
   or: git stash pop [--index] [-q | --quiet] [<stash>]
   or: git stash apply [--index] [-q | --quiet] [<stash>]
   or: git stash branch <branchname> [<stash>]
   or: git stash [push [-p | --patch] [-S | --staged] [-k | --[no-]keep-index] [-q | --quiet]
                 [-u | --include-untracked] [-a | --all] [(-m | --message) <message>]
                 [--pathspec-from-file=<file> [--pathspec-file-nul]]
                 [--] [<pathspec>...]]
   or: git stash save [-p | --patch] [-S | --staged] [-k | --[no-]keep-index] [-q | --quiet]
                 [-u | --include-untracked] [-a | --all] [<message>]
   or: git stash clear
   or: git stash create [<message>]
   or: git stash store [(-m | --message) <message>] [-q | --quiet] <commit>";

const PUSH: Known = Known {
    usage: USAGE,
    options: "k/keep-index S/staged p/patch q/quiet u/include-untracked a/all m/message= \
              /pathspec-from-file= /pathspec-file-nul",
    style: Style::Usual,
};

const POP: Known = Known {
    usage: USAGE,
    options: "q/quiet /index",
    style: Style::Usual,
};

const SHOW: Known = Known {
    usage: USAGE,
    options: with_diff_options!("/include-untracked /only-untracked"),
    style: Style::Usual,
};

pub fn run(words: &[String]) -> Result {
    let command = words.first().map_or("push", String::as_str);
    let rest = words.get(1..).unwrap_or_default();
    match command {
        "push" => push(rest, false),
        "save" => push(rest, true),
        "list" => {
            let git = Git::open()?;
            if git.reference("refs/stash").is_none() {
                return Ok(());
            }
            let mut all: Vec<String> = ["-g", "--first-parent", "--format=%gd: %gs"]
                .map(str::to_owned)
                .into();
            all.extend(rest.iter().cloned());
            all.push("refs/stash".into());
            crate::log::log(&all)
        }
        "show" => show(rest),
        "drop" => {
            let words = POP.read(rest)?;
            let git = Git::with_files()?;
            let (at, id) = find(&git, words.operands.first())?;
            drop_entry(&git, at, id, words.has("quiet"))
        }
        "clear" => {
            let git = Git::open()?;
            match git.reference("refs/stash") {
                Some(_) => git.remove_reference("refs/stash"),
                None => Ok(()),
            }
        }
        "pop" | "apply" => {
            let words = POP.read(rest)?;
            let git = Git::with_files()?;
            let (at, id) = find(&git, words.operands.first())?;
            let result = apply(&git, id, words.has("index"), words.has("quiet"));
            if command == "apply" {
                return result;
            }
            if let Err(why) = result {
                eprintln!("The stash entry is kept in case you need it again.");
                return Err(why);
            }
            drop_entry(&git, at, id, words.has("quiet"))
        }
        "branch" => {
            let [name, rest @ ..] = rest else {
                return fatal("No branch name specified");
            };
            let git = Git::with_files()?;
            let (at, id) = find(&git, rest.first())?;
            let base = git.info(id)?.parents[0];
            crate::switch::checkout(&["-b".into(), name.clone(), base.to_string()])?;
            let git = Git::with_files()?;
            apply(&git, id, true, false)?;
            drop_entry(&git, at, id, false)
        }
        "create" => {
            let git = Git::with_files()?;
            if let Some(saved) = save(&git, &rest.join(" "), Untracked::No, false, &[], false)? {
                println!("{}", saved.id);
            }
            Ok(())
        }
        "store" => {
            let words = PUSH.read(rest)?;
            let git = Git::open()?;
            let [name] = &words.operands[..] else {
                return error("\"git stash store\" requires one <commit> argument");
            };
            let message = words
                .value("message")
                .unwrap_or("Created via \"git stash store\".");
            git.move_to("refs/stash", git.commit(name)?, message)
        }
        _ if command.starts_with('-') => push(words, false),
        _ => {
            eprintln!(
                "fatal: subcommand wasn't specified; 'push' can't be assumed due to unexpected token '{command}'"
            );
            Err(Stop::Status(128))
        }
    }
}

/// The entry with a name such as `stash@{1}` or `1`.
fn find(git: &Git, word: Option<&String>) -> Result<(Option<usize>, ObjectId)> {
    let at = match word {
        None => Some(0),
        Some(word) => {
            let inner = word
                .strip_prefix("stash@{")
                .and_then(|rest| rest.strip_suffix('}'));
            inner.unwrap_or(word).parse::<usize>().ok()
        }
    };
    let Some(at) = at else {
        let word = word.map_or("", String::as_str);
        let id = match git.find(word) {
            Some(id) => git.peel(id)?,
            None => return error(format!("{word} is not a valid reference")),
        };
        if !(2..=3).contains(&git.info(id)?.parents.len()) {
            return error(format!("'{word}' is not a stash-like commit"));
        }
        return Ok((None, id));
    };
    if git.reference("refs/stash").is_none() {
        return match word {
            None => {
                eprintln!("No stash entries found.");
                Err(Stop::Status(1))
            }
            Some(_) => error(format!("stash@{{{at}}} is not a valid reference")),
        };
    }
    match git.entries_of("refs/stash")?.get(at) {
        Some((id, _)) => Ok((Some(at), *id)),
        None => error(format!("stash@{{{at}}} is not a valid reference")),
    }
}

fn drop_entry(git: &Git, at: Option<usize>, id: ObjectId, is_quiet: bool) -> Result {
    let Some(at) = at else {
        return Ok(());
    };
    let count = git.entries_of("refs/stash")?.len();
    if count <= 1 {
        git.remove_reference("refs/stash")?;
    } else {
        crate::references::delete_entry(git, &format!("refs/stash@{{{at}}}"))?;
        if at == 0 {
            let newest = git.entries_of("refs/stash")?[0].0;
            let place = git.repo.common_dir().join("refs/stash");
            crate::moves::write_whole(&place, format!("{newest}\n").as_bytes())?;
        }
    }
    if !is_quiet {
        println!("Dropped refs/stash@{{{at}}} ({id})");
    }
    Ok(())
}

struct Saved {
    id: ObjectId,
    message: String,
    /// The files that are not known to Git.
    untracked: Vec<BString>,
}

/// Keeps all changes in a commit. There is none if nothing changed.
fn save(
    git: &Git,
    message: &str,
    untracked: Untracked,
    with_ignored: bool,
    patterns: &[BString],
    only_staged: bool,
) -> Result<Option<Saved>> {
    let head = git.head()?;
    let Some(base) = head.id() else {
        return error("You do not have the initial commit yet");
    };
    let mut index = Index::read(git)?;
    let base_tree = git.tree_of(base)?;
    git.refuse_stash(&index)?;
    let state = State::read(git, untracked, with_ignored, patterns)?;
    let mut others = state.untracked.clone();
    others.extend(state.ignored.iter().cloned());
    let has_changes = !state.staged.is_empty() || !state.unstaged.is_empty() && !only_staged;
    if !has_changes && others.is_empty() {
        return Ok(None);
    }
    let branch = match &head {
        Head::Branch(name, _) => name.clone(),
        Head::Detached(_) => "(no branch)".into(),
    };
    let commit = git.read_commit(base)?;
    let place = format!(
        "{branch}: {} {}",
        git.short(base),
        title_and_body(commit.message.as_bstr()).0
    );
    let author = git.person("AUTHOR").or_else(|_| {
        // Nobody has to be known to put something aside.
        let (time, zone) = crate::moves::now();
        Ok::<_, Stop>(crate::pretty::Person {
            name: "git stash".into(),
            email: "git@stash".into(),
            time,
            zone,
        })
    })?;
    let index_tree = index.write_tree(git)?;
    let index_commit = git.make_commit(
        index_tree,
        &[base],
        &author,
        format!("index on {place}\n").as_bytes(),
    )?;
    let mut parents = vec![base, index_commit];
    let mut files = Vec::new();
    if !others.is_empty() {
        let mut only = Index::of_tree(git, None)?;
        for path in &others {
            let name = BString::from(path.trim_end_with(|end| end == '/'));
            if git.path_of(name.as_bstr())?.join(".git").exists() {
                continue;
            }
            only.set(name.as_bstr(), git.add_file(name.as_bstr(), None)?);
            files.push(name);
        }
        let tree = only.write_tree(git)?;
        let text = format!("untracked files on {place}\n");
        parents.push(git.make_commit(tree, &[], &author, text.as_bytes())?);
    }
    if !only_staged {
        git.add_known(&mut index, patterns)?;
    }
    if !patterns.is_empty() {
        // Files that are not named stay as they are, so they are not part of it.
        let mut filter = Filter::new(git, patterns)?;
        let mut only = Index::of_tree(git, Some(base_tree))?;
        only.files
            .retain(|path, _| !filter.includes(path.as_bstr()));
        for (path, entries) in &index.files {
            if filter.includes(path.as_bstr()) {
                only.files.insert(path.clone(), entries.clone());
            }
        }
        index.files = only.files;
    }
    let tree = index.write_tree(git)?;
    let message = match message {
        "" => format!("WIP on {place}"),
        text => format!("On {branch}: {text}"),
    };
    let id = git.make_commit(tree, &parents, &author, message.as_bytes())?;
    Ok(Some(Saved {
        id,
        message,
        untracked: files,
    }))
}

/// Keeps all changes in a commit for later, and takes them away. The list of stashes stays as it is.
pub fn put_aside(git: &Git) -> Result<Option<ObjectId>> {
    let Some(saved) = save(git, "autostash", Untracked::No, false, &[], false)? else {
        return Ok(None);
    };
    let mut index = Index::read(git)?;
    let base = git.info(saved.id)?.parents[0];
    git.reset_to_tree(&mut index, Some(git.tree_of(base)?))?;
    index.write(git)?;
    Ok(Some(saved.id))
}

pub fn bring_back(git: &Git, id: ObjectId) -> Result {
    apply(git, id, false, true)
}

impl Git {
    fn refuse_stash(&self, index: &Index) -> Result {
        let mut unmerged = index.unmerged().peekable();
        if unmerged.peek().is_none() {
            return Ok(());
        }
        for path in unmerged {
            println!("{path}: needs merge");
        }
        error("could not write index")
    }
}

fn push(words: &[String], is_save: bool) -> Result {
    let words = PUSH.read(words)?;
    let git = Git::with_files()?;
    if words.has("patch") {
        return fatal("choosing parts of changes is not supported");
    }
    let (message, operands) = match is_save {
        true => (words.operands.join(" "), Vec::new()),
        false => (
            words.value("message").unwrap_or_default().to_owned(),
            words.operands.clone(),
        ),
    };
    let patterns = git.patterns(&operands)?;
    let index = Index::read(&git)?;
    for word in &operands {
        let mut one = Filter::new(&git, &git.patterns(std::slice::from_ref(word))?)?;
        let is_known = index.files.keys().any(|path| one.includes(path.as_bstr()));
        if !is_known && !words.has("include-untracked") && !words.has("all") {
            eprintln!("error: pathspec '{word}' did not match any file(s) known to git");
            eprintln!("Did you forget to 'git add'?");
            return Err(Stop::Status(1));
        }
    }
    let untracked = match words.has("include-untracked") || words.has("all") {
        true => Untracked::All,
        false => Untracked::No,
    };
    let only_staged = words.has("staged");
    let saved = save(
        &git,
        &message,
        untracked,
        words.has("all"),
        &patterns,
        only_staged,
    )?;
    let Some(saved) = saved else {
        if !words.has("quiet") {
            println!("No local changes to save");
        }
        return Ok(());
    };
    git.move_to("refs/stash", saved.id, &saved.message)?;
    if !words.has("quiet") {
        println!("Saved working directory and index state {}", saved.message);
    }
    let base = git.info(saved.id)?.parents;
    let base_tree = git.tree_of(base[0])?;
    let mut index = index;
    if only_staged {
        // The changes that were in the index go away from the files, too.
        let obstacles =
            git.go_to_tree(&mut index, Some(git.tree_of(saved.id)?), Some(base_tree))?;
        if !obstacles.is_empty() {
            obstacles.report("checkout");
            return error("Cannot remove worktree changes");
        }
        return index.write(&git);
    }
    for path in &saved.untracked {
        git.remove_file(path.as_bstr())?;
    }
    let target = match words.has("keep-index") {
        true => git.tree_of(base[1])?,
        false => base_tree,
    };
    if patterns.is_empty() {
        git.reset_to_tree(&mut index, Some(target))?;
    } else {
        let how = crate::add::Place {
            in_index: true,
            in_files: true,
            ..Default::default()
        };
        let mut names = operands;
        // Files that are only new were already dealt with.
        let mut wanted = git.files_of(Some(target))?;
        wanted.extend(
            index
                .files
                .iter()
                .map(|(path, all)| (path.clone(), (all[0].mode, all[0].id))),
        );
        let mut kept = Vec::new();
        for name in names.drain(..) {
            let mut one = Filter::new(&git, &git.patterns(std::slice::from_ref(&name))?)?;
            if wanted.keys().any(|path| one.includes(path.as_bstr())) {
                kept.push(name);
            }
        }
        if !kept.is_empty() {
            crate::add::restore_paths(&git, &mut index, Some(Some(target)), &kept, &how)?;
        }
    }
    index.write(&git)
}

/// Brings the changes of an entry back.
fn apply(git: &Git, id: ObjectId, with_index: bool, is_quiet: bool) -> Result {
    let parents = git.info(id)?.parents;
    let mut index = Index::read(git)?;
    git.refuse_stash(&index)?;
    let ours = index.write_tree(git)?;
    let (base, theirs) = (git.tree_of(parents[0])?, git.tree_of(id)?);
    let labels = Labels {
        base: "Stash base".into(),
        ours: "Updated upstream".into(),
        theirs: "Stashed changes".into(),
    };
    let mut staged = None;
    if with_index {
        let tree = git.tree_of(parents[1])?;
        if tree != base {
            let merged =
                git.merge_trees(Some(base), Some(ours), Some(tree), &labels, Favor::None, 7)?;
            if !merged.conflicts.is_empty() {
                return error("conflicts in index. Try without --index.");
            }
            staged = Some(merged.tree(git)?);
        }
    }
    if let Some(other) = parents.get(2) {
        let mut is_wrong = false;
        for (path, (mode, blob)) in git.files_of(Some(git.tree_of(*other)?))? {
            if git.is_there(path.as_bstr()) {
                eprintln!("{path} already exists, no checkout");
                is_wrong = true;
                continue;
            }
            git.write_file(path.as_bstr(), mode, blob)?;
        }
        if is_wrong {
            return error("could not restore untracked files from stash");
        }
    }
    let mut merged = git.merge_trees(
        Some(base),
        Some(ours),
        Some(theirs),
        &labels,
        Favor::None,
        7,
    )?;
    let mut out = Vec::new();
    merged.report(&mut out)?;
    let before = index.files.clone();
    if !git.take_merged(&mut index, Some(ours), &merged, "merge")? {
        return Err(Stop::Status(1));
    }
    if !is_quiet {
        std::io::stdout().write_all(&out)?;
    }
    if merged.conflicts.is_empty() {
        // Changes stay out of the index, except for new files.
        let mut plain = match staged {
            Some(tree) => Index::of_tree(git, Some(tree))?.files,
            None => before.clone(),
        };
        for (path, entries) in &index.files {
            if !plain.contains_key(path) && staged.is_none() {
                plain.insert(path.clone(), entries.clone());
            } else if let Some(known) = plain.get_mut(path)
                && known[0].id == entries[0].id
                && known[0].mode == entries[0].mode
            {
                known.clone_from(entries);
            }
        }
        index.files = plain;
        index.write(git)?;
    } else if with_index {
        eprintln!("Index was not unstashed.");
    }
    if !is_quiet {
        crate::status::run(&[])?;
    }
    if merged.conflicts.is_empty() {
        Ok(())
    } else {
        Err(Stop::Status(1))
    }
}

fn show(words: &[String]) -> Result {
    let words = SHOW.read(words)?;
    let git = Git::open()?;
    let (_, id) = find(&git, words.operands.first())?;
    let mut shape = Shape::read(&git, &words)?;
    if !shape.is_chosen(&words) {
        shape.stat = git.flag("stash.showStat", true);
        shape.patch = git.flag("stash.showPatch", false);
    }
    let parents = git.info(id)?.parents;
    let mut all = Filter::new(&git, &[])?;
    let mut out = Vec::new();
    let mut pairs = Vec::new();
    use crate::changes::Source;
    if !words.has("only-untracked") {
        let old = Source::Tree(Some(git.tree_of(parents[0])?));
        pairs = git.compare(old, Source::Tree(Some(git.tree_of(id)?)), &mut all)?;
        if let Some(renames) = &shape.renames {
            pairs = git.find_renames(pairs, old, renames)?;
        }
    }
    if let Some(other) = parents.get(2)
        && (words.has("include-untracked") || words.has("only-untracked"))
    {
        let new = Source::Tree(Some(git.tree_of(*other)?));
        pairs.extend(git.compare(Source::Tree(None), new, &mut all)?);
        pairs.sort_by(|one, other| one.path().cmp(other.path()));
    }
    git.show(&pairs, &shape, 0, &mut out)?;
    std::io::stdout().write_all(&out)?;
    Ok(())
}
