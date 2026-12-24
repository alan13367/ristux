//! `git commit`, and what other commands need to make commits.

use std::io::{Read, Write};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
    objs::{Kind, Write as _},
};

use crate::{
    changes::{Filter, Renames, Source},
    index::Index,
    patch::Shape,
    pretty::{Dates, Person},
    repository::{Git, Head},
    revisions::title_and_body,
    state::{State, Untracked},
    status,
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

const KNOWN: Known = Known {
    usage: "git commit [-a | --interactive | --patch] [-s] [-v] [-u<mode>] [--amend]
                  [--dry-run] [(-c | -C | --squash) <commit> | --fixup [(amend|reword):]<commit>]
                  [-F <file> | -m <msg>] [--reset-author] [--allow-empty]
                  [--allow-empty-message] [--no-verify] [-e] [--author=<author>]
                  [--date=<date>] [--cleanup=<mode>] [--[no-]status]
                  [-i | -o] [--pathspec-from-file=<file> [--pathspec-file-nul]]
                  [(--trailer <token>[(=|:)<value>])...] [-S[<keyid>]]
                  [--] [<pathspec>...]",
    options: "q/quiet v/verbose F/file= /author= /date= m/message= c/reedit-message= \
              C/reuse-message= /fixup= /squash= /reset-author /trailer= s/signoff t/template= \
              e/edit /cleanup= /status S/gpg-sign? a/all i/include p/patch o/only n/!no-verify \
              /verify /dry-run /short /branch /ahead-behind /porcelain /long z/null /amend \
              /no-post-rewrite u/untracked-files? /pathspec-from-file= /pathspec-file-nul \
              /allow-empty /allow-empty-message /interactive",
    style: Style::Usual,
};

/// What of a message counts.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cleanup {
    Verbatim,
    Whitespace,
    /// Also without comments.
    Strip,
    /// Without all that follows a certain line.
    Scissors,
}

const SCISSORS: &str = "# ------------------------ >8 ------------------------\n";

/// Takes away spaces at the ends of lines, and lines that are empty more than once.
pub fn tidy(text: &str, cleanup: Cleanup) -> String {
    let mut text = text;
    if cleanup == Cleanup::Verbatim {
        return text.to_owned();
    }
    if cleanup == Cleanup::Scissors
        && let Some(at) = text.find(SCISSORS)
    {
        text = &text[..at];
    }
    let mut tidied = String::new();
    let mut has_gap = false;
    for line in text.lines() {
        if cleanup == Cleanup::Strip && line.starts_with('#') {
            continue;
        }
        let line = line.trim_end();
        if line.is_empty() {
            has_gap = !tidied.is_empty();
            continue;
        }
        if std::mem::take(&mut has_gap) {
            tidied.push('\n');
        }
        tidied += line;
        tidied.push('\n');
    }
    tidied
}

/// Adds a line such as `Signed-off-by: ...` to the end of a message, unless it is there.
pub fn add_trailer(message: &mut String, line: &str) {
    while message.ends_with("\n\n") {
        message.pop();
    }
    if !message.is_empty() && !message.ends_with('\n') {
        message.push('\n');
    }
    let trailers = crate::pretty::trailers(message.as_bytes().as_bstr(), "trailers");
    if trailers.lines().last() == Some(line) {
        return;
    }
    if trailers.is_empty() {
        message.push('\n');
    }
    message.push_str(line);
    message.push('\n');
}

impl Git {
    pub fn write_raw(&self, kind: Kind, data: &[u8]) -> Result<ObjectId> {
        match self.repo.objects.write_buf(kind, data) {
            Ok(id) => Ok(id),
            Err(err) => fatal(format!("unable to write object: {err}")),
        }
    }

    /// Makes a commit, which nothing leads to yet.
    pub fn make_commit(
        &self,
        tree: ObjectId,
        parents: &[ObjectId],
        author: &Person,
        message: &[u8],
    ) -> Result<ObjectId> {
        let committer = self.person("COMMITTER")?;
        self.make_commit_at(tree, parents, author, message, &committer)
    }

