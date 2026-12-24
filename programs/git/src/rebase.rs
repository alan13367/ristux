//! `git rebase`, which does commits again on top of others.
//!
//! What it still has to do is in `.git/rebase-merge`, in the same files as with Git, so that one can
//! go on with what the other began.

use std::{collections::HashMap, fs, io::Write, process::Command};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    changes::{Filter, Source},
    commit::{Also, Cleanup, run_with, tidy},
    index::Index,
    merge::{Favor, conflicts_text},
    patch::Shape,
    pretty::{Commit, Person},
    repository::{Git, Head},
    revisions::{Order, Walk, sort, title_and_body},
    sequence::{Outcome, Replay, action, favor_of},
    stop::{Result, Stop, error, fatal},
    trailers,
    words::{Known, Style, Words},
};

const KNOWN: Known = Known {
    usage: "git rebase [-i] [options] [--exec <cmd>] [--onto <newbase> | --keep-base] [<upstream> \
            [<branch>]]
   or: git rebase [-i] [options] [--exec <cmd>] [--onto <newbase>] --root [<branch>]
   or: git rebase --continue | --abort | --skip | --edit-todo",
    options: "/onto= /keep-base /verify q/quiet v/verbose n/no-stat /signoff \
              /committer-date-is-author-date /reset-author-date /ignore-date C= \
              /ignore-whitespace /whitespace= f/force-rebase /no-ff /!continue /!skip /!abort \
              /!quit /!edit-todo /!show-current-patch /apply m/merge i/interactive \
              /rerere-autoupdate /empty= k/keep-empty /autosquash /update-refs S/gpg-sign? \
              /autostash x/exec= /allow-empty-message r/rebase-merges? /fork-point s/strategy= \
              X/strategy-option= /root /reschedule-failed-exec /reapply-cherry-picks",
    style: Style::Usual,
};

/// The directory with what is left to do.
const PLACE: &str = "rebase-merge";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Verb {
    Pick,
    Reword,
    Edit,
    Squash,
    Fixup,
    Exec,
    Break,
    Drop,
    Noop,
}

const VERBS: [(Verb, &str, &str); 9] = [
    (Verb::Pick, "pick", "p"),
    (Verb::Reword, "reword", "r"),
    (Verb::Edit, "edit", "e"),
    (Verb::Squash, "squash", "s"),
    (Verb::Fixup, "fixup", "f"),
    (Verb::Exec, "exec", "x"),
    (Verb::Break, "break", "b"),
    (Verb::Drop, "drop", "d"),
    (Verb::Noop, "noop", "noop"),
];

const HELP: &str = "\
# Commands:
# p, pick <commit> = use commit
# r, reword <commit> = use commit, but edit the commit message
# e, edit <commit> = use commit, but stop for amending
# s, squash <commit> = use commit, but meld into previous commit
# f, fixup [-C | -c] <commit> = like \"squash\" but keep only the previous
#                    commit's log message, unless -C is used, in which case
#                    keep only this commit's message; -c is same as -C but
#                    opens the editor
# x, exec <command> = run command (the rest of the line) using shell
# b, break = stop here (continue rebase later with 'git rebase --continue')
# d, drop <commit> = remove commit
# l, label <label> = label current HEAD with a name
# t, reset <label> = reset HEAD to a label
# m, merge [-C <commit> | -c <commit>] <label> [# <oneline>]
#         create a merge commit using the original merge commit's
#         message (or the oneline, if no original merge commit was
#         specified); use -c <commit> to reword the commit message
# u, update-ref <ref> = track a placeholder for the <ref> to be updated
#                       to this position in the new commits. The <ref> is
#                       updated at the end of the rebase
#
# These lines can be re-ordered; they are executed from top to bottom.
#
# If you remove a line here THAT COMMIT WILL BE LOST.
#
";

/// One line of the list.
#[derive(Clone, Debug)]
struct Step {
    verb: Verb,
    id: Option<ObjectId>,
    /// `-C` or `-c` of a fixup.
    takes: Option<char>,
    /// The command to run, or the title of the commit.
    text: String,
}

impl Step {
    fn melds(&self) -> bool {
        matches!(self.verb, Verb::Squash | Verb::Fixup)
    }

    fn line(&self, name: impl Fn(ObjectId) -> String) -> String {
        let verb = VERBS
            .iter()
            .find(|known| known.0 == self.verb)
            .map_or("", |known| known.1);
        let mut line = verb.to_owned();
        if let Some(takes) = self.takes {
            line += &format!(" -{takes}");
        }
        if let Some(id) = self.id {
            line += &format!(" {}", name(id));
        }
        if !self.text.is_empty() {
            line += &format!(" {}", self.text);
        }
        line + "\n"
    }
}

/// Reads the list. Lines that are wrong are said, and nothing comes back then.
fn read_steps(git: &Git, text: &str) -> Option<Vec<Step>> {
    let mut steps: Vec<Step> = Vec::new();
    let mut is_wrong = false;
    for (at, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut wrong = |why: &str| {
            eprintln!("error: {why}");
            eprintln!("error: invalid line {}: {line}", at + 1);
            is_wrong = true;
        };
        let (word, rest) = line.split_once([' ', '\t']).unwrap_or((line, ""));
        let rest = rest.trim_start();
        let Some((verb, ..)) = VERBS
            .iter()
            .find(|known| word == known.1 || word == known.2)
        else {
            wrong(&format!("invalid command '{word}'"));
            continue;
        };
        let mut step = Step {
            verb: *verb,
            id: None,
            takes: None,
            text: rest.to_owned(),
        };
        if matches!(verb, Verb::Exec | Verb::Break | Verb::Noop) {
            if *verb == Verb::Exec && rest.is_empty() {
                wrong("missing arguments for exec");
                continue;
            }
            steps.push(step);
            continue;
        }
        let mut rest = rest;
        for (takes, option) in [('C', "-C "), ('c', "-c ")] {
            if let Some(after) = rest.strip_prefix(option).filter(|_| *verb == Verb::Fixup) {
                step.takes = Some(takes);
                rest = after.trim_start();
            }
        }
        let (name, title) = rest.split_once([' ', '\t']).unwrap_or((rest, ""));
        if name.is_empty() {
            wrong(&format!(
                "missing arguments for {}",
                VERBS[*verb as usize].1
            ));
            continue;
        }
        let found = git.find(name).and_then(|id| git.peel(id).ok());
        let Some(id) = found else {
            wrong(&format!("could not parse '{name}'"));
            continue;
        };
        step.id = Some(id);
        step.text = title.to_owned();
        let has_commit = steps.iter().any(|step| {
            matches!(step.verb, Verb::Pick | Verb::Reword | Verb::Edit) || step.melds()
        });
        if step.melds() && !has_commit && !git.own(&format!("{PLACE}/done")).exists() {
            let verb = VERBS[step.verb as usize].1;
            eprintln!("error: cannot '{verb}' without a previous commit");
            is_wrong = true;
        }
        steps.push(step);
    }
    (!is_wrong).then_some(steps)
}

pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::with_files()?;
    let actions = [
        "continue",
        "skip",
        "abort",
        "quit",
        "edit-todo",
        "show-current-patch",
    ];
    let Some(asked) = actions.into_iter().find(|name| words.has(name)) else {
        return start(git, &words);
    };
    if !git.is_rebasing() {
        return fatal("no rebase in progress");
    }
    let rebase = Rebase::read(git)?;
    match asked {
        "continue" => {
            rebase.finish_step()?;
            rebase.go()
        }
        "skip" => {
            let git = &rebase.git;
            let mut index = Index::read(git)?;
            let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
            git.reset_to_tree(&mut index, head)?;
            index.write(git)?;
            git.forget_progress();
            rebase.end_chain_without_last()?;
            rebase.go()
        }
        "abort" => rebase.abort(),
        "quit" => {
            rebase.return_changes(true)?;
            rebase.forget();
            Ok(())
        }
        "edit-todo" => rebase.edit_again(),
        _ => crate::log::show(&["REBASE_HEAD".into(), "--".into()]),
    }
}

/// What a rebase knows, also after a stop.
struct Rebase {
    git: Git,
    /// The branch, or `detached HEAD`.
    name: String,
    onto: ObjectId,
    /// Where the branch was.
    old: ObjectId,
    is_quiet: bool,
    is_verbose: bool,
    /// Commits are made again, even if they would stay the same.
    is_forced: bool,
    signs_off: bool,
    /// The time of the author becomes now.
    resets_date: bool,
    /// The time of the committer becomes that of the author.
    copies_date: bool,
    favor: Favor,
    /// Commits that change nothing any more are left out.
    drops_empty: bool,
    keeps_failed: bool,
}

/// Refuses to go on when there are changes. `what` is what was asked for.
pub fn need_clean(git: &Git, what: &str) -> Result {
    let index = Index::read(git)?;
    let mut changed = index.clone();
    let has_changes = !git.refresh(&mut changed)?.is_empty();
    let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
    let has_staged = !git.staged(&index, head)?.is_empty();
    match (has_changes, has_staged) {
        (false, false) => return Ok(()),
        (true, true) => {
            eprintln!("error: cannot {what}: You have unstaged changes.");
            eprintln!("error: additionally, your index contains uncommitted changes.");
        }
        (true, false) => eprintln!("error: cannot {what}: You have unstaged changes."),
        (false, true) => {
            eprintln!("error: cannot {what}: Your index contains uncommitted changes.");
        }
    }
    error("Please commit or stash them.")
}

/// The commit of the other branch from which this one started, also if that branch was rewritten.
pub fn fork_point(git: &Git, name: &str, head: ObjectId) -> Result<Option<ObjectId>> {
    let mut known: Vec<ObjectId> = Vec::new();
    for (id, _) in git.entries_of(name).unwrap_or_default() {
        if !known.contains(&id) && git.repo.has_object(id) {
            known.push(id);
        }
    }
    if known.is_empty() {
        return Ok(None);
    }
    let bases = git.repo.merge_bases_many(head, &known)?;
    Ok(match &bases[..] {
        // It has to be a place where the other branch really was.
        [one] if known.contains(&one.detach()) => Some(one.detach()),
        _ => None,
    })
}

fn no_upstream(branch: Option<&str>) -> Stop {
    println!(
        "{}\nPlease specify which branch you want to rebase against.\n\
         See git-rebase(1) for details.\n\n    git rebase '<branch>'\n",
        match branch {
            Some(_) => "There is no tracking information for the current branch.",
            None => "You are not currently on a branch.",
        }
    );
    if let Some(branch) = branch {
        println!(
            "If you wish to set tracking information for this branch you can do so with:\n\n    \
             git branch --set-upstream-to=<remote>/<branch> {branch}\n"
        );
    }
    Stop::Status(1)
}

