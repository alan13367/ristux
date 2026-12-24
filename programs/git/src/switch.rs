//! Going from one branch to another, and the lists of branches and tags.

use std::{cmp::Ordering, io::Write};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
    objs::Kind,
};

use crate::{
    add::{Place, restore_paths},
    changes::Source,
    index::Index,
    merge::{Favor, Labels},
    options::wants_color,
    pretty::Dates,
    repository::{Git, Head},
    revisions::title_and_body,
    status::follows_text,
    stop::{Result, Stop, error, fatal},
    words::{ABOUT_COMMITS, Known, Style, Words, join_optional},
};

const CHECKOUT: Known = Known {
    usage: "git checkout [<options>] <branch>
   or: git checkout [<options>] [<branch>] -- <file>...",
    options: "b= B= l /guess /overlay q/quiet /recurse-submodules? /progress m/merge /conflict= \
              d/detach t/track? f/force /orphan= /overwrite-ignore /ignore-other-worktrees \
              2/ours 3/theirs p/patch /ignore-skip-worktree-bits /pathspec-from-file= \
              /pathspec-file-nul",
    style: Style::Usual,
};

const SWITCH: Known = Known {
    usage: "git switch [<options>] [<branch>]",
    options: "c/create= C/force-create= /guess /discard-changes q/quiet /recurse-submodules? \
              /progress m/merge /conflict= d/detach t/track? f/force /orphan= \
              /overwrite-ignore /ignore-other-worktrees",
    style: Style::Usual,
};

/// Where to go, and what to do on the way.
#[derive(Default)]
struct Trip<'a> {
    /// The word that names the place.
    word: &'a str,
    /// A branch to make, and whether it may be there already.
    new: Option<(&'a str, bool)>,
    is_detached: bool,
    is_forced: bool,
    merges: bool,
    is_quiet: bool,
    /// Whether the new branch follows the place that it starts from.
    tracks: Option<bool>,
    guesses: bool,
}

pub fn checkout(words: &[String]) -> Result {
    let words = CHECKOUT.read(words)?;
    let git = Git::with_files()?;
    if words.has("patch") {
        return fatal("choosing parts of changes is not supported");
    }
    if let Some(name) = words.value("orphan") {
        return orphan(
            &git,
            name,
            words.operands.first().map(String::as_str),
            false,
            &words,
        );
    }
    let new = words.value("b").map(|name| (name, false));
    let new = new.or_else(|| words.value("B").map(|name| (name, true)));
    let operands = &words.operands[..];
    let has_dashes = words.before_dashes.is_some();
    // The first word is a commit, or else all are files.
    let (place, paths) = match (operands, words.before_dashes) {
        (_, Some(0)) | ([], _) => (None, operands),
        ([first, rest @ ..], Some(1)) => {
            if !rest.is_empty() && git.find(first).is_none() {
                return fatal(format!("invalid reference: {first}"));
            }
            (Some(first.as_str()), rest)
        }
        ([first, rest @ ..], _) => {
            let is_file = std::fs::symlink_metadata(first).is_ok();
            let is_commit = git.find(first).is_some();
            if new.is_some() {
                (Some(first.as_str()), rest)
            } else if is_commit && is_file && rest.is_empty() && !has_dashes && first != "-" {
                return fatal(format!(
                    "ambiguous argument '{first}': both revision and filename\n\
                     Use '--' to separate paths from revisions, like this:\n\
                     'git <command> [<revision>...] -- [<file>...]'"
                ));
            } else if is_commit || rest.is_empty() && !is_file && guess(&git, first)?.is_some() {
                (Some(first.as_str()), rest)
            } else {
                (None, operands)
            }
        }
    };
    if !paths.is_empty() || words.has("pathspec-from-file") {
        if let Some((name, _)) = new {
            return fatal(format!(
                "'{}' is not a commit and a branch '{name}' cannot be created from it",
                paths[0]
            ));
        }
        return checkout_paths(&git, &words, place, paths);
    }
    if place.is_none() && new.is_none() && has_dashes && !operands.is_empty() {
        return checkout_paths(&git, &words, None, operands);
    }
    let trip = Trip {
        word: place.unwrap_or("HEAD"),
        new,
        is_detached: words.has("detach"),
        is_forced: words.has("force"),
        merges: words.has("merge"),
        is_quiet: words.has("quiet"),
        tracks: words.state("track"),
        guesses: words.state("guess") != Some(false),
    };
    if place.is_none() && new.is_none() && !trip.is_detached {
        return stay(&git, &trip);
    }
    go(&git, &trip, false)
}

/// Goes nowhere, and only says what was changed.
fn stay(git: &Git, trip: &Trip<'_>) -> Result {
    let mut index = Index::read(git)?;
    let head = git.head()?;
    if trip.is_forced {
        let tree = head.id().map(|id| git.tree_of(id)).transpose()?;
        git.reset_to_tree(&mut index, tree)?;
        index.write(git)?;
        git.forget_progress();
    } else if !trip.is_quiet {
        report_changes(git, head.id().map(|id| git.tree_of(id)).transpose()?)?;
    }
    if !trip.is_quiet && head.id().is_some() {
        print!("{}", follows_text(git, &head)?);
    }
    Ok(())
}

fn checkout_paths(git: &Git, words: &Words, place: Option<&str>, paths: &[String]) -> Result {
    let mut index = Index::read(git)?;
    let tree = match place {
        Some(word) => match git.find(word) {
            Some(id) => Some(git.tree_of(id)?),
            None => {
                return error(format!(
                    "pathspec '{word}' did not match any file(s) known to git"
                ));
            }
        },
        None => None,
    };
    let mut names = paths.to_vec();
    if let Some(name) = words.value("pathspec-from-file") {
        let text = std::fs::read_to_string(name)?;
        names.extend(text.lines().map(str::to_owned));
    }
    let side = match (words.has("ours"), words.has("theirs")) {
        (true, _) => Some(2),
        (_, true) => Some(3),
        _ => None,
    };
    let how = Place {
        in_index: tree.is_some(),
        in_files: true,
        keeps_others: words.state("overlay") != Some(false),
        side,
        skips_unmerged: words.has("force"),
        merges: words.has("merge") || words.has("conflict"),
    };
    let count = restore_paths(git, &mut index, tree.map(Some), &names, &how)?;
    index.write(git)?;
    if !words.has("quiet") && words.before_dashes.is_none() {
        let end = if count == 1 { "" } else { "s" };
        match tree {
            Some(tree) => eprintln!("Updated {count} path{end} from {}", git.short(tree)),
            None if how.merges => eprintln!("Recreated {count} merge conflict{end}"),
            None => eprintln!("Updated {count} path{end} from the index"),
        }
    }
    Ok(())
}