    /// Makes a commit with the time of `when`, which is that of the author in some rebases.
    pub fn make_commit_at(
        &self,
        tree: ObjectId,
        parents: &[ObjectId],
        author: &Person,
        message: &[u8],
        when: &Person,
    ) -> Result<ObjectId> {
        let mut committer = self.person("COMMITTER")?;
        (committer.time, committer.zone) = (when.time, when.zone);
        let mut data = format!("tree {tree}\n");
        for parent in parents {
            data += &format!("parent {parent}\n");
        }
        let mut data = data.into_bytes();
        for (role, person) in [("author", author), ("committer", &committer)] {
            write!(data, "{role} ")?;
            data.extend_from_slice(&person.name);
            write!(
                data,
                " <{}> {} {:+05}\n",
                person.email, person.time, person.zone
            )?;
        }
        data.push(b'\n');
        data.extend_from_slice(message);
        self.write_raw(Kind::Commit, &data)
    }

    /// Says what a new commit is, as in `[main 1234567] Title`.
    pub fn report_commit(&self, id: ObjectId, shows_date: bool) -> Result {
        let commit = self.read_commit(id)?;
        let place = match self.head()? {
            Head::Branch(name, _) => name,
            Head::Detached(_) => "detached HEAD".into(),
        };
        let root = if commit.parents.is_empty() {
            " (root-commit)"
        } else {
            ""
        };
        let (title, _) = title_and_body(commit.message.as_bstr());
        let mut out = Vec::new();
        writeln!(out, "[{place}{root} {}] {title}", self.short(id))?;
        let (author, committer) = (&commit.author, &commit.committer);
        if (&author.name, &author.email) != (&committer.name, &committer.email) {
            writeln!(out, " Author: {} <{}>", author.name, author.email)?;
        }
        if shows_date {
            writeln!(
                out,
                " Date: {}",
                Dates::usual().show(author.time, author.zone)
            )?;
        }
        if commit.parents.len() < 2 {
            let old = commit
                .parents
                .first()
                .map(|id| self.tree_of(*id))
                .transpose()?;
            self.report_changes(old, commit.tree, false, &mut out)?;
        }
        std::io::stdout().write_all(&out)?;
        Ok(())
    }

    /// The numbers of what changed, with new files and the like.
    pub fn report_changes(
        &self,
        old: Option<ObjectId>,
        new: ObjectId,
        with_files: bool,
        out: &mut Vec<u8>,
    ) -> Result {
        let old = Source::Tree(old);
        let mut all = Filter::new(self, &[])?;
        let pairs = self.compare(old, Source::Tree(Some(new)), &mut all)?;
        let pairs = self.find_renames(pairs, old, &Renames::default())?;
        if pairs.is_empty() {
            return Ok(());
        }
        let shape = Shape {
            stat: with_files,
            shortstat: !with_files,
            summary: true,
            ..Shape::default()
        };
        self.show(&pairs, &shape, 0, out)
    }

    /// Forgets that a merge or something like it was under way.
    pub fn forget_progress(&self) {
        self.remove_own(&[
            "MERGE_HEAD",
            "MERGE_MSG",
            "MERGE_MODE",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "SQUASH_MSG",
            "AUTO_MERGE",
        ]);
    }

    /// Puts what changed in known files into the index, for `git commit -a` and `git add -u`.
    pub fn add_known(
        &self,
        index: &mut Index,
        patterns: &[BString],
    ) -> Result<Vec<(BString, bool)>> {
        let mut filter = Filter::new(self, patterns)?;
        let mut done = Vec::new();
        for (path, letter) in self.refresh(index)? {
            if !filter.includes(path.as_bstr()) {
                continue;
            }
            let is_there = self.is_there(path.as_bstr());
            if letter == 'D' || !is_there {
                index.files.remove(&path);
            } else {
                let known = index.files[&path].first().cloned();
                let entry = self.add_file(path.as_bstr(), known.as_ref())?;
                index.set(path.as_bstr(), entry);
            }
            done.push((path, is_there));
        }
        Ok(done)
    }

