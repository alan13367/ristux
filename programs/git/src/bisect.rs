//! `git bisect`: finds the commit that changed something, by halves.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{IsTerminal, Write},
};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    changes::{Filter, Source},
    names,
    repository::{Git, Head},
    revisions::{Walk, title_and_body},
    stop::{About, Result, Stop, fatal},
    words::{Known, Style},
};

const KNOWN: Known = Known {
    usage: "git bisect start [--term-(new|bad)=<term> --term-(old|good)=<term>]    [--no-checkout] [--first-parent] [<bad> [<good>...]] [--]    [<pathspec>...]
   or: git bisect (good|bad) [<rev>...]
   or: git bisect terms [--term-good | --term-bad]
   or: git bisect skip [(<rev>|<range>)...]
   or: git bisect next
   or: git bisect reset [<commit>]
   or: git bisect visualize
   or: git bisect replay <logfile>
   or: git bisect log
   or: git bisect run <cmd> [<arg>...]
",
    options: "",
    style: Style::Usual,
};

/// How a step went that did not fail.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    /// There is more to test, or more to tell.
    More,
    /// The commit that is there now is where the histories part.
    MergeBase,
    Found,
}

/// What the two states are called.
struct Terms {
    bad: String,
    good: String,
}

fn wrong<T>(status: u8, message: impl Into<String>) -> Result<T> {
    Err(Stop::Error(message.into(), status))
}

pub fn run(words: &[String]) -> Result {
    let Some((command, rest)) = words.split_first() else {
        eprint!("fatal: need a command\n\n");
        return Err(KNOWN.wrong(""));
    };
    if command == "-h" {
        return KNOWN.read(words).map(|_| ());
    }
    let git = Git::open()?;
    let mut work = Bisect {
        terms: Terms::read(&git),
        git,
    };
    let takes_nothing = |name: &str| match rest.is_empty() {
        true => Ok(()),
        false => wrong(1, format!("'git bisect {name}' requires 0 arguments")),
    };
    let done = match command.as_str() {
        "start" => work.start(rest),
        "reset" => match rest {
            [] => work.reset(None),
            [commit] => work.reset(Some(commit)),
            _ => wrong(
                1,
                "'git bisect reset' requires either no argument or a commit",
            ),
        },
        "terms" => work.show_terms(rest),
        "next" => {
            takes_nothing("next")?;
            work.next()
        }
        "log" => {
            takes_nothing("log")?;
            work.show_log()
        }
        "skip" => work.skip(rest),
        "replay" => work.replay(rest),
        "visualize" | "view" => work.visualize(rest),
        "run" => work.run(rest),
        state => {
            let chosen = work.choose_terms(state);
            if let Err(err) = &chosen {
                err.report();
            }
            if chosen.is_err() || state != work.terms.bad && state != work.terms.good {
                eprint!("fatal: unknown command: '{state}'\n\n");
                return Err(KNOWN.wrong(""));
            }
            work.set(state, rest)
        }
    };
    done.map(|_| ())
}

impl Terms {
    fn read(git: &Git) -> Self {
        let text = fs::read_to_string(git.own("BISECT_TERMS")).unwrap_or_default();
        let mut lines = text.lines();
        let mut next = |usual: &str| lines.next().unwrap_or(usual).to_owned();
        Self {
            bad: next("bad"),
            good: next("good"),
        }
    }

    fn check(term: &str, usual: &str) -> Result {
        let is_name = gix::refs::FullName::try_from(format!("refs/bisect/{term}")).is_ok();
        if !is_name {
            return wrong(1, format!("'{term}' is not a valid term"));
        }
        let commands = [
            "help",
            "start",
            "skip",
            "next",
            "reset",
            "visualize",
            "view",
            "replay",
            "log",
            "run",
            "terms",
        ];
        if commands.contains(&term) {
            return wrong(
                1,
                format!("can't use the builtin command '{term}' as a term"),
            );
        }
        // Each of the usual words keeps its meaning.
        let others = match usual {
            "bad" => ["good", "old"],
            _ => ["bad", "new"],
        };
        if others.contains(&term) {
            return wrong(1, format!("can't change the meaning of the term '{term}'"));
        }
        Ok(())
    }

    fn write(&self, git: &Git) -> Result {
        if self.bad == self.good {
            return wrong(1, "please use two different terms");
        }
        Self::check(&self.bad, "bad")?;
        Self::check(&self.good, "good")?;
        git.write_own("BISECT_TERMS", format!("{}\n{}\n", self.bad, self.good))
    }
}

