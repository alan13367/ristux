//! `git status`.

use std::{fs, io::Write};

use gix::{
    bstr::{BStr, BString, ByteSlice},
    state::InProgress,
};

use crate::{
    changes::MODULE,
    inside::{Ignored, Inside},
    names,
    repository::{Git, Head},
    state::{Change, State, Untracked},
    stop::{Result, fatal},
    words::{Known, Style},
};

const KNOWN: Known = Known {
    usage: "git status [<options>] [--] [<pathspec>...]",
    options: "v/verbose s/short b/branch /show-stash /ahead-behind /porcelain? /long z/null \
              u/untracked-files? /ignored? /ignore-submodules? /column? /no-renames \
              M/find-renames?",
    style: Style::Usual,
};

pub fn run(words: &[String]) -> Result {
    run_with(words, &[])
}

/// What `git commit` says when there is nothing to commit, which is not quite the same.
pub fn run_for_commit(words: &[String], is_amend: bool) -> Result {
    let hint =
        "  (use \"git pull\" if you want to integrate the remote branch with yours)\n".to_owned();
    let nothing = "nothing to commit, working tree clean\n".to_owned();
    let mut changes = vec![(hint, "")];
    if is_amend {
        changes.push((nothing, "No changes\n"));
    }
    run_with(words, &changes)
}

fn run_with(words: &[String], changes: &[(String, &str)]) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::with_files()?;
    let mode = match words.state("untracked-files") {
        Some(false) => "no".into(),
        Some(true) => words.value("untracked-files").unwrap_or("all").to_owned(),
        None => git
            .setting("status.showUntrackedFiles")
            .unwrap_or_else(|| "normal".into()),
    };
    let untracked = match mode.as_str() {
        "no" | "false" => Untracked::No,
        "normal" | "true" => Untracked::Normal,
        "all" => Untracked::All,
        _ => return fatal(format!("Invalid untracked files mode '{mode}'")),
    };
    let shows_ignored = words.has("ignored") && words.value("ignored") != Some("no");
    let porcelain = words.has("porcelain").then(|| words.value("porcelain"));
    let is_second = match porcelain.flatten() {
        None | Some("v1" | "1") => false,
        Some("v2" | "2") => true,
        Some(other) => return fatal(format!("unsupported porcelain version '{other}'")),
    };
    let ends_with_null = words.has("null");
    let is_porcelain = porcelain.is_some() || ends_with_null && !words.has("short");
    let is_short = !words.has("long")
        && (is_porcelain
            || words
                .state("short")
                .unwrap_or_else(|| git.flag("status.short", false)));
    let shows_branch = match words.state("branch") {
        Some(state) => state,
        None => !is_porcelain && git.flag("status.branch", false),
    };
    let paths = git.patterns(&words.operands)?;
    if words.has("ignore-submodules") {
        let word = words.value("ignore-submodules");
        git.ignores.set(Some(Ignored::read(word)?));
    }
    let state = State::read(&git, untracked, shows_ignored, &paths)?;
    let mut out = Vec::new();
    if !is_short {
        long(&git, &state, untracked, &mut out)?;
    } else {
        let form = Form {
            git: &git,
            is_relative: !is_porcelain && git.flag("status.relativePaths", true),
            ends_with_null,
        };
        match is_second {
            true => form.second(&state, shows_branch, &mut out)?,
            false => form.short(&state, shows_branch, !is_porcelain, &mut out)?,
        }
    }
    std::io::stdout().write_all(&changed(out, changes))?;
    Ok(())
}

/// How the formats for programs show names.
struct Form<'a> {
    git: &'a Git,
    is_relative: bool,
    ends_with_null: bool,
}