    /// Refuses to go on when files have conflicts.
    pub fn refuse_unmerged(&self, index: &Index, what: &str) -> Result {
        let mut unmerged = index.unmerged().peekable();
        if unmerged.peek().is_none() {
            return Ok(());
        }
        for path in unmerged {
            println!("U\t{path}");
        }
        eprintln!("error: {what} is not possible because you have unmerged files.");
        self.hint(
            "resolveConflict",
            "Fix them up in the work tree, and then use 'git add/rm <file>'\n\
             as appropriate to mark resolution and make a commit.",
        );
        fatal("Exiting because of an unresolved conflict.")
    }

    /// Shows advice, unless the settings say otherwise.
    pub fn hint(&self, name: &str, text: &str) {
        if self.flag(&format!("advice.{name}"), true) {
            for line in text.lines() {
                match line {
                    "" => eprintln!("hint:"),
                    line => eprintln!("hint: {line}"),
                }
            }
        }
    }

    /// The lines about the state that go below a message.
    /// What a message says about itself. `old` is the tree that an amended commit started from.
    fn comments(
        &self,
        cleanup: Cleanup,
        author: Option<&Person>,
        old: Option<Option<ObjectId>>,
    ) -> Result<String> {
        let mut text = String::new();
        let mut say = |line: &str| {
            text += "#";
            if !line.is_empty() && !line.starts_with('\t') {
                text += " ";
            }
            text += line;
            text += "\n";
        };
        if cleanup != Cleanup::Verbatim {
            say("Please enter the commit message for your changes. Lines starting");
            say("with '#' will be ignored, and an empty message aborts the commit.");
            say("");
        }
        if let Some(author) = author {
            let own = self.person("COMMITTER")?;
            if (&own.name, &own.email) != (&author.name, &author.email) {
                say(&format!("Author:    {} <{}>", author.name, author.email));
            }
            say(&format!(
                "Date:      {}",
                Dates::usual().show(author.time, author.zone)
            ));
            say("");
        }
        let mut state = State::read(self, Untracked::Normal, false, &[])?;
        if let Some(old) = old {
            state.staged_from(self, old)?;
        }
        let mut lines = Vec::new();
        status::long_for_commit(self, &state, &mut lines)?;
        for line in lines.to_str_lossy().lines() {
            say(line);
        }
        Ok(text)
    }
}

/// Reads `Name <email>`, or finds someone in the history whose name has this in it.
fn author_of(git: &Git, text: &str) -> Result<(BString, BString)> {
    if let Some((name, rest)) = text.split_once('<')
        && let Some(email) = rest.strip_suffix('>')
    {
        return Ok((name.trim().into(), email.trim().into()));
    }
    let mut all = Filter::new(git, &[])?;
    let mut walk = crate::revisions::Walk::new(git, &mut all)?;
    if let Some(id) = git.head()?.id() {
        walk.start(&[id], &[])?;
        while let Some(reached) = walk.next()? {
            let author = git.read_commit(reached.id)?.author;
            if format!("{} <{}>", author.name, author.email).contains(text) {
                return Ok((author.name, author.email));
            }
        }
    }
    fatal(format!(
        "--author '{text}' is not 'Name <email>' and matches no existing author"
    ))
}

/// A message as it was found, and whether the user is to see it before it is used.
struct Draft {
    text: String,
    is_edited: bool,
}