pub fn switch(words: &[String]) -> Result {
    let words = SWITCH.read(words)?;
    let git = Git::with_files()?;
    if let Some(name) = words.value("orphan") {
        return orphan(
            &git,
            name,
            words.operands.first().map(String::as_str),
            true,
            &words,
        );
    }
    let new = words.value("create").map(|name| (name, false));
    let new = new.or_else(|| words.value("force-create").map(|name| (name, true)));
    let [first, more @ ..] = &words.operands[..] else {
        if new.is_none() && !words.has("detach") {
            return fatal("missing branch or commit argument");
        }
        let trip = Trip {
            word: "HEAD",
            new,
            is_detached: words.has("detach"),
            is_quiet: words.has("quiet"),
            ..Trip::default()
        };
        return go(&git, &trip, true);
    };
    if !more.is_empty() {
        return fatal("only one reference expected");
    }
    let trip = Trip {
        word: first,
        new,
        is_detached: words.has("detach"),
        is_forced: words.has("force") || words.has("discard-changes"),
        merges: words.has("merge"),
        is_quiet: words.has("quiet"),
        tracks: words.state("track"),
        guesses: words.state("guess") != Some(false),
    };
    go(&git, &trip, true)
}

/// Begins a branch without any commit.
fn orphan(git: &Git, name: &str, start: Option<&str>, empties: bool, words: &Words) -> Result {
    check_branch(git, name, false)?;
    let mut index = Index::read(git)?;
    let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
    if empties || start.is_some() {
        let tree = start
            .map(|word| git.tree_of(git.object(word)?))
            .transpose()?;
        let obstacles = git.go_to_tree(&mut index, head, tree)?;
        if !obstacles.is_empty() {
            obstacles.report("checkout");
            return Err(Stop::Status(1));
        }
        index.write(git)?;
    }
    git.attach(name, "")?;
    if !words.has("quiet") {
        eprintln!("Switched to a new branch '{name}'");
    }
    Ok(())
}

/// The branch of a remote repository that a name could mean, as in `origin/feature`.
fn guess(git: &Git, name: &str) -> Result<Option<String>> {
    let mut found = Vec::new();
    for remote in git.remote_names() {
        let short = format!("{remote}/{name}");
        if git.reference(&format!("refs/remotes/{short}")).is_some() {
            found.push(short);
        }
    }
    if found.len() > 1 {
        let default = git.setting("checkout.defaultRemote");
        let wanted = default.map(|remote| format!("{remote}/{name}"));
        return Ok(found.into_iter().find(|name| Some(name) == wanted.as_ref()));
    }
    Ok(found.pop())
}

pub fn is_branch_name(name: &str) -> bool {
    !name.starts_with('-')
        && name != "HEAD"
        && gix::refs::FullName::try_from(format!("refs/heads/{name}")).is_ok()
}

fn check_branch(git: &Git, name: &str, may_exist: bool) -> Result {
    if !is_branch_name(name) {
        eprintln!("fatal: '{name}' is not a valid branch name");
        git.hint(
            "refSyntax",
            "See `man git check-ref-format`\n\
             Disable this message with \"git config advice.refSyntax false\"",
        );
        return Err(Stop::Status(128));
    }
    if !may_exist && git.reference(&format!("refs/heads/{name}")).is_some() {
        return fatal(format!("a branch named '{name}' already exists"));
    }
    Ok(())
}

/// Lists the files that differ from the commit that is there now, or will be in a moment.
fn report_changes(git: &Git, tree: Option<ObjectId>) -> Result {
    let mut all = crate::changes::Filter::new(git, &[])?;
    for pair in git.compare(Source::Tree(tree), Source::Files, &mut all)? {
        println!("{}\t{}", pair.letter(), pair.path());
    }
    Ok(())
}

