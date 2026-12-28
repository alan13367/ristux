//! Commands that bring files into the index and out of it.

use std::{collections::BTreeSet, fs};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
};

use crate::{
    changes::{Filter, MODULE},
    index::{Entry, Index},
    repository::Git,
    revisions::title_and_body,
    state::{State, Untracked},
    stop::{About, Result, Stop, error, fatal},
    words::{Known, Style, Words},
};

const ADD: Known = Known {
    usage: "git add [<options>] [--] <pathspec>...",
    options: "n/dry-run v/verbose i/interactive p/patch e/edit f/force u/update /renormalize \
              N/intent-to-add A/all /ignore-removal /refresh /ignore-errors /ignore-missing \
              /sparse /chmod= /pathspec-from-file= /pathspec-file-nul",
    style: Style::Usual,
};

/// The operands of a command, with those that `--pathspec-from-file` names.
fn operands(words: &Words) -> Result<Vec<String>> {
    let mut found = words.operands.clone();
    if let Some(name) = words.value("pathspec-from-file") {
        let text = match name {
            "-" => std::io::read_to_string(std::io::stdin())?,
            name => fs::read_to_string(name).or_else(|_| {
                fatal(format!(
                    "could not open '{name}' for reading: No such file or directory"
                ))
            })?,
        };
        let end = if words.has("pathspec-file-nul") {
            '\0'
        } else {
            '\n'
        };
        found.extend(
            text.split(end)
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
        );
    }
    Ok(found)
}