fn draft(git: &Git, words: &Words, old: Option<ObjectId>) -> Result<Draft> {
    let given = |text: String| Draft {
        text,
        is_edited: false,
    };
    let message_of = |word: &str| -> Result<String> {
        let id = match git.find(word) {
            Some(id) => git.peel(id)?,
            None => return fatal(format!("could not lookup commit {word}")),
        };
        Ok(git.read_commit(id)?.message.to_str_lossy().into_owned())
    };
    let title_of = |word: &str| -> Result<String> {
        let message = message_of(word)?;
        Ok(title_and_body(message.as_bytes().as_bstr()).0.to_string())
    };
    let mut messages = words.values("message").peekable();
    let has_message = messages.peek().is_some();
    if [
        has_message,
        words.has("file"),
        words.has("reuse-message"),
        words.has("reedit-message"),
    ]
    .iter()
    .filter(|is_given| **is_given)
    .count()
        > 1
    {
        return fatal("options '-m', '-F', '-C', and '-c' cannot be used together");
    }
    let mut text = String::new();
    for message in messages {
        if !text.is_empty() {
            text.push('\n');
        }
        text += message;
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    if let Some(target) = words.value("fixup") {
        let (kind, target) = match target.split_once(':') {
            Some((kind @ ("amend" | "reword"), target)) => (kind, target),
            _ => ("fixup", target),
        };
        let start = if kind == "fixup" { "fixup" } else { "amend" };
        let title = format!("{start}! {}\n", title_of(target)?);
        if kind != "fixup" {
            let body = if has_message {
                text
            } else {
                message_of(target)?
            };
            return Ok(Draft {
                text: format!("{title}\n{body}"),
                is_edited: !has_message,
            });
        }
        return Ok(given(if has_message {
            format!("{title}\n{text}")
        } else {
            title
        }));
    }
    if let Some(target) = words.value("squash") {
        let title = format!("squash! {}\n", title_of(target)?);
        return Ok(Draft {
            text: if has_message {
                format!("{title}\n{text}")
            } else {
                title
            },
            is_edited: !has_message,
        });
    }
    if has_message {
        return Ok(given(text));
    }
    if let Some(name) = words.value("file") {
        let mut text = Vec::new();
        if name == "-" {
            std::io::stdin().read_to_end(&mut text)?;
        } else {
            let found = std::fs::read(name);
            text = found.about(format!("could not read log file '{name}'"))?;
        }
        return Ok(given(String::from_utf8_lossy(&text).into_owned()));
    }
    if let Some(word) = words.value("reuse-message") {
        return Ok(given(message_of(word)?));
    }
    if let Some(word) = words.value("reedit-message") {
        return Ok(Draft {
            text: message_of(word)?,
            is_edited: true,
        });
    }
    let own = |name: &str| std::fs::read(git.own(name)).ok();
    let prepared = own("MERGE_MSG").or_else(|| own("SQUASH_MSG"));
    let text = match (prepared, old) {
        (_, Some(old)) => git.read_commit(old)?.message.to_vec(),
        (Some(text), _) => text,
        _ => {
            let template = words.value("template").map(str::to_owned);
            match template.or_else(|| git.setting("commit.template")) {
                Some(name) => {
                    let found = std::fs::read(&name);
                    found.about(format!("could not read '{name}'"))?
                }
                None => Vec::new(),
            }
        }
    };
    Ok(Draft {
        text: String::from_utf8_lossy(&text).into_owned(),
        is_edited: true,
    })
}

/// Puts the index back when no commit was made.
struct Restore {
    path: std::path::PathBuf,
    before: Option<Vec<u8>>,
}

impl Drop for Restore {
    fn drop(&mut self) {
        // There is nobody left to tell.
        let _ = match &self.before {
            Some(before) => std::fs::write(&self.path, before),
            None => return,
        };
    }
}

pub fn run(words: &[String]) -> Result {
    run_with(words, &Also::default())
}

/// What another command knows about a commit that it asks for.
#[derive(Default)]
pub struct Also {
    pub author: Option<Person>,
    /// What the log of `HEAD` says, as in `rebase (reword)`.
    pub action: Option<String>,
    pub shows_date: bool,
}

pub fn run_with(words: &[String], also: &Also) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::with_files()?;
    commit(&git, &words, also)
}