fn go(git: &Git, trip: &Trip<'_>, is_switch: bool) -> Result {
    let head = git.head()?;
    let mut trip = Trip {
        new: trip.new,
        ..*trip
    };
    let guessed;
    // A branch, or only a commit.
    let mut word = trip.word.to_owned();
    if word == "-" {
        word = match previous(git, 1)? {
            Some(name) => name,
            None => return fatal("invalid reference: @{-1}"),
        };
    }
    let branch = git
        .reference(&format!("refs/heads/{word}"))
        .map(|_| word.clone());
    if branch.is_none() && git.find(&word).is_none() && !word.is_empty() {
        guessed = match trip.guesses && trip.new.is_none() && !trip.is_detached {
            true => guess(git, &word)?,
            false => None,
        };
        let is_unborn = matches!(&head, Head::Branch(_, None)) && word == "HEAD";
        if let Some(remote) = guessed {
            trip.new = Some((trip.word, false));
            trip.tracks = Some(true);
            word = remote;
        } else if !is_unborn {
            if let Some((name, _)) = trip.new
                && !is_switch
            {
                return fatal(format!(
                    "'{word}' is not a commit and a branch '{name}' cannot be created from it"
                ));
            }
            return match is_switch {
                true => fatal(format!("invalid reference: {word}")),
                false => error(format!(
                    "pathspec '{word}' did not match any file(s) known to git"
                )),
            };
        }
    }
    if let Some((name, may_exist)) = trip.new {
        check_branch(git, name, may_exist)?;
    }
    let mut index = Index::read(git)?;
    let Some(object) = git.find(&word) else {
        // There is no commit yet, so only the name of the branch changes.
        if let Some((name, _)) = trip.new {
            git.attach(name, "")?;
            if !trip.is_quiet {
                eprintln!("Switched to a new branch '{name}'");
            }
        }
        return Ok(());
    };
    let id = git.peel(object)?;
    if git.kind(id)? != Kind::Commit {
        return fatal(format!("Cannot switch branch to a non-commit '{word}'"));
    }
    if is_switch && branch.is_none() && trip.new.is_none() && !trip.is_detached {
        let is_there = |start: &str| git.reference(&format!("{start}{word}")).is_some();
        let kind = match () {
            () if is_there("refs/tags/") => "tag",
            () if is_there("refs/remotes/") => "remote branch",
            () => "commit",
        };
        eprintln!("fatal: a branch is expected, got {kind} '{word}'");
        git.hint(
            "suggestDetachingHead",
            "If you want to detach HEAD at the commit, try again with the --detach option.",
        );
        return Err(Stop::Status(128));
    }
    if let Some(state) = git.repo.state().filter(|_| is_switch && !trip.is_forced) {
        use gix::state::InProgress;
        let (doing, command) = match state {
            InProgress::Merge => ("merging", "merge"),
            InProgress::Rebase | InProgress::RebaseInteractive => ("rebasing", "rebase"),
            InProgress::CherryPick | InProgress::CherryPickSequence => {
                ("cherry-picking", "cherry-pick")
            }
            InProgress::Revert | InProgress::RevertSequence => ("reverting", "revert"),
            _ => ("", ""),
        };
        if !doing.is_empty() {
            return fatal(format!(
                "cannot switch branch while {doing}\n\
                 Consider \"git {command} --quit\" or \"git worktree add\"."
            ));
        }
    }
    let target = branch
        .clone()
        .filter(|_| !trip.is_detached && trip.new.is_none());
    if let Some(name) = &target
        && let Some(place) = used_elsewhere(git, name)?
    {
        return fatal(format!("'{name}' is already used by worktree at '{place}'"));
    }
    let old_tree = head.id().map(|id| git.tree_of(id)).transpose()?;
    let new_tree = git.tree_of(id)?;
    let unmerged: Vec<BString> = index.unmerged().cloned().collect();
    if trip.is_forced {
        git.reset_to_tree(&mut index, Some(new_tree))?;
        git.forget_progress();
    } else {
        if !unmerged.is_empty() {
            for path in unmerged {
                println!("{path}: needs merge");
            }
            return error("you need to resolve your current index first");
        }
        let is_same = head.id() == Some(id);
        let obstacles = match is_same {
            true => Default::default(),
            false => git.go_to_tree(&mut index, old_tree, Some(new_tree))?,
        };
        if !obstacles.is_empty() {
            let can_merge = trip.merges && obstacles.untracked.is_empty();
            if !can_merge {
                obstacles.report("checkout");
                return Err(Stop::Status(1));
            }
            carry(git, &mut index, (old_tree, new_tree), &word)?;
        }
    }
    index.write(git)?;
    let from = match &head {
        Head::Branch(name, _) => name.clone(),
        Head::Detached(id) => id.to_string(),
    };
    if let (Head::Detached(old), false) = (&head, trip.is_quiet) {
        let stays = trip.new.is_none() && target.is_none() && *old == id;
        if !stays && *old != id {
            leave(git, *old, id)?;
        }
    }
    if let Some((name, may_exist)) = trip.new {
        let full = format!("refs/heads/{name}");
        let existed = git.reference(&full).is_some();
        let from_word = if trip.word == "HEAD" || trip.word.is_empty() {
            "HEAD"
        } else {
            &word
        };
        let what = if existed { "Reset to" } else { "Created from" };
        git.move_to(&full, id, &format!("branch: {what} {from_word}"))?;
        git.attach(name, &format!("checkout: moving from {from} to {name}"))?;
        track(git, name, &word, trip.tracks, trip.is_quiet)?;
        if !trip.is_quiet {
            report_changes(git, Some(new_tree))?;
            match may_exist && existed {
                true if from == name => eprintln!("Reset branch '{name}'"),
                true => eprintln!("Switched to and reset branch '{name}'"),
                false => eprintln!("Switched to a new branch '{name}'"),
            }
        }
    } else if let Some(name) = &target {
        let is_same = matches!(&head, Head::Branch(old, _) if old == name);
        if !is_same {
            git.attach(name, &format!("checkout: moving from {from} to {name}"))?;
        }
        if !trip.is_quiet {
            report_changes(git, Some(new_tree))?;
            match is_same {
                true => eprintln!("Already on '{name}'"),
                false => eprintln!("Switched to branch '{name}'"),
            }
            print!("{}", follows_text(git, &git.head()?)?);
        }
    } else {
        let to = if trip.word == "HEAD" && trip.is_detached {
            "HEAD"
        } else {
            &word
        };
        git.detach(id, &format!("checkout: moving from {from} to {to}"))?;
        if !trip.is_quiet {
            report_changes(git, Some(new_tree))?;
            if matches!(head, Head::Branch(..)) && !trip.is_detached {
                advise_detached(git, &word);
            }
            let commit = git.read_commit(id)?;
            let (title, _) = title_and_body(commit.message.as_bstr());
            eprintln!("HEAD is now at {} {title}", git.short(id));
        }
    }
    let old = head.id().unwrap_or(git.repo.object_hash().null());
    if !git.hook(
        "post-checkout",
        &[&old.to_string(), &id.to_string(), "1"],
        None,
    )? {
        return Err(Stop::Status(1));
    }
    Ok(())
}

/// Takes changes along to another commit, and leaves conflicts where they do not fit.
fn carry(
    git: &Git,
    index: &mut Index,
    (old, new): (Option<ObjectId>, ObjectId),
    word: &str,
) -> Result {
    let mut files = Index::read(git)?;
    git.add_known(&mut files, &[])?;
    let mine = files.write_tree(git)?;
    let labels = Labels {
        base: "HEAD".into(),
        ours: word.into(),
        theirs: "local".into(),
    };
    let mut merged = git.merge_trees(old, Some(new), Some(mine), &labels, Favor::None, 7)?;
    git.reset_to_tree(index, old)?;
    let mut out = Vec::new();
    merged.report(&mut out)?;
    git.take_merged(index, old, &merged, "checkout")?;
    // The changes stay out of the index.
    let conflicts: Vec<_> = merged.conflicts.keys().cloned().collect();
    let mut plain = Index::of_tree(git, Some(new))?;
    for path in conflicts {
        if let Some(entries) = index.files.get(&path) {
            plain.files.insert(path, entries.clone());
        }
    }
    index.files = plain.files;
    git.refresh(index)?;
    std::io::stdout().write_all(&out)?;
    Ok(())
}