/// Words for the shell, each in quotes, with a space before each.
fn in_quotes(words: &[String]) -> String {
    let quoted = words.iter().map(|word| {
        let word = word.replace('\'', "'\\''").replace('!', "'\\!'");
        format!(" '{word}'")
    });
    quoted.collect()
}

/// A commit among those that can be the wanted one.
struct Candidate {
    id: ObjectId,
    /// Places in the list.
    parents: Vec<usize>,
    /// Whether it leaves the files alone that matter.
    is_same: bool,
}

/// The commits to test next, the best one first, and for how many the answer would be known then.
struct Halves {
    list: Vec<ObjectId>,
    reaches: usize,
    all: usize,
}

struct Bisect {
    git: Git,
    terms: Terms,
}

impl Bisect {
    fn has_started(&self) -> bool {
        fs::metadata(self.git.own("BISECT_START")).is_ok_and(|facts| facts.len() > 0)
    }

    fn append(&self, text: &str) -> Result {
        let path = self.git.own("BISECT_LOG");
        let file = fs::OpenOptions::new().create(true).append(true).open(path);
        Ok(file?.write_all(text.as_bytes())?)
    }

    /// Commits with one of the states.
    fn marked(&self, state: &str) -> Result<Vec<ObjectId>> {
        let start = format!("refs/bisect/{state}-");
        let all = self.git.references("refs/bisect/")?;
        let fitting = all.into_iter().filter(|(name, _)| name.starts_with(&start));
        let mut ids: Vec<ObjectId> = fitting.map(|(_, id)| id).collect();
        ids.sort();
        Ok(ids)
    }

    fn bad(&self) -> Option<ObjectId> {
        self.git
            .reference(&format!("refs/bisect/{}", self.terms.bad))
    }

    fn title(&self, id: ObjectId) -> Result<String> {
        let commit = self.git.read_commit(id)?;
        let (title, _) = title_and_body(commit.message.as_bstr());
        Ok(format!("[{id}] {title}"))
    }