fn start(git: Git, words: &Words) -> Result {
    if git.is_rebasing() {
        return fatal(
            "It seems that there is already a rebase-merge directory, and\n\
             I wonder if you are in the middle of another rebase.  If that is the\n\
             case, please try\n\tgit rebase (--continue | --abort | --skip)\n\
             If that is not the case, please\n\trm -fr \".git/rebase-merge\"\n\
             and run me again.  I am stopping in case you still have something\n\
             valuable there.\n",
        );
    }
    if words.has("apply")
        && !words
            .values("strategy-option")
            .next()
            .unwrap_or("")
            .is_empty()
    {
        return fatal("apply options and merge options cannot be used together");
    }
    if words.has("rebase-merges") {
        return fatal("keeping merges with --rebase-merges is not supported");
    }
    let is_root = words.has("root");
    let mut operands = words.operands.iter().map(String::as_str);
    let mut upstream = if is_root {
        None
    } else {
        operands.next().map(str::to_owned)
    };
    let branch = operands.next();
    if operands.next().is_some() {
        return Err(KNOWN.wrong(""));
    }
    let current = git.head()?;
    let own = match &current {
        Head::Branch(name, _) => Some(name.clone()),
        Head::Detached(_) => None,
    };
    let mut wants_fork = words.state("fork-point");
    if upstream.is_none() && !is_root {
        let found = own.as_ref().and_then(|name| git.upstream(name));
        match found {
            Some(name) => upstream = Some(name.shorten().to_string()),
            None => return Err(no_upstream(own.as_deref())),
        }
        wants_fork = wants_fork.or(Some(true));
    }
    if upstream.as_deref() == Some("-") {
        upstream = crate::switch::previous(&git, 1)?;
    }
    let base = match &upstream {
        Some(word) => match git.find(word).and_then(|id| git.peel(id).ok()) {
            Some(id) => Some(id),
            None => return fatal(format!("invalid upstream '{word}'")),
        },
        None => None,
    };
    let (name, old) = match branch {
        Some(word) => match (git.reference(&format!("refs/heads/{word}")), git.find(word)) {
            (Some(id), _) => (Some(word.to_owned()), id),
            (None, Some(id)) => (None, git.peel(id)?),
            _ => return fatal(format!("no such branch/commit '{word}'")),
        },
        None => match current.id() {
            Some(id) => (own.clone(), id),
            None => return fatal("No such ref: HEAD"),
        },
    };
    let onto_word = words.value("onto").map(str::to_owned);
    let mut onto_name = onto_word.clone().or(upstream.clone()).unwrap_or_default();
    let only_base = |one: ObjectId, other: ObjectId, word: &str| match git.bases(one, other)?[..] {
        [base] => Ok(base),
        [] => fatal(format!("'{word}': need exactly one merge base")),
        _ => fatal(format!("'{word}': need exactly one merge base with branch")),
    };
    let onto = match (&onto_word, base) {
        (Some(word), _) => match word.split_once("...") {
            Some((one, other)) => {
                let side = |word: &str| git.commit(if word.is_empty() { "HEAD" } else { word });
                only_base(side(one)?, side(other)?, word)?
            }
            None => match git.find(word).and_then(|id| git.peel(id).ok()) {
                Some(id) => id,
                None => return fatal(format!("Does not point to a valid commit '{word}'")),
            },
        },
        (None, Some(base)) if words.has("keep-base") => only_base(base, old, &onto_name)?,
        (None, Some(base)) => base,
        (None, None) => {
            // An empty commit, which only the first commit replaces.
            let tree = Index::of_tree(&git, None)?.write_tree(&git)?;
            let id = git.make_commit(tree, &[], &git.person("COMMITTER")?, b"")?;
            onto_name = id.to_string();
            id
        }
    };
    let mut exclude = base;
    if wants_fork == Some(true)
        && let Some(word) = &upstream
        && let Some(point) = fork_point(&git, word, old)?
    {
        exclude = Some(point);
    }
    if is_root && onto_word.is_some() {
        exclude = Some(onto);
    }
    let autostash = words
        .state("autostash")
        .unwrap_or(git.flag("rebase.autostash", false));
    let mut stashed = None;
    if autostash {
        if let Some(id) = crate::stash::put_aside(&git)? {
            println!("Created autostash: {}", git.short(id));
            stashed = Some(id);
        }
    } else {
        need_clean(&git, "rebase")?;
    }
    let is_interactive = words.has("interactive");
    let commands: Vec<&str> = words.values("exec").collect();
    let squashes = match words.state("autosquash") {
        Some(is_on) => is_on,
        None => is_interactive && git.flag("rebase.autoSquash", false),
    };
    let resets_date = words.has("reset-author-date") || words.has("ignore-date");
    let rebase = Rebase {
        name: name
            .as_ref()
            .map_or("detached HEAD".into(), |name| format!("refs/heads/{name}")),
        onto,
        old,
        is_quiet: words.has("quiet"),
        is_verbose: words.has("verbose"),
        is_forced: words.has("force-rebase")
            || words.has("no-ff")
            || words.has("signoff")
            || words.has("committer-date-is-author-date")
            || resets_date,
        signs_off: words.has("signoff"),
        resets_date,
        copies_date: words.has("committer-date-is-author-date"),
        favor: favor_of(words),
        drops_empty: match words.value("empty") {
            Some("keep") => false,
            _ => commands.is_empty() && !is_interactive || words.value("empty") == Some("drop"),
        },
        keeps_failed: words.has("reschedule-failed-exec"),
        git,
    };
    let git = &rebase.git;
    let ends_at_once = !is_root && !is_interactive && commands.is_empty() && !squashes;
    if ends_at_once && rebase.is_up_to_date(exclude)? {
        let shown = match &name {
            Some(name) => format!("Current branch {name}"),
            None => "HEAD".into(),
        };
        if !rebase.is_forced {
            if branch.is_some() && name != own {
                crate::switch::checkout(&["-q".into(), branch.unwrap_or_default().into()])?;
            }
            if let Some(id) = stashed {
                give_back(git, id, false)?;
            }
            if !rebase.is_quiet {
                println!("{shown} is up to date.");
            }
            return Ok(());
        }
        if !rebase.is_quiet {
            println!("{shown} is up to date, rebase forced.");
        }
    }
    if words.state("verify") != Some(false) {
        let mut hook_words: Vec<&str> = upstream.iter().map(String::as_str).collect();
        hook_words.extend(branch);
        if !git.hook("pre-rebase", &hook_words, None)? {
            return fatal("The pre-rebase hook refused to rebase.");
        }
    }
    let shows_stat = words.state("no-stat").map(|is_off| !is_off);
    if shows_stat.unwrap_or(rebase.is_verbose || git.flag("rebase.stat", false)) {
        rebase.show_stat(&onto_name)?;
    }
    let reapplies = words
        .state("reapply-cherry-picks")
        .unwrap_or(words.has("keep-base"));
    let mut steps = rebase.steps(exclude, base.filter(|_| !reapplies))?;
    if squashes {
        steps = rebase.arrange(steps)?;
    }
    if !commands.is_empty() {
        steps = with_commands(steps, &commands);
    }
    if steps.is_empty() {
        steps.push(Step {
            verb: Verb::Noop,
            id: None,
            takes: None,
            text: String::new(),
        });
    }
    fs::create_dir_all(git.own(PLACE))?;
    rebase.keep()?;
    if let Some(id) = stashed {
        rebase.write("autostash", format!("{id}\n"))?;
    }
    git.write_own("ORIG_HEAD", format!("{old}\n"))?;
    let mut list = rebase.list(&steps, |id| id.to_string());
    if is_interactive {
        let count = steps.len();
        let end = if count == 1 { "" } else { "s" };
        let from = exclude.unwrap_or(onto);
        let short: String = steps
            .iter()
            .map(|step| step.line(|id| git.short(id)))
            .collect();
        let text = format!(
            "{short}\n# Rebase {}..{} onto {} ({count} command{end})\n#\n{HELP}\
             # However, if you remove everything, the rebase will be aborted.\n#\n",
            git.short(from),
            git.short(old),
            git.short(onto),
        );
        rebase.write("git-rebase-todo", &text)?;
        rebase.write("git-rebase-todo.backup", &text)?;
        let place = git.own(&format!("{PLACE}/git-rebase-todo"));
        let edited = edit_steps(git, &place).and_then(|()| Ok(fs::read_to_string(&place)?));
        let edited = match edited {
            Ok(text) => text,
            Err(why) => {
                rebase.return_changes(false)?;
                rebase.forget();
                return Err(why);
            }
        };
        let is_blank = |line: &str| line.trim().is_empty() || line.trim_start().starts_with('#');
        if edited.lines().all(is_blank) {
            rebase.return_changes(false)?;
            rebase.forget();
            return error("nothing to do");
        }
        match read_steps(git, &edited) {
            Some(read) => {
                steps = read;
                list = rebase.list(&steps, |id| id.to_string());
            }
            None => {
                eprint!("{FIX}");
                rebase.write("end", format!("{}\n", steps.len()))?;
                rebase.leave(onto, &onto_name)?;
                return Err(Stop::Status(1));
            }
        }
    }
    // What would not change stays as it is.
    let mut from = onto;
    let mut skipped = 0;
    if !rebase.is_forced {
        for step in &steps {
            match (step.verb, step.id) {
                (Verb::Noop | Verb::Drop, _) => {}
                (Verb::Pick, Some(id)) if git.info(id)?.parents == [from] => from = id,
                _ => break,
            }
            skipped += 1;
        }
    }
    let done = rebase.list(&steps[..skipped], |id| id.to_string());
    if skipped > 0 {
        list = rebase.list(&steps[skipped..], |id| id.to_string());
    }
    rebase.write("git-rebase-todo", &list)?;
    rebase.write("done", done)?;
    rebase.write("msgnum", format!("{skipped}\n"))?;
    rebase.write("end", format!("{}\n", steps.len()))?;
    rebase.leave(from, &onto_name)?;
    rebase.go()
}

const FIX: &str = "You can fix this with 'git rebase --edit-todo' and then run 'git rebase \
                   --continue'.\nOr you can abort the rebase with 'git rebase --abort'.\n";

/// Lets the user change the list.
fn edit_steps(git: &Git, place: &std::path::Path) -> Result {
    let own = std::env::var("GIT_SEQUENCE_EDITOR")
        .ok()
        .filter(|text| !text.is_empty());
    let Some(editor) = own.or_else(|| git.setting("sequence.editor")) else {
        return git.edit(place);
    };
    if editor == ":" {
        return Ok(());
    }
    let mut command = Command::new("sh");
    command
        .args(["-c", &format!("{editor} \"$@\""), &editor])
        .arg(place);
    if command.status()?.success() {
        return Ok(());
    }
    error(format!("There was a problem with the editor '{editor}'."))
}

/// Puts commands behind each commit, and behind all that is melded into it.
fn with_commands(steps: Vec<Step>, commands: &[&str]) -> Vec<Step> {
    let mut all = Vec::new();
    let mut steps = steps.into_iter().peekable();
    while let Some(step) = steps.next() {
        all.push(step);
        if steps.peek().is_none_or(|next| !next.melds()) {
            all.extend(commands.iter().map(|command| Step {
                verb: Verb::Exec,
                id: None,
                takes: None,
                text: (*command).to_owned(),
            }));
        }
    }
    all
}

