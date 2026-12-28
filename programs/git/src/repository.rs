//! What all commands ask of a repository.

use gix::{
    ObjectId, Repository,
    bstr::{BStr, BString, ByteSlice},
};

use crate::{
    names,
    stop::{Result, fatal},
};

pub struct Git {
    pub repo: Repository,
    /// The current directory from the top of the working tree, empty or with `/` at the end.
    pub prefix: BString,
    /// Which changes inside of modules the user does not want to see.
    pub ignores: std::cell::Cell<Option<crate::inside::Ignored>>,
    pub attributes: crate::files::Attributes,
    pub objects: crate::objects::Objects,
    /// What of a file has to be the same as before, so that nobody has to read it.
    pub looks: gix::index::entry::stat::Options,
}

/// Where `HEAD` is.
pub enum Head {
    /// On a branch, with its short name. There is no commit before the first one.
    Branch(String, Option<ObjectId>),
    Detached(ObjectId),
}

impl Head {
    pub fn id(&self) -> Option<ObjectId> {
        match self {
            Self::Branch(_, id) => *id,
            Self::Detached(id) => Some(*id),
        }
    }
}

/// Says that there is no repository. The search ends where another file system begins.
fn not_found<T>() -> Result<T> {
    use std::os::unix::fs::MetadataExt;
    if let Some(name) = std::env::var_os("GIT_DIR") {
        return fatal(format!("not a git repository: '{}'", name.display()));
    }
    let here = std::env::current_dir()?;
    let device = |path: &std::path::Path| path.metadata().map(|facts| facts.dev()).ok();
    let own = device(&here);
    match here.ancestors().find(|above| device(above) != own) {
        Some(outside) => fatal(format!(
            "not a git repository (or any parent up to mount point {})\n\
             Stopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set).",
            outside.display()
        )),
        None => fatal("not a git repository (or any of the parent directories): .git"),
    }
}

/// Compares times of files with their nanoseconds. Otherwise, all files that were written in the same second as
/// the index would have to be read again by each command. If the index is on another volume, that one
/// could have a more exact clock than the files.
pub fn compare_exactly(repo: &mut Repository) -> gix::index::entry::stat::Options {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &std::path::Path| path.metadata().map(|facts| facts.dev()).ok();
    if let Some(top) = repo.workdir()
        && device(top) == device(repo.git_dir())
    {
        let name = &gix::config::tree::gitoxide::Core::USE_NSEC;
        // The repository gets it once this is dropped.
        let _ = repo.config_snapshot_mut().set_value(name, "true");
    }
    repo.stat_options().unwrap_or_default()
}

impl Git {
    /// Finds the repository of the current directory.
    pub fn open() -> Result<Self> {
        // Inside `.git` itself, `.` does not say that it is one, but the whole path does.
        let whole = || gix::discover(std::env::current_dir().ok()?).ok();
        let found = gix::discover_with_environment_overrides(".").ok();
        let is_given = std::env::var_os("GIT_DIR").is_some();
        let Some(mut repo) = found.or_else(|| if is_given { None } else { whole() }) else {
            return not_found();
        };
        let mut prefix = BString::default();
        if let Ok(Some(path)) = repo.prefix()
            && !path.as_os_str().is_empty()
        {
            prefix = gix::path::into_bstr(path)?.into_owned();
            prefix.push(b'/');
        }
        let looks = compare_exactly(&mut repo);
        Ok(Self {
            repo,
            looks,
            prefix,
            ignores: Default::default(),
            attributes: Default::default(),
            objects: Default::default(),
        })
    }

    /// Like `open`, for commands that need files to work on.
    pub fn with_files() -> Result<Self> {
        let git = Self::open()?;
        match git.repo.workdir() {
            Some(_) => Ok(git),
            None => fatal("this operation must be run in a work tree"),
        }
    }

    /// The index as it is in its file. What the library keeps can be older, because files that are
    /// written in the same moment have the same time.
    pub fn index_now(&self) -> Result<gix::index::File> {
        if self.repo.index_path().exists() {
            return Ok(self.repo.open_index()?);
        }
        let state = gix::index::State::new(self.repo.object_hash());
        Ok(gix::index::File::from_state(state, self.repo.index_path()))
    }

    pub fn head(&self) -> Result<Head> {
        let mut head = self.repo.head()?;
        let id = head.try_peel_to_id()?.map(gix::Id::detach);
        Ok(match (head.referent_name(), id) {
            (Some(name), id) => Head::Branch(name.shorten().to_string(), id),
            (None, Some(id)) => Head::Detached(id),
            (None, None) => return fatal("bad object HEAD"),
        })
    }

    pub fn flag(&self, name: &str, default: bool) -> bool {
        self.repo.config_snapshot().boolean(name).unwrap_or(default)
    }