pub fn add(words: &[String]) -> Result {
    let words = ADD.read(words)?;
    let git = Git::with_files()?;
    let operands = operands(&words)?;
    if words.has("patch") || words.has("interactive") || words.has("edit") {
        return fatal("choosing parts of changes is not supported, use 'git apply --cached'");
    }
    let takes_all = words.has("all") || words.has("update");
    if operands.is_empty() && !takes_all && !words.has("renormalize") {
        eprintln!("Nothing specified, nothing added.");
        git.hint(
            "addEmptyPathspec",
            "Maybe you wanted to say 'git add .'?\n\
             Disable this message with \"git config advice.addEmptyPathspec false\"",
        );
        return Ok(());
    }
    if words.has("all") && words.has("update") {
        return fatal("options '-A' and '-u' cannot be used together");
    }
    let mode = match words.value("chmod") {
        None => None,
        Some("+x") => Some(0o100755),
        Some("-x") => Some(0o100644),
        Some(other) => {
            return fatal(format!("--chmod param '{other}' must be either -x or +x"));
        }
    };
    let mut index = Index::read(&git)?;
    let patterns = git.patterns(&operands)?;
    let is_forced = words.has("force");
    let untracked = match words.has("update") {
        true => Untracked::No,
        false => Untracked::All,
    };
    let state = State::read(&git, untracked, is_forced, &patterns)?;
    let mut ignored = Vec::new();
    for word in &operands {
        let mut one = Filter::new(&git, &git.patterns(std::slice::from_ref(word))?)?;
        let is_known = one.is_empty()
            || index.files.keys().any(|path| one.includes(path.as_bstr()))
            || state
                .untracked
                .iter()
                .any(|path| one.includes(path.as_bstr()))
            || state
                .ignored
                .iter()
                .any(|path| one.includes(path.as_bstr()));
        if is_known {
            continue;
        }
        let name = git.name(word)?;
        let name: BString = name.trim_end_with(|end| end == '/').into();
        if !git.is_there(name.as_bstr()) {
            if words.has("ignore-missing") {
                continue;
            }
            return fatal(format!("pathspec '{word}' did not match any files"));
        }
        if git.is_ignored(&[name.as_bstr()])?[0] {
            // The outermost directory that is ignored says it all.
            let above = crate::index::directories(name.as_bstr());
            let mut whole = name.clone();
            for above in above {
                if git.is_ignored(&[above])?[0] {
                    whole = above.to_owned();
                    break;
                }
            }
            ignored.push(whole);
        }
    }
    if !ignored.is_empty() {
        eprintln!("The following paths are ignored by one of your .gitignore files:");
        for name in &ignored {
            eprintln!("{name}");
        }
        git.hint(
            "addIgnoredFile",
            "Use -f if you really want to add them.\n\
             Disable this message with \"git config advice.addIgnoredFile false\"",
        );
        if words.has("dry-run") {
            return Err(Stop::Status(1));
        }
    }
    let mut paths: BTreeSet<BString> = BTreeSet::new();
    paths.extend(state.unstaged.iter().map(|change| change.path.clone()));
    paths.extend(state.unmerged.keys().cloned());
    paths.extend(state.untracked.iter().cloned());
    paths.extend(state.ignored.iter().cloned());
    let (is_dry, says) = (
        words.has("dry-run"),
        words.has("dry-run") || words.has("verbose"),
    );
    let mut is_wrong = !ignored.is_empty();
    let mut known_directory = BString::default();
    git.keep_many(|| {
        for path in paths {
            let path: BString = path.trim_end_with(|end| end == '/').into();
            if git
                .stat_behind(path.as_bstr(), &mut known_directory)
                .is_none()
            {
                if words.state("all") == Some(false) || words.has("ignore-removal") {
                    continue;
                }
                if says {
                    println!("remove '{path}'");
                }
                index.files.remove(&path);
                continue;
            }
            if words.has("intent-to-add") {
                if !index.has(path.as_bstr()) {
                    let mode = git.mode_of_file(path.as_bstr()).unwrap_or(0o100644);
                    let id = ObjectId::empty_blob(git.repo.object_hash());
                    let entry = Entry {
                        is_intent: true,
                        ..Entry::new(mode, id)
                    };
                    index.set(path.as_bstr(), entry);
                }
                continue;
            }
            if is_dry {
                println!("add '{path}'");
                continue;
            }
            let known = index.files.get(&path).and_then(|all| all.first()).cloned();
            let entry = match git.add_file(path.as_bstr(), known.as_ref()) {
                Ok(entry) => entry,
                Err(why) if words.has("ignore-errors") => {
                    why.report();
                    is_wrong = true;
                    continue;
                }
                Err(why) => return Err(why),
            };
            if entry.mode == MODULE && known.is_none() {
                eprintln!("warning: adding embedded git repository: {path}");
                git.hint("addEmbeddedRepo", &embedded(path.as_bstr()));
            }
            index.set(path.as_bstr(), entry);
            if says {
                println!("add '{path}'");
            }
        }
        Ok(())
    })?;
    if let Some(mode) = mode
        && !is_dry
    {
        let mut filter = Filter::new(&git, &patterns)?;
        for (path, entries) in &mut index.files {
            if filter.includes(path.as_bstr()) && entries[0].mode & 0o170000 == 0o100000 {
                entries[0].mode = mode;
                // The file may have another one, so it is to be looked at.
                entries[0].stat = Default::default();
            }
        }
    }
    if !is_dry {
        index.write(&git)?;
    }
    if is_wrong {
        Err(Stop::Status(1))
    } else {
        Ok(())
    }
}

fn embedded(path: &BStr) -> String {
    format!(
        "You've added another git repository inside your current repository.\n\
         Clones of the outer repository will not contain the contents of\n\
         the embedded repository and will not know how to obtain it.\n\
         If you meant to add a submodule, use:\n\n\
         \tgit submodule add <url> {path}\n\n\
         If you added this path by mistake, you can remove it from the\n\
         index with:\n\n\
         \tgit rm --cached {path}\n\n\
         See \"git help submodule\" for more information.\n\
         Disable this message with \"git config advice.addEmbeddedRepo false\""
    )
}

const REMOVE: Known = Known {
    usage: "git rm [-f | --force] [-n] [-r] [--cached] [--ignore-unmatch]
              [--quiet] [--pathspec-from-file=<file> [--pathspec-file-nul]]
              [--] [<pathspec>...]",
    options: "n/dry-run q/quiet /cached f/force r /ignore-unmatch /sparse /pathspec-from-file= \
              /pathspec-file-nul",
    style: Style::Usual,
};