/// Applies changes that were put aside, or keeps them if they do not fit.
fn give_back(git: &Git, id: ObjectId, only_keeps: bool) -> Result {
    if !only_keeps && crate::stash::bring_back(git, id).is_ok() {
        eprintln!("Applied autostash.");
        return Ok(());
    }
    git.move_to("refs/stash", id, "autostash")?;
    match only_keeps {
        true => eprintln!("Autostash exists; creating a new stash entry."),
        false => eprintln!("Applying autostash resulted in conflicts."),
    }
    eprintln!(
        "Your changes are safe in the stash.\n\
         You can run \"git stash pop\" or \"git stash drop\" at any time."
    );
    Ok(())
}

/// The author in the form in which a shell could read it.
fn author_script(person: &Person) -> String {
    let quoted = |text: &BString| format!("'{}'", text.to_str_lossy().replace('\'', "'\\''"));
    format!(
        "GIT_AUTHOR_NAME={}\nGIT_AUTHOR_EMAIL={}\nGIT_AUTHOR_DATE='@{} {:+05}'\n",
        quoted(&person.name),
        quoted(&person.email),
        person.time,
        person.zone
    )
}

fn read_author(text: &str) -> Option<Person> {
    let value = |name: &str| {
        let line = text
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))?;
        let inner = line.strip_prefix('\'')?.strip_suffix('\'')?;
        Some(inner.replace("'\\''", "'"))
    };
    let date = value("GIT_AUTHOR_DATE")?;
    let (time, zone) = date.strip_prefix('@')?.split_once(' ')?;
    Some(Person {
        name: value("GIT_AUTHOR_NAME")?.into(),
        email: value("GIT_AUTHOR_EMAIL")?.into(),
        time: time.parse().ok()?,
        zone: zone.parse().ok()?,
    })
}

impl Rebase {
    fn read(git: Git) -> Result<Self> {
        let text = |name: &str| {
            let text = fs::read_to_string(git.own(&format!("{PLACE}/{name}")));
            text.map(|text| text.trim_end().to_owned()).ok()
        };
        let id = |name: &str| match text(name).map(|text| ObjectId::from_hex(text.as_bytes())) {
            Some(Ok(id)) => Ok(id),
            _ => fatal(format!("could not read '.git/{PLACE}/{name}'")),
        };
        Ok(Self {
            name: text("head-name").unwrap_or_default(),
            onto: id("onto")?,
            old: id("orig-head")?,
            is_quiet: text("quiet").is_some(),
            is_verbose: text("verbose").is_some(),
            is_forced: text("force-rebase").is_some(),
            signs_off: text("signoff").is_some(),
            resets_date: text("ignore_date").is_some(),
            copies_date: text("cdate_is_adate").is_some(),
            favor: match text("strategy_opts").as_deref() {
                Some(text) if text.contains("ours") => Favor::Ours,
                Some(text) if text.contains("theirs") => Favor::Theirs,
                _ => Favor::None,
            },
            drops_empty: text("drop_redundant_commits").is_some(),
            keeps_failed: text("reschedule-failed-exec").is_some(),
            git,
        })
    }

    fn write(&self, name: &str, text: impl AsRef<[u8]>) -> Result {
        self.git.write_own(&format!("{PLACE}/{name}"), text)
    }

    fn text(&self, name: &str) -> Option<String> {
        let text = fs::read(self.git.own(&format!("{PLACE}/{name}"))).ok()?;
        Some(String::from_utf8_lossy(&text).into_owned())
    }

    fn remove(&self, names: &[&str]) {
        for name in names {
            // Most of them are not there.
            let _ = fs::remove_file(self.git.own(&format!("{PLACE}/{name}")));
        }
    }

    fn keep(&self) -> Result {
        self.write("head-name", format!("{}\n", self.name))?;
        self.write("onto", format!("{}\n", self.onto))?;
        self.write("orig-head", format!("{}\n", self.old))?;
        let favor = match self.favor {
            Favor::None | Favor::Union => "",
            Favor::Ours => " '--ours'\n",
            Favor::Theirs => " '--theirs'\n",
        };
        for (is_on, name, text) in [
            (true, "interactive", ""),
            (self.is_quiet, "quiet", "\n"),
            (self.is_verbose, "verbose", ""),
            (self.is_forced, "force-rebase", ""),
            (self.signs_off, "signoff", "--signoff\n"),
            (self.resets_date, "ignore_date", ""),
            (self.copies_date, "cdate_is_adate", ""),
            (self.favor != Favor::None, "strategy_opts", favor),
            (self.drops_empty, "drop_redundant_commits", ""),
            (self.keeps_failed, "reschedule-failed-exec", ""),
            (!self.keeps_failed, "no-reschedule-failed-exec", ""),
        ] {
            if is_on {
                self.write(name, text)?;
            }
        }
        Ok(())
    }

    fn forget(&self) {
        // Leaving something behind would only show up as a rebase that never ends.
        if let Err(why) = fs::remove_dir_all(self.git.own(PLACE)) {
            eprintln!("warning: could not remove '.git/{PLACE}': {why}");
        }
        self.git.remove_own(&["REBASE_HEAD", "MERGE_MSG"]);
    }

    fn list(&self, steps: &[Step], name: impl Fn(ObjectId) -> String + Copy) -> String {
        steps.iter().map(|step| step.line(name)).collect()
    }

    fn action(&self, what: &str) -> String {
        format!("{} ({what})", action("rebase"))
    }

