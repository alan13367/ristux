//! Names of commits, and which commits are reached from them in which order.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    rc::Rc,
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
    objs::Kind,
};

use crate::{
    changes::{Filter, Source},
    repository::Git,
    stop::{Result, fatal},
    words::Words,
};

/// Something that was named on the command line.
#[derive(Debug, Clone)]
pub struct Tip {
    pub word: String,
    /// The object itself, which can also be a tag, a tree, or a file.
    pub id: ObjectId,
    /// What this reaches is left out.
    pub is_hidden: bool,
    /// The second one of `a...b`.
    pub is_right: bool,
}

impl Tip {
    /// The name of the file in `commit:file`.
    pub fn path(&self) -> &str {
        self.word
            .split_once(':')
            .map_or(&self.word, |parts| parts.1)
    }
}

pub fn unknown(git: &Git, word: &str) -> String {
    if let Some((start, path)) = word.split_once(':')
        && !start.is_empty()
    {
        return match git.find(start) {
            None => format!("invalid object name '{start}'."),
            Some(_)
                if git
                    .repo
                    .workdir()
                    .is_some_and(|top| top.join(path).exists()) =>
            {
                format!("path '{path}' exists on disk, but not in '{start}'")
            }
            Some(_) => format!("path '{path}' does not exist in '{start}'"),
        };
    }
    format!(
        "ambiguous argument '{word}': unknown revision or path not in the working tree.\n\
         Use '--' to separate paths from revisions, like this:\n\
         'git <command> [<revision>...] -- [<file>...]'"
    )
}

impl Git {
    /// The object with a name, if there is one.
    pub fn find(&self, word: &str) -> Option<ObjectId> {
        let word = if word == "@" { "HEAD" } else { word };
        if let Some(rest) = word.strip_prefix("-")
            && rest.is_empty()
        {
            return self.find("@{-1}");
        }
        // Names of files after `:` can be as seen from here.
        if let Some((start, path)) = word.split_once(':')
            && (path.starts_with("./") || path.starts_with("../"))
        {
            let path = self.name(path).ok()?;
            return self.find(&format!("{start}:{path}"));
        }
        let id = self.repo.rev_parse_single(word).ok()?.detach();
        self.repo.has_object(id).then_some(id)
    }

    /// The object with a name that has to be there.
    pub fn object(&self, word: &str) -> Result<ObjectId> {
        match self.find(word) {
            Some(id) => Ok(id),
            None => fatal(unknown(self, word)),
        }
    }

    pub fn kind(&self, id: ObjectId) -> Result<Kind> {
        Ok(self.repo.find_header(id)?.kind())
    }

    pub fn is_blob(&self, id: ObjectId) -> bool {
        matches!(self.kind(id), Ok(Kind::Blob))
    }

    /// The object behind tags.
    pub fn peel(&self, id: ObjectId) -> Result<ObjectId> {
        Ok(self.repo.find_object(id)?.peel_tags_to_end()?.id)
    }

    /// The commit with a name.
    pub fn commit(&self, word: &str) -> Result<ObjectId> {
        let id = self.peel(self.object(word)?)?;
        match self.kind(id)? {
            Kind::Commit => Ok(id),
            _ => fatal(format!("Not a valid commit name {word}")),
        }
    }

    pub fn tree_of(&self, id: ObjectId) -> Result<ObjectId> {
        let id = self.peel(id)?;
        match self.kind(id)? {
            Kind::Tree => Ok(id),
            Kind::Commit => Ok(self.info(id)?.tree),
            _ => fatal(format!("not a tree object: {id}")),
        }
    }