impl Form<'_> {
    fn name(&self, name: &BStr, quotes_spaces: bool) -> BString {
        let name = match self.is_relative {
            true => names::relative(name, self.git.prefix.as_bstr()),
            false => name.to_owned(),
        };
        if self.ends_with_null {
            return name;
        }
        let quotes_all = self.git.flag("core.quotePath", true);
        names::quote(name.as_bstr(), quotes_all, quotes_spaces)
    }

    fn end(&self) -> char {
        if self.ends_with_null { '\0' } else { '\n' }
    }

    fn short(
        &self,
        state: &State,
        shows_branch: bool,
        looks_inside: bool,
        out: &mut Vec<u8>,
    ) -> Result {
        let end = self.end();
        if shows_branch {
            write!(out, "## {}{end}", branch_line(self.git)?)?;
        }
        for (path, (staged, unstaged, from)) in state.letters() {
            let unstaged = match state.modules.get(path) {
                Some(inside) if looks_inside => inside.letter(),
                _ => unstaged,
            };
            write!(out, "{staged}{unstaged} ")?;
            let path = self.name(path, true);
            match from.map(|from| self.name(from, true)) {
                None => write!(out, "{path}{end}")?,
                Some(from) if self.ends_with_null => write!(out, "{path}\0{from}\0")?,
                Some(from) => write!(out, "{from} -> {path}{end}")?,
            }
        }
        for (letters, paths) in [("??", &state.untracked), ("!!", &state.ignored)] {
            for path in paths {
                write!(out, "{letters} {}{end}", self.name(path.as_bstr(), true))?;
            }
        }
        Ok(())
    }

    /// The second format for programs, which also has modes and identifiers.
    fn second(&self, state: &State, shows_branch: bool, out: &mut Vec<u8>) -> Result {
        let (git, end) = (self.git, self.end());
        if shows_branch {
            let head = git.head()?;
            let id = head
                .id()
                .map_or("(initial)".into(), |id| id.to_hex().to_string());
            let name = match &head {
                Head::Branch(name, _) => name.as_str(),
                Head::Detached(_) => "(detached)",
            };
            write!(out, "# branch.oid {id}{end}# branch.head {name}{end}")?;
            if let Some(follows) = Follows::of(git, &head)? {
                write!(out, "# branch.upstream {}{end}", follows.name)?;
                if let Some((ahead, behind)) = follows.counts {
                    write!(out, "# branch.ab +{ahead} -{behind}{end}")?;
                }
            }
        }
        let index = git.index_now()?;
        let zero = git.repo.object_hash().null();
        let file_mode = |path: &BStr, usual: u32| -> u32 {
            let Some(path) = git.repo.workdir_path(path) else {
                return usual;
            };
            use std::os::unix::fs::PermissionsExt;
            match fs::symlink_metadata(path) {
                Ok(found) if found.is_dir() => MODULE,
                Ok(found) if found.is_symlink() => 0o120000,
                Ok(found) if found.permissions().mode() & 0o100 != 0 => 0o100755,
                Ok(_) => 0o100644,
                Err(_) => 0,
            }
        };
        for (path, (staged, unstaged, from)) in state.letters() {
            if let Some(sides) = state.unmerged.get(path) {
                let stage = |stage: u32| {
                    let stage = gix::index::entry::Flags::from_bits_retain(stage << 12).stage();
                    let entry = index.entry_by_path_and_stage(path, stage);
                    entry.map_or((0, zero), |entry| (entry.mode.bits(), entry.id))
                };
                let (base, ours, theirs) = (stage(1), stage(2), stage(3));
                let usual = ours.0.max(theirs.0);
                write!(
                    out,
                    "u {sides} N... {:06o} {:06o} {:06o} {:06o} {} {} {} {}{end}",
                    base.0,
                    ours.0,
                    theirs.0,
                    file_mode(path, usual),
                    base.1,
                    ours.1,
                    theirs.1,
                    self.name(path, false)
                )?;
                continue;
            }
            let find = |changes: &[Change]| changes.iter().find(|one| one.path == path).cloned();
            let (in_index, in_files) = (find(&state.staged), find(&state.unstaged));
            let now = index
                .entry_by_path(path)
                .map_or((0, zero), |entry| (entry.mode.bits(), entry.id));
            let before = match &in_index {
                Some(change) => change.before.unwrap_or((0, zero)),
                None => now,
            };
            let on_disk = match &in_files {
                Some(change) if change.letter == 'D' => 0,
                Some(_) => file_mode(path, now.0),
                None => now.0,
            };
            let dot = |letter: char| if letter == ' ' { '.' } else { letter };
            let (staged, unstaged) = (dot(staged), dot(unstaged));
            let kind = if from.is_some() { 2 } else { 1 };
            let sign = |is_so: bool, letter: char| if is_so { letter } else { '.' };
            let inside = match state.modules.get(path) {
                Some(one) => format!(
                    "S{}{}{}",
                    sign(one.has_new, 'C'),
                    sign(one.is_changed, 'M'),
                    sign(one.has_untracked, 'U')
                ),
                None if now.0 == MODULE || before.0 == MODULE => "S...".into(),
                None => "N...".into(),
            };
            write!(
                out,
                "{kind} {staged}{unstaged} {inside} {:06o} {:06o} {on_disk:06o} {} {} ",
                before.0, now.0, before.1, now.1
            )?;
            let path = self.name(path, false);
            match from {
                None => write!(out, "{path}{end}")?,
                Some(from) => {
                    let score = git.similarity(before.1, now.1)?;
                    let between = if self.ends_with_null { '\0' } else { '\t' };
                    let from = self.name(from, false);
                    write!(out, "{staged}{score} {path}{between}{from}{end}")?;
                }
            }
        }
        for (letter, paths) in [('?', &state.untracked), ('!', &state.ignored)] {
            for path in paths {
                write!(out, "{letter} {}{end}", self.name(path.as_bstr(), false))?;
            }
        }
        Ok(())
    }
}