pub fn remove(words: &[String]) -> Result {
    let words = REMOVE.read(words)?;
    let operands = operands(&words)?;
    if operands.is_empty() {
        return fatal("No pathspec was given. Which files should I remove?");
    }
    let git = Git::with_files()?;
    let mut index = Index::read(&git)?;
    let mut paths: BTreeSet<BString> = BTreeSet::new();
    for word in &operands {
        let mut filter = Filter::new(&git, &git.patterns(std::slice::from_ref(word))?)?;
        let found = index
            .files
            .keys()
            .filter(|path| filter.includes(path.as_bstr()));
        let found: Vec<BString> = found.cloned().collect();
        if found.is_empty() && !words.has("ignore-unmatch") {
            return fatal(format!("pathspec '{word}' did not match any files"));
        }
        let name = git.name(word).unwrap_or_default();
        let name = name.trim_end_with(|end| end == '/').as_bstr();
        let has_wildcard = word.contains(['*', '?', '[']) || word.starts_with(':');
        if !words.has("r") && !has_wildcard && found.iter().any(|path| path.as_bstr() != name) {
            return fatal(format!("not removing '{word}' recursively without -r"));
        }
        paths.extend(found);
    }
    let is_cached = words.has("cached");
    let is_module = |path: &&BString| index.files[*path].iter().any(|entry| entry.mode == MODULE);
    let modules: Vec<BString> = paths.iter().filter(is_module).cloned().collect();
    if !modules.is_empty() && !is_cached {
        crate::submodule::check_list(&git, &index)?;
    }
    if !words.has("force") {
        let tree = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
        let committed = git.files_of(tree)?;
        let (mut both, mut staged, mut local) = (Vec::new(), Vec::new(), Vec::new());
        for path in &paths {
            // A conflict is resolved by this.
            let Some(entry) = index.get(path.as_bstr()) else {
                continue;
            };
            if !git.is_there(path.as_bstr()) {
                continue;
            }
            let is_local = git.is_changed(path.as_bstr(), entry, &index)?;
            let is_staged = committed.get(path) != Some(&(entry.mode, entry.id));
            match (is_staged, is_local) {
                (true, true) if !(is_cached && entry.is_intent) => both.push(path),
                (true, false) if !is_cached => staged.push(path),
                (false, true) if !is_cached => local.push(path),
                _ => {}
            }
        }
        let tell = |paths: &[&BString], one: &str, many: &str, end: &str| {
            if paths.is_empty() {
                return;
            }
            eprintln!("error: {}", if paths.len() == 1 { one } else { many });
            for path in paths {
                eprintln!("    {path}");
            }
            eprintln!("{end}");
        };
        let keep = "(use --cached to keep the file, or -f to force removal)";
        tell(
            &both,
            "the following file has staged content different from both the\nfile and the HEAD:",
            "the following files have staged content different from both the\nfile and the HEAD:",
            "(use -f to force removal)",
        );
        tell(
            &staged,
            "the following file has changes staged in the index:",
            "the following files have changes staged in the index:",
            keep,
        );
        tell(
            &local,
            "the following file has local modifications:",
            "the following files have local modifications:",
            keep,
        );
        if !(both.is_empty() && staged.is_empty() && local.is_empty()) {
            return Err(Stop::Status(1));
        }
    }
    if !modules.is_empty() && !is_cached {
        for path in &modules {
            crate::submodule::absorb_at(&git, path.as_bstr())?;
        }
    }
    for path in &paths {
        if !words.has("quiet") {
            println!("rm '{path}'");
        }
        index.files.remove(path);
    }
    if words.has("dry-run") {
        return Ok(());
    }
    if !is_cached {
        for path in &paths {
            if modules.contains(path) {
                let place = git.path_of(path.as_bstr())?;
                if place.is_dir() {
                    fs::remove_dir_all(&place).about(format!("could not remove '{path}'"))?;
                }
                continue;
            }
            git.remove_file(path.as_bstr())?;
        }
        for path in &modules {
            crate::submodule::change_path(&git, &mut index, path.as_bstr(), None)?;
        }
    }
    index.write(&git)
}