/// Says what is left behind when nothing leads to the old commit any more.
fn leave(git: &Git, old: ObjectId, new: ObjectId) -> Result {
    let mut all = crate::changes::Filter::new(git, &[])?;
    let mut walk = crate::revisions::Walk::new(git, &mut all)?;
    let mut others = vec![new];
    for (_, id) in git.references("refs/")? {
        let id = git.peel(id).unwrap_or(id);
        if git.kind(id)? == Kind::Commit {
            others.push(id);
        }
    }
    walk.start(&[old], &others)?;
    let mut lost = Vec::new();
    while let Some(reached) = walk.next()? {
        lost.push(reached.id);
    }
    let title = |id: ObjectId| -> Result<String> {
        let commit = git.read_commit(id)?;
        let (title, _) = title_and_body(commit.message.as_bstr());
        Ok(format!("{} {title}", git.short(id)))
    };
    if lost.is_empty() {
        eprintln!("Previous HEAD position was {}", title(old)?);
        return Ok(());
    }
    let count = lost.len();
    let (end, them) = if count == 1 {
        ("", "it")
    } else {
        ("s", "them")
    };
    eprintln!(
        "Warning: you are leaving {count} commit{end} behind, not connected to\n\
         any of your branches:\n"
    );
    for id in lost.iter().take(4) {
        eprintln!("  {}", title(*id)?);
    }
    if count > 4 {
        eprintln!(" ... and {} more.", count - 4);
    }
    eprintln!();
    if git.flag("advice.detachedHead", true) {
        eprintln!(
            "If you want to keep {them} by creating a new branch, this may be a good time\n\
             to do so with:\n\n git branch <new-branch-name> {}\n",
            git.short(old)
        );
    }
    Ok(())
}

pub fn advise_detached(git: &Git, word: &str) {
    if !git.flag("advice.detachedHead", true) {
        return;
    }
    eprintln!(
        "Note: switching to '{word}'.\n\n\
         You are in 'detached HEAD' state. You can look around, make experimental\n\
         changes and commit them, and you can discard any commits you make in this\n\
         state without impacting any branches by switching back to a branch.\n\n\
         If you want to create a new branch to retain commits you create, you may\n\
         do so (now or later) by using -c with the switch command. Example:\n\n  \
         git switch -c <new-branch-name>\n\n\
         Or undo this operation with:\n\n  \
         git switch -\n\n\
         Turn off this advice by setting config variable advice.detachedHead to false\n"
    );
}

/// The name of the place where `HEAD` was before.
pub fn previous(git: &Git, back: usize) -> Result<Option<String>> {
    let mut left = back;
    for (_, entry) in git.entries_of("HEAD")? {
        let message = entry.message.to_str_lossy().into_owned();
        let Some(moving) = message.strip_prefix("checkout: moving from ") else {
            continue;
        };
        left -= 1;
        if left == 0 {
            return Ok(moving.split(" to ").next().map(str::to_owned));
        }
    }
    Ok(None)
}

/// Where another working tree has this branch.
fn used_elsewhere(git: &Git, name: &str) -> Result<Option<String>> {
    let wanted = format!("ref: refs/heads/{name}");
    let own = git.repo.git_dir().canonicalize()?;
    let common = git.repo.common_dir().canonicalize()?;
    let is_used = |place: &std::path::Path| {
        let text = std::fs::read_to_string(place.join("HEAD")).unwrap_or_default();
        text.trim_end() == wanted
    };
    if own != common && is_used(&common) {
        let top = common.parent().unwrap_or(&common);
        return Ok(Some(top.display().to_string()));
    }
    let Ok(places) = std::fs::read_dir(common.join("worktrees")) else {
        return Ok(None);
    };
    for place in places {
        let place = place?.path();
        if place.canonicalize()? != own && is_used(&place) {
            let text = std::fs::read_to_string(place.join("gitdir")).unwrap_or_default();
            return Ok(Some(text.trim_end().trim_end_matches("/.git").to_owned()));
        }
    }
    Ok(None)
}

/// Lets a branch follow the one that it started from, if that is asked for or usual.
fn track(git: &Git, name: &str, start: &str, asked: Option<bool>, is_quiet: bool) -> Result {
    let is_remote = git.reference(&format!("refs/remotes/{start}")).is_some();
    let is_local = git.reference(&format!("refs/heads/{start}")).is_some();
    let setting = git.setting("branch.autoSetupMerge");
    let wants = asked.unwrap_or(match setting.as_deref() {
        Some("false") => false,
        Some("always") => is_remote || is_local,
        _ => is_remote,
    });
    if !wants {
        return Ok(());
    }
    let start = match start {
        "HEAD" => match git.head()? {
            Head::Branch(name, _) => name,
            Head::Detached(_) => String::new(),
        },
        start => start.to_owned(),
    };
    set_upstream(git, name, &start, is_quiet)
}

pub fn set_upstream(git: &Git, name: &str, start: &str, is_quiet: bool) -> Result {
    let start = start.strip_prefix("refs/remotes/").unwrap_or(start);
    let (remote, merge) = if git.reference(&format!("refs/remotes/{start}")).is_some() {
        let remotes = git.remote_names();
        let found = remotes
            .iter()
            .filter_map(|remote| {
                let rest = start.strip_prefix(&format!("{remote}/"))?;
                Some((remote.to_string(), format!("refs/heads/{rest}")))
            })
            .next();
        match found {
            Some(found) => found,
            None => {
                return fatal(format!(
                    "cannot set up tracking information; starting point '{start}' is not a branch"
                ));
            }
        }
    } else if git.reference(&format!("refs/heads/{start}")).is_some() {
        (".".into(), format!("refs/heads/{start}"))
    } else {
        eprintln!("fatal: the requested upstream branch '{start}' does not exist");
        git.hint(
            "setUpstreamFailure",
            "\nIf you are planning on basing your work on an upstream\n\
             branch that already exists at the remote, you may need to\n\
             run \"git fetch\" to retrieve it.\n\n\
             If you are planning to push out a new local branch that\n\
             will track its remote counterpart, you may want to use\n\
             \"git push -u\" to set the upstream config as you push.\n\
             Disable this message with \"git config advice.setUpstreamFailure false\"",
        );
        return Err(Stop::Status(128));
    };
    git.set_config(&format!("branch.{name}.remote"), &remote)?;
    git.set_config(&format!("branch.{name}.merge"), &merge)?;
    if !is_quiet {
        println!("branch '{name}' set up to track '{start}'.");
    }
    Ok(())
}