    /// Asks a question whose usual answer is yes. `None` if nobody is there.
    fn ask(question: &str) -> Option<bool> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        eprint!("{question}");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).ok()?;
        Some(!answer.trim_start().to_lowercase().starts_with('n'))
    }

    fn begin_if_asked(&mut self) -> Result {
        if self.git.own("BISECT_START").exists() {
            return Ok(());
        }
        eprintln!("You need to start by \"git bisect start\"\n");
        match Self::ask("Do you want me to do it for you [Y/n]? ") {
            Some(true) => self.start(&[]).map(|_| ()),
            _ => Err(Stop::Status(1)),
        }
    }

    /// The first of `bad` and `new` decides about the words for this time.
    fn choose_terms(&mut self, state: &str) -> Result {
        if state == "skip" {
            return Ok(());
        }
        let path = self.git.own("BISECT_TERMS");
        if fs::metadata(path).is_ok_and(|facts| facts.len() > 0) {
            let Terms { bad, good } = &self.terms;
            return match state == bad || state == good {
                true => Ok(()),
                false => wrong(
                    1,
                    format!("Invalid command: you're currently in a {bad}/{good} bisect"),
                ),
            };
        }
        let (bad, good) = match state {
            "bad" | "good" => ("bad", "good"),
            "new" | "old" => ("new", "old"),
            _ => return Ok(()),
        };
        self.terms = Terms {
            bad: bad.into(),
            good: good.into(),
        };
        self.terms.write(&self.git)
    }

    fn mark(&self, state: &str, id: ObjectId, is_logged: bool) -> Result {
        let name = match state == self.terms.bad {
            true => format!("refs/bisect/{state}"),
            false => format!("refs/bisect/{state}-{id}"),
        };
        self.git.move_to(&name, id, "")?;
        let mut line = format!("# {state}: {}\n", self.title(id)?);
        if is_logged {
            line += &format!("git bisect {state} {id}\n");
        }
        self.append(&line)
    }

    fn forget(&self) -> Result {
        for (name, _) in self.git.references("refs/bisect/")? {
            self.git.remove_reference(&name)?;
        }
        self.git.remove_own(&[
            "BISECT_HEAD",
            "BISECT_EXPECTED_REV",
            "BISECT_ANCESTORS_OK",
            "BISECT_LOG",
            "BISECT_RUN",
            "BISECT_TERMS",
            "BISECT_FIRST_PARENT",
            "BISECT_NAMES",
            "BISECT_START",
        ]);
        Ok(())
    }

    fn start(&mut self, words: &[String]) -> Result<Step> {
        let mut keeps_files = self.git.repo.workdir().is_none();
        let mut is_first_parent = false;
        let mut writes_terms = false;
        let mut commits = Vec::new();
        let mut at = 0;
        let has_dashes = words.iter().any(|word| word == "--");
        while let Some(word) = words.get(at) {
            let term = |rest: &str| match rest {
                "good" | "old" => Some(false),
                "bad" | "new" => Some(true),
                _ => None,
            };
            let (name, value) = match word.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (word.as_str(), None),
            };
            match word.as_str() {
                "--" => break,
                "--no-checkout" => keeps_files = true,
                "--first-parent" => is_first_parent = true,
                _ if let Some(is_bad) = name.strip_prefix("--term-").and_then(term) => {
                    let value = value.or_else(|| {
                        at += 1;
                        words.get(at).cloned()
                    });
                    let Some(value) = value else {
                        return wrong(1, "'' is not a valid term");
                    };
                    writes_terms = true;
                    match is_bad {
                        true => self.terms.bad = value,
                        false => self.terms.good = value,
                    }
                }
                word if word.starts_with("--") => {
                    return wrong(1, format!("unrecognized option: '{word}'"));
                }
                word => match self.git.find(&format!("{word}^{{commit}}")) {
                    Some(id) => commits.push(id),
                    None if has_dashes => {
                        return fatal(format!("'{word}' does not appear to be a valid revision"));
                    }
                    None => break,
                },
            }
            at += 1;
        }
        writes_terms |= !commits.is_empty();
        let start = match self.has_started() {
            true => {
                let start = fs::read_to_string(self.git.own("BISECT_START"))?;
                let start = start.trim_end().to_owned();
                if !keeps_files
                    && let Err(err) = crate::switch::checkout(&[start.clone(), "--".into()])
                {
                    err.report();
                    return wrong(
                        1,
                        format!(
                            "checking out '{start}' failed. Try 'git bisect start <valid-branch>'."
                        ),
                    );
                }
                start
            }
            false => match self.git.head()? {
                Head::Branch(_, None) => return wrong(1, "bad HEAD - I need a HEAD"),
                Head::Branch(name, _) => name,
                Head::Detached(id) => id.to_string(),
            },
        };
        self.forget()?;
        self.git.write_own("BISECT_START", format!("{start}\n"))?;
        if is_first_parent {
            self.git.write_own("BISECT_FIRST_PARENT", "\n")?;
        }
        if keeps_files {
            let id = self.git.commit(&start)?;
            self.git.write_own("BISECT_HEAD", format!("{id}\n"))?;
        }
        let paths = words.get(at..).unwrap_or_default();
        self.git
            .write_own("BISECT_NAMES", format!("{}\n", in_quotes(paths)))?;
        let made = (|| {
            for (at, id) in commits.iter().enumerate() {
                let state = if at == 0 {
                    &self.terms.bad
                } else {
                    &self.terms.good
                };
                self.mark(state, *id, false)?;
            }
            if writes_terms {
                self.terms.write(&self.git)?;
            }
            self.append(&format!("git bisect start{}\n", in_quotes(words)))?;
            self.go_on()
        })();
        if made.is_err() {
            self.forget()?;
        }
        made
    }

    /// Takes the next step, or says what is missing for it.
    fn go_on(&mut self) -> Result<Step> {
        let count = self.marked(&self.terms.good)?.len();
        let end = if count == 1 { "" } else { "s" };
        let status = match (self.bad(), count) {
            (Some(_), 1..) => return self.next(),
            (None, 0) => "status: waiting for both good and bad commits".to_owned(),
            (None, _) => format!("status: waiting for bad commit, {count} good commit{end} known"),
            (Some(_), 0) => "status: waiting for good commit(s), bad commit known".to_owned(),
        };
        println!("{status}");
        self.append(&format!("# {status}\n"))?;
        Ok(Step::More)
    }

    /// Whether both states are known. For `next` a bad commit alone is enough.
    fn check_states(&self, is_next: bool) -> Result {
        let has_good = !self.marked(&self.terms.good)?.is_empty();
        let has_bad = self.bad().is_some();
        if has_good && has_bad {
            return Ok(());
        }
        if !is_next {
            return Err(Stop::Status(1));
        }
        if has_bad {
            eprintln!("warning: bisecting only with a {} commit", self.terms.bad);
            return match Self::ask("Are you sure [Y/n]? ") {
                Some(false) => Err(Stop::Status(1)),
                _ => Ok(()),
            };
        }
        let both = "You can use \"git bisect bad|new\" and \"git bisect good|old\" for that.";
        wrong(
            1,
            match self.has_started() {
                true => format!(
                    "You need to give me at least one bad|new and good|old revision.\n{both}"
                ),
                false => format!(
                    "You need to start by \"git bisect start\".\nYou then need to give me at \
                     least one bad|new and good|old revision.\n{both}"
                ),
            },
        )
    }

    fn next(&mut self) -> Result<Step> {
        self.begin_if_asked()?;
        self.check_states(true)?;
        let Some(bad) = self.bad() else {
            return Err(Stop::Status(1));
        };
        let good = self.marked(&self.terms.good)?;
        let skipped = self.marked("skip")?;
        if let Some(step) = self.check_bases(bad, &good, &skipped)? {
            return Ok(step);
        }
        let halves = self.halves(bad, &good, !skipped.is_empty())?;
        let (list, tried) = leave_skipped(halves.list, &skipped, bad);
        let Some(best) = list.first().copied() else {
            self.stop_if_skipped(&tried, None)?;
            println!("{bad} was both {} and {}", self.terms.good, self.terms.bad);
            return Err(Stop::Status(1));
        };
        if halves.all == 0 {
            eprintln!("No testable commit found.\nMaybe you started with bad path arguments?");
            return Err(Stop::Status(4));
        }
        if best == bad {
            self.stop_if_skipped(&tried, Some(bad))?;
            println!("{bad} is the first {} commit", self.terms.bad);
            let words = [
                "--pretty=medium",
                "--stat",
                "--summary",
                "--no-abbrev-commit",
                "--diff-merges=first-parent",
                &bad.to_string(),
            ];
            crate::log::show(&words.map(str::to_owned))?;
            self.append(&format!(
                "# first {} commit: {}\n",
                self.terms.bad,
                self.title(bad)?
            ))?;
            return Ok(Step::Found);
        }
        // Without anything to test in between, Git says -1 here.
        let left = halves.all.cast_signed() - halves.reaches.cast_signed() - 1;
        let steps = steps_for(halves.all);
        let end = |count: isize| if count == 1 { "" } else { "s" };
        println!(
            "Bisecting: {left} revision{} left to test after this (roughly {steps} step{})",
            end(left),
            end(steps.cast_signed())
        );
        self.go_to(best)?;
        Ok(Step::More)
    }

    fn go_to(&self, id: ObjectId) -> Result {
        self.git
            .write_own("BISECT_EXPECTED_REV", format!("{id}\n"))?;
        match self.git.own("BISECT_HEAD").exists() {
            true => self.git.write_own("BISECT_HEAD", format!("{id}\n"))?,
            false => crate::switch::checkout(&["-q".into(), id.to_string(), "--".into()])?,
        }
        println!("{}", self.title(id)?);
        Ok(())
    }

    fn stop_if_skipped(&self, tried: &[ObjectId], bad: Option<ObjectId>) -> Result {
        if tried.is_empty() {
            return Ok(());
        }
        println!(
            "There are only 'skip'ped commits left to test.\n\
             The first {} commit could be any of:",
            self.terms.bad
        );
        for id in tried.iter().chain(&bad) {
            println!("{id}");
        }
        println!("We cannot bisect more!");
        let mut text = "# only skipped commits left to test\n".to_owned();
        let good = self.marked(&self.terms.good)?;
        for id in self.between(self.bad(), &good)? {
            let title = self.title(id)?;
            text += &format!("# possible first {} commit: {title}\n", self.terms.bad);
        }
        self.append(&text)?;
        Err(Stop::Status(2))
    }

    fn between(&self, tip: Option<ObjectId>, hidden: &[ObjectId]) -> Result<Vec<ObjectId>> {
        let mut all = Filter::new(&self.git, &[])?;
        let mut walk = Walk::new(&self.git, &mut all)?;
        walk.start(tip.as_slice(), hidden)?;
        let mut found = Vec::new();
        while let Some(reached) = walk.next()? {
            found.push(reached.id);
        }
        Ok(found)
    }

    /// If a good commit is not below the bad one, the place where they part comes first.
    fn check_bases(
        &self,
        bad: ObjectId,
        good: &[ObjectId],
        skipped: &[ObjectId],
    ) -> Result<Option<Step>> {
        if good.is_empty() || self.git.own("BISECT_ANCESTORS_OK").exists() {
            return Ok(None);
        }
        let goods: Vec<String> = good.iter().map(ObjectId::to_string).collect();
        let goods = goods.join(" ");
        let Terms { bad: b, good: g } = &self.terms;
        let mut bases: Vec<ObjectId> = Vec::new();
        let is_above = |id: &ObjectId| self.git.is_ancestor(*id, bad).is_ok_and(|is_it| !is_it);
        if good.iter().any(is_above) {
            let found = self.git.repo.merge_bases_many(bad, good)?;
            bases.extend(found.into_iter().map(gix::Id::detach));
        }
        for base in bases {
            if base == bad {
                if self.git.own_id("BISECT_EXPECTED_REV") != Some(bad) {
                    eprintln!(
                        "Some {g} revs are not ancestors of the {b} rev.\n\
                         git bisect cannot work properly in this case.\n\
                         Maybe you mistook {g} and {b} revs?"
                    );
                    return Err(Stop::Status(1));
                }
                eprintln!("The merge base {bad} is {b}.");
                match (b.as_str(), g.as_str()) {
                    ("bad", "good") => {
                        eprintln!("This means the bug has been fixed between {bad} and [{goods}].")
                    }
                    ("new", "old") => {
                        eprintln!("The property has changed between {bad} and [{goods}].");
                    }
                    _ => eprintln!(
                        "This means the first '{g}' commit is between {bad} and [{goods}]."
                    ),
                }
                return Err(Stop::Status(3));
            }
            if good.contains(&base) {
                continue;
            }
            if skipped.contains(&base) {
                eprintln!(
                    "warning: the merge base between {bad} and [{goods}] must be skipped.\n\
                     So we cannot be sure the first {b} commit is between {base} and {bad}.\n\
                     We continue anyway."
                );
                continue;
            }
            println!("Bisecting: a merge base must be tested");
            self.go_to(base)?;
            return Ok(Some(Step::MergeBase));
        }
        self.git.write_own("BISECT_ANCESTORS_OK", "")?;
        Ok(None)
    }

    /// The commits that can be the first bad one, the oldest first.
    fn candidates(&self, bad: ObjectId, good: &[ObjectId]) -> Result<Vec<Candidate>> {
        let ids = self.between(Some(bad), good)?;
        let inside: HashSet<ObjectId> = ids.iter().copied().collect();
        let only_first = self.git.own("BISECT_FIRST_PARENT").exists();
        let text = fs::read_to_string(self.git.own("BISECT_NAMES")).unwrap_or_default();
        let mut paths = names::split_words(&text).unwrap_or_default();
        paths.retain(|path| path != "--");
        let paths: Vec<BString> = self.git.patterns(&paths)?;
        let mut filter = Filter::new(&self.git, &paths)?;
        let mut reached: HashMap<ObjectId, (Vec<ObjectId>, bool)> = HashMap::new();
        let mut waiting = vec![bad];
        while let Some(id) = waiting.pop() {
            if !inside.contains(&id) || reached.contains_key(&id) {
                continue;
            }
            let mut parents = self.git.info(id)?.parents.to_vec();
            if only_first {
                parents.truncate(1);
            }
            let mut is_same = false;
            if !paths.is_empty() {
                let tree = self.git.tree_of(id)?;
                let mut is_like = |parent: Option<ObjectId>| -> Result<bool> {
                    let old = parent.map(|id| self.git.tree_of(id)).transpose()?;
                    let (old, new) = (Source::Tree(old), Source::Tree(Some(tree)));
                    Ok(self.git.compare(old, new, &mut filter)?.is_empty())
                };
                if parents.is_empty() {
                    is_same = is_like(None)?;
                }
                for parent in parents.clone() {
                    if is_like(Some(parent))? {
                        // The rest of the history does not matter then.
                        is_same = true;
                        parents = vec![parent];
                        break;
                    }
                }
            }
            waiting.extend(&parents);
            reached.insert(id, (parents, is_same));
        }
        let ids: Vec<ObjectId> = ids
            .into_iter()
            .rev()
            .filter(|id| reached.contains_key(id))
            .collect();
        let places: HashMap<ObjectId, usize> =
            ids.iter().enumerate().map(|(at, id)| (*id, at)).collect();
        let found = ids.iter().filter_map(|id| {
            let (parents, is_same) = reached.remove(id)?;
            Some(Candidate {
                id: *id,
                parents: parents
                    .iter()
                    .filter_map(|id| places.get(id).copied())
                    .collect(),
                is_same,
            })
        });
        Ok(found.collect())
    }

    fn halves(&self, bad: ObjectId, good: &[ObjectId], needs_all: bool) -> Result<Halves> {
        let list = self.candidates(bad, good)?;
        let all = list.iter().filter(|one| !one.is_same).count();
        let found = in_halves(&list, all, needs_all);
        Ok(Halves {
            reaches: found.first().map_or(0, |(_, weight)| *weight),
            list: found.into_iter().map(|(at, _)| list[at].id).collect(),
            all,
        })
    }

    fn set(&mut self, state: &str, words: &[String]) -> Result<Step> {
        self.begin_if_asked()?;
        self.choose_terms(state)?;
        if state == self.terms.bad && words.len() > 1 {
            return wrong(
                1,
                format!("'git bisect {state}' can take only one argument."),
            );
        }
        let mut ids = Vec::new();
        if words.is_empty() {
            match self
                .git
                .own_id("BISECT_HEAD")
                .or_else(|| self.git.find("HEAD"))
            {
                Some(id) => ids.push(id),
                None => return wrong(1, "Bad rev input: HEAD"),
            }
        }
        for word in words {
            let Some(id) = self.git.find(word) else {
                return wrong(1, format!("Bad rev input: {word}"));
            };
            match self.git.find(&format!("{id}^{{commit}}")) {
                Some(id) => ids.push(id),
                None => return fatal(format!("Bad rev input (not a commit): {word}")),
            }
        }
        let expected = self.git.own_id("BISECT_EXPECTED_REV");
        for id in ids {
            self.mark(state, id, true)?;
            if expected.is_some_and(|expected| expected != id) {
                self.git
                    .remove_own(&["BISECT_ANCESTORS_OK", "BISECT_EXPECTED_REV"]);
            }
        }
        self.go_on()
    }

    fn skip(&mut self, words: &[String]) -> Result<Step> {
        let mut all = Vec::new();
        for word in words {
            if !word.contains("..") {
                all.push(word.clone());
                continue;
            }
            let Some(tips) = self.git.read_tips(word)? else {
                return fatal(format!("bad revision '{word}'"));
            };
            let of = |is_hidden: bool| -> Vec<ObjectId> {
                let fitting = tips.iter().filter(|tip| tip.is_hidden == is_hidden);
                fitting.map(|tip| tip.id).collect()
            };
            let hidden = of(true);
            for tip in of(false) {
                let found = self.between(Some(tip), &hidden)?;
                all.extend(found.iter().map(ObjectId::to_string));
            }
        }
        self.set("skip", &all)
    }

    fn reset(&mut self, commit: Option<&str>) -> Result<Step> {
        let place = match commit {
            Some(word) => match self.git.find(&format!("{word}^{{commit}}")) {
                Some(_) => word.to_owned(),
                None => return wrong(1, format!("'{word}' is not a valid commit")),
            },
            // Git says nothing here.
            None if !self.has_started() => return Ok(Step::More),
            None => fs::read_to_string(self.git.own("BISECT_START"))?
                .trim_end()
                .to_owned(),
        };
        if !self.git.own("BISECT_HEAD").exists() {
            let words = [
                "--ignore-other-worktrees".to_owned(),
                place.clone(),
                "--".to_owned(),
            ];
            if let Err(err) = crate::switch::checkout(&words) {
                err.report();
                return wrong(
                    1,
                    format!(
                        "could not check out original HEAD '{place}'. Try 'git bisect reset <commit>'."
                    ),
                );
            }
        }
        self.forget()?;
        Ok(Step::More)
    }

    fn show_terms(&self, words: &[String]) -> Result<Step> {
        if words.len() > 1 {
            return wrong(1, "'git bisect terms' requires 0 or 1 argument");
        }
        if !self.git.own("BISECT_TERMS").exists() {
            return wrong(1, "no terms defined");
        }
        let Terms { bad, good } = &self.terms;
        match words.first().map(String::as_str) {
            None => println!(
                "Your current terms are {good} for the old state\nand {bad} for the new state."
            ),
            Some("--term-good" | "--term-old") => println!("{good}"),
            Some("--term-bad" | "--term-new") => println!("{bad}"),
            Some(word) => {
                return wrong(
                    1,
                    format!(
                        "invalid argument {word} for 'git bisect terms'.\nSupported options are: \
                         --term-good|--term-old and --term-bad|--term-new."
                    ),
                );
            }
        }
        Ok(Step::More)
    }

    fn show_log(&self) -> Result<Step> {
        let text = fs::read(self.git.own("BISECT_LOG")).unwrap_or_default();
        if text.is_empty() {
            return wrong(1, "We are not bisecting.");
        }
        std::io::stdout().write_all(&text)?;
        Ok(Step::More)
    }

    fn replay(&mut self, words: &[String]) -> Result<Step> {
        let [name] = words else {
            return wrong(1, "no logfile given");
        };
        let text = fs::read_to_string(name).unwrap_or_default();
        if text.is_empty() {
            return wrong(1, format!("cannot read file '{name}' for replaying"));
        }
        self.reset(None)?;
        for line in text.lines() {
            let line = line.trim_start();
            let rest = line
                .strip_prefix("git bisect")
                .or_else(|| line.strip_prefix("git-bisect"));
            let Some(rest) = rest else {
                continue;
            };
            let Some(words) = names::split_words(rest) else {
                return wrong(1, format!("'{rest}'?? what are you talking about?"));
            };
            let Some((word, rest)) = words.split_first() else {
                continue;
            };
            self.terms = Terms::read(&self.git);
            match word.as_str() {
                "start" => {
                    self.start(rest)?;
                }
                "terms" => {
                    self.show_terms(rest)?;
                }
                state => {
                    self.choose_terms(state)?;
                    if ![&self.terms.bad, &self.terms.good, "skip"].contains(&state) {
                        return wrong(1, format!("'{state}'?? what are you talking about?"));
                    }
                    for word in rest {
                        self.mark(state, self.git.commit(word)?, true)?;
                    }
                }
            }
        }
        self.go_on()
    }

    fn visualize(&self, words: &[String]) -> Result<Step> {
        self.check_states(false)?;
        let mut words = words.to_vec();
        if words.first().is_some_and(|word| !word.starts_with('-')) {
            words.remove(0);
        }
        words.push(format!("refs/bisect/{}", self.terms.bad));
        for id in self.marked(&self.terms.good)? {
            words.push(format!("^{id}"));
        }
        // Real Git means to leave out other paths here as well, but does not.
        words.push("--".into());
        crate::log::log(&words)?;
        Ok(Step::More)
    }

    /// Lets a program decide about each commit.
    fn run(&mut self, words: &[String]) -> Result<Step> {
        self.check_states(false)?;
        if words.is_empty() {
            return wrong(1, "bisect run failed: no command provided.");
        }
        let command = in_quotes(words);
        let command = command.trim_start();
        let test = || -> Result<i32> {
            use std::os::unix::process::ExitStatusExt;
            println!("running {command}");
            std::io::stdout().flush()?;
            let status = std::process::Command::new("sh")
                .args(["-c", command])
                .status()
                .about("cannot run sh")?;
            Ok(status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
        };
        let mut is_first = true;
        loop {
            let status = test()?;
            if is_first && matches!(status, 126 | 127) {
                // The program itself may be missing, and that says nothing about the commit.
                let good = self.marked(&self.terms.good)?;
                let place = match self.git.own_id("BISECT_HEAD") {
                    Some(id) => Some(id),
                    None => self.git.head()?.id(),
                };
                if let (Some(good), Some(here)) = (good.first(), place) {
                    self.go_to(*good)?;
                    let known = test()?;
                    self.go_to(here)?;
                    if known >= 128 {
                        let text = format!("unable to verify {command} on good revision");
                        return wrong(1, text);
                    }
                    if known == status {
                        let text = format!("bogus exit code {known} for good revision");
                        return wrong(1, text);
                    }
                }
            }
            is_first = false;
            let state = match status {
                0 => self.terms.good.clone(),
                125 => "skip".to_owned(),
                1..128 => self.terms.bad.clone(),
                _ => {
                    return wrong(
                        // Git gives the status back with the sign changed.
                        u8::try_from(256 - status).unwrap_or(1),
                        format!(
                            "bisect run failed: exit code {status} from {command} is < 0 or >= 128"
                        ),
                    );
                }
            };
            match self.set(&state, &[]) {
                Ok(Step::More) => {}
                Ok(Step::MergeBase) => {
                    println!("bisect run success");
                    return Ok(Step::More);
                }
                Ok(Step::Found) => {
                    println!("bisect found first bad commit");
                    return Ok(Step::More);
                }
                Err(err) => {
                    let status = err.report();
                    return wrong(
                        status,
                        match status {
                            2 => "bisect run cannot continue any more".to_owned(),
                            _ => format!(
                                "bisect run failed: 'git bisect {state}' exited with error code -{status}"
                            ),
                        },
                    );
                }
            }
        }
    }
}