const RENAME: Known = Known {
    usage: "git mv [<options>] <source>... <destination>",
    options: "v/verbose n/dry-run f/force k /sparse",
    style: Style::Usual,
};

pub fn rename(words: &[String]) -> Result {
    let words = RENAME.read(words)?;
    let [sources @ .., target] = &words.operands[..] else {
        return Err(RENAME.wrong(""));
    };
    if sources.is_empty() {
        return Err(RENAME.wrong(""));
    }
    let git = Git::with_files()?;
    let mut index = Index::read(&git)?;
    let trim = |name: BString| BString::from(name.trim_end_with(|end| end == '/'));
    let goal = trim(git.name(target)?);
    let is_dir = goal.is_empty() || git.path_of(goal.as_bstr())?.is_dir();
    if !is_dir && (sources.len() > 1 || target.ends_with('/')) {
        return fatal(match sources.len() {
            1 => format!(
                "destination directory does not exist, source={}, destination={target}",
                sources[0]
            ),
            _ => format!("destination '{target}' is not a directory"),
        });
    }
    let mut moves: Vec<(BString, BString)> = Vec::new();
    for word in sources {
        let from = trim(git.name(word)?);
        let mut to = goal.clone();
        if is_dir {
            if !to.is_empty() {
                to.push(b'/');
            }
            to.extend_from_slice(from.rsplit_str("/").next().unwrap_or_default());
        }
        let is_known = index.has(from.as_bstr());
        let inside = index.below(from.as_bstr());
        let why = if !git.is_there(from.as_bstr()) {
            "bad source"
        } else if to == from || to.starts_with(&[&from[..], b"/"].concat()) {
            "can not move directory into itself"
        } else if !is_known && inside.is_empty() {
            let is_dir = git.path_of(from.as_bstr())?.is_dir();
            if is_dir {
                "source directory is empty"
            } else {
                "not under version control"
            }
        } else if index.get(from.as_bstr()).is_none() && is_known {
            "conflicted"
        } else if git.is_there(to.as_bstr()) && !words.has("force") {
            "destination exists"
        } else {
            moves.push((from, to));
            continue;
        };
        if words.has("k") {
            continue;
        }
        return fatal(format!("{why}, source={from}, destination={to}"));
    }
    for (from, to) in moves {
        if words.has("verbose") || words.has("dry-run") {
            println!("Renaming {from} to {to}");
        }
        if words.has("dry-run") {
            continue;
        }
        let place = git.path_of(to.as_bstr())?;
        if let Err(err) = fs::rename(git.path_of(from.as_bstr())?, place) {
            return fatal(format!(
                "renaming '{from}' failed: {}",
                ristux_programs::describe(&err)
            ));
        }
        let mut inside = index.below(from.as_bstr());
        if index.has(from.as_bstr()) {
            inside.push(from.clone());
        }
        let mut modules = Vec::new();
        for path in inside {
            let is_module = index.files[&path].iter().any(|entry| entry.mode == MODULE);
            let mut new = to.clone();
            new.extend_from_slice(&path[from.len()..]);
            if let Some(entries) = index.files.remove(&path) {
                index.files.insert(new.clone(), entries);
            }
            if is_module {
                modules.push((path, new));
            }
        }
        for (old, new) in modules {
            crate::submodule::change_path(&git, &mut index, old.as_bstr(), Some(new.as_bstr()))?;
        }
    }
    if words.has("dry-run") {
        return Ok(());
    }
    index.write(&git)
}

const CLEAN: Known = Known {
    usage: "git clean [-d] [-f] [-i] [-n] [-q] [-e <pattern>] [-x | -X] [--] [<pathspec>...]",
    options: "q/quiet n/dry-run f/force i/interactive d e/exclude= x X",
    style: Style::Usual,
};