/// The branch that the current one follows.
struct Follows {
    name: String,
    /// The commits that only we have, and that only it has. Nothing if it is gone.
    counts: Option<(usize, usize)>,
}

impl Follows {
    fn of(git: &Git, head: &Head) -> Result<Option<Self>> {
        let Head::Branch(branch, id) = head else {
            return Ok(None);
        };
        let Some(upstream) = git.upstream(branch) else {
            return Ok(None);
        };
        let name = upstream.shorten().to_string();
        let mut counts = None;
        if let (Some(id), Some(mut found)) = (*id, git.repo.try_find_reference(upstream.as_ref())?)
        {
            let other = found.peel_to_id()?.detach();
            counts = Some(git.ahead_and_behind(id, other)?);
        }
        Ok(Some(Self { name, counts }))
    }
}

fn branch_line(git: &Git) -> Result<String> {
    let head = git.head()?;
    let mut line = match &head {
        Head::Detached(_) => return Ok("HEAD (no branch)".into()),
        Head::Branch(name, None) => format!("No commits yet on {name}"),
        Head::Branch(name, Some(_)) => name.clone(),
    };
    if let Some(follows) = Follows::of(git, &head)? {
        line += &format!("...{}", follows.name);
        match follows.counts {
            None => line += " [gone]",
            Some((0, 0)) => {}
            Some((ahead, 0)) => line += &format!(" [ahead {ahead}]"),
            Some((0, behind)) => line += &format!(" [behind {behind}]"),
            Some((ahead, behind)) => line += &format!(" [ahead {ahead}, behind {behind}]"),
        }
    }
    Ok(line)
}

fn changed(text: Vec<u8>, changes: &[(String, &str)]) -> Vec<u8> {
    let replace = |text: Vec<u8>, (old, new): &(String, &str)| text.replace(old, new);
    changes.iter().fold(text, replace)
}

/// What is said about the branch that the current one follows.
pub fn follows_text(git: &Git, head: &Head) -> Result<String> {
    let Some(Follows { name, counts }) = Follows::of(git, head)? else {
        return Ok(String::new());
    };
    let hints = git.flag("advice.statusHints", true);
    let hint = |text: &str| {
        if hints {
            format!("  ({text})\n")
        } else {
            String::new()
        }
    };
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    Ok(match counts {
        None if head.id().is_none() => String::new(),
        None => {
            format!("Your branch is based on '{name}', but the upstream is gone.\n")
                + &hint("use \"git branch --unset-upstream\" to fixup")
        }
        Some((0, 0)) => format!("Your branch is up to date with '{name}'.\n"),
        Some((ahead, 0)) => {
            let commits = format!("{ahead} commit{}", plural(ahead));
            format!("Your branch is ahead of '{name}' by {commits}.\n")
                + &hint("use \"git push\" to publish your local commits")
        }
        Some((0, behind)) => {
            let commits = format!("{behind} commit{}", plural(behind));
            format!("Your branch is behind '{name}' by {commits}, and can be fast-forwarded.\n")
                + &hint("use \"git pull\" to update your local branch")
        }
        Some((ahead, behind)) => {
            format!(
                "Your branch and '{name}' have diverged,\n\
                 and have {ahead} and {behind} different commits each, respectively.\n"
            ) + &hint("use \"git pull\" if you want to integrate the remote branch with yours")
        }
    })
}

/// The format for people, which `git commit` also uses.
pub fn long(git: &Git, state: &State, untracked: Untracked, out: &mut Vec<u8>) -> Result {
    let hints = git.flag("advice.statusHints", true);
    write_long(git, state, untracked, hints, "No commits yet", out)
}

/// The same for the comments below the message of a commit, which have no advice.
pub fn long_for_commit(git: &Git, state: &State, out: &mut Vec<u8>) -> Result {
    write_long(git, state, Untracked::Normal, false, "Initial commit", out)
}

