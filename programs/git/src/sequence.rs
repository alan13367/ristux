//! `git cherry-pick` and `git revert`, and what they share with `git rebase`.

use std::io::{IsTerminal, Write};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    changes::Filter,
    commit::Also,
    index::Index,
    merge::{Favor, Labels, conflicts_text},
    pretty::Commit,
    repository::Git,
    revisions::{Order, Walk, sort, title_and_body},
    stop::{Result, Stop, fatal},
    trailers,
    words::{Known, Style, Words},
};

/// How a commit is done again, or undone.
#[derive(Clone, Copy, Default)]
pub struct Replay {
    pub is_revert: bool,
    /// Which parent of a merge counts, from 1.
    pub mainline: Option<usize>,
    pub favor: Favor,
    /// Says what happened only when there are conflicts.
    pub is_quiet: bool,
}

pub enum Outcome {
    Fits(ObjectId),
    Conflicts(Vec<BString>),
    /// Changes are in the way. It was said already.
    Blocked,
}

impl Git {
    /// The parent whose difference to the commit counts.
    pub fn parent_of(&self, commit: &Commit, mainline: Option<usize>) -> Result<Option<ObjectId>> {
        let id = commit.id;
        match (commit.parents.len(), mainline) {
            (0 | 1, None) => Ok(commit.parents.first().copied()),
            (_, None) => {
                eprintln!("error: commit {id} is a merge but no -m option was given.");
                Err(Stop::Status(128))
            }
            (_, Some(at)) => match commit.parents.get(at.wrapping_sub(1)) {
                Some(parent) => Ok(Some(*parent)),
                None => {
                    eprintln!("error: commit {id} does not have parent {at}");
                    Err(Stop::Status(128))
                }
            },
        }
    }

    /// Brings the changes of a commit into the index and the files, on top of the tree `ours`.
    pub fn replay(
        &self,
        index: &mut Index,
        commit: &Commit,
        ours: Option<ObjectId>,
        how: &Replay,
    ) -> Result<Outcome> {
        let parent = self.parent_of(commit, how.mainline)?;
        let parent = parent.map(|id| self.tree_of(id)).transpose()?;
        let title = title_and_body(commit.message.as_bstr()).0;
        let own = format!("{} ({title})", self.short(commit.id));
        let before = format!("parent of {own}");
        let (base, theirs, base_name, their_name) = match how.is_revert {
            true => (Some(commit.tree), parent, own, before),
            false => (parent, Some(commit.tree), before, own),
        };
        let labels = Labels {
            base: base_name,
            ours: "HEAD".into(),
            theirs: their_name,
        };
        let mut merged = self.merge_trees(base, ours, theirs, &labels, how.favor, 7)?;
        if !self.take_merged(index, ours, &merged, "merge")? {
            return Ok(Outcome::Blocked);
        }
        if !how.is_quiet || !merged.conflicts.is_empty() {
            let mut out = Vec::new();
            merged.report(&mut out)?;
            std::io::stdout().write_all(&out)?;
        }
        if merged.conflicts.is_empty() {
            return Ok(Outcome::Fits(merged.tree(self)?));
        }
        Ok(Outcome::Conflicts(merged.conflicts.into_keys().collect()))
    }

    /// Stops when files are still in conflict.
    pub fn refuse_unmerged_for(&self, index: &Index, doing: &str) -> Result {
        if index.unmerged().next().is_none() {
            return Ok(());
        }
        eprintln!("error: {doing} is not possible because you have unmerged files.");
        self.hint(
            "resolveConflict",
            "Fix them up in the work tree, and then use 'git add/rm <file>'\n\
             as appropriate to mark resolution and make a commit.",
        );
        Err(Stop::Status(128))
    }
}