pub fn clean(words: &[String]) -> Result {
    let words = CLEAN.read(words)?;
    let git = Git::with_files()?;
    if words.has("interactive") {
        return fatal("asking about each file is not supported, use 'git clean -n'");
    }
    let is_dry = words.has("dry-run");
    if !is_dry && !words.has("force") && git.flag("clean.requireForce", true) {
        return fatal("clean.requireForce is true and -f not given: refusing to clean");
    }
    if words.has("x") && words.has("X") {
        return fatal("options '-x' and '-X' cannot be used together");
    }
    let mut paths = words.operands.clone();
    if paths.is_empty() && !git.prefix.is_empty() {
        paths.push(".".into());
    }
    let patterns = git.patterns(&paths)?;
    let index = Index::read(&git)?;
    let takes_ignored = words.has("x") || words.has("X");
    let state = State::read(&git, Untracked::Normal, takes_ignored, &patterns)?;
    let mut found: Vec<BString> = Vec::new();
    if !words.has("X") {
        found.extend(state.untracked);
    }
    found.extend(state.ignored);
    found.sort();
    let excluded: Vec<&str> = words.values("exclude").collect();
    let is_excluded = |path: &BStr| {
        let name = path.trim_end_with(|end| end == '/');
        let base = name.rsplit_str("/").next().unwrap_or_default();
        excluded.iter().any(|pattern| {
            let options = ristux_programs::glob::Options::default();
            let pattern = pattern.trim_end_matches('/').as_bytes();
            ristux_programs::glob::matches(pattern, base, options)
                || ristux_programs::glob::matches(pattern, name, options)
        })
    };
    let names_some = !words.operands.is_empty();
    let prefix = |what: &str| {
        if is_dry {
            format!("Would {}", what.to_lowercase())
        } else {
            what.into()
        }
    };
    for path in found {
        let is_dir = path.ends_with(b"/");
        if is_excluded(path.as_bstr()) || is_dir && !words.has("d") && !names_some {
            continue;
        }
        let name = BString::from(path.trim_end_with(|end| end == '/'));
        let place = git.path_of(name.as_bstr())?;
        let shown = git.shown(path.as_bstr());
        if is_dir
            && place.join(".git").exists()
            && words
                .options
                .iter()
                .filter(|given| given.name == "force")
                .count()
                < 2
        {
            println!(
                "{} repository {shown}",
                if is_dry { "Would skip" } else { "Skipping" }
            );
            continue;
        }
        if !words.has("quiet") || is_dry {
            let verb = if is_dry {
                prefix("remove")
            } else {
                "Removing".into()
            };
            println!("{verb} {shown}");
        }
        if is_dry {
            continue;
        }
        if is_dir && index.below(name.as_bstr()).is_empty() {
            fs::remove_dir_all(&place)?;
        } else {
            fs::remove_file(&place)?;
        }
    }
    Ok(())
}

const RESET: Known = Known {
    usage: "git reset [--mixed | --soft | --hard | --merge | --keep] [-q] [<commit>]
   or: git reset [-q] [<tree-ish>] [--] <pathspec>...
   or: git reset [-q] [--pathspec-from-file [--pathspec-file-nul]] [<tree-ish>]
   or: git reset --patch [<tree-ish>] [--] [<pathspec>...]",
    options: "q/quiet /no-refresh /refresh /mixed /soft /hard /merge /keep /recurse-submodules? \
              p/patch N/intent-to-add /pathspec-from-file= /pathspec-file-nul",
    style: Style::Usual,
};