/// How many tests are left for so many commits.
fn steps_for(all: usize) -> usize {
    if all < 3 {
        return 0;
    }
    let log = all.ilog2() as usize;
    let rest = all - (1 << log);
    match (1 << log) < 3 * rest {
        true => log,
        false => log - 1,
    }
}

/// The commits that split the others best, with the number that each one reaches. This counts as
/// Git does, because of several equal ones any would do.
fn in_halves(list: &[Candidate], all: usize, needs_all: bool) -> Vec<(usize, usize)> {
    let mut weights: Vec<Option<usize>> = list
        .iter()
        .map(|one| one.parents.is_empty().then_some(usize::from(!one.is_same)))
        .collect();
    let is_half = |at: usize, weight: usize| {
        let distance = (2 * weight).abs_diff(all);
        !list[at].is_same && !needs_all && (distance <= 1 || distance < all / 1024)
    };
    // Below a merge, histories can share commits, so each one is counted.
    for (at, one) in list.iter().enumerate() {
        if one.parents.len() < 2 {
            continue;
        }
        let mut seen = vec![false; list.len()];
        let mut waiting = vec![at];
        let mut weight = 0;
        while let Some(at) = waiting.pop() {
            if !std::mem::replace(&mut seen[at], true) {
                weight += usize::from(!list[at].is_same);
                waiting.extend(&list[at].parents);
            }
        }
        weights[at] = Some(weight);
        if is_half(at, weight) {
            return vec![(at, weight)];
        }
    }
    while weights.iter().any(Option::is_none) {
        let mut is_stuck = true;
        for (at, one) in list.iter().enumerate() {
            if weights[at].is_some() {
                continue;
            }
            let Some(below) = one.parents.iter().find_map(|parent| weights[*parent]) else {
                continue;
            };
            let weight = below + usize::from(!one.is_same);
            weights[at] = Some(weight);
            is_stuck = false;
            if is_half(at, weight) {
                return vec![(at, weight)];
            }
        }
        if is_stuck {
            break;
        }
    }
    let split = |weight: usize| weight.min(all.saturating_sub(weight));
    let weighed = weights.iter().enumerate();
    let mut found: Vec<(usize, usize)> = weighed
        .filter(|(at, _)| !list[*at].is_same)
        .map(|(at, weight)| (at, weight.unwrap_or(0)))
        .collect();
    if needs_all {
        found.sort_by_key(|(at, weight)| (std::cmp::Reverse(split(*weight)), list[*at].id));
        // With nothing to test, Git keeps the first one.
        if found.is_empty() && !list.is_empty() {
            found.push((0, 0));
        }
        return found;
    }
    let mut best = weights.first().map(|weight| (0, weight.unwrap_or(0)));
    let mut most = None;
    for (at, weight) in found {
        if most.is_none_or(|most| split(weight) > most) {
            most = Some(split(weight));
            best = Some((at, weight));
        }
    }
    best.into_iter().collect()
}