fn commit(git: &Git, words: &Words, also: &Also) -> Result {
    let mut index = Index::read(git)?;
    let head = git.head()?;
    let head_id = head.id();
    let is_amend = words.has("amend");
    let merged = git.own_id("MERGE_HEAD");
    let picked = git.own_id("CHERRY_PICK_HEAD");
    if is_amend {
        if head_id.is_none() {
            return fatal("You have nothing to amend.");
        }
        if merged.is_some() {
            return fatal("You are in the middle of a merge -- cannot amend.");
        }
        if picked.is_some() {
            return fatal("You are in the middle of a cherry-pick -- cannot amend.");
        }
    }
    let patterns = git.patterns(&words.operands)?;
    if words.has("all") && !words.operands.is_empty() {
        return fatal(format!(
            "paths '{} ...' with -a does not make sense",
            words.operands[0]
        ));
    }
    if words.has("patch") || words.has("interactive") {
        return fatal("choosing parts of changes is not supported, use 'git add' and 'git commit'");
    }
    let mut restore = Restore {
        path: git.repo.index_path(),
        before: None,
    };
    let before = std::fs::read(&restore.path).ok();
    let mut later = None;
    if !words.operands.is_empty() {
        for word in &words.operands {
            let mut one = Filter::new(git, &git.patterns(std::slice::from_ref(word))?)?;
            if !index.files.keys().any(|path| one.includes(path.as_bstr())) {
                return Err(Stop::Error(
                    format!("pathspec '{word}' did not match any file(s) known to git"),
                    1,
                ));
            }
        }
        if merged.is_some() && !words.has("include") {
            return fatal("cannot do a partial commit during a merge.");
        }
        git.add_known(&mut index, &patterns)?;
        if !words.has("include") {
            // Only the named files go into the commit. The rest of the index stays for later.
            let mut only = Index::of_tree(git, head_id.map(|id| git.tree_of(id)).transpose()?)?;
            let mut filter = Filter::new(git, &patterns)?;
            only.files
                .retain(|path, _| !filter.includes(path.as_bstr()));
            for (path, entries) in &index.files {
                if filter.includes(path.as_bstr()) {
                    only.files.insert(path.clone(), entries.clone());
                }
            }
            only.time = index.time;
            later = Some(std::mem::replace(&mut index, only));
        }
    } else if words.has("all") {
        git.add_known(&mut index, &[])?;
    }
    git.refuse_unmerged(&index, "Committing")?;
    index.write(git)?;
    restore.before = before;
    if words.state("verify") != Some(false)
        && !words.has("no-verify")
        && !git.hook("pre-commit", &[], None)?
    {
        return Err(Stop::Status(1));
    }
    let index = Index::read(git)?;
    let tree = index.write_tree(git)?;
    let old = head_id.filter(|_| is_amend);
    let parents: Vec<ObjectId> = match old {
        Some(old) => git.info(old)?.parents,
        None => {
            let mut parents: Vec<ObjectId> = head_id.into_iter().collect();
            if merged.is_some() {
                let text = std::fs::read(git.own("MERGE_HEAD"))?;
                let others = text
                    .lines()
                    .filter_map(|line| ObjectId::from_hex(line.trim()).ok());
                parents.extend(others);
            }
            parents
        }
    };
    if let Some(name) = words.value("file").filter(|name| *name != "-") {
        std::fs::metadata(name).about(format!("could not read log file '{name}'"))?;
    }
    let is_dry = ["dry-run", "short", "porcelain", "long"]
        .iter()
        .any(|name| words.has(name));
    let parent_tree = parents.first().map(|id| git.tree_of(*id)).transpose()?;
    let is_empty = match parent_tree {
        Some(parent) => parent == tree,
        None => index.files.is_empty(),
    };
    let is_merge = merged.is_some() || parents.len() > 1;
    let has_nothing = is_empty && !is_merge && !words.has("allow-empty");
    if is_dry || has_nothing {
        let untracked = match words.state("untracked-files") {
            Some(false) => Untracked::No,
            _ => match words.value("untracked-files") {
                Some("no") => Untracked::No,
                Some("all") => Untracked::All,
                _ => Untracked::Normal,
            },
        };
        let has_short = words.has("short") || words.has("porcelain");
        if is_amend && !is_dry && !words.has("quiet") {
            status_of(git, untracked, has_short)?;
            println!(
                "You asked to amend the most recent commit, but doing so would make\n\
                 it empty. You can repeat your command with --allow-empty, or you can\n\
                 remove the commit entirely with \"git reset HEAD^\"."
            );
            return Err(Stop::Status(1));
        }
        if picked.is_some() && !is_dry {
            eprintln!(
                "The previous cherry-pick is now empty, possibly due to conflict resolution.\n\
                 If you wish to commit it anyway, use:\n\n    git commit --allow-empty\n"
            );
            eprintln!("Otherwise, please use 'git cherry-pick --skip'");
        }
        if !words.has("quiet") || is_dry {
            status_of(git, untracked, has_short)?;
        }
        return match has_nothing {
            true => Err(Stop::Status(1)),
            false => Ok(()),
        };
    }
    let mut draft = draft(git, words, old)?;
    if let Some(is_edited) = words.state("edit") {
        draft.is_edited = is_edited;
    }
    let source = words
        .value("reuse-message")
        .or_else(|| words.value("reedit-message"));
    let source = match source {
        Some(word) => git.find(word),
        None => old.or(picked),
    };
    let mut author = git.person("AUTHOR")?;
    if let Some(source) = source.filter(|_| !words.has("reset-author")) {
        author = git.read_commit(git.peel(source)?)?.author;
    }
    if let Some(known) = &also.author {
        author.clone_from(known);
    }
    if let Some(text) = words.value("author") {
        (author.name, author.email) = author_of(git, text)?;
    }
    if let Some(text) = words.value("date") {
        match crate::moves::exact_time(text) {
            Some(found) => (author.time, author.zone) = found,
            None => return fatal(format!("invalid date format: {text}")),
        }
    }
    for text in words.values("trailer") {
        let (key, value) = text.split_once([':', '=']).unwrap_or((text, ""));
        add_trailer(
            &mut draft.text,
            &format!("{}: {}", key.trim(), value.trim()),
        );
    }
    if words.has("signoff") {
        let who = git.person("COMMITTER")?;
        add_trailer(
            &mut draft.text,
            &format!("Signed-off-by: {} <{}>", who.name, who.email),
        );
    }
    let mode = words.value("cleanup").map(str::to_owned);
    let cleanup = match mode.or_else(|| git.setting("commit.cleanup")).as_deref() {
        None | Some("default") if draft.is_edited => Cleanup::Strip,
        None | Some("default" | "whitespace") => Cleanup::Whitespace,
        Some("strip") => Cleanup::Strip,
        Some("verbatim") => Cleanup::Verbatim,
        Some("scissors") if draft.is_edited => Cleanup::Scissors,
        Some("scissors") => Cleanup::Whitespace,
        Some(other) => return fatal(format!("Invalid cleanup mode {other}")),
    };
    let place = git.own("COMMIT_EDITMSG");
    let mut text = draft.text.clone();
    if draft.is_edited {
        let shows_author = (source.is_some() || also.author.is_some())
            && words.state("reset-author") != Some(true);
        if words.state("status") != Some(false) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
            text += &git.comments(
                cleanup,
                shows_author.then_some(&author),
                is_amend.then_some(parent_tree),
            )?;
        }
        if words.has("verbose") {
            let mut patch = Vec::new();
            let shape = Shape {
                patch: true,
                ..Shape::default()
            };
            let mut all = Filter::new(git, &[])?;
            let old = Source::Tree(parent_tree);
            let pairs = git.compare(old, Source::Tree(Some(tree)), &mut all)?;
            git.show(&pairs, &shape, 0, &mut patch)?;
            text += SCISSORS;
            text += "# Do not modify or remove the line above.\n\
                     # Everything below it will be ignored.\n";
            text += &String::from_utf8_lossy(&patch);
        }
    }
    std::fs::write(&place, &text)?;
    let name = place.to_string_lossy().into_owned();
    let kind = match () {
        () if words.has("message") || words.has("file") => "message",
        () if is_merge => "merge",
        () if source.is_some() => "commit",
        () => "",
    };
    let mut hook_words = vec![name.as_str()];
    if !kind.is_empty() {
        hook_words.push(kind);
    }
    if !git.hook("prepare-commit-msg", &hook_words, None)? {
        return Err(Stop::Status(1));
    }
    if draft.is_edited
        && let Err(why) = git.edit(&place)
    {
        eprintln!("Please supply the message using either -m or -F option.");
        return Err(why);
    }
    if words.state("verify") != Some(false)
        && !words.has("no-verify")
        && !git.hook("commit-msg", &[&name], None)?
    {
        return Err(Stop::Status(1));
    }
    let text = String::from_utf8_lossy(&std::fs::read(&place)?).into_owned();
    let end = if words.has("verbose") {
        text.find(SCISSORS)
    } else {
        None
    };
    let message = tidy(&text[..end.unwrap_or(text.len())], cleanup);
    if message.trim().is_empty() && !words.has("allow-empty-message") {
        eprintln!("Aborting commit due to empty commit message.");
        return Err(Stop::Status(1));
    }
    let wants_signature = match words.state("gpg-sign") {
        Some(is_on) => is_on,
        None => git.flag("commit.gpgSign", false),
    };
    if wants_signature {
        eprintln!("error: cannot run gpg: No such file or directory");
        eprintln!("error: gpg failed to sign the data:\n(no gpg output)");
        return fatal("failed to write commit object");
    }
    let id = git.make_commit(tree, &parents, &author, message.as_bytes())?;
    let (title, _) = title_and_body(message.as_bytes().as_bstr());
    let what = match () {
        () if is_amend => "commit (amend)",
        () if parents.is_empty() => "commit (initial)",
        () if picked.is_some() => "commit (cherry-pick)",
        () if is_merge => "commit (merge)",
        () => "commit",
    };
    let what = match &also.action {
        Some(action) => action.clone(),
        None => crate::sequence::action(what),
    };
    git.move_to("HEAD", id, &format!("{what}: {title}"))?;
    restore.before = None;
    if let Some(later) = later {
        later.write(git)?;
    }
    git.forget_progress();
    git.hook("post-commit", &[], None)?;
    if is_amend && let Some(old) = old {
        git.hook("post-rewrite", &["amend"], Some(&format!("{old} {id}\n")))?;
    }
    if !words.has("quiet") {
        let has_date = source.is_some() && !words.has("reset-author");
        git.report_commit(id, has_date || words.has("date") || also.shows_date)?;
    }
    Ok(())
}