    pub fn setting(&self, name: &str) -> Option<String> {
        let value = self.repo.config_snapshot().string(name)?;
        Some(value.to_str_lossy().into_owned())
    }

    /// The start of an identifier that only one object has.
    pub fn short(&self, id: ObjectId) -> String {
        use gix::prelude::ObjectIdExt;
        id.attach(&self.repo).shorten_or_id().to_string()
    }

    /// A name as it is shown to people: from the current directory, and in quotes if needed.
    pub fn shown(&self, name: &BStr) -> BString {
        let name = names::relative(name, self.prefix.as_bstr());
        names::quote(name.as_bstr(), self.flag("core.quotePath", true), false)
    }

    /// The branch that this one follows, as in `refs/remotes/origin/main`.
    pub fn upstream(&self, branch: &str) -> Option<gix::refs::FullName> {
        let name = gix::refs::FullName::try_from(format!("refs/heads/{branch}")).ok()?;
        let found = self
            .repo
            .branch_remote_tracking_ref_name(name.as_ref(), gix::remote::Direction::Fetch);
        found?.ok()
    }

    /// How many commits only the first and only the second has.
    pub fn ahead_and_behind(&self, one: ObjectId, other: ObjectId) -> Result<(usize, usize)> {
        let count = |tip, hidden| -> Result<usize> {
            let walk = self.repo.rev_walk([tip]).with_hidden([hidden]).all()?;
            Ok(walk.filter_map(|info| info.ok()).count())
        };
        Ok((count(one, other)?, count(other, one)?))
    }
}

/// What is under way, such as a merge.
impl Git {
    fn read(&self, name: &str) -> Option<String> {
        let text = std::fs::read(self.repo.git_dir().join(name)).ok()?;
        Some(String::from_utf8_lossy(&text).trim_end().to_owned())
    }

    /// Where a commit was checked out from, by the name of a reference if it was one.
    pub fn detached_at(&self, id: ObjectId) -> Result<String> {
        let log = self.read("logs/HEAD").unwrap_or_default();
        for line in log.lines().rev() {
            let Some((facts, message)) = line.split_once('\t') else {
                continue;
            };
            let moving = message.strip_prefix("checkout: moving from ");
            let Some((_, to)) = moving.and_then(|moving| moving.rsplit_once(" to ")) else {
                continue;
            };
            let there = facts.split(' ').nth(1).unwrap_or_default();
            let Ok(there) = ObjectId::from_hex(there.as_bytes()) else {
                continue;
            };
            let is_name = to != "HEAD" && matches!(self.repo.try_find_reference(to), Ok(Some(_)));
            let name = if is_name {
                let is_branch = self.reference(&format!("refs/heads/{to}")).is_some();
                let start = if is_branch { "refs/heads/" } else { "" };
                format!("{start}{to}")
            } else {
                self.short(there)
            };
            let word = if there == id { "at" } else { "from" };
            return Ok(format!("HEAD detached {word} {name}"));
        }
        Ok(String::from("Not currently on any branch."))
    }

    pub fn is_rebasing(&self) -> bool {
        self.repo.git_dir().join("rebase-merge").exists()
    }

    pub fn write_progress(
        &self,
        state: &crate::state::State,
        hints: bool,
        out: &mut Vec<u8>,
    ) -> Result {
        use gix::state::InProgress;
        use std::io::Write;
        let has_conflicts = !state.unmerged.is_empty();
        let lines: Vec<String> = match self.repo.state() {
            None => return Ok(()),
            Some(InProgress::Merge) if has_conflicts => vec![
                "You have unmerged paths.".into(),
                "  (fix conflicts and run \"git commit\")".into(),
                "  (use \"git merge --abort\" to abort the merge)".into(),
            ],
            Some(InProgress::Merge) => vec![
                "All conflicts fixed but you are still merging.".into(),
                "  (use \"git commit\" to conclude merge)".into(),
            ],
            Some(InProgress::CherryPick | InProgress::CherryPickSequence) => self.replaying(
                "CHERRY_PICK_HEAD",
                "cherry-pick",
                "cherry-picking",
                has_conflicts,
            ),
            Some(InProgress::Revert | InProgress::RevertSequence) => {
                self.replaying("REVERT_HEAD", "revert", "reverting", has_conflicts)
            }
            Some(InProgress::Bisect) => {
                let from = self.read("BISECT_START").unwrap_or_default();
                vec![
                    format!("You are currently bisecting, started from branch '{from}'."),
                    "  (use \"git bisect reset\" to get back to the original branch)".into(),
                ]
            }
            Some(InProgress::Rebase | InProgress::RebaseInteractive) => {
                self.rebasing(has_conflicts)
            }
            Some(InProgress::ApplyMailbox) => {
                let patch = std::fs::metadata(self.own("rebase-apply/patch"));
                let is_empty = patch.is_ok_and(|patch| patch.len() == 0);
                let mut lines = vec!["You are in the middle of an am session.".into()];
                if is_empty {
                    lines.push("The current patch is empty.".into());
                } else {
                    let how = "  (fix conflicts and then run \"git am --continue\")";
                    lines.push(how.into());
                }
                lines.push("  (use \"git am --skip\" to skip this patch)".into());
                if is_empty {
                    let how =
                        "  (use \"git am --allow-empty\" to record this patch as an empty commit)";
                    lines.push(how.into());
                }
                lines.push("  (use \"git am --abort\" to restore the original branch)".into());
                lines
            }
            Some(_) => return Ok(()),
        };
        for line in lines {
            if hints || !line.starts_with("  (") {
                writeln!(out, "{line}")?;
            }
        }
        writeln!(out)?;
        Ok(())
    }