const BRANCH: Known = Known {
    usage: "git branch [<options>] [-r | -a] [--merged] [--no-merged]
   or: git branch [<options>] [-f] [--recurse-submodules] <branch-name> [<start-point>]
   or: git branch [<options>] [-l] [<pattern>...]
   or: git branch [<options>] [-r] (-d | -D) <branch-name>...
   or: git branch [<options>] (-m | -M) [<old-branch>] <new-branch>
   or: git branch [<options>] (-c | -C) [<old-branch>] <new-branch>
   or: git branch [<options>] [-r | -a] [--points-at]
   or: git branch [<options>] [-r | -a] [--format]",
    options: "v/verbose q/quiet t/track? u/set-upstream-to= /unset-upstream /color? r/remotes \
              /!contains? /!no-contains? /abbrev? a/all d/delete D m/move M c/copy C l/list \
              /show-current /create-reflog /edit-description f/force /!merged? /!no-merged? \
              /column? /sort= /points-at= i/ignore-case /recurse-submodules /format=",
    style: Style::Usual,
};

/// A branch or a tag in a list.
struct Listed {
    name: String,
    short: String,
    id: ObjectId,
}

pub fn branch(words: &[String]) -> Result {
    let words = BRANCH.read(&join_optional(words, &ABOUT_COMMITS))?;
    let git = Git::open()?;
    let head = git.head()?;
    let current = match &head {
        Head::Branch(name, _) => Some(name.clone()),
        Head::Detached(_) => None,
    };
    let operands = &words.operands[..];
    if words.has("show-current") {
        if let Some(name) = current {
            println!("{name}");
        }
        return Ok(());
    }
    if words.has("delete") || words.has("D") {
        return delete_branches(&git, &words, &head);
    }
    let is_move = words.has("move") || words.has("M");
    if is_move || words.has("copy") || words.has("C") {
        let (old, new) = match operands {
            [new] => match &current {
                Some(old) => (old.clone(), new),
                None => return fatal("cannot rename the current branch while not on any"),
            },
            [old, new] => (old.clone(), new),
            _ => {
                return fatal(match is_move {
                    true => "too many arguments for a rename operation",
                    false => "too many arguments for a copy operation",
                });
            }
        };
        let is_forced = words.has("M") || words.has("C") || words.has("force");
        return move_branch(&git, &old, new, is_move, is_forced, current.as_deref());
    }
    if let Some(start) = words.value("set-upstream-to") {
        let name = match operands.first().or(current.as_ref()) {
            Some(name) => name,
            None => {
                return fatal(format!(
                    "could not set upstream of HEAD to {start} when it does not point to any \
                     branch"
                ));
            }
        };
        if git.reference(&format!("refs/heads/{name}")).is_none() {
            return fatal(format!("branch '{name}' does not exist"));
        }
        return set_upstream(&git, name, start, words.has("quiet"));
    }
    if words.has("unset-upstream") {
        let Some(name) = operands.first().or(current.as_ref()) else {
            return fatal("could not unset upstream of HEAD when it does not point to any branch");
        };
        if git.upstream(name).is_none() {
            return fatal(format!("branch '{name}' has no upstream information"));
        }
        git.unset_config(&format!("branch.{name}.remote"))?;
        return git.unset_config(&format!("branch.{name}.merge"));
    }
    let filters = [
        "contains",
        "no-contains",
        "merged",
        "no-merged",
        "points-at",
        "sort",
        "format",
    ];
    let is_list = operands.is_empty()
        || words.has("list")
        || filters
            .iter()
            .any(|name| words.has(name) || words.value(name).is_some())
        || words.has("all")
        || words.has("remotes")
        || words.has("verbose");
    if is_list {
        return list_branches(&git, &words, &head);
    }
    let (name, start) = match operands {
        [name] => (name, "HEAD"),
        [name, start] => (name, start.as_str()),
        _ => return Err(BRANCH.wrong("")),
    };
    check_branch(&git, name, words.has("force"))?;
    if words.has("force") && current.as_ref() == Some(name) && git.repo.workdir().is_some() {
        let top = git
            .repo
            .workdir()
            .map(|top| top.canonicalize())
            .transpose()?;
        let top = top.unwrap_or_default();
        return fatal(format!(
            "cannot force update the branch '{name}' used by worktree at '{}'",
            top.display()
        ));
    }
    let Some(id) = git.find(start) else {
        return fatal(match (&head, start) {
            (Head::Branch(name, None), "HEAD") => format!("not a valid object name: '{name}'"),
            _ => format!("not a valid object name: '{start}'"),
        });
    };
    let id = git.peel(id)?;
    let full = format!("refs/heads/{name}");
    let what = if git.reference(&full).is_some() {
        "Reset to"
    } else {
        "Created from"
    };
    let from = match (start, &current) {
        ("HEAD", Some(name)) => name.as_str(),
        _ => start,
    };
    git.move_to(&full, id, &format!("branch: {what} {from}"))?;
    track(&git, name, start, words.state("track"), words.has("quiet"))
}

fn delete_branches(git: &Git, words: &Words, head: &Head) -> Result {
    if words.operands.is_empty() {
        return fatal("branch name required");
    }
    let is_forced = words.has("D") || words.has("force");
    let start = if words.has("remotes") {
        "refs/remotes/"
    } else {
        "refs/heads/"
    };
    let mut is_wrong = false;
    for name in &words.operands {
        let found;
        let name = match name.as_str() {
            "-" | "@{-1}" => {
                found = previous(git, 1)?.unwrap_or_default();
                &found
            }
            _ => name,
        };
        let full = format!("{start}{name}");
        if matches!(head, Head::Branch(current, _) if current == name) && start == "refs/heads/" {
            let top = git
                .repo
                .workdir()
                .unwrap_or(git.repo.git_dir())
                .canonicalize()?;
            eprintln!(
                "error: cannot delete branch '{name}' used by worktree at '{}'",
                top.display()
            );
            is_wrong = true;
            continue;
        }
        let Some(id) = git.reference(&full) else {
            match start {
                "refs/heads/" => eprintln!("error: branch '{name}' not found"),
                _ => eprintln!("error: remote-tracking branch '{name}' not found"),
            }
            is_wrong = true;
            continue;
        };
        if let Some(place) = used_elsewhere(git, name)? {
            eprintln!("error: cannot delete branch '{name}' used by worktree at '{place}'");
            is_wrong = true;
            continue;
        }
        if !is_forced && start == "refs/heads/" {
            let upstream = git
                .upstream(name)
                .and_then(|full| git.reference(&full.to_string()));
            let into = upstream.or(head.id());
            let is_merged = match into {
                Some(into) => git.is_ancestor(id, into)?,
                None => false,
            };
            if !is_merged {
                eprintln!("error: the branch '{name}' is not fully merged");
                git.hint(
                    "forceDeleteBranch",
                    &format!(
                        "If you are sure you want to delete it, run 'git branch -D {name}'\n\
                         Disable this message with \"git config advice.forceDeleteBranch \
                         false\""
                    ),
                );
                is_wrong = true;
                continue;
            }
        }
        git.remove_reference(&full)?;
        if start == "refs/heads/" {
            git.remove_section("branch", name)?;
        }
        if !words.has("quiet") {
            let kind = if start == "refs/heads/" {
                ""
            } else {
                "remote-tracking "
            };
            println!("Deleted {kind}branch {name} (was {}).", git.short(id));
        }
    }
    if is_wrong {
        Err(Stop::Status(1))
    } else {
        Ok(())
    }
}