const PICK: Known = Known {
    usage: "git cherry-pick [--edit] [-n] [-m <parent-number>] [-s] [-x] [--ff]
                       [-S[<keyid>]] <commit>...
   or: git cherry-pick (--continue | --skip | --abort | --quit)

    --quit                end revert or cherry-pick sequence
    --continue            resume revert or cherry-pick sequence
    --abort               cancel revert or cherry-pick sequence
    --skip                skip current commit and continue
    --[no-]cleanup <mode> how to strip spaces and #comments from message
    -n, --no-commit       don't automatically commit
    --commit              opposite of --no-commit
    -e, --[no-]edit       edit the commit message
    -s, --[no-]signoff    add a Signed-off-by trailer
    -m, --[no-]mainline <parent-number>
                          select mainline parent
    --[no-]rerere-autoupdate
                          update the index with reused conflict resolution if possible
    --[no-]strategy <strategy>
                          merge strategy
    -X, --[no-]strategy-option <option>
                          option for merge strategy
    -S, --[no-]gpg-sign[=<key-id>]
                          GPG sign commit
    -x                    append commit name
    --[no-]ff             allow fast-forward
    --[no-]allow-empty    preserve initially empty commits
    --[no-]allow-empty-message
                          allow commits with empty messages
    --[no-]keep-redundant-commits
                          deprecated: use --empty=keep instead
    --empty (stop|drop|keep)
                          how to handle commits that become empty
",
    options: "/quit /continue /abort /skip /cleanup= n/!no-commit /!commit e/edit s/signoff \
              m/mainline= /rerere-autoupdate /strategy= X/strategy-option= S/gpg-sign? x /ff \
              /allow-empty /allow-empty-message /keep-redundant-commits /empty=",
    style: Style::Usual,
};

const REVERT: Known = Known {
    usage: "git revert [--[no-]edit] [-n] [-m <parent-number>] [-s] [-S[<keyid>]] <commit>...
   or: git revert (--continue | --skip | --abort | --quit)

    --quit                end revert or cherry-pick sequence
    --continue            resume revert or cherry-pick sequence
    --abort               cancel revert or cherry-pick sequence
    --skip                skip current commit and continue
    --[no-]cleanup <mode> how to strip spaces and #comments from message
    -n, --no-commit       don't automatically commit
    --commit              opposite of --no-commit
    -e, --[no-]edit       edit the commit message
    -s, --[no-]signoff    add a Signed-off-by trailer
    -m, --[no-]mainline <parent-number>
                          select mainline parent
    --[no-]rerere-autoupdate
                          update the index with reused conflict resolution if possible
    --[no-]strategy <strategy>
                          merge strategy
    -X, --[no-]strategy-option <option>
                          option for merge strategy
    -S, --[no-]gpg-sign[=<key-id>]
                          GPG sign commit
    --[no-]reference      use the 'reference' format to refer to commits
",
    options: "/quit /continue /abort /skip /cleanup= n/!no-commit /!commit e/edit s/signoff \
                       m/mainline= /rerere-autoupdate /strategy= X/strategy-option= S/gpg-sign? \
                       /reference",
    style: Style::Usual,
};

pub fn cherry_pick(words: &[String]) -> Result {
    Series::run(&PICK.read(words)?, false)
}

pub fn revert(words: &[String]) -> Result {
    Series::run(&REVERT.read(words)?, true)
}

/// What to do about commits that change nothing any more.
#[derive(Clone, Copy, PartialEq)]
enum Empty {
    Stop,
    Drop,
    Keep,
}

/// Several commits that are picked or reverted.
struct Series {
    git: Git,
    replay: Replay,
    no_commit: bool,
    edit: Option<bool>,
    signs_off: bool,
    names_origin: bool,
    is_forward: bool,
    allows_empty: bool,
    empty: Empty,
}

/// The options that are kept while a series waits, with their names in the file.
const KEPT: [&str; 6] = [
    "no-commit",
    "signoff",
    "record-origin",
    "allow-ff",
    "allow-empty",
    "keep-redundant-commits",
];