    fn replaying(
        &self,
        file: &str,
        command: &str,
        doing: &str,
        has_conflicts: bool,
    ) -> Vec<String> {
        let id = self.read(file);
        let id = id.and_then(|id| ObjectId::from_hex(id.as_bytes()).ok());
        let mut lines = vec![match id {
            Some(id) => format!("You are currently {doing} commit {}.", self.short(id)),
            None => format!(
                "{} currently in progress.",
                if command == "revert" {
                    "Revert"
                } else {
                    "Cherry-pick"
                }
            ),
        }];
        lines.push(match has_conflicts {
            true => format!("  (fix conflicts and run \"git {command} --continue\")"),
            false if id.is_none() => format!("  (run \"git {command} --continue\" to continue)"),
            false => {
                format!("  (all conflicts fixed: run \"git {command} --continue\")")
            }
        });
        lines.push(format!(
            "  (use \"git {command} --skip\" to skip this patch)"
        ));
        lines.push(format!(
            "  (use \"git {command} --abort\" to cancel the {command} operation)"
        ));
        lines
    }

    fn rebasing(&self, has_conflicts: bool) -> Vec<String> {
        let branch = self.read("rebase-merge/head-name").unwrap_or_default();
        let branch = branch.trim_start_matches("refs/heads/").to_owned();
        let onto = self.read("rebase-merge/onto").unwrap_or_default();
        let onto = ObjectId::from_hex(onto.as_bytes()).map_or(onto, |id| self.short(id));
        let steps = |file: &str| -> Vec<String> {
            let text = self.read(file).unwrap_or_default();
            let lines = text
                .lines()
                .filter(|line| !line.starts_with('#') && !line.is_empty());
            lines.map(|line| self.shorten_step(line)).collect()
        };
        let (done, left) = (
            steps("rebase-merge/done"),
            steps("rebase-merge/git-rebase-todo"),
        );
        let mut lines = Vec::new();
        let is_interactive = self
            .repo
            .git_dir()
            .join("rebase-merge/interactive")
            .exists();
        if is_interactive {
            lines.insert(0, format!("interactive rebase in progress; onto {onto}"));
            let plural = |count: usize| if count == 1 { "" } else { "s" };
            if done.is_empty() {
                lines.push("No commands done.".into());
            } else {
                let count = done.len();
                lines.push(match count {
                    1 => "Last command done (1 command done):".into(),
                    _ => format!("Last commands done ({count} commands done):"),
                });
                let last = &done[count.saturating_sub(2)..];
                lines.extend(last.iter().map(|step| format!("   {step}")));
                if count > 2 {
                    lines.push("  (see more in file .git/rebase-merge/done)".into());
                }
            }
            if left.is_empty() {
                lines.push("No commands remaining.".into());
            } else {
                let count = left.len();
                lines.push(format!(
                    "Next command{0} to do ({count} remaining command{0}):",
                    plural(count)
                ));
                lines.extend(left.iter().take(2).map(|step| format!("   {step}")));
                lines.push("  (use \"git rebase --edit-todo\" to view and edit)".into());
            }
        }
        let on = format!("rebasing branch '{branch}' on '{onto}'.");
        if has_conflicts {
            lines.push(format!("You are currently {on}"));
            lines.push("  (fix conflicts and then run \"git rebase --continue\")".into());
            lines.push("  (use \"git rebase --skip\" to skip this patch)".into());
            lines.push("  (use \"git rebase --abort\" to check out the original branch)".into());
        } else if self.repo.git_dir().join("MERGE_MSG").exists() {
            lines.push(format!("You are currently {on}"));
            lines.push("  (all conflicts fixed: run \"git rebase --continue\")".into());
        } else {
            lines.push(format!("You are currently editing a commit while {on}"));
            lines.push("  (use \"git commit --amend\" to amend the current commit)".into());
            lines.push(
                "  (use \"git rebase --continue\" once you are satisfied with your changes)".into(),
            );
        }
        lines
    }