fn move_branch(
    git: &Git,
    old: &str,
    new: &str,
    is_move: bool,
    is_forced: bool,
    current: Option<&str>,
) -> Result {
    let (from, to) = (format!("refs/heads/{old}"), format!("refs/heads/{new}"));
    let id = git.reference(&from);
    if id.is_none() && current != Some(old) {
        return fatal(format!("no branch named '{old}'"));
    }
    check_branch(git, new, is_forced || old == new)?;
    if old == new {
        return Ok(());
    }
    if let Some(id) = id {
        let logs = git.repo.common_dir().join("logs");
        let log = std::fs::read(logs.join(&from)).ok();
        if is_move {
            git.remove_reference(&from)?;
        }
        if git.reference(&to).is_some() {
            git.remove_reference(&to)?;
        }
        if let Some(log) = log {
            let place = logs.join(&to);
            if let Some(above) = place.parent() {
                std::fs::create_dir_all(above)?;
            }
            std::fs::write(place, log)?;
        }
        let verb = if is_move { "renamed" } else { "copied" };
        git.move_to(&to, id, &format!("Branch: {verb} {from} to {to}"))?;
    }
    if is_move && current == Some(old) {
        let message = match id {
            Some(_) => format!("Branch: renamed {from} to {to}"),
            None => String::new(),
        };
        git.attach(new, &message)?;
    }
    for key in ["remote", "merge", "rebase", "description", "pushRemote"] {
        if let Some(value) = git.setting(&format!("branch.{old}.{key}")) {
            git.set_config(&format!("branch.{new}.{key}"), &value)?;
        }
    }
    if is_move {
        git.remove_section("branch", old)?;
    }
    Ok(())
}

/// Leaves out what the options about commits do not want.
fn select(git: &Git, words: &Words, listed: &mut Vec<Listed>) -> Result {
    let commit = |word: Option<&str>| -> Result<ObjectId> {
        let word = word.unwrap_or("HEAD");
        match git.find(word) {
            Some(id) => git.peel(id),
            None => match word.len() {
                40 => Err(Stop::Error(format!("no such commit {word}"), 129)),
                _ => Err(Stop::Error(format!("malformed object name {word}"), 129)),
            },
        }
    };
    for given in &words.options {
        let value = given.value.as_deref();
        let kinds = [
            "contains",
            "no-contains",
            "merged",
            "no-merged",
            "points-at",
        ];
        if !kinds.contains(&given.name) {
            continue;
        }
        let id = commit(value)?;
        let mut kept = Vec::new();
        for one in listed.drain(..) {
            let tip = git.peel(one.id)?;
            let is_wanted = match given.name {
                "contains" => git.is_ancestor(id, tip)?,
                "no-contains" => !git.is_ancestor(id, tip)?,
                "merged" => git.is_ancestor(tip, id)?,
                "no-merged" => !git.is_ancestor(tip, id)?,
                _ => tip == id || one.id == id,
            };
            if is_wanted {
                kept.push(one);
            }
        }
        *listed = kept;
    }
    Ok(())
}

fn matches_any(patterns: &[String], name: &str, ignore_case: bool) -> bool {
    let options = ristux_programs::glob::Options {
        ignore_case,
        ..Default::default()
    };
    let matches = |pattern: &String| {
        ristux_programs::glob::matches(pattern.as_bytes(), name.as_bytes(), options)
    };
    patterns.is_empty() || patterns.iter().any(matches)
}

/// Compares names in which numbers count as such, as in `v1.10` and `v1.9`.
fn by_version(one: &str, other: &str) -> Ordering {
    let (mut one, mut other) = (one, other);
    loop {
        let split = |text: &'_ str| {
            let len = text
                .find(|sign: char| sign.is_ascii_digit())
                .unwrap_or(text.len());
            let end = text[len..].find(|sign: char| !sign.is_ascii_digit());
            (len, end.map_or(text.len(), |end| len + end))
        };
        let ((a, a_end), (b, b_end)) = (split(one), split(other));
        let number = |text: &str| text.parse::<u64>().unwrap_or(0);
        let order = one[..a]
            .cmp(&other[..b])
            .then_with(|| number(&one[a..a_end]).cmp(&number(&other[b..b_end])));
        if order != Ordering::Equal || one.is_empty() || other.is_empty() {
            return order;
        }
        (one, other) = (&one[a_end..], &other[b_end..]);
    }
}

fn sort(git: &Git, words: &Words, setting: &str, listed: &mut [Listed]) -> Result {
    let setting = git.setting(setting);
    let mut keys: Vec<&str> = words.values("sort").collect();
    if keys.is_empty() {
        keys.extend(setting.as_deref());
    }
    listed.sort_by(|one, other| one.name.cmp(&other.name));
    for key in keys {
        let (is_reversed, key) = match key.strip_prefix('-') {
            Some(key) => (true, key),
            None => (false, key),
        };
        let field = |one: &Listed| -> Result<(i64, String)> {
            Ok(match key {
                "refname" => (0, one.name.clone()),
                "version:refname" | "v:refname" => (0, String::new()),
                "objectname" => (0, one.id.to_string()),
                "creatordate" | "committerdate" | "authordate" | "taggerdate" => {
                    let time = crate::references::time_of(git, one.id, key)?;
                    (time, String::new())
                }
                _ => return fatal(format!("unknown field name: {key}")),
            })
        };
        let mut fields = Vec::new();
        for one in listed.iter() {
            fields.push((one.name.clone(), field(one)?));
        }
        let of = |name: &str| {
            fields
                .iter()
                .find(|field| field.0 == name)
                .map(|field| &field.1)
        };
        listed.sort_by(|one, other| {
            let order = match key.ends_with(":refname") {
                true => by_version(&one.name, &other.name),
                false => of(&one.name).cmp(&of(&other.name)),
            };
            if is_reversed { order.reverse() } else { order }
        });
    }
    Ok(())
}