fn write_long(
    git: &Git,
    state: &State,
    untracked: Untracked,
    hints: bool,
    without_commits: &str,
    out: &mut Vec<u8>,
) -> Result {
    let head = git.head()?;
    // Restoring would lose what is being merged or picked.
    let is_merging = matches!(
        git.repo.state(),
        Some(InProgress::Merge | InProgress::CherryPick | InProgress::CherryPickSequence)
    );
    match &head {
        Head::Branch(name, _) => writeln!(out, "On branch {name}")?,
        Head::Detached(_) if git.is_rebasing() => {}
        Head::Detached(id) => writeln!(out, "{}", git.detached_at(*id)?)?,
    }
    let follows = follows_text(git, &head)?;
    if !follows.is_empty() {
        writeln!(out, "{follows}")?;
    }
    git.write_progress(state, hints, out)?;
    if head.id().is_none() {
        writeln!(out, "\n{without_commits}\n")?;
    }
    let restore = match head.id() {
        Some(_) => "use \"git restore --staged <file>...\" to unstage",
        None => "use \"git rm --cached <file>...\" to unstage",
    };
    let hint = |out: &mut Vec<u8>, text: &str| -> Result {
        if hints {
            writeln!(out, "  ({text})")?;
        }
        Ok(())
    };
    let changes = |out: &mut Vec<u8>, changes: &[Change]| -> Result {
        for change in changes {
            let what = match change.letter {
                'A' => "new file:",
                'D' => "deleted:",
                'R' => "renamed:",
                'C' => "copied:",
                'T' => "typechange:",
                _ => "modified:",
            };
            write!(out, "\t{what:<12}")?;
            if let Some(from) = &change.from {
                write!(out, "{} -> ", git.shown(from.as_bstr()))?;
            }
            write!(out, "{}", git.shown(change.path.as_bstr()))?;
            match state
                .modules
                .get(&change.path)
                .filter(|_| change.after.is_none())
            {
                Some(inside) => writeln!(out, " ({})", inside.text())?,
                None => writeln!(out)?,
            }
        }
        writeln!(out)?;
        Ok(())
    };
    if !state.staged.is_empty() {
        writeln!(out, "Changes to be committed:")?;
        if !is_merging {
            hint(out, restore)?;
        }
        changes(out, &state.staged)?;
    }
    if !state.unmerged.is_empty() {
        writeln!(out, "Unmerged paths:")?;
        if !is_merging {
            hint(out, restore)?;
        }
        let is_deleted = |sides: &&str| sides.contains('D');
        hint(
            out,
            match (
                state.unmerged.values().any(is_deleted),
                state.unmerged.values().all(|sides| *sides == "DD"),
            ) {
                (false, _) => "use \"git add <file>...\" to mark resolution",
                (_, true) => "use \"git rm <file>...\" to mark resolution",
                _ => "use \"git add/rm <file>...\" as appropriate to mark resolution",
            },
        )?;
        for (path, sides) in &state.unmerged {
            let what = match *sides {
                "DD" => "both deleted:",
                "AU" => "added by us:",
                "UD" => "deleted by them:",
                "UA" => "added by them:",
                "DU" => "deleted by us:",
                "AA" => "both added:",
                _ => "both modified:",
            };
            writeln!(out, "\t{what:<17}{}", git.shown(path.as_bstr()))?;
        }
        writeln!(out)?;
    }
    if !state.unstaged.is_empty() {
        writeln!(out, "Changes not staged for commit:")?;
        let has_deleted = state.unstaged.iter().any(|change| change.letter == 'D');
        let add = if has_deleted { "add/rm" } else { "add" };
        hint(
            out,
            &format!("use \"git {add} <file>...\" to update what will be committed"),
        )?;
        hint(
            out,
            "use \"git restore <file>...\" to discard changes in working directory",
        )?;
        if state.modules.values().any(Inside::is_dirty) {
            hint(
                out,
                "commit or discard the untracked or modified content in submodules",
            )?;
        }
        changes(out, &state.unstaged)?;
    }
    let add = "use \"git add <file>...\" to include in what will be committed";
    let force = "use \"git add -f <file>...\" to include in what will be committed";
    for (title, text, paths) in [
        ("Untracked files:", add, &state.untracked),
        ("Ignored files:", force, &state.ignored),
    ] {
        if !paths.is_empty() {
            writeln!(out, "{title}")?;
            hint(out, text)?;
            for path in paths {
                writeln!(out, "\t{}", git.shown(path.as_bstr()))?;
            }
            writeln!(out)?;
        }
    }
    if untracked == Untracked::No && !state.staged.is_empty() {
        write!(out, "Untracked files not listed")?;
        writeln!(
            out,
            "{}",
            if hints {
                " (use -u option to show untracked files)"
            } else {
                ""
            }
        )?;
    }
    if state.staged.is_empty() {
        let said = if !state.unstaged.is_empty() || !state.unmerged.is_empty() {
            let hint = " (use \"git add\" and/or \"git commit -a\")";
            Some(("no changes added to commit", hint))
        } else if !state.untracked.is_empty() {
            let hint = " (use \"git add\" to track)";
            let text = "nothing added to commit but untracked files present";
            Some((text, hint))
        } else if head.id().is_none() {
            let hint = " (create/copy files and use \"git add\" to track)";
            Some(("nothing to commit", hint))
        } else if untracked == Untracked::No {
            Some(("nothing to commit", " (use -u to show untracked files)"))
        } else {
            writeln!(out, "nothing to commit, working tree clean")?;
            None
        };
        if let Some((text, hint)) = said {
            writeln!(out, "{text}{}", if hints { hint } else { "" })?;
        }
    }
    Ok(())
}