    /// Reads one word as a commit, a range, or what is to be left out.
    pub fn read_tips(&self, word: &str) -> Result<Option<Vec<Tip>>> {
        let tip = |word: &str, id, is_hidden, is_right| Tip {
            word: word.to_owned(),
            id,
            is_hidden,
            is_right,
        };
        let or_head = |word: &str| {
            if word.is_empty() {
                "HEAD".into()
            } else {
                word.to_owned()
            }
        };
        // `..` can also be the start of a path, and in `HEAD:../x` it belongs to one.
        let range = word
            .split_once("..")
            .filter(|(start, _)| !start.contains(':'));
        if word != ".."
            && !word.starts_with("../")
            && let Some((start, end)) = range
        {
            let (is_both, end) = match end.strip_prefix('.') {
                Some(end) => (true, end),
                None => (false, end),
            };
            let (start, end) = (or_head(start), or_head(end));
            let (Some(one), Some(other)) = (self.find(&start), self.find(&end)) else {
                return Ok(None);
            };
            if !is_both {
                return Ok(Some(vec![
                    tip(&start, one, true, false),
                    tip(&end, other, false, false),
                ]));
            }
            let (one, other) = (self.peel(one)?, self.peel(other)?);
            let mut tips = Vec::new();
            for base in self.repo.merge_bases_many(one, &[other])? {
                tips.push(tip(&base.to_string(), base.detach(), true, false));
            }
            tips.push(tip(&start, one, false, false));
            tips.push(tip(&end, other, false, true));
            return Ok(Some(tips));
        }
        if let Some(rest) = word.strip_prefix('^') {
            return Ok(self.find(rest).map(|id| vec![tip(rest, id, true, false)]));
        }
        for (end, with_itself) in [("^@", false), ("^!", true)] {
            if let Some(rest) = word.strip_suffix(end)
                && let Some(id) = self.find(rest)
            {
                let id = self.peel(id)?;
                let parents = self.info(id)?.parents.clone();
                let mut tips = Vec::new();
                for parent in parents {
                    tips.push(tip(&parent.to_string(), parent, with_itself, false));
                }
                if with_itself {
                    tips.push(tip(rest, id, false, false));
                }
                return Ok(Some(tips));
            }
        }
        Ok(self.find(word).map(|id| vec![tip(word, id, false, false)]))
    }

    /// Tells the commits on the command line from the files, and adds those of options such as
    /// `--all`.
    pub fn split_words(&self, words: &Words) -> Result<(Vec<Tip>, Vec<String>)> {
        let mut tips = Vec::new();
        let count = words.before_dashes.unwrap_or(words.operands.len());
        let mut is_negated = false;
        let mut options = words.options.iter().enumerate().peekable();
        let mut read_options = |until: usize, tips: &mut Vec<Tip>, is_negated: &mut bool| {
            while let Some((_, given)) = options.next_if(|(at, _)| *at < until) {
                let found = match (given.name, given.value.as_deref()) {
                    ("not", _) => {
                        *is_negated = !*is_negated;
                        continue;
                    }
                    ("all", _) => self.tips_of("refs/", None)?,
                    ("branches", pattern) => self.tips_of("refs/heads/", pattern)?,
                    ("tags", pattern) => self.tips_of("refs/tags/", pattern)?,
                    ("remotes", pattern) => self.tips_of("refs/remotes/", pattern)?,
                    ("glob", pattern) => {
                        let pattern = pattern.unwrap_or_default().trim_start_matches("refs/");
                        self.tips_of("refs/", Some(pattern))?
                    }
                    _ => continue,
                };
                let negate = |tip: Tip| Tip {
                    is_hidden: *is_negated,
                    ..tip
                };
                tips.extend(found.into_iter().map(negate));
                if given.name == "all"
                    && let Some(id) = self.find("HEAD")
                {
                    tips.push(Tip {
                        word: "HEAD".into(),
                        id,
                        is_hidden: *is_negated,
                        is_right: false,
                    });
                }
            }
            Ok::<(), crate::stop::Stop>(())
        };
        let mut paths = None;
        for (at, word) in words.operands[..count].iter().enumerate() {
            read_options(words.places[at], &mut tips, &mut is_negated)?;
            let is_file = || {
                self.repo.workdir().is_some()
                    && (word.starts_with(':')
                        || word.contains(['*', '?', '['])
                        || std::fs::symlink_metadata(word).is_ok())
            };
            match self.read_tips(word)? {
                Some(found) => {
                    if words.before_dashes.is_none() && is_file() && !word.contains(':') {
                        return fatal(format!(
                            "ambiguous argument '{word}': both revision and filename\n\
                             Use '--' to separate paths from revisions, like this:\n\
                             'git <command> [<revision>...] -- [<file>...]'"
                        ));
                    }
                    let negate = |tip: Tip| Tip {
                        is_hidden: tip.is_hidden != is_negated,
                        ..tip
                    };
                    tips.extend(found.into_iter().map(negate));
                }
                None if words.before_dashes.is_some() => {
                    return fatal(format!("bad revision '{word}'"));
                }
                None if is_file() => {
                    for path in &words.operands[at..] {
                        if std::fs::symlink_metadata(path).is_err()
                            && !path.starts_with(':')
                            && !path.contains(['*', '?', '['])
                        {
                            return fatal(format!(
                                "{path}: no such path in the working tree.\n\
                                 Use 'git <command> -- <path>...' to specify paths that do not \
                                 exist locally."
                            ));
                        }
                    }
                    paths = Some(words.operands[at..].to_vec());
                    break;
                }
                None => return fatal(unknown(self, word)),
            }
        }
        read_options(usize::MAX, &mut tips, &mut is_negated)?;
        let paths = paths.unwrap_or_else(|| words.operands[count..].to_vec());
        Ok((tips, paths))
    }