fn list_branches(git: &Git, words: &Words, head: &Head) -> Result {
    let mut listed = Vec::new();
    let shows_local = !words.has("remotes");
    let shows_remote = words.has("remotes") || words.has("all");
    for (name, id) in git.references("refs/")? {
        let short = if let Some(short) = name.strip_prefix("refs/heads/").filter(|_| shows_local) {
            short.to_owned()
        } else if let Some(short) = name.strip_prefix("refs/remotes/").filter(|_| shows_remote) {
            match words.has("all") {
                true => format!("remotes/{short}"),
                false => short.to_owned(),
            }
        } else {
            continue;
        };
        let plain = name.splitn(3, '/').nth(2).unwrap_or_default();
        if matches_any(&words.operands, plain, words.has("ignore-case")) {
            listed.push(Listed { name, short, id });
        }
    }
    select(git, words, &mut listed)?;
    sort(git, words, "branch.sort", &mut listed)?;
    if words.value("sort").is_none() {
        // Those of this repository come first.
        listed.sort_by_key(|one| one.name.starts_with("refs/remotes/"));
    }
    let mut out = Vec::new();
    if let Some(format) = words.value("format") {
        for one in &listed {
            let text = crate::references::fill(git, format, &one.name, one.id)?;
            writeln!(out, "{text}")?;
        }
        std::io::stdout().write_all(&out)?;
        return Ok(());
    }
    let asked = words.state("color").map(|is_on| match is_on {
        true => words.value("color"),
        false => Some("never"),
    });
    let color = wants_color(git, asked, "color.branch")?;
    let mut lines: Vec<(char, String, &str, Option<&Listed>)> = Vec::new();
    if let Head::Detached(id) = head
        && shows_local
        && matches_any(&words.operands, "HEAD", false)
        && !words.has("contains")
    {
        let text = if git.is_rebasing() {
            let branch = std::fs::read_to_string(git.own("rebase-merge/head-name"));
            let branch = branch.unwrap_or_default();
            format!(
                "(no branch, rebasing {})",
                branch.trim_end().trim_start_matches("refs/heads/")
            )
        } else {
            format!("({})", git.detached_at(*id)?)
        };
        lines.push(('*', text, "\x1b[32m", None));
    }
    for one in &listed {
        let current =
            matches!(head, Head::Branch(name, _) if one.name == format!("refs/heads/{name}"));
        let elsewhere = one.name.starts_with("refs/heads/") && !current;
        let sign = match () {
            () if current => '*',
            () if elsewhere && used_elsewhere(git, &one.short)?.is_some() => '+',
            () => ' ',
        };
        let paint = match () {
            () if current => "\x1b[32m",
            () if sign == '+' => "\x1b[36m",
            () if one.name.starts_with("refs/remotes/") => "\x1b[31m",
            () => "",
        };
        lines.push((sign, one.short.clone(), paint, Some(one)));
    }
    let count = words
        .options
        .iter()
        .filter(|given| given.name == "verbose")
        .count();
    let width = lines
        .iter()
        .map(|line| line.1.chars().count())
        .max()
        .unwrap_or(0);
    for (sign, text, paint, one) in lines {
        let painted = match color && !paint.is_empty() {
            true => format!("{paint}{text}\x1b[m"),
            false => text.clone(),
        };
        let leads_to = match one {
            Some(one) => match git.repo.find_reference(one.name.as_str()) {
                Ok(found) => match found.target() {
                    gix::refs::TargetRef::Symbolic(name) => Some(name.shorten().to_string()),
                    gix::refs::TargetRef::Object(_) => None,
                },
                Err(_) => None,
            },
            None => None,
        };
        write!(out, "{sign} {painted}")?;
        if count == 0 {
            if let Some(target) = leads_to {
                write!(out, " -> {target}")?;
            }
            writeln!(out)?;
            continue;
        }
        write!(out, "{}", " ".repeat(width - text.chars().count()))?;
        if let Some(target) = leads_to {
            writeln!(out, " -> {target}")?;
            continue;
        }
        let id = match one {
            Some(one) => Some(one.id),
            None => head.id(),
        };
        let Some(id) = id else {
            writeln!(out)?;
            continue;
        };
        write!(out, " {}", git.short(id))?;
        if let Some(one) = one.filter(|one| one.name.starts_with("refs/heads/")) {
            write!(out, "{}", follows(git, one, count > 1, color)?)?;
        }
        let commit = git.read_commit(git.peel(id)?)?;
        writeln!(out, " {}", title_and_body(commit.message.as_bstr()).0)?;
    }
    std::io::stdout().write_all(&out)?;
    Ok(())
}

/// How far a branch is from the one that it follows, as in ` [origin/main: ahead 1]`.
fn follows(git: &Git, one: &Listed, with_name: bool, color: bool) -> Result<String> {
    let Some(upstream) = git.upstream(&one.short) else {
        return Ok(String::new());
    };
    let mut parts = String::new();
    if with_name {
        let name = upstream.shorten().to_string();
        parts = match color {
            true => format!("\x1b[34m{name}\x1b[m"),
            false => name,
        };
    }
    let Some(there) = git.reference(&upstream.to_string()) else {
        return Ok(match with_name {
            true => format!(" [{parts}: gone]"),
            false => " [gone]".into(),
        });
    };
    let numbers = match git.ahead_and_behind(one.id, there)? {
        (0, 0) => String::new(),
        (ahead, 0) => format!("ahead {ahead}"),
        (0, behind) => format!("behind {behind}"),
        (ahead, behind) => format!("ahead {ahead}, behind {behind}"),
    };
    Ok(match (parts.is_empty(), numbers.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!(" [{numbers}]"),
        (false, true) => format!(" [{parts}]"),
        (false, false) => format!(" [{parts}: {numbers}]"),
    })
}