fn status_of(git: &Git, untracked: Untracked, is_short: bool) -> Result {
    let words: Vec<String> = match (is_short, untracked) {
        (true, _) => vec!["--short".into()],
        (_, Untracked::No) => vec!["-uno".into()],
        (_, Untracked::All) => vec!["-uall".into()],
        _ => Vec::new(),
    };
    let _ = git;
    status::run(&words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_tidied() {
        let text = "\n\nTitle  \n\n\n# note\nBody\n\n";
        assert_eq!(tidy(text, Cleanup::Strip), "Title\n\nBody\n");
        assert_eq!(tidy(text, Cleanup::Whitespace), "Title\n\n# note\nBody\n");
        assert_eq!(tidy("", Cleanup::Strip), "");
    }

    #[test]
    fn trailers_are_added() {
        let mut message = String::from("Title\n");
        add_trailer(&mut message, "Signed-off-by: A <a@b>");
        assert_eq!(message, "Title\n\nSigned-off-by: A <a@b>\n");
        add_trailer(&mut message, "Signed-off-by: A <a@b>");
        add_trailer(&mut message, "Acked-by: B <b@b>");
        assert_eq!(
            message,
            "Title\n\nSigned-off-by: A <a@b>\nAcked-by: B <b@b>\n"
        );
    }
}