    /// Whether the branch already is a straight line on top of the new base.
    fn is_up_to_date(&self, exclude: Option<ObjectId>) -> Result<bool> {
        let git = &self.git;
        if git.bases(self.onto, self.old)? != [self.onto] {
            return Ok(false);
        }
        if let Some(exclude) = exclude
            && git.bases(exclude, self.old)? != [self.onto]
        {
            return Ok(false);
        }
        let mut at = self.old;
        while at != self.onto {
            match git.info(at)?.parents[..] {
                [parent] => at = parent,
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    fn show_stat(&self, onto_name: &str) -> Result {
        let git = &self.git;
        let base = git.bases(self.onto, self.old)?.first().copied();
        let mut out = Vec::new();
        if self.is_verbose {
            match base {
                Some(base) => writeln!(out, "Changes from {base} to {}:", self.onto)?,
                None => writeln!(out, "Changes to {onto_name}:")?,
            }
        }
        let old = base.map(|id| git.tree_of(id)).transpose()?;
        git.report_changes(old, git.tree_of(self.onto)?, true, &mut out)?;
        std::io::stdout().write_all(&out)?;
        Ok(())
    }

    /// The commits between two others, the oldest first, without merges.
    fn commits(&self, from: Option<ObjectId>, to: ObjectId) -> Result<Vec<ObjectId>> {
        let mut all = Filter::new(&self.git, &[])?;
        let mut walk = Walk::new(&self.git, &mut all)?;
        let hidden: Vec<ObjectId> = from.into_iter().collect();
        walk.start(&[to], &hidden)?;
        let mut list = Vec::new();
        while let Some(reached) = walk.next()? {
            list.push(reached);
        }
        let mut found = Vec::new();
        for reached in sort(list, Order::Topology).iter().rev() {
            if self.git.info(reached.id)?.parents.len() < 2 {
                found.push(reached.id);
            }
        }
        Ok(found)
    }

    /// The changes of a commit without the numbers of lines and without spaces.
    fn patch_of(&self, id: ObjectId) -> Result<(Vec<BString>, impl Fn() -> Result<Vec<u8>> + '_)> {
        let git = &self.git;
        let info = git.read_commit(id)?;
        let old = info
            .parents
            .first()
            .map(|id| git.tree_of(*id))
            .transpose()?;
        let mut all = Filter::new(git, &[])?;
        let pairs = git.compare(Source::Tree(old), Source::Tree(Some(info.tree)), &mut all)?;
        let paths = pairs.iter().map(|pair| pair.path().to_owned()).collect();
        let text = move || {
            let shape = Shape {
                patch: true,
                ..Shape::default()
            };
            let mut out = Vec::new();
            git.show(&pairs, &shape, 0, &mut out)?;
            let mut kept = Vec::new();
            for line in out.lines() {
                if !line.starts_with(b"@@") && !line.starts_with(b"index ") {
                    kept.extend(line.iter().filter(|sign| !sign.is_ascii_whitespace()));
                }
            }
            Ok(kept)
        };
        Ok((paths, text))
    }

    /// What there is to do. Changes that are upstream already are left out.
    fn steps(&self, exclude: Option<ObjectId>, upstream: Option<ObjectId>) -> Result<Vec<Step>> {
        let git = &self.git;
        let mut list = self.commits(exclude, self.old)?;
        let theirs = match upstream {
            Some(upstream) => self.commits(Some(self.old), upstream)?,
            None => Vec::new(),
        };
        let mut known: HashMap<Vec<BString>, Vec<ObjectId>> = HashMap::new();
        if !list.is_empty() {
            for id in theirs {
                known.entry(self.patch_of(id)?.0).or_default().push(id);
            }
        }
        let mut skipped = Vec::new();
        if !known.is_empty() {
            for id in &list {
                let (paths, patch) = self.patch_of(*id)?;
                let Some(others) = known.get(&paths).filter(|_| !paths.is_empty()) else {
                    continue;
                };
                let patch = patch()?;
                for other in others {
                    if self.patch_of(*other)?.1()? == patch {
                        skipped.push(*id);
                        break;
                    }
                }
            }
        }
        for id in &skipped {
            eprintln!(
                "warning: skipped previously applied commit {}",
                git.short(*id)
            );
        }
        if !skipped.is_empty() {
            git.hint(
                "skippedCherryPicks",
                "use --reapply-cherry-picks to include skipped commits\n\
                 Disable this message with \"git config advice.skippedCherryPicks false\"",
            );
        }
        list.retain(|id| !skipped.contains(id));
        let mut steps = Vec::new();
        for id in list {
            let commit = git.read_commit(id)?;
            let title = title_and_body(commit.message.as_bstr()).0;
            let parent = commit
                .parents
                .first()
                .map(|id| git.tree_of(*id))
                .transpose()?;
            let end = if parent == Some(commit.tree) {
                " # empty"
            } else {
                ""
            };
            steps.push(Step {
                verb: Verb::Pick,
                id: Some(id),
                takes: None,
                text: format!("{title}{end}"),
            });
        }
        Ok(steps)
    }

    /// Moves commits such as `fixup! Title` behind the ones that they belong to.
    fn arrange(&self, steps: Vec<Step>) -> Result<Vec<Step>> {
        let mut groups: Vec<Vec<Step>> = Vec::new();
        for mut step in steps {
            let mut title = step.text.as_str();
            let mut verb = None;
            while let Some((start, rest)) = title.split_once("! ") {
                let found = match start {
                    "fixup" => (Verb::Fixup, None),
                    "squash" => (Verb::Squash, None),
                    "amend" => (Verb::Fixup, Some('C')),
                    _ => break,
                };
                verb = verb.or(Some(found));
                title = rest.trim_start();
            }
            let title = title.to_owned();
            let target = match verb {
                None => None,
                Some(_) => {
                    let fits = |found: &dyn Fn(&Step) -> bool| {
                        groups.iter().position(|group| group.iter().any(found))
                    };
                    let id = Some(&title).filter(|title| !title.contains(' '));
                    let id = id.and_then(|title| self.git.find(title));
                    fits(&|other| other.text == title)
                        .or_else(|| id.and_then(|_| fits(&|other| other.id == id)))
                        .or_else(|| fits(&|other| other.text.starts_with(&title)))
                }
            };
            match (target, verb) {
                (Some(at), Some((verb, takes))) => {
                    (step.verb, step.takes) = (verb, takes);
                    groups[at].push(step);
                }
                _ => groups.push(vec![step]),
            }
        }
        Ok(groups.into_iter().flatten().collect())
    }

    /// Leaves the branch for the commit on which the others go.
    fn leave(&self, to: ObjectId, onto_name: &str) -> Result {
        let git = &self.git;
        let mut index = Index::read(git)?;
        let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
        let obstacles = git.go_to_tree(&mut index, head, Some(git.tree_of(to)?))?;
        if !obstacles.is_empty() {
            obstacles.report("checkout");
            self.return_changes(false)?;
            self.forget();
            return error("could not detach HEAD");
        }
        index.write(git)?;
        git.detach(
            to,
            &format!("{}: checkout {onto_name}", self.action("start")),
        )
    }

    fn return_changes(&self, only_keeps: bool) -> Result {
        let id = self.text("autostash");
        let id = id.and_then(|text| ObjectId::from_hex(text.trim().as_bytes()).ok());
        match id {
            Some(id) => give_back(&self.git, id, only_keeps),
            None => Ok(()),
        }
    }

    fn abort(&self) -> Result {
        let git = &self.git;
        let mut index = Index::read(git)?;
        git.reset_to_tree(&mut index, Some(git.tree_of(self.old)?))?;
        index.write(git)?;
        let message = format!("{}: returning to {}", self.action("abort"), self.name);
        match self.name.strip_prefix("refs/heads/") {
            Some(branch) => {
                git.move_to(&self.name, self.old, &message)?;
                git.attach(branch, &message)?;
            }
            None => git.detach(self.old, &message)?,
        }
        git.forget_progress();
        self.return_changes(false)?;
        self.forget();
        Ok(())
    }

    fn edit_again(&self) -> Result {
        let git = &self.git;
        let place = git.own(&format!("{PLACE}/git-rebase-todo"));
        let text = self.text("git-rebase-todo").unwrap_or_default();
        let shown = match read_steps(git, &text) {
            Some(steps) => self.list(&steps, |id| git.short(id)),
            None => {
                let lines = text
                    .lines()
                    .filter(|line| !line.starts_with('#') && !line.is_empty());
                lines.map(|line| format!("{line}\n")).collect()
            }
        };
        let text = format!(
            "{shown}\n{HELP}# You are editing the todo file of an ongoing interactive rebase.\n\
             # To continue rebase after editing, run:\n#     git rebase --continue\n#\n"
        );
        self.write("git-rebase-todo", text)?;
        edit_steps(git, &place)?;
        let text = fs::read_to_string(&place)?;
        let Some(steps) = read_steps(git, &text) else {
            eprint!("{FIX}");
            return Err(Stop::Status(1));
        };
        let done = self.text("done").unwrap_or_default();
        let done = done.lines().filter(|line| !line.is_empty()).count();
        self.write("end", format!("{}\n", done + steps.len()))?;
        self.write("git-rebase-todo", self.list(&steps, |id| id.to_string()))
    }

    /// Commits what the user did about the step that stopped.
    fn finish_step(&self) -> Result {
        let git = &self.git;
        let mut index = Index::read(git)?;
        let unmerged: Vec<BString> = index.unmerged().cloned().collect();
        for path in &unmerged {
            println!("{path}: needs merge");
        }
        if !unmerged.is_empty() || !git.refresh(&mut index)?.is_empty() {
            println!(
                "You must edit all merge conflicts and then\nmark them as resolved using git add"
            );
            return Err(Stop::Status(1));
        }
        let head = git.head()?.id();
        let head_tree = head.map(|id| git.tree_of(id)).transpose()?;
        let amended = self.text("amend");
        let is_same = amended
            .as_ref()
            .is_some_and(|id| ObjectId::from_hex(id.trim().as_bytes()).ok() == head);
        let is_clean = git.staged(&index, head_tree)?.is_empty();
        let is_melding = self
            .text("current-fixups")
            .is_some_and(|text| !text.is_empty());
        if is_clean && !(is_melding && is_same) {
            git.forget_progress();
            return Ok(());
        }
        if amended.is_some() && !is_same {
            return error(
                "\nYou have uncommitted changes in your working tree. Please, commit them\n\
                 first and then run 'git rebase --continue' again.",
            );
        }
        if is_melding && is_same {
            let Some(head) = head else {
                return fatal("could not read HEAD");
            };
            let tree = index.write_tree(git)?;
            return self.end_meld(head, tree);
        }
        let place = git.own(&format!("{PLACE}/message"));
        let mut words = vec![
            "--edit".to_owned(),
            "--cleanup=strip".into(),
            "--allow-empty".into(),
            "--no-verify".into(),
        ];
        if place.exists() {
            words.extend(["-F".into(), place.to_string_lossy().into_owned()]);
        }
        if is_same {
            words.push("--amend".into());
        }
        let author = self
            .text("author-script")
            .and_then(|text| read_author(&text));
        let also = Also {
            author: author.filter(|_| !is_same),
            action: Some(self.action("continue")),
            shows_date: false,
        };
        if let Err(why) = run_with(&words, &also) {
            eprintln!("error: could not commit staged changes.");
            return Err(match why {
                Stop::Status(_) => Stop::Status(1),
                why => why,
            });
        }
        Ok(())
    }

    /// Does all that is left.
    fn go(&self) -> Result {
        let git = &self.git;
        loop {
            let text = self.text("git-rebase-todo").unwrap_or_default();
            let Some(steps) = read_steps(git, &text) else {
                eprint!("{FIX}");
                return Err(Stop::Status(1));
            };
            let Some((step, rest)) = steps.split_first() else {
                break;
            };
            let number = |name: &str| {
                let text = self.text(name).unwrap_or_default();
                text.trim().parse::<usize>().unwrap_or(0)
            };
            self.write("git-rebase-todo", self.list(rest, |id| id.to_string()))?;
            let mut done = self.text("done").unwrap_or_default();
            done += &step.line(|id| id.to_string());
            self.write("done", done)?;
            let at = number("msgnum") + 1;
            self.write("msgnum", format!("{at}\n"))?;
            if !self.is_quiet {
                let end = if self.is_verbose { '\n' } else { '\r' };
                eprint!("Rebasing ({at}/{}){end}", number("end").max(at));
            }
            self.remove(&["message", "author-script", "stopped-sha", "amend"]);
            git.remove_own(&["REBASE_HEAD"]);
            if self.do_step(step, rest)? {
                return Ok(());
            }
        }
        self.finish()
    }

    fn clear_line(&self) {
        if !self.is_verbose && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
            eprint!("\r\x1b[K");
        }
    }

    fn finish(&self) -> Result {
        let git = &self.git;
        let Some(head) = git.head()?.id() else {
            return fatal("could not read HEAD");
        };
        if let Some(branch) = self.name.strip_prefix("refs/heads/") {
            let finish = self.action("finish");
            git.move_to(
                &self.name,
                head,
                &format!("{finish}: {} onto {}", self.name, self.onto),
            )?;
            git.attach(branch, &format!("{finish}: returning to {}", self.name))?;
        }
        if let Some(rewritten) = self.text("rewritten-list").filter(|text| !text.is_empty()) {
            git.hook("post-rewrite", &["rebase"], Some(&rewritten))?;
        }
        self.return_changes(false)?;
        if !self.is_quiet {
            self.clear_line();
            eprintln!("Successfully rebased and updated {}.", self.name);
        }
        self.forget();
        Ok(())
    }

    /// Notes which commit another one became.
    fn note(&self, old: ObjectId, new: ObjectId) -> Result {
        let mut text = self.text("rewritten-list").unwrap_or_default();
        text += &format!("{old} {new}\n");
        self.write("rewritten-list", text)
    }

    /// Does one step. Gives true when the user wanted to stop there.
    fn do_step(&self, step: &Step, rest: &[Step]) -> Result<bool> {
        let git = &self.git;
        match (step.verb, step.id) {
            (Verb::Break, _) => {
                self.clear_line();
                if let Some(id) = git.head()?.id() {
                    let title = title_and_body(git.read_commit(id)?.message.as_bstr()).0;
                    eprintln!("Stopped at {} ({title})", git.short(id));
                }
                Ok(true)
            }
            (Verb::Exec, _) => {
                self.clear_line();
                self.execute(step)?;
                Ok(false)
            }
            (Verb::Noop | Verb::Drop, _) | (_, None) => Ok(false),
            (_, Some(id)) => {
                let commit = git.read_commit(id)?;
                if step.melds() {
                    self.meld(step, &commit, rest)?;
                    return Ok(false);
                }
                self.pick(step, &commit)?;
                if step.verb != Verb::Edit {
                    return Ok(false);
                }
                let Some(head) = git.head()?.id() else {
                    return Ok(true);
                };
                self.write("amend", format!("{head}\n"))?;
                self.write("stopped-sha", format!("{id}\n"))?;
                self.write("message", &commit.message)?;
                git.write_own("REBASE_HEAD", format!("{id}\n"))?;
                let title = title_and_body(commit.message.as_bstr()).0;
                eprintln!(
                    "Stopped at {}...  {title}\nYou can amend the commit now, with\n\n  \
                     git commit --amend \n\nOnce you are satisfied with your changes, run\n\n  \
                     git rebase --continue",
                    git.short(id)
                );
                Ok(true)
            }
        }
    }

    fn execute(&self, step: &Step) -> Result {
        let git = &self.git;
        eprintln!("Executing: {}", step.text);
        let mut command = Command::new("sh");
        command.args(["-c", &step.text]);
        if let Some(top) = git.repo.workdir() {
            command.current_dir(top);
        }
        let status = command.status()?;
        let index = Index::read(git)?;
        let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
        let is_dirty =
            !git.staged(&index, head)?.is_empty() || !git.refresh(&mut index.clone())?.is_empty();
        if status.success() && !is_dirty {
            return Ok(());
        }
        if status.success() {
            eprintln!(
                "warning: execution succeeded: {}\nbut left changes to the index and/or the \
                 working tree.\nCommit or stash your changes, and then run\n\n  \
                 git rebase --continue\n\n",
                step.text
            );
            return Err(Stop::Status(1));
        }
        let dirt = match is_dirty {
            true => "and made changes to the index and/or the working tree.\n",
            false => "",
        };
        eprintln!(
            "warning: execution failed: {}\n{dirt}You can fix the problem, and then run\n\n  \
             git rebase --continue\n\n",
            step.text
        );
        if self.keeps_failed {
            let left = self.text("git-rebase-todo").unwrap_or_default();
            self.write("git-rebase-todo", step.line(|id| id.to_string()) + &left)?;
        }
        Err(Stop::Status(1))
    }

    /// Brings the changes of a commit into the index and the files. Stops at conflicts.
    fn apply(&self, step: &Step, commit: &Commit, message: &str) -> Result<ObjectId> {
        let git = &self.git;
        let mut index = Index::read(git)?;
        if git.refuse_unmerged_for(&index, "Rebasing").is_err() {
            return Err(Stop::Status(1));
        }
        let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
        let how = Replay {
            favor: self.favor,
            is_quiet: true,
            ..Replay::default()
        };
        let title = title_and_body(commit.message.as_bstr()).0;
        let short = git.short(commit.id);
        let paths = match git.replay(&mut index, commit, head, &how)? {
            Outcome::Fits(tree) => return Ok(tree),
            Outcome::Conflicts(paths) => paths,
            Outcome::Blocked => {
                // It is tried again once the files are out of the way.
                let left = self.text("git-rebase-todo").unwrap_or_default();
                self.write("git-rebase-todo", step.line(|id| id.to_string()) + &left)?;
                let done = self.text("done").unwrap_or_default();
                let kept: Vec<&str> = done.lines().collect();
                let kept = kept
                    .split_last()
                    .map_or(String::new(), |(_, kept)| kept.join("\n"));
                self.write("done", if kept.is_empty() { kept } else { kept + "\n" })?;
                let at = self
                    .text("msgnum")
                    .unwrap_or_default()
                    .trim()
                    .parse()
                    .unwrap_or(1usize);
                self.write("msgnum", format!("{}\n", at.saturating_sub(1)))?;
                git.hint(
                    "rebaseTodoError",
                    &format!(
                        "Could not execute the todo command\n\n    {}\nIt has been rescheduled; \
                         To edit the command before continuing, please\nedit the todo list \
                         first:\n\n    git rebase --edit-todo\n    git rebase --continue",
                        step.line(|id| id.to_string())
                    ),
                );
                return Err(Stop::Status(1));
            }
        };
        let text = format!("{message}{}", conflicts_text(paths.iter()));
        git.write_own("MERGE_MSG", &text)?;
        self.write("message", &text)?;
        self.write("author-script", author_script(&self.author(commit)?))?;
        self.write("stopped-sha", format!("{}\n", commit.id))?;
        git.write_own("REBASE_HEAD", format!("{}\n", commit.id))?;
        eprintln!("error: could not apply {short}... {title}");
        git.hint(
            "mergeConflict",
            "Resolve all conflicts manually, mark them as resolved with\n\
             \"git add/rm <conflicted_files>\", then run \"git rebase --continue\".\n\
             You can instead skip this commit: run \"git rebase --skip\".\n\
             To abort and get back to the state before \"git rebase\", run \"git rebase \
             --abort\".\n\
             Disable this message with \"git config advice.mergeConflict false\"",
        );
        eprintln!("Could not apply {short}... {title}");
        Err(Stop::Status(1))
    }

    fn author(&self, commit: &Commit) -> Result<Person> {
        let mut author = commit.author.clone();
        if self.resets_date {
            (author.time, author.zone) = crate::moves::now();
        }
        Ok(author)
    }

    /// Makes a commit without asking.
    fn make(
        &self,
        tree: ObjectId,
        parents: &[ObjectId],
        author: &Person,
        message: &str,
        verb: &str,
    ) -> Result<ObjectId> {
        let git = &self.git;
        let id = match self.copies_date {
            true => git.make_commit_at(tree, parents, author, message.as_bytes(), author)?,
            false => git.make_commit(tree, parents, author, message.as_bytes())?,
        };
        let title = title_and_body(message.as_bytes().as_bstr()).0;
        git.move_to("HEAD", id, &format!("{}: {title}", self.action(verb)))?;
        git.forget_progress();
        Ok(id)
    }

    fn pick(&self, step: &Step, commit: &Commit) -> Result {
        let git = &self.git;
        let Some(head) = git.head()?.id() else {
            return fatal("could not read HEAD");
        };
        let head_commit = git.read_commit(head)?;
        // The empty commit that `--root` starts from is replaced by the first one.
        let is_start = head == self.onto
            && head_commit.parents.is_empty()
            && head_commit.message.is_empty()
            && git.files_of(Some(head_commit.tree))?.is_empty();
        let is_same = match commit.parents[..] {
            [parent] => parent == head,
            [] => is_start,
            _ => {
                eprintln!(
                    "error: commit {} is a merge but no -m option was given.",
                    commit.id
                );
                return Err(Stop::Status(1));
            }
        };
        let verb = VERBS[step.verb as usize].1;
        if is_same && !self.is_forced {
            let mut index = Index::read(git)?;
            let obstacles =
                git.go_to_tree(&mut index, Some(head_commit.tree), Some(commit.tree))?;
            if !obstacles.is_empty() {
                obstacles.report("merge");
                return Err(Stop::Status(1));
            }
            index.write(git)?;
            git.move_to(
                "HEAD",
                commit.id,
                &format!("{}: fast-forward", action("rebase")),
            )?;
            if step.verb == Verb::Reword {
                return self.reword(commit, None);
            }
            return Ok(());
        }
        let mut message = commit.message.to_str_lossy().into_owned();
        if !message.is_empty() && !message.ends_with('\n') {
            message.push('\n');
        }
        if self.signs_off {
            let who = git.person("COMMITTER")?;
            trailers::add(
                &mut message,
                &format!("Signed-off-by: {} <{}>", who.name, who.email),
            );
        }
        let tree = self.apply(step, commit, &message)?;
        let parent_tree = commit
            .parents
            .first()
            .map(|id| git.tree_of(*id))
            .transpose()?;
        if tree == head_commit.tree && parent_tree != Some(commit.tree) {
            if self.drops_empty {
                let title = title_and_body(commit.message.as_bstr()).0;
                eprintln!(
                    "dropping {} {title} -- patch contents already upstream",
                    commit.id
                );
                return Ok(());
            }
            if step.verb == Verb::Pick && !self.is_forced {
                return self
                    .make(tree, &[head], &self.author(commit)?, &message, verb)
                    .map(drop);
            }
        }
        if step.verb == Verb::Reword {
            git.write_own("MERGE_MSG", &message)?;
            return self.reword(commit, Some(self.author(commit)?));
        }
        let parents = if is_start { vec![] } else { vec![head] };
        let new = self.make(tree, &parents, &self.author(commit)?, &message, verb)?;
        self.note(commit.id, new)
    }

    /// Asks for another message, for a commit that is there already or for a new one.
    fn reword(&self, commit: &Commit, author: Option<Person>) -> Result {
        let mut words = vec!["--edit".to_owned(), "--allow-empty".into()];
        if author.is_none() {
            words.push("--amend".into());
        }
        let shows_date = author.is_none();
        let also = Also {
            author,
            action: Some(self.action("reword")),
            shows_date,
        };
        if let Err(why) = run_with(&words, &also) {
            let id = commit.id;
            self.write("stopped-sha", format!("{id}\n"))?;
            self.write("message", &commit.message)?;
            self.write("author-script", author_script(&commit.author))?;
            let title = title_and_body(commit.message.as_bstr()).0;
            eprintln!("Could not apply {}... {title}", self.git.short(id));
            return Err(why);
        }
        match self.git.head()?.id() {
            Some(new) => self.note(commit.id, new),
            None => Ok(()),
        }
    }

    /// Melds a commit into the one before it.
    fn meld(&self, step: &Step, commit: &Commit, rest: &[Step]) -> Result {
        let git = &self.git;
        let Some(head) = git.head()?.id() else {
            return error("need a HEAD to fixup");
        };
        let mut chain = self.text("current-fixups").unwrap_or_default();
        let mut text = self.text("message-squash").unwrap_or_default();
        if chain.is_empty() {
            let first = git.read_commit(head)?.message.to_str_lossy().into_owned();
            self.write("message-fixup", &first)?;
            text = format!(
                "# This is a combination of 1 commits.\n# This is the 1st commit message:\n\n{first}"
            );
        }
        let verb = match (step.verb, step.takes) {
            (Verb::Squash, _) => "squash",
            (_, Some('c')) => "fixup -c",
            (_, Some(_)) => "fixup -C",
            _ => "fixup",
        };
        chain += &format!("{verb} {}\n", commit.id);
        let count = chain.lines().count() + 1;
        let own = commit.message.to_str_lossy();
        let heading = text.find('\n').map_or(0, |at| at + 1);
        text.replace_range(
            ..heading,
            &format!("# This is a combination of {count} commits.\n"),
        );
        if step.verb == Verb::Squash {
            let own = match own.starts_with("squash! ") || own.starts_with("fixup! ") {
                true => format!("# {own}"),
                false => own.into_owned(),
            };
            text += &format!("\n# This is the commit message #{count}:\n\n{own}");
        } else if step.takes.is_some() {
            let body = title_and_body(commit.message.as_bstr()).1.to_string();
            let own = match own.starts_with("amend! ") {
                true => body,
                false => own.into_owned(),
            };
            self.write("message-fixup", &own)?;
            text = format!(
                "# This is a combination of {count} commits.\n\
                 # This is the commit message #{count}:\n\n{own}"
            );
        } else {
            let hidden: String = own.lines().map(|line| comment(line)).collect();
            text += &format!("\n# The commit message #{count} will be skipped:\n\n{hidden}");
        }
        self.write("current-fixups", &chain)?;
        self.write("message-squash", &text)?;
        let is_last = rest.first().is_none_or(|next| !next.melds());
        self.write("amend", format!("{head}\n"))?;
        let tree = self.apply(step, commit, &text)?;
        self.remove(&["amend"]);
        self.end_or_go_on(head, tree, is_last)?;
        match git.head()?.id() {
            Some(new) => self.note(commit.id, new),
            None => Ok(()),
        }
    }

    /// Goes on with a chain of melded commits after the user solved a conflict in it.
    fn end_meld(&self, head: ObjectId, tree: ObjectId) -> Result {
        let text = self.text("git-rebase-todo").unwrap_or_default();
        let next = read_steps(&self.git, &text).unwrap_or_default();
        self.end_or_go_on(head, tree, next.first().is_none_or(|next| !next.melds()))
    }

    /// Replaces the last commit by one with the melded changes. The last of a chain can ask for a
    /// message.
    fn end_or_go_on(&self, head: ObjectId, tree: ObjectId, is_last: bool) -> Result {
        let git = &self.git;
        let old = git.read_commit(head)?;
        let chain = self.text("current-fixups").unwrap_or_default();
        let asks = chain
            .lines()
            .any(|line| line.starts_with("squash") || line.starts_with("fixup -c"));
        let text = self.text("message-squash").unwrap_or_default();
        let last = chain.lines().last().unwrap_or_default();
        let verb = if last.starts_with("squash") {
            "squash"
        } else {
            "fixup"
        };
        if !is_last {
            self.make(tree, &old.parents, &old.author, &text, verb)?;
            return Ok(());
        }
        if !asks {
            let text = self.text("message-fixup").unwrap_or(text);
            self.make(tree, &old.parents, &old.author, &text, verb)?;
        } else {
            git.write_own("MERGE_MSG", &text)?;
            let place = git.own(&format!("{PLACE}/message-squash"));
            let words = [
                "--amend",
                "--edit",
                "--allow-empty",
                "--cleanup=strip",
                "-F",
                &place.to_string_lossy(),
            ];
            let words = words.map(str::to_owned);
            let also = Also {
                author: None,
                action: Some(self.action(verb)),
                shows_date: true,
            };
            run_with(&words, &also)?;
        }
        self.remove(&["current-fixups", "message-squash", "message-fixup"]);
        Ok(())
    }

    /// Ends a chain whose last step was left out.
    fn end_chain_without_last(&self) -> Result {
        let Some(chain) = self.text("current-fixups").filter(|text| !text.is_empty()) else {
            return Ok(());
        };
        let left = self.text("git-rebase-todo").unwrap_or_default();
        let next = read_steps(&self.git, &left).unwrap_or_default();
        let mut kept: Vec<&str> = chain.lines().collect();
        kept.pop();
        if next.first().is_some_and(Step::melds) {
            let kept: String = kept.iter().map(|line| format!("{line}\n")).collect();
            return self.write("current-fixups", kept);
        }
        if !kept.is_empty()
            && let Some(head) = self.git.head()?.id()
        {
            let old = self.git.read_commit(head)?;
            let text = tidy(&old.message.to_str_lossy(), Cleanup::Strip);
            self.make(old.tree, &old.parents, &old.author, &text, "skip")?;
        }
        self.remove(&["current-fixups", "message-squash", "message-fixup"]);
        Ok(())
    }
}

/// A line that does not become part of a message.
fn comment(line: &str) -> String {
    match line {
        "" => "#\n".into(),
        line => format!("# {line}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authors_are_kept() {
        let person = Person {
            name: "O'Hara".into(),
            email: "o@example.com".into(),
            time: 1700000000,
            zone: -330,
        };
        let text = author_script(&person);
        assert!(text.starts_with("GIT_AUTHOR_NAME='O'\\''Hara'\n"), "{text}");
        let read = read_author(&text).unwrap();
        assert_eq!(
            (read.name, read.time, read.zone),
            (person.name, 1700000000, -330)
        );
    }

    #[test]
    fn verbs_are_in_their_places() {
        for (at, (verb, ..)) in VERBS.iter().enumerate() {
            assert_eq!(*verb as usize, at);
        }
    }

    #[test]
    fn commands_come_after_chains() {
        let step = |verb| Step {
            verb,
            id: None,
            takes: None,
            text: String::new(),
        };
        let steps = vec![step(Verb::Pick), step(Verb::Fixup), step(Verb::Pick)];
        let verbs: Vec<Verb> = with_commands(steps, &["x"])
            .iter()
            .map(|one| one.verb)
            .collect();
        let expected = [Verb::Pick, Verb::Fixup, Verb::Exec, Verb::Pick, Verb::Exec];
        assert_eq!(verbs, expected);
    }
}