const TAG: Known = Known {
    usage: "git tag [-a | -s | -u <key-id>] [-f] [-m <msg> | -F <file>] [-e]
              [(--trailer <token>[(=|:)<value>])...]
              <tagname> [<commit> | <object>]
   or: git tag -d <tagname>...
   or: git tag [-n[<num>]] -l [--contains <commit>] [--no-contains <commit>]
              [--points-at <object>] [--column[=<options>] | --no-column]
              [--create-reflog] [--sort=<key>] [--format=<format>]
              [--merged <commit>] [--no-merged <commit>] [<pattern>...]
   or: git tag -v [--format=<format>] <tagname>...",
    options: "l/list n? d/delete v/verify a/annotate m/message= F/file= e/edit s/sign /cleanup= \
              u/local-user= f/force /create-reflog /column? /!contains? /!no-contains? /!merged? \
              /!no-merged? /sort= /points-at= /format= /color? i/ignore-case /trailer=",
    style: Style::Usual,
};

pub fn tag(words: &[String]) -> Result {
    let words = TAG.read(&join_optional(words, &ABOUT_COMMITS))?;
    let git = Git::open()?;
    let operands = &words.operands[..];
    if words.has("delete") {
        let mut is_wrong = false;
        for name in operands {
            let full = format!("refs/tags/{name}");
            let Some(id) = git.reference(&full) else {
                eprintln!("error: tag '{name}' not found.");
                is_wrong = true;
                continue;
            };
            git.remove_reference(&full)?;
            println!("Deleted tag '{name}' (was {})", git.short(id));
        }
        return if is_wrong {
            Err(Stop::Status(1))
        } else {
            Ok(())
        };
    }
    let filters = [
        "contains",
        "no-contains",
        "merged",
        "no-merged",
        "points-at",
    ];
    let is_list = operands.is_empty()
        || words.has("list")
        || words.has("n")
        || filters.iter().any(|name| words.has(name));
    if is_list {
        return list_tags(&git, &words);
    }
    if words.has("sign") || words.has("local-user") || words.has("verify") {
        return error("cannot run gpg: No such file or directory\nerror: unable to sign the tag");
    }
    let (name, target) = match operands {
        [name] => (name, "HEAD"),
        [name, target] => (name, target.as_str()),
        _ => return fatal("too many arguments"),
    };
    let full = format!("refs/tags/{name}");
    if name.starts_with('-') || gix::refs::FullName::try_from(full.as_str()).is_err() {
        return fatal(format!("'{name}' is not a valid tag name."));
    }
    let Some(id) = git.find(target) else {
        return fatal(format!("Failed to resolve '{target}' as a valid ref."));
    };
    let old = git.reference(&full);
    if old.is_some() && !words.has("force") {
        return fatal(format!("tag '{name}' already exists"));
    }
    let mut messages: Vec<String> = words
        .values("message")
        .map(|text| format!("{text}\n"))
        .collect();
    if let Some(file) = words.value("file") {
        messages.push(match file {
            "-" => std::io::read_to_string(std::io::stdin())?,
            file => std::fs::read_to_string(file).or_else(|_| {
                fatal(format!(
                    "could not open or read '{file}': No such file or directory"
                ))
            })?,
        });
    }
    let mut new = id;
    if words.has("annotate") || !messages.is_empty() {
        let mut text = messages.join("\n");
        let mut cleanup = crate::commit::Cleanup::Whitespace;
        if messages.is_empty() || words.has("edit") {
            let place = git.own("TAG_EDITMSG");
            let comments = format!(
                "{text}\n#\n# Write a message for tag:\n#   {name}\n# Lines starting with '#' \
                 will be ignored.\n"
            );
            std::fs::write(&place, comments)?;
            if let Err(why) = git.edit(&place) {
                eprintln!("Please supply the message using either -m or -F option.");
                return Err(why);
            }
            text = std::fs::read_to_string(&place)?;
            cleanup = crate::commit::Cleanup::Strip;
            std::fs::remove_file(&place)?;
        }
        for trailer in words.values("trailer") {
            let (key, value) = trailer.split_once([':', '=']).unwrap_or((trailer, ""));
            let line = format!("{}: {}", key.trim(), value.trim());
            crate::commit::add_trailer(&mut text, &line);
        }
        let text = crate::commit::tidy(&text, cleanup);
        if text.is_empty() && messages.is_empty() {
            return fatal("no tag message?");
        }
        let who = git.person("COMMITTER")?;
        let data = format!(
            "object {id}\ntype {}\ntag {name}\ntagger {} <{}> {} {:+05}\n\n{text}",
            git.kind(id)?,
            who.name,
            who.email,
            who.time,
            who.zone
        );
        new = git.write_raw(Kind::Tag, data.as_bytes())?;
    }
    git.move_to(&full, new, "")?;
    if let Some(old) = old.filter(|old| *old != new) {
        println!("Updated tag '{name}' (was {})", git.short(old));
    }
    Ok(())
}

fn list_tags(git: &Git, words: &Words) -> Result {
    let mut listed = Vec::new();
    for (name, id) in git.references("refs/tags/")? {
        let short = name["refs/tags/".len()..].to_owned();
        if matches_any(&words.operands, &short, words.has("ignore-case")) {
            listed.push(Listed { name, short, id });
        }
    }
    select(git, words, &mut listed)?;
    sort(git, words, "tag.sort", &mut listed)?;
    let count = match words.has("n") {
        true => words
            .value("n")
            .map_or(1, |count| count.parse().unwrap_or(1)),
        false => 0,
    };
    let mut out = Vec::new();
    for one in &listed {
        if let Some(format) = words.value("format") {
            writeln!(
                out,
                "{}",
                crate::references::fill(git, format, &one.name, one.id)?
            )?;
            continue;
        }
        if count == 0 {
            writeln!(out, "{}", one.short)?;
            continue;
        }
        let data = git.repo.find_object(one.id)?.detach().data;
        let message = data
            .split_once_str("\n\n")
            .map_or(&b""[..], |parts| parts.1);
        let mut lines = message.lines().take(count);
        let first = lines.next().unwrap_or_default().as_bstr();
        writeln!(out, "{:<15} {first}", one.short)?;
        for line in lines {
            writeln!(out, "    {}", line.as_bstr())?;
        }
    }
    std::io::stdout().write_all(&out)?;
    let _ = Dates::usual();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(by_version("v1.9", "v1.10"), Ordering::Less);
        assert_eq!(by_version("v1.10", "v1.10"), Ordering::Equal);
        assert_eq!(by_version("v2", "v1.10"), Ordering::Greater);
        assert_eq!(by_version("a", "b"), Ordering::Less);
    }

    #[test]
    fn branch_names() {
        assert!(is_branch_name("feature/x"));
        for name in ["-x", "a..b", "a b", "x.lock", "HEAD", ""] {
            assert!(!is_branch_name(name), "{name}");
        }
    }
}