pub fn reset(words: &[String]) -> Result {
    let words = RESET.read(words)?;
    let git = Git::open()?;
    if words.has("patch") {
        return fatal("choosing parts of changes is not supported");
    }
    // The first word can be a commit or a file.
    let operands = &words.operands[..];
    let (commit, paths) = match (operands, words.before_dashes) {
        ([], _) => (None, operands),
        (_, Some(0)) => (None, operands),
        ([first, rest @ ..], Some(1)) => (Some(first.as_str()), rest),
        ([first, rest @ ..], _) => match git.find(first) {
            Some(_) => (Some(first.as_str()), rest),
            None if operands
                .iter()
                .all(|word| fs::symlink_metadata(word).is_ok()) =>
            {
                (None, operands)
            }
            None => return fatal(crate::revisions::unknown(&git, first)),
        },
    };
    let mode = ["soft", "hard", "merge", "keep", "mixed"];
    let mode = mode.into_iter().find(|name| words.has(name));
    let head = git.head()?;
    let word = commit.unwrap_or("HEAD");
    let has_paths = !paths.is_empty() || words.has("pathspec-from-file");
    let mut index = Index::read(&git)?;
    if has_paths {
        if let Some(mode) = mode {
            if mode != "mixed" {
                return fatal(format!("Cannot do {mode} reset with paths."));
            }
            eprintln!(
                "warning: --mixed with paths is deprecated; use 'git reset -- <paths>' instead."
            );
        }
        let tree = match (head.id(), commit) {
            (None, None) => None,
            _ => Some(git.tree_of(git.object(word)?)?),
        };
        let patterns = git.patterns(&operands_with(&words, paths)?)?;
        reset_paths(
            &git,
            &mut index,
            tree,
            &patterns,
            words.has("intent-to-add"),
        )?;
        let changed = git.refresh(&mut index)?;
        index.write(&git)?;
        report_unstaged(&words, &changed);
        return Ok(());
    }
    let is_unborn = head.id().is_none() && commit.is_none();
    let target = match is_unborn {
        true => None,
        false => {
            let id = git.peel(git.object(word)?)?;
            if git.kind(id)? != gix::objs::Kind::Commit {
                return fatal(format!("Could not parse object '{word}'."));
            }
            Some(id)
        }
    };
    let mode = mode.unwrap_or("mixed");
    let tree = target.map(|id| git.tree_of(id)).transpose()?;
    if mode != "soft" && mode != "mixed" && git.repo.workdir().is_none() {
        return fatal(format!("{mode} reset is not allowed in a bare repository"));
    }
    if matches!(mode, "soft" | "keep") && git.own("MERGE_HEAD").exists() {
        return fatal(format!(
            "Cannot do a {mode} reset in the middle of a merge."
        ));
    }
    let mut changed = Vec::new();
    match mode {
        "soft" => {}
        "mixed" => {
            git.index_to_tree(&mut index, tree)?;
            if git.repo.workdir().is_some() {
                changed = git.refresh(&mut index)?;
            }
        }
        "hard" => git.reset_to_tree(&mut index, tree)?,
        _ => {
            let old = head.id().map(|id| git.tree_of(id)).transpose()?;
            if mode == "merge" {
                // What is in the index goes, but changes of other files stay.
                let committed = git.files_of(old)?;
                let staged: Vec<BString> = index
                    .files
                    .iter()
                    .filter(|(path, entries)| {
                        let entry = &entries[0];
                        entry.stage > 0 || committed.get(*path) != Some(&(entry.mode, entry.id))
                    })
                    .map(|(path, _)| path.clone())
                    .collect();
                let gone = committed
                    .keys()
                    .filter(|path| !index.files.contains_key(*path));
                let gone: Vec<BString> = gone.cloned().collect();
                for path in staged.into_iter().chain(gone) {
                    if let Some(entry) = index.get(path.as_bstr())
                        && git.is_changed(path.as_bstr(), entry, &index)?
                    {
                        return error(format!(
                            "Entry '{path}' not uptodate. Cannot merge.\nfatal: Could not reset \
                             index file to revision '{word}'."
                        ));
                    }
                    match committed.get(&path) {
                        Some((mode, id)) => {
                            let entry = git.write_file(path.as_bstr(), *mode, *id)?;
                            index.set(path.as_bstr(), entry);
                        }
                        None => {
                            index.files.remove(&path);
                            git.remove_file(path.as_bstr())?;
                        }
                    }
                }
            }
            let obstacles = git.go_to_tree(&mut index, old, tree)?;
            if !obstacles.is_empty() {
                for path in &obstacles.changed {
                    eprintln!("error: Entry '{path}' not uptodate. Cannot merge.");
                }
                return fatal(format!("Could not reset index file to revision '{word}'."));
            }
        }
    }
    index.write(&git)?;
    if let Some(id) = target {
        if let Some(old) = head.id() {
            git.write_own("ORIG_HEAD", format!("{old}\n"))?;
        }
        git.move_to("HEAD", id, &format!("reset: moving to {word}"))?;
        if mode == "hard" && !words.has("quiet") {
            let commit = git.read_commit(id)?;
            let (title, _) = title_and_body(commit.message.as_bstr());
            println!("HEAD is now at {} {title}", git.short(id));
        }
    }
    if mode != "soft" {
        git.forget_progress();
    }
    report_unstaged(&words, &changed);
    Ok(())
}