impl Series {
    fn name(&self) -> &'static str {
        match self.replay.is_revert {
            true => "revert",
            false => "cherry-pick",
        }
    }

    /// Ends with the last line that Git has for all that does not work.
    fn failed<T>(&self) -> Result<T> {
        fatal(format!("{} failed", self.name()))
    }

    fn run(words: &Words, is_revert: bool) -> Result {
        let mut series = Self {
            git: Git::with_files()?,
            replay: Replay {
                is_revert,
                mainline: None,
                favor: favor_of(words),
                is_quiet: false,
            },
            no_commit: words.has("no-commit"),
            edit: words.state("edit"),
            signs_off: words.has("signoff"),
            names_origin: words.has("x"),
            is_forward: words.has("ff"),
            allows_empty: words.has("allow-empty"),
            empty: Empty::Stop,
        };
        if let Some(text) = words.value("mainline") {
            series.replay.mainline = match text.parse() {
                Ok(at) if at > 0 => Some(at),
                _ => {
                    let message = "option `mainline' expects a number greater than zero";
                    return Err(Stop::Error(message.into(), 129));
                }
            };
        }
        match words.value("empty") {
            Some("stop") | None => {}
            Some("drop") => series.empty = Empty::Drop,
            Some("keep") => series.empty = Empty::Keep,
            Some(other) => {
                let message = format!("invalid value for '--empty': '{other}'");
                return Err(Stop::Error(message, 129));
            }
        }
        if words.has("keep-redundant-commits") {
            series.empty = Empty::Keep;
        }
        series.allows_empty |= series.empty == Empty::Keep;
        for (is_used, name) in [
            (series.signs_off, "--signoff"),
            (series.no_commit, "--no-commit"),
            (series.names_origin, "-x"),
            (series.edit == Some(true), "--edit"),
        ] {
            if series.is_forward && is_used {
                return fatal(format!("cherry-pick: --ff cannot be used with {name}"));
            }
        }
        for (name, action) in [
            ("quit", Self::quit as fn(&mut Self) -> Result),
            ("continue", Self::go_on),
            ("abort", Self::abort),
            ("skip", Self::skip),
        ] {
            if words.has(name) {
                return action(&mut series);
            }
        }
        if words.operands.is_empty() {
            let known = if is_revert { &REVERT } else { &PICK };
            return Err(known.wrong(""));
        }
        let (list, is_single) = series.commits(words)?;
        if is_single {
            return series.pick(list[0]);
        }
        if series.git.own("sequencer").exists() {
            let name = series.name();
            eprintln!("error: {name} is already in progress");
            series.git.hint(
                "sequencerInUse",
                &format!("try \"git {name} (--continue | --abort | --quit)\""),
            );
            return series.failed();
        }
        let head = series.git.head()?.id();
        let head = head.unwrap_or(series.git.repo.object_hash().null());
        std::fs::create_dir_all(series.git.own("sequencer"))?;
        series
            .git
            .write_own("sequencer/head", format!("{head}\n"))?;
        series.keep_options()?;
        series.pick_all(&list)
    }

    /// The commits that are named, and whether it is just one by its name.
    fn commits(&self, words: &Words) -> Result<(Vec<ObjectId>, bool)> {
        let mut tips = Vec::new();
        for word in &words.operands {
            match self.git.read_tips(word)? {
                Some(found) => tips.extend(found),
                None => return fatal(format!("bad revision '{word}'")),
            }
        }
        let mut wanted = Vec::new();
        let mut hidden = Vec::new();
        for tip in &tips {
            let id = self.git.peel(tip.id)?;
            if self.git.kind(id)? != gix::objs::Kind::Commit {
                eprintln!(
                    "error: {}: can't {} a {}",
                    tip.word,
                    self.name(),
                    self.git.kind(id)?
                );
                return self.failed();
            }
            match tip.is_hidden {
                true => hidden.push(id),
                false => wanted.push(id),
            }
        }
        if hidden.is_empty() {
            let is_single = wanted.len() == 1;
            return Ok((wanted, is_single));
        }
        let mut all = Filter::new(&self.git, &[])?;
        let mut walk = Walk::new(&self.git, &mut all)?;
        walk.start(&wanted, &hidden)?;
        let mut list = Vec::new();
        while let Some(reached) = walk.next()? {
            list.push(reached);
        }
        let mut list: Vec<ObjectId> = sort(list, Order::Topology)
            .iter()
            .map(|one| one.id)
            .collect();
        if !self.replay.is_revert {
            list.reverse();
        }
        if list.is_empty() {
            eprintln!("error: empty commit set passed");
            return self.failed();
        }
        Ok((list, false))
    }

    /// Does the commits of a series, and remembers how far it came.
    fn pick_all(&self, list: &[ObjectId]) -> Result {
        let verb = if self.replay.is_revert {
            "revert"
        } else {
            "pick"
        };
        for (at, id) in list.iter().enumerate() {
            let mut todo = String::new();
            for id in &list[at..] {
                let commit = self.git.read_commit(*id)?;
                let title = title_and_body(commit.message.as_bstr()).0;
                todo += &format!("{verb} {} {title}\n", self.git.short(*id));
            }
            self.git.write_own("sequencer/todo", todo)?;
            self.remember_head()?;
            self.pick(*id)?;
        }
        self.forget_series();
        Ok(())
    }

    /// Notes where `HEAD` is, so that nobody loses commits that were made in between.
    fn remember_head(&self) -> Result {
        let head = self.git.head()?.id().map(|id| id.to_string());
        self.git
            .write_own("sequencer/abort-safety", head.unwrap_or_default() + "\n")
    }

    fn forget_series(&self) {
        // It is not there for a single commit.
        let _ = std::fs::remove_dir_all(self.git.own("sequencer"));
    }

    fn keep_options(&self) -> Result {
        let states = [
            self.no_commit,
            self.signs_off,
            self.names_origin,
            self.is_forward,
            self.allows_empty,
            self.empty == Empty::Keep,
        ];
        let mut text = String::new();
        for (name, _) in KEPT.iter().zip(states).filter(|(_, is_on)| *is_on) {
            text += &format!("\t{name} = true\n");
        }
        if let Some(edit) = self.edit {
            text += &format!("\tedit = {edit}\n");
        }
        if let Some(at) = self.replay.mainline {
            text += &format!("\tmainline = {at}\n");
        }
        match self.replay.favor {
            Favor::None | Favor::Union => {}
            Favor::Ours => text += "\tstrategy-option = ours\n",
            Favor::Theirs => text += "\tstrategy-option = theirs\n",
        }
        if text.is_empty() {
            return Ok(());
        }
        self.git
            .write_own("sequencer/opts", format!("[options]\n{text}"))
    }

    fn read_options(&mut self) {
        let text = std::fs::read_to_string(self.git.own("sequencer/opts")).unwrap_or_default();
        for line in text.lines() {
            let Some((name, value)) = line.trim().split_once(" = ") else {
                continue;
            };
            match name {
                "no-commit" => self.no_commit = true,
                "signoff" => self.signs_off = true,
                "record-origin" => self.names_origin = true,
                "allow-ff" => self.is_forward = true,
                "allow-empty" => self.allows_empty = true,
                "keep-redundant-commits" => self.empty = Empty::Keep,
                "edit" => self.edit = self.edit.or(Some(value == "true")),
                "mainline" => self.replay.mainline = value.parse().ok(),
                "strategy-option" if value == "ours" => self.replay.favor = Favor::Ours,
                "strategy-option" => self.replay.favor = Favor::Theirs,
                _ => {}
            }
        }
    }

    fn message(&self, commit: &Commit) -> Result<String> {
        let mut text = commit.message.to_str_lossy().into_owned();
        if self.replay.is_revert {
            let title = title_and_body(commit.message.as_bstr()).0;
            text = revert_title(&title.to_str_lossy());
            text += &format!("\n\nThis reverts commit {}", commit.id);
            if commit.parents.len() > 1
                && let Some(parent) = self.git.parent_of(commit, self.replay.mainline)?
            {
                text += &format!(", reversing\nchanges made to {parent}");
            }
            text += ".\n";
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        if self.names_origin {
            trailers::add(
                &mut text,
                &format!("(cherry picked from commit {})", commit.id),
            );
        }
        if self.signs_off {
            let who = self.git.person("COMMITTER")?;
            trailers::add(
                &mut text,
                &format!("Signed-off-by: {} <{}>", who.name, who.email),
            );
        }
        Ok(text)
    }

    fn pick(&self, id: ObjectId) -> Result {
        let git = &self.git;
        let name = self.name();
        let mut index = Index::read(git)?;
        let doing = if self.replay.is_revert {
            "Reverting"
        } else {
            "Cherry-picking"
        };
        if git.refuse_unmerged_for(&index, doing).is_err() {
            return self.failed();
        }
        let head = git.head()?.id();
        let head_tree = head.map(|id| git.tree_of(id)).transpose()?;
        let ours = match self.no_commit {
            true => Some(index.write_tree(git)?),
            false => head_tree,
        };
        if !self.no_commit && !git.staged(&index, head_tree)?.is_empty() {
            eprintln!("error: your local changes would be overwritten by {name}.");
            git.hint(
                "commitBeforeMerge",
                "commit your changes or stash them to proceed.",
            );
            return self.failed();
        }
        let commit = git.read_commit(id)?;
        let Ok(parent) = git.parent_of(&commit, self.replay.mainline) else {
            return self.failed();
        };
        let title = title_and_body(commit.message.as_bstr()).0;
        if self.is_forward && parent == head {
            let obstacles = git.go_to_tree(&mut index, head_tree, Some(commit.tree))?;
            if !obstacles.is_empty() {
                obstacles.report("merge");
                return self.failed();
            }
            index.write(git)?;
            return git.move_to("HEAD", id, &format!("{name}: fast-forward"));
        }
        let mut message = self.message(&commit)?;
        let outcome = git.replay(&mut index, &commit, ours, &self.replay)?;
        let mark = if self.replay.is_revert {
            "REVERT_HEAD"
        } else {
            "CHERRY_PICK_HEAD"
        };
        let tree = match outcome {
            Outcome::Blocked => return self.failed(),
            Outcome::Conflicts(paths) => {
                message += &conflicts_text(paths.iter());
                git.write_own("MERGE_MSG", message)?;
                if self.replay.is_revert || !self.no_commit {
                    git.write_own(mark, format!("{id}\n"))?;
                }
                let verb = if self.replay.is_revert {
                    "revert"
                } else {
                    "apply"
                };
                eprintln!("error: could not {verb} {}... {title}", git.short(id));
                git.hint("mergeConflict", &self.advice());
                return Err(Stop::Status(1));
            }
            Outcome::Fits(tree) => tree,
        };
        if self.no_commit {
            git.write_own("MERGE_MSG", message)?;
            if self.replay.is_revert {
                git.write_own(mark, format!("{id}\n"))?;
            }
            return Ok(());
        }
        let is_empty = Some(tree) == head_tree;
        if is_empty {
            let parent_tree = parent.map(|id| git.tree_of(id)).transpose()?;
            let was_empty = parent_tree == Some(commit.tree);
            if !was_empty && self.empty == Empty::Drop {
                eprintln!("dropping {id} {title} -- patch contents already upstream");
                return Ok(());
            }
            if !(self.allows_empty && was_empty || self.empty == Empty::Keep) {
                git.write_own("MERGE_MSG", message)?;
                if !self.replay.is_revert {
                    git.write_own(mark, format!("{id}\n"))?;
                }
                return crate::commit::run(&["--no-edit".into()]);
            }
        }
        let is_edited = self
            .edit
            .unwrap_or(self.replay.is_revert && std::io::stdin().is_terminal());
        let author = match self.replay.is_revert {
            true => git.person("AUTHOR")?,
            false => commit.author.clone(),
        };
        if is_edited {
            git.write_own("MERGE_MSG", message)?;
            let also = Also {
                author: Some(author),
                action: Some(action(name)),
                shows_date: true,
            };
            return crate::commit::run_with(&["--edit".into(), "--allow-empty".into()], &also);
        }
        let parents: Vec<ObjectId> = head.into_iter().collect();
        let new = git.make_commit(tree, &parents, &author, message.as_bytes())?;
        let title = title_and_body(message.as_bytes().as_bstr()).0;
        git.move_to("HEAD", new, &format!("{}: {title}", action(name)))?;
        git.forget_progress();
        git.hook("post-commit", &[], None)?;
        git.report_commit(new, true)
    }

    fn advice(&self) -> String {
        if self.no_commit {
            return "after resolving the conflicts, mark the corrected paths\n\
                    with 'git add <paths>' or 'git rm <paths>'\n\
                    Disable this message with \"git config advice.mergeConflict false\""
                .into();
        }
        let name = self.name();
        format!(
            "After resolving the conflicts, mark them with\n\
             \"git add/rm <pathspec>\", then run\n\
             \"git {name} --continue\".\n\
             You can instead skip this commit with \"git {name} --skip\".\n\
             To abort and get back to the state before \"git {name}\",\n\
             run \"git {name} --abort\".\n\
             Disable this message with \"git config advice.mergeConflict false\""
        )
    }

    fn quit(&mut self) -> Result {
        self.git.remove_own(&["CHERRY_PICK_HEAD", "REVERT_HEAD"]);
        self.forget_series();
        Ok(())
    }

    /// The commits of a series that are left. The first of them is the one that waits.
    fn left(&self) -> Result<Option<Vec<ObjectId>>> {
        let Ok(text) = std::fs::read_to_string(self.git.own("sequencer/todo")) else {
            return Ok(None);
        };
        let words = text.lines().filter_map(|line| line.split(' ').nth(1));
        Ok(Some(
            words
                .map(|word| self.git.commit(word))
                .collect::<Result<_>>()?,
        ))
    }

    fn waits(&self) -> bool {
        let is_there = |name: &str| self.git.own(name).exists();
        is_there("CHERRY_PICK_HEAD") || is_there("REVERT_HEAD")
    }

    fn go_on(&mut self) -> Result {
        let left = self.left()?;
        self.read_options();
        if !self.waits() && left.is_none() {
            eprintln!("error: no cherry-pick or revert in progress");
            return self.failed();
        }
        if self.waits() {
            let is_edited = self.edit.unwrap_or(std::io::stdin().is_terminal());
            let words: &[&str] = match is_edited {
                true => &[],
                false => &["--no-edit", "--cleanup=strip"],
            };
            let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
            crate::commit::run(&words)?;
        }
        match left {
            Some(left) => self.pick_all(left.get(1..).unwrap_or_default()),
            None => Ok(()),
        }
    }

    fn abort(&mut self) -> Result {
        let Ok(head) = std::fs::read_to_string(self.git.own("sequencer/head")) else {
            if !self.waits() {
                eprintln!("error: no cherry-pick or revert in progress");
                return self.failed();
            }
            let head = self.git.head()?.id();
            let mut words = vec!["--merge".to_owned()];
            words.extend(head.map(|id| id.to_string()));
            return crate::add::reset(&words);
        };
        let safe = std::fs::read_to_string(self.git.own("sequencer/abort-safety"));
        let safe = safe.unwrap_or_default();
        let now = self
            .git
            .head()?
            .id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        if safe.trim() == now {
            crate::add::reset(&["--merge".into(), head.trim().into()])?;
        } else {
            eprintln!("warning: You seem to have moved HEAD. Not rewinding, check your HEAD!");
        }
        self.git.remove_own(&["CHERRY_PICK_HEAD", "REVERT_HEAD"]);
        self.forget_series();
        Ok(())
    }

    fn skip(&mut self) -> Result {
        let mark = if self.replay.is_revert {
            "REVERT_HEAD"
        } else {
            "CHERRY_PICK_HEAD"
        };
        let left = self.left()?;
        if !self.git.own(mark).exists() {
            if left.is_none() {
                eprintln!("error: no {} in progress", self.name());
                return self.failed();
            }
            let safe = std::fs::read_to_string(self.git.own("sequencer/abort-safety"));
            let now = self.git.head()?.id().map(|id| id.to_string());
            if Some(safe.unwrap_or_default().trim()) != now.as_deref() {
                eprintln!("error: there is nothing to skip");
                let name = self.name();
                self.git.hint(
                    "resolveConflict",
                    &format!("have you committed already?\ntry \"git {name} --continue\""),
                );
                return self.failed();
            }
        }
        self.read_options();
        crate::add::reset(&["--merge".into()])?;
        match left {
            Some(left) => self.pick_all(left.get(1..).unwrap_or_default()),
            None => Ok(()),
        }
    }
}

/// What the log of `HEAD` says a command did.
pub fn action(name: &str) -> String {
    std::env::var("GIT_REFLOG_ACTION").unwrap_or(name.into())
}

/// The side that wins, from `-X ours` or `-X theirs`.
pub fn favor_of(words: &Words) -> Favor {
    let favor = |text: &str| match text.trim_start_matches('-') {
        "ours" => Some(Favor::Ours),
        "theirs" => Some(Favor::Theirs),
        _ => None,
    };
    words
        .values("strategy-option")
        .filter_map(favor)
        .last()
        .unwrap_or_default()
}

/// Undoing something that was undone is called applying it again.
fn revert_title(title: &str) -> String {
    match title.strip_prefix("Revert \"") {
        Some(rest) if !rest.starts_with("Revert \"") => format!("Reapply \"{rest}"),
        _ => format!("Revert \"{title}\""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_of_reverts() {
        assert_eq!(revert_title("A"), "Revert \"A\"");
        assert_eq!(revert_title("Revert \"A\""), "Reapply \"A\"");
        assert_eq!(revert_title("Reapply \"A\""), "Revert \"Reapply \"A\"\"");
    }
}