    /// A step of a rebase with a short identifier.
    fn shorten_step(&self, step: &str) -> String {
        let mut words: Vec<String> = step.splitn(3, ' ').map(str::to_owned).collect();
        if let Some(word) = words.get_mut(1)
            && let Ok(id) = ObjectId::from_hex(word.as_bytes())
        {
            *word = self.short(id);
        }
        words.join(" ")
    }

    /// Patterns from the command line, as seen from the top of the working tree. None are left
    /// if one of them covers everything.
    pub fn patterns(&self, words: &[String]) -> Result<Vec<BString>> {
        let mut patterns = Vec::new();
        for word in words {
            if word.starts_with(':') {
                patterns.push(BString::from(word.as_str()));
                continue;
            }
            let name = self.name(word)?;
            if name.is_empty() {
                return Ok(Vec::new());
            }
            let mut pattern = BString::from(":(top)");
            pattern.extend_from_slice(&name);
            patterns.push(pattern);
        }
        Ok(patterns)
    }

    /// The name of a file in the repository, given as seen from the current directory. The top
    /// itself has an empty one.
    pub fn name(&self, word: &str) -> Result<BString> {
        let top = self.repo.workdir().unwrap_or_else(|| self.repo.git_dir());
        let top = top.canonicalize()?;
        let outside = || {
            fatal(format!(
                "{word}: '{word}' is outside repository at '{}'",
                top.display()
            ))
        };
        let mut parts: Vec<&str> = Vec::new();
        let prefix = self.prefix.to_str_lossy();
        let inner = if word.starts_with('/') {
            // The directory can be known by another name, through a symbolic link.
            let whole = std::path::Path::new(word);
            let found = whole.ancestors().find_map(|start| {
                (start.canonicalize().ok()? == top).then(|| whole.strip_prefix(start).ok())?
            });
            match found.and_then(|rest| rest.to_str()) {
                Some(rest) => rest,
                None => return outside(),
            }
        } else {
            parts.extend(prefix.split('/').filter(|part| !part.is_empty()));
            word
        };
        for part in inner.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() {
                        return outside();
                    }
                }
                part => parts.push(part),
            }
        }
        let mut name = BString::from(parts.join("/"));
        if word.ends_with('/') && !name.is_empty() {
            name.push(b'/');
        }
        Ok(name)
    }

    /// How alike two files are, from 0 to 100.
    pub fn similarity(&self, one: ObjectId, other: ObjectId) -> Result<u32> {
        if one == other {
            return Ok(100);
        }
        let (one, other) = (self.repo.find_object(one)?, self.repo.find_object(other)?);
        Ok(names::similarity(&one.data, &other.data) * 100 / names::MOST_ALIKE)
    }
}

/// An extended regular expression, as `git log -E` and others take them.
pub fn extended_pattern(pattern: &str, ignore_case: bool) -> Result<ristux_programs::regex::Regex> {
    use ristux_programs::regex::{Options, Regex, Syntax};
    let options = Options {
        syntax: Syntax::Extended,
        ignore_case,
        ..Default::default()
    };
    Regex::new(pattern.as_bytes(), options).or_else(|why| fatal(format!("invalid regex: {why}")))
}

/// Reads a time such as `yesterday` or `2026-01-02`. What it does not understand means now, as
/// in Git.
pub fn time(text: &str) -> i64 {
    let now = ristux_programs::dates::now();
    if let Ok(time) = gix::date::parse(
        text,
        gix::date::ZonedDateTime::try_from(std::time::SystemTime::now()).ok(),
    ) {
        return time.seconds;
    }
    now
}

impl Git {
    /// The versions of a file with a conflict, with the file as it is now.
    pub fn sides_of_conflict(
        &self,
        pair: &crate::changes::Pair,
    ) -> Result<Option<crate::combined::Joined>> {
        let index = self.index_now()?;
        let mut parents = Vec::new();
        for stage in [
            gix::index::entry::Stage::Ours,
            gix::index::entry::Stage::Theirs,
        ] {
            let entry = index.entry_by_path_and_stage(pair.path(), stage);
            parents.push(entry.map(|entry| crate::changes::Side {
                path: pair.path().to_owned(),
                mode: entry.mode.bits(),
                id: Some(entry.id),
            }));
        }
        let result = pair.new.clone().filter(|side| side.mode != 0);
        if parents.iter().any(Option::is_none) {
            return Ok(None);
        }
        Ok(Some(crate::combined::Joined {
            parents,
            result,
            letters: "MM".into(),
        }))
    }
}