    /// The targets of all references below a name.
    fn tips_of(&self, start: &str, pattern: Option<&str>) -> Result<Vec<Tip>> {
        let mut tips = Vec::new();
        for (name, id) in self.references(start)? {
            let short = &name[start.len()..];
            let is_wanted = pattern.is_none_or(|pattern| {
                let options = ristux_programs::glob::Options::default();
                match pattern.contains(['*', '?', '[']) {
                    true => ristux_programs::glob::matches(
                        pattern.as_bytes(),
                        short.as_bytes(),
                        options,
                    ),
                    false => short == pattern || short.starts_with(&format!("{pattern}/")),
                }
            });
            if is_wanted {
                tips.push(Tip {
                    word: name,
                    id,
                    is_hidden: false,
                    is_right: false,
                });
            }
        }
        Ok(tips)
    }

    /// All references below a name, with the object that each leads to.
    pub fn references(&self, start: &str) -> Result<Vec<(String, ObjectId)>> {
        let mut found = Vec::new();
        for reference in self.repo.references()?.all()? {
            let Ok(mut reference) = reference else {
                continue;
            };
            let name = reference.name().as_bstr().to_string();
            if !name.starts_with(start) {
                continue;
            }
            // Those that lead nowhere are left out.
            let id = match reference.try_id() {
                Some(id) => id.detach(),
                None => match reference.follow_to_object() {
                    Ok(id) => id.detach(),
                    Err(_) => continue,
                },
            };
            found.push((name, id));
        }
        found.sort();
        Ok(found)
    }