fn operands_with(words: &Words, paths: &[String]) -> Result<Vec<String>> {
    let plain = Words {
        operands: paths.to_vec(),
        ..words.clone()
    };
    operands(&plain)
}

fn report_unstaged(words: &Words, changed: &[(BString, char)]) {
    if changed.is_empty() || words.has("quiet") {
        return;
    }
    println!("Unstaged changes after reset:");
    for (path, letter) in changed {
        println!("{letter}\t{path}");
    }
}

/// Puts files into the index as a tree has them.
pub fn reset_paths(
    git: &Git,
    index: &mut Index,
    tree: Option<ObjectId>,
    patterns: &[BString],
    keeps_names: bool,
) -> Result {
    let wanted = git.files_of(tree)?;
    let mut filter = Filter::new(git, patterns)?;
    let mut gone = Vec::new();
    for (path, entries) in &index.files {
        if filter.includes(path.as_bstr())
            && wanted.get(path) != Some(&(entries[0].mode, entries[0].id))
        {
            gone.push(path.clone());
        }
    }
    for path in gone {
        index.files.remove(&path);
        if keeps_names && !wanted.contains_key(&path) {
            let empty = ObjectId::empty_blob(git.repo.object_hash());
            let entry = Entry {
                is_intent: true,
                ..Entry::new(0o100644, empty)
            };
            index.files.insert(path, vec![entry]);
        }
    }
    for (path, (mode, id)) in wanted {
        if filter.includes(path.as_bstr()) && index.get(path.as_bstr()).is_none() {
            index.set(path.as_bstr(), Entry::new(mode, id));
        }
    }
    Ok(())
}

const RESTORE: Known = Known {
    usage: "git restore [<options>] [--source=<branch>] <file>...",
    options: "s/source= S/staged W/worktree /ignore-unmerged /overlay q/quiet \
              /recurse-submodules? /progress m/merge /conflict= 2/ours 3/theirs p/patch \
              /ignore-skip-worktree-bits /pathspec-from-file= /pathspec-file-nul",
    style: Style::Usual,
};

pub fn restore(words: &[String]) -> Result {
    let words = RESTORE.read(words)?;
    let git = Git::with_files()?;
    let operands = operands(&words)?;
    if operands.is_empty() {
        return fatal("you must specify path(s) to restore");
    }
    let is_staged = words.has("staged");
    let has_files = words.has("worktree") || !is_staged;
    let source = match words.value("source") {
        Some(word) => match git.find(word) {
            Some(id) => Some(git.tree_of(id)?),
            None => return fatal(format!("could not resolve {word}")),
        },
        None if is_staged => git.head()?.id().map(|id| git.tree_of(id)).transpose()?,
        None => None,
    };
    let mut index = Index::read(&git)?;
    let side = match (words.has("ours"), words.has("theirs")) {
        (true, _) => Some(2),
        (_, true) => Some(3),
        _ => None,
    };
    let place = Place {
        in_index: is_staged,
        in_files: has_files,
        keeps_others: words.has("overlay"),
        side,
        skips_unmerged: words.has("ignore-unmerged"),
        merges: words.has("merge") || words.has("conflict"),
    };
    let is_tree = words.has("source") || is_staged;
    restore_paths(
        &git,
        &mut index,
        is_tree.then_some(source),
        &operands,
        &place,
    )?;
    index.write(&git)
}