/// Takes out skipped commits. If the best one is among them, the next is some way away from it,
/// because those close to it probably cannot be tested either. The skipped ones come second.
fn leave_skipped(
    list: Vec<ObjectId>,
    skipped: &[ObjectId],
    bad: ObjectId,
) -> (Vec<ObjectId>, Vec<ObjectId>) {
    let is_skipped = |id: &ObjectId| skipped.contains(id);
    if !list.first().is_some_and(is_skipped) {
        return (list, Vec::new());
    }
    let (tried, mut left): (Vec<_>, Vec<_>) = list.into_iter().partition(is_skipped);
    // Not by chance, so that the same answers lead the same way.
    const LIMIT: u32 = 32768;
    let count = u32::try_from(left.len()).unwrap_or(u32::MAX);
    let number = count.wrapping_mul(1_103_515_245).wrapping_add(12345) / 65536 % LIMIT;
    let index = (count.wrapping_mul(number) / LIMIT).wrapping_mul(root(number)) / root(LIMIT);
    let mut index = index as usize;
    if left.get(index) == Some(&bad) {
        index = index.saturating_sub(1);
    }
    left.drain(..index.min(left.len()));
    (left, tried)
}

/// The square root as Git finds it, which is not always exact.
fn root(value: u32) -> u32 {
    if value == 0 {
        return 0;
    }
    let whole = value as f32;
    let mut root = whole;
    loop {
        let next = f32::midpoint(root, whole / root);
        let step = (next - root).abs();
        root = next;
        if step < 0.5 {
            return root as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(count: usize) -> Vec<Candidate> {
        let one = |at: usize| Candidate {
            id: ObjectId::null(gix::hash::Kind::Sha1),
            parents: at.checked_sub(1).into_iter().collect(),
            is_same: false,
        };
        (0..count).map(one).collect()
    }

    #[test]
    fn a_line_is_split_in_the_middle() {
        assert_eq!(in_halves(&line(9), 9, false), [(3, 4)]);
        assert_eq!(in_halves(&line(1), 1, false), [(0, 1)]);
        assert_eq!(in_halves(&line(8), 8, true)[0].1, 4);
        assert!(in_halves(&[], 0, false).is_empty());
    }

    #[test]
    fn steps_are_estimated() {
        let steps: Vec<usize> = [1, 2, 3, 4, 6, 9, 100].map(steps_for).to_vec();
        assert_eq!(steps, [0, 0, 1, 1, 2, 2, 6]);
    }
}