    /// What is needed of a commit to walk on.
    pub fn info(&self, id: ObjectId) -> Result<Info> {
        let commit = self.repo.find_commit(id)?;
        let read = commit.decode()?;
        Ok(Info {
            tree: read.tree(),
            parents: read.parents().collect(),
            time: read.committer()?.seconds(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Info {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub time: i64,
}

#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Order {
    /// The newest first, as they are found.
    #[default]
    Found,
    /// No parent before its children, branches in one piece.
    Topology,
    /// No parent before its children, otherwise the newest first.
    Date,
}

/// A commit that was reached.
#[derive(Debug, Clone)]
pub struct Reached {
    pub id: ObjectId,
    /// The parents that belong to what is shown.
    pub parents: Vec<ObjectId>,
    pub time: i64,
}

/// Walks from commits to their parents.
pub struct Walk<'a, 'f> {
    git: &'a Git,
    filter: &'f mut Filter<'a>,
    infos: HashMap<ObjectId, Rc<Info>>,
    /// Commits whose parents are not here, in a repository that is not complete.
    shallow: HashSet<ObjectId>,
    pub order: Order,
    pub first_parent: bool,
    pub since: Option<i64>,
    /// Keeps the whole history of files, also that of branches that did not matter.
    pub is_full: bool,
    pub needs_parents: bool,
    queue: BinaryHeap<(i64, Reverse<usize>, ObjectId)>,
    seen: HashSet<ObjectId>,
    count: usize,
    list: Option<std::vec::IntoIter<Reached>>,
}

impl<'a, 'f> Walk<'a, 'f> {
    pub fn new(git: &'a Git, filter: &'f mut Filter<'a>) -> Result<Self> {
        let shallow = git.repo.shallow_commits()?;
        let shallow = shallow.map(|ids| ids.iter().copied().collect());
        Ok(Self {
            git,
            filter,
            infos: HashMap::new(),
            shallow: shallow.unwrap_or_default(),
            order: Order::default(),
            first_parent: false,
            since: None,
            is_full: false,
            needs_parents: false,
            queue: BinaryHeap::new(),
            seen: HashSet::new(),
            count: 0,
            list: None,
        })
    }

    pub fn info(&mut self, id: ObjectId) -> Result<Rc<Info>> {
        if let Some(info) = self.infos.get(&id) {
            return Ok(info.clone());
        }
        let mut info = self.git.info(id)?;
        if self.shallow.contains(&id) {
            info.parents.clear();
        }
        let info = Rc::new(info);
        self.infos.insert(id, info.clone());
        Ok(info)
    }

    fn push(&mut self, id: ObjectId) -> Result {
        if self.seen.insert(id) {
            let time = self.info(id)?.time;
            self.queue.push((time, Reverse(self.count), id));
            self.count += 1;
        }
        Ok(())
    }

    /// The first commits, and those that are left out with all that they reach.
    pub fn start(&mut self, tips: &[ObjectId], hidden: &[ObjectId]) -> Result {
        if hidden.is_empty() && self.order == Order::Found && !self.needs_parents {
            for tip in tips {
                self.push(*tip)?;
            }
            return Ok(());
        }
        let hidden = self.hide(tips, hidden)?;
        let mut list = Vec::new();
        for tip in tips {
            if !hidden.contains(tip) {
                self.push(*tip)?;
            }
        }
        while let Some((_, _, id)) = self.queue.pop() {
            if let Some((parents, is_shown)) = self.visit(id, &hidden)? {
                let time = self.info(id)?.time;
                list.push((Reached { id, parents, time }, is_shown));
            }
        }
        if self.needs_parents {
            rewrite(&mut list);
        }
        let mut list: Vec<Reached> = list
            .into_iter()
            .filter(|(_, is_shown)| *is_shown)
            .map(|(reached, _)| reached)
            .collect();
        if self.order != Order::Found {
            list = sort(list, self.order);
        }
        self.list = Some(list.into_iter());
        Ok(())
    }

    /// All commits that are left out, as far as they matter.
    fn hide(&mut self, tips: &[ObjectId], hidden: &[ObjectId]) -> Result<HashSet<ObjectId>> {
        let mut left_out: HashSet<ObjectId> = HashSet::new();
        if hidden.is_empty() {
            return Ok(left_out);
        }
        let mut queue = BinaryHeap::new();
        let mut seen = HashSet::new();
        for id in hidden {
            left_out.insert(*id);
        }
        for id in tips.iter().chain(hidden) {
            if seen.insert(*id) {
                queue.push((self.info(*id)?.time, *id));
            }
        }
        // Clocks can be wrong, so it goes on for a while after the last commit that counts.
        let mut spare = 64;
        while let Some((_, id)) = queue.pop() {
            let is_hidden = left_out.contains(&id);
            for parent in self.info(id)?.parents.clone() {
                if is_hidden && left_out.insert(parent) && seen.contains(&parent) {
                    // It was passed before, so what it reaches has to follow.
                    let mut behind = vec![parent];
                    while let Some(id) = behind.pop() {
                        for parent in self.info(id)?.parents.clone() {
                            if seen.contains(&parent) && left_out.insert(parent) {
                                behind.push(parent);
                            }
                        }
                    }
                }
                if seen.insert(parent) {
                    queue.push((self.info(parent)?.time, parent));
                }
            }
            match queue.iter().any(|(_, id)| !left_out.contains(id)) {
                true => spare = 64,
                false if spare == 0 => break,
                false => spare -= 1,
            }
        }
        Ok(left_out)
    }

    /// Whether the files that are asked for are the same in both.
    fn is_same(&mut self, old: Option<ObjectId>, new: ObjectId) -> Result<bool> {
        if old == Some(new) {
            return Ok(true);
        }
        let old_side = Source::Tree(old);
        let pairs = self
            .git
            .compare(old_side, Source::Tree(Some(new)), self.filter)?;
        Ok(pairs.is_empty())
    }

    /// Goes on to the parents of a commit. Gives those that matter, and whether the commit
    /// itself is to be shown.
    fn visit(
        &mut self,
        id: ObjectId,
        hidden: &HashSet<ObjectId>,
    ) -> Result<Option<(Vec<ObjectId>, bool)>> {
        let info = self.info(id)?;
        if self.since.is_some_and(|since| info.time < since) {
            return Ok(None);
        }
        let mut parents = info.parents.clone();
        if self.first_parent {
            parents.truncate(1);
        }
        let mut is_shown = true;
        if !self.filter.is_empty() {
            is_shown = match parents.is_empty() {
                true => !self.is_same(None, info.tree)?,
                false => {
                    let (mut changed, mut relevant_changed) = (false, false);
                    let mut has_relevant = false;
                    for parent in parents.clone() {
                        let is_relevant = !hidden.contains(&parent);
                        has_relevant |= is_relevant;
                        let tree = self.info(parent)?.tree;
                        if self.is_same(Some(tree), info.tree)? {
                            if is_relevant && !self.is_full {
                                // The others did not matter for these files.
                                parents = vec![parent];
                                (changed, relevant_changed) = (false, false);
                                break;
                            }
                        } else {
                            changed = true;
                            relevant_changed |= is_relevant;
                        }
                    }
                    if has_relevant {
                        relevant_changed
                    } else {
                        changed
                    }
                }
            };
        }
        parents.retain(|parent| !hidden.contains(parent));
        for parent in &parents {
            self.push(*parent)?;
        }
        Ok(Some((parents, is_shown)))
    }

    pub fn next(&mut self) -> Result<Option<Reached>> {
        if let Some(list) = &mut self.list {
            return Ok(list.next());
        }
        let hidden = HashSet::new();
        while let Some((time, _, id)) = self.queue.pop() {
            if let Some((parents, true)) = self.visit(id, &hidden)? {
                return Ok(Some(Reached { id, parents, time }));
            }
        }
        Ok(None)
    }
}

/// Leads from each commit to the next ones that are shown.
fn rewrite(list: &mut [(Reached, bool)]) {
    let known: HashMap<ObjectId, (Vec<ObjectId>, bool)> = list
        .iter()
        .map(|(reached, is_shown)| (reached.id, (reached.parents.clone(), *is_shown)))
        .collect();
    for (reached, _) in list {
        let mut parents: Vec<ObjectId> = Vec::new();
        for parent in &reached.parents {
            let mut at = Some(*parent);
            while let Some(id) = at {
                match known.get(&id) {
                    Some((next, false)) if next.len() <= 1 => at = next.first().copied(),
                    Some(_) => break,
                    None => at = None,
                }
            }
            if let Some(id) = at
                && !parents.contains(&id)
            {
                parents.push(id);
            }
        }
        reached.parents = parents;
    }
}

/// Puts children before their parents.
pub fn sort(list: Vec<Reached>, order: Order) -> Vec<Reached> {
    let mut children: HashMap<ObjectId, usize> =
        list.iter().map(|reached| (reached.id, 0)).collect();
    for parent in list.iter().flat_map(|reached| &reached.parents) {
        if let Some(count) = children.get_mut(parent) {
            *count += 1;
        }
    }
    let first: Vec<ObjectId> = list
        .iter()
        .map(|reached| reached.id)
        .filter(|id| children[id] == 0)
        .collect();
    let len = list.len();
    let mut left: HashMap<ObjectId, Reached> = list
        .into_iter()
        .map(|reached| (reached.id, reached))
        .collect();
    let mut sorted = Vec::with_capacity(len);
    let mut stack: Vec<ObjectId> = Vec::new();
    let mut heap = BinaryHeap::new();
    let mut count = 0;
    for id in first.iter().rev() {
        stack.push(*id);
    }
    for id in &first {
        heap.push((left[id].time, Reverse(count), *id));
        count += 1;
    }
    loop {
        let next = match order {
            Order::Date => heap.pop().map(|entry| entry.2),
            _ => stack.pop(),
        };
        let Some(reached) = next.and_then(|id| left.remove(&id)) else {
            break;
        };
        for parent in &reached.parents {
            if let Some(count_left) = children.get_mut(parent) {
                *count_left -= 1;
                if *count_left == 0
                    && let Some(found) = left.get(parent)
                {
                    stack.push(*parent);
                    heap.push((found.time, Reverse(count), *parent));
                    count += 1;
                }
            }
        }
        sorted.push(reached);
    }
    sorted
}

/// The names that lead to a commit, as `git log --decorate` shows them.
pub struct Decorations {
    names: HashMap<ObjectId, Vec<String>>,
    head: Option<ObjectId>,
    branch: Option<String>,
}

impl Decorations {
    pub fn read(git: &Git) -> Result<Self> {
        let mut names: HashMap<ObjectId, Vec<String>> = HashMap::new();
        for (name, id) in git.references("refs/")? {
            let is_usual = ["refs/heads/", "refs/remotes/", "refs/tags/"]
                .iter()
                .any(|start| name.starts_with(start));
            if !is_usual && name != "refs/stash" {
                continue;
            }
            let id = git.peel(id).unwrap_or(id);
            names.entry(id).or_default().insert(0, name);
        }
        let (head, branch) = match git.head() {
            Ok(crate::repository::Head::Branch(name, id)) => (id, Some(name)),
            Ok(crate::repository::Head::Detached(id)) => (Some(id), None),
            Err(_) => (None, None),
        };
        Ok(Self {
            names,
            head,
            branch,
        })
    }

    /// The names of a commit, each with its color, and `HEAD` first.
    pub fn of(&self, id: ObjectId, is_full: bool) -> Vec<(&'static str, String)> {
        const HEAD: &str = "\x1b[1;36m";
        const BRANCH: &str = "\x1b[1;32m";
        const REMOTE: &str = "\x1b[1;31m";
        const TAG: &str = "\x1b[1;33m";
        const STASH: &str = "\x1b[1;35m";
        let mut found = Vec::new();
        let is_head = self.head == Some(id);
        let current = self
            .branch
            .as_ref()
            .map(|branch| format!("refs/heads/{branch}"));
        if is_head {
            found.push((HEAD, String::from("HEAD")));
        }
        for name in self.names.get(&id).into_iter().flatten() {
            let (color, start) = if name.starts_with("refs/heads/") {
                (BRANCH, "refs/heads/")
            } else if name.starts_with("refs/remotes/") {
                (REMOTE, "refs/remotes/")
            } else if name.starts_with("refs/tags/") {
                (TAG, "refs/tags/")
            } else {
                (STASH, "")
            };
            let short = if is_full {
                name.as_str()
            } else {
                &name[start.len()..]
            };
            let shown = if color == TAG {
                format!("tag: {short}")
            } else {
                short.to_owned()
            };
            match is_head && Some(name) == current.as_ref() {
                true => found.insert(1, (color, format!("-> {shown}"))),
                false => found.push((color, shown)),
            }
        }
        found
    }
}

/// The part of a message that is its title, in one line, and the rest.
pub fn title_and_body(message: &BStr) -> (BString, BString) {
    let mut lines = message.split_inclusive(|byte| *byte == b'\n').peekable();
    while lines.next_if(|line| line.trim().is_empty()).is_some() {}
    let mut title = BString::default();
    while let Some(line) = lines.next_if(|line| !line.trim().is_empty()) {
        if !title.is_empty() {
            title.push(b' ');
        }
        title.extend_from_slice(line.trim_end());
    }
    while lines.next_if(|line| line.trim().is_empty()).is_some() {}
    let body: Vec<&[u8]> = lines.collect();
    (title, body.concat().into())
}