/// Where files are restored, and how.
#[derive(Default)]
pub struct Place {
    pub in_index: bool,
    pub in_files: bool,
    /// Files that are not in the source stay.
    pub keeps_others: bool,
    /// The side of a conflict that is taken.
    pub side: Option<u8>,
    pub skips_unmerged: bool,
    /// Makes conflicts anew.
    pub merges: bool,
}

/// Takes files from a tree, or from the index if there is none. Gives their number.
pub fn restore_paths(
    git: &Git,
    index: &mut Index,
    tree: Option<Option<ObjectId>>,
    operands: &[String],
    place: &Place,
) -> Result<usize> {
    let wanted: std::collections::BTreeMap<BString, (u32, ObjectId)> = match tree {
        Some(tree) => git.files_of(tree)?,
        None => {
            let entry = |entries: &Vec<Entry>| {
                let side = place.side.unwrap_or(0);
                let mut entries = entries.iter();
                entries
                    .find(|entry| entry.stage == 0 || entry.stage == side)
                    .cloned()
            };
            let files = index.files.iter();
            files
                .filter_map(|(path, entries)| Some((path.clone(), entry(entries)?)))
                .map(|(path, entry)| (path, (entry.mode, entry.id)))
                .collect()
        }
    };
    let mut filters = Vec::new();
    for word in operands {
        let mut filter = Filter::new(git, &git.patterns(std::slice::from_ref(word))?)?;
        let is_known = wanted.keys().any(|path| filter.includes(path.as_bstr()))
            || index
                .files
                .keys()
                .any(|path| filter.includes(path.as_bstr()));
        if !is_known {
            return error(format!(
                "pathspec '{word}' did not match any file(s) known to git"
            ));
        }
        filters.push(filter);
    }
    let mut includes = |path: &BStr| filters.iter_mut().any(|filter| filter.includes(path));
    let mut count = 0;
    if tree.is_none() {
        let mut is_wrong = false;
        let unmerged: Vec<BString> = index.unmerged().cloned().collect();
        for path in unmerged {
            if !includes(path.as_bstr()) || wanted.contains_key(&path) {
                continue;
            }
            if place.merges {
                crate::merge::restore_conflict(git, index, path.as_bstr())?;
                count += 1;
            } else if place.skips_unmerged {
                eprintln!("warning: path '{path}' is unmerged");
            } else {
                eprintln!("error: path '{path}' is unmerged");
                is_wrong = true;
            }
        }
        if is_wrong {
            return Err(Stop::Status(1));
        }
    }
    let mut gone = Vec::new();
    if tree.is_some() && !place.keeps_others {
        for path in index.files.keys() {
            if includes(path.as_bstr()) && !wanted.contains_key(path) {
                gone.push(path.clone());
            }
        }
    }
    for path in gone {
        if place.in_index {
            index.files.remove(&path);
        }
        if place.in_files {
            git.remove_file(path.as_bstr())?;
        }
        count += 1;
    }
    for (path, (mode, id)) in wanted {
        if !includes(path.as_bstr()) {
            continue;
        }
        let known = index.get(path.as_bstr()).cloned();
        let is_same = known
            .as_ref()
            .is_some_and(|entry| (entry.mode, entry.id) == (mode, id));
        if let (true, Some(entry)) = (is_same, &known)
            && (!place.in_files || !git.is_changed(path.as_bstr(), entry, index)?)
        {
            continue;
        }
        let mut entry = Entry::new(mode, id);
        if place.in_files {
            let place = git.path_of(path.as_bstr())?;
            if place.is_dir() && !place.is_symlink() && mode != MODULE {
                fs::remove_dir_all(place)?;
            }
            entry = git.write_file(path.as_bstr(), mode, id)?;
        }
        if place.in_index || is_same {
            index.set(path.as_bstr(), entry);
        }
        count += 1;
    }
    Ok(count)
}
