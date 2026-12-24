//! `git blame`: which commit wrote each line of a file.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Write},
};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    changes::{Filter, Renames, Side, Source},
    lines::{range_of, tidy},
    patch::{Change, Shape, Space, lines_of},
    pretty::{Commit, DateStyle, Dates, Person},
    repository::Git,
    revisions::{Walk, title_and_body},
    stop::{About, Result, Stop, fatal},
    words::{Known, Style},
};

const KNOWN: Known = Known {
    usage: "git blame [<options>] [<rev-opts>] [<rev>] [--] <file>

    <rev-opts> are documented in git-rev-list(1)

    --[no-]incremental    show blame entries as we find them, incrementally
    -b                    do not show object names of boundary commits (Default: off)
    --[no-]root           do not treat root commits as boundaries (Default: off)
    --[no-]show-stats     show work cost statistics
    --[no-]progress       force progress reporting
    --[no-]score-debug    show output score for blame entries
    -f, --[no-]show-name  show original filename (Default: auto)
    -n, --[no-]show-number
                          show original linenumber (Default: off)
    -p, --[no-]porcelain  show in a format designed for machine consumption
    --[no-]line-porcelain show porcelain format with per-line commit information
    -c                    use the same output mode as git-annotate (Default: off)
    -t                    show raw timestamp (Default: off)
    -l                    show long commit SHA1 (Default: off)
    -s                    suppress author name and timestamp (Default: off)
    -e, --[no-]show-email show author email instead of name (Default: off)
    -w                    ignore whitespace differences
    --[no-]ignore-rev <rev>
                          ignore <rev> when blaming
    --[no-]ignore-revs-file <file>
                          ignore revisions from <file>
    --[no-]color-lines    color redundant metadata from previous line differently
    --[no-]color-by-age   color lines by age
    --[no-]minimal        spend extra cycles to find better match
    -S <file>             use revisions from <file> instead of calling git-rev-list
    --[no-]contents <file>
                          use <file>'s contents as the final image
    -C[<score>]           find line copies within and across files
    -M[<score>]           find line movements within and across files
    -L <range>            process only line range <start>,<end> or function :<funcname>
    --[no-]abbrev[=<n>]   use <n> digits to display object names
",
    options: "/incremental b /root /show-stats /progress /score-debug f/show-name n/show-number \
              p/porcelain /line-porcelain c t l s e/show-email w /ignore-rev= \
              /ignore-revs-file= /color-lines /color-by-age /minimal S= /contents= C? M? L= \
              /abbrev? /date= /first-parent /since= /reverse /no-renames",
    style: Style::Usual,
};

/// A group of lines that came into the file together. Lines count from 0.
#[derive(Clone, Debug, PartialEq)]
struct Group {
    /// Where they are now.
    at: usize,
    /// Where they are in the version of the commit.
    from: usize,
    len: usize,
}

/// Lines whose origin is known.
struct Origin {
    group: Group,
    commit: ObjectId,
    path: BString,
}

/// The commit before the one that wrote a line, and the name of the file there.
type Before = (ObjectId, BString);

struct Blame<'a> {
    git: &'a Git,
    shape: Shape,
    /// Commits that are only passed through, as `--ignore-rev` wants.
    ignored: HashSet<ObjectId>,
    /// Commits at which the search ends.
    hidden: HashSet<ObjectId>,
    shallow: HashSet<ObjectId>,
    first_parent: bool,
    before: HashMap<(ObjectId, BString), Before>,
    /// What each commit still has to answer for, by the name of the file.
    left: HashMap<ObjectId, BTreeMap<BString, Vec<Group>>>,
    /// The commits to look at, by their time and the order in which they came.
    queue: BTreeMap<(std::cmp::Reverse<i64>, usize), ObjectId>,
    count: usize,
}

/// Shares lines between a commit and its parent, whose version differs by `changes`. The first
/// part is for the parent, the second one stays.
fn share(groups: &[Group], changes: &[Change]) -> (Vec<Group>, Vec<Group>) {
    let (mut given, mut kept) = (Vec::new(), Vec::new());
    for group in groups {
        let end = group.from + group.len;
        let mut from = group.from;
        let mut shift = 0isize;
        let mut part = |start: usize, end: usize, shift: Option<isize>| {
            if start >= end {
                return;
            }
            let piece = Group {
                at: group.at + (start - group.from),
                from: start.saturating_add_signed(shift.unwrap_or(0)),
                len: end - start,
            };
            match shift {
                Some(_) => given.push(piece),
                None => kept.push(piece),
            }
        };
        // Only those from the first one that reaches into the group on matter.
        let first = changes.partition_point(|change| change.new.end <= from);
        if let Some(last) = first.checked_sub(1).map(|at| &changes[at]) {
            shift = last.old.end as isize - last.new.end as isize;
        }
        for change in &changes[first..] {
            if change.new.start >= end {
                break;
            }
            part(from, change.new.start.max(from), Some(shift));
            part(change.new.start.max(from), change.new.end.min(end), None);
            from = change.new.end.clamp(from, end);
            shift = change.old.end as isize - change.new.end as isize;
        }
        part(from, end, Some(shift));
    }
    (given, kept)
}

impl Blame<'_> {
    fn add(&mut self, commit: ObjectId, path: BString, mut groups: Vec<Group>) -> Result {
        if groups.is_empty() {
            return Ok(());
        }
        if !self.left.contains_key(&commit) {
            let time = self.git.info(commit)?.time;
            self.count += 1;
            let key = (std::cmp::Reverse(time), self.count);
            self.queue.insert(key, commit);
        }
        let files = self.left.entry(commit).or_default();
        files.entry(path).or_default().append(&mut groups);
        Ok(())
    }

    /// The mode and content of a file in a commit.
    fn entry(&self, commit: ObjectId, path: &BString) -> Result<Option<(u32, ObjectId)>> {
        let tree = self.git.repo.find_tree(self.git.info(commit)?.tree)?;
        let entry = tree.lookup_entry(path.split_str("/"))?;
        let entry = entry.filter(|entry| !entry.mode().is_tree());
        Ok(entry.map(|entry| (u32::from(entry.mode().value()), entry.object_id())))
    }

    /// The name that a file had in the parent of a commit.
    fn old_name(
        &self,
        commit: ObjectId,
        parent: ObjectId,
        path: &BString,
    ) -> Result<Option<BString>> {
        let git = self.git;
        let old = Source::Tree(Some(git.info(parent)?.tree));
        let new = Source::Tree(Some(git.info(commit)?.tree));
        let mut all = Filter::new(git, &[])?;
        let mut pairs = git.compare(old, new, &mut all)?;
        // Other new files do not matter, and comparing them takes time.
        pairs.retain(|pair| pair.old.is_some() || pair.path() == path);
        let found = git.find_renames(pairs, old, &Renames::default())?;
        let pair = found
            .into_iter()
            .find(|pair| pair.path() == path && pair.is_rename());
        Ok(pair.and_then(|pair| pair.old).map(|side| side.path))
    }

    fn read(&self, id: ObjectId) -> Result<Vec<u8>> {
        Ok(self.git.repo.find_object(id)?.detach().data)
    }

    /// Hands the lines of a file on to the parents of a commit. Gives those that are new in it.
    fn step(&mut self, commit: ObjectId, path: &BString, groups: Vec<Group>) -> Result<Vec<Group>> {
        let mut parents = match self.shallow.contains(&commit) {
            true => Vec::new(),
            false => self.git.info(commit)?.parents,
        };
        if self.first_parent {
            parents.truncate(1);
        }
        if self.hidden.contains(&commit) || parents.is_empty() {
            return Ok(groups);
        }
        let Some((_, id)) = self.entry(commit, path)? else {
            return Ok(groups);
        };
        let new = self.read(id)?;
        self.pass_on(commit, &parents, path, &new, Some(id), groups)
    }

    fn pass_on(
        &mut self,
        commit: ObjectId,
        parents: &[ObjectId],
        path: &BString,
        new: &[u8],
        id: Option<ObjectId>,
        groups: Vec<Group>,
    ) -> Result<Vec<Group>> {
        let mut origins: Vec<Option<(BString, ObjectId)>> = vec![None; parents.len()];
        for looks_for_renames in [false, true] {
            for (at, parent) in parents.iter().enumerate() {
                if origins[at].is_some() {
                    continue;
                }
                let name = match looks_for_renames {
                    false => Some(path.clone()),
                    // Files that were never in a commit have no other name.
                    true if commit.is_null() => None,
                    true => self.old_name(commit, *parent, path)?,
                };
                let Some(name) = name else {
                    continue;
                };
                let Some((_, old)) = self.entry(*parent, &name)? else {
                    continue;
                };
                if Some(old) == id {
                    self.add(*parent, name, groups)?;
                    return Ok(Vec::new());
                }
                origins[at] = Some((name, old));
            }
        }
        let new = lines_of(new);
        let mut groups = groups;
        for (parent, origin) in parents.iter().zip(origins) {
            let Some((name, old)) = origin else {
                continue;
            };
            let key = (commit, path.clone());
            let before = (*parent, name.clone());
            self.before.entry(key).or_insert(before);
            if groups.is_empty() {
                continue;
            }
            let old = self.read(old)?;
            let changes = self.shape.changes(&lines_of(&old), &new);
            let (mut given, mut kept) = share(&groups, &changes);
            if self.ignored.contains(&commit) {
                // Changed lines go to those that they took the place of.
                let mut really_new = Vec::new();
                for group in kept {
                    for step in 0..group.len {
                        let from = group.from + step;
                        let one = Group {
                            at: group.at + step,
                            from,
                            len: 1,
                        };
                        let change = changes.iter().find(|change| change.new.contains(&from));
                        match change.filter(|change| !change.old.is_empty()) {
                            Some(change) => {
                                let far = (from - change.new.start).min(change.old.len() - 1);
                                given.push(Group {
                                    from: change.old.start + far,
                                    ..one
                                });
                            }
                            None => really_new.push(one),
                        }
                    }
                }
                kept = really_new;
            }
            self.add(*parent, name, given)?;
            groups = kept;
        }
        Ok(groups)
    }
}

/// Puts lines that follow each other in both versions together.
fn join(mut known: Vec<Origin>) -> Vec<Origin> {
    known.sort_by_key(|one| one.group.at);
    let mut joined: Vec<Origin> = Vec::new();
    for one in known {
        match joined.last_mut() {
            Some(last)
                if last.commit == one.commit
                    && last.path == one.path
                    && last.group.at + last.group.len == one.group.at
                    && last.group.from + last.group.len == one.group.from =>
            {
                last.group.len += one.group.len;
            }
            _ => joined.push(one),
        }
    }
    joined
}

fn width(text: &str) -> usize {
    ristux_programs::format::width_of(text)
}

/// How much room a date takes at most.
fn date_width(dates: &Dates) -> usize {
    match &dates.style {
        DateStyle::Usual => 30,
        DateStyle::Iso | DateStyle::StrictIso => 25,
        DateStyle::Mail => 31,
        DateStyle::Short | DateStyle::Unix => 10,
        DateStyle::Raw => 16,
        DateStyle::Relative => 22,
        DateStyle::Custom(_) => width(&dates.show(0, 0)),
    }
}

/// `git annotate`, which prints in an older way.
pub fn annotate(words: &[String]) -> Result {
    let mut all = vec!["-c".to_owned()];
    all.extend(words.iter().cloned());
    run(&all)
}

pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let has = |name: &str| words.has(name);
    // The file is the last word, or the only one after `--`.
    let mut operands = words.operands.clone();
    let split = words.before_dashes.unwrap_or(operands.len());
    let is_after = split < operands.len();
    let word = match is_after {
        true if operands.len() == split + 1 => operands.pop(),
        true => None,
        false => {
            // `git blame file rev` works as well.
            let is_other = operands.len() > 1
                && git.repo.workdir().is_some()
                && !std::path::Path::new(&operands[operands.len() - 1]).exists()
                && std::path::Path::new(&operands[0]).exists();
            match is_other {
                true => Some(operands.remove(0)),
                false => operands.pop(),
            }
        }
    };
    let Some(word) = word else {
        return Err(KNOWN.wrong(""));
    };
    let path = git.name(&word)?;
    let mut tip = None;
    let mut hidden = Vec::new();
    for operand in &operands {
        let Some(tips) = git.read_tips(operand)? else {
            return fatal(format!("bad revision '{operand}'"));
        };
        for one in tips {
            let id = git.peel(one.id)?;
            if one.is_hidden {
                hidden.push(id);
            } else if tip.replace((id, one.word.clone())).is_some() {
                return fatal("More than one commit to dig from");
            }
        }
    }
    if has("reverse") {
        return fatal("--reverse is not supported");
    }
    let mut shape = Shape {
        context: 0,
        ..Shape::default()
    };
    if has("w") {
        shape.space = Space::All;
    }
    let mut blame = Blame {
        git: &git,
        shape,
        ignored: HashSet::new(),
        hidden: HashSet::new(),
        shallow: git
            .repo
            .shallow_commits()?
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default(),
        first_parent: has("first-parent"),
        before: HashMap::new(),
        left: HashMap::new(),
        queue: BTreeMap::new(),
        count: 0,
    };
    for word in words.values("ignore-rev") {
        match git.find(word) {
            Some(id) => blame.ignored.insert(git.peel(id)?),
            None => return fatal(format!("cannot find revision {word} to ignore")),
        };
    }
    let from_setting = git.setting("blame.ignoreRevsFile");
    let files = words.values("ignore-revs-file").map(str::to_owned);
    for file in from_setting
        .into_iter()
        .chain(files)
        .filter(|file| !file.is_empty())
    {
        let text = std::fs::read_to_string(&file)
            .about(format!("could not open object name list: {file}"))?;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            match ObjectId::from_hex(line.as_bytes()) {
                Ok(id) => blame.ignored.insert(id),
                Err(_) => return fatal(format!("invalid object name: {line}")),
            };
        }
    }
    if !hidden.is_empty() {
        let mut all = Filter::new(&git, &[])?;
        let mut walk = Walk::new(&git, &mut all)?;
        walk.start(&hidden, &[])?;
        while let Some(reached) = walk.next()? {
            blame.hidden.insert(reached.id);
        }
    }
    let head = git.head()?.id();
    let start = match &tip {
        Some((id, _)) => Some(*id),
        None => head,
    };
    let Some(start) = start else {
        return fatal("no such ref: HEAD");
    };
    // Without a commit, the file as it is now counts.
    let uses_files = tip.is_none() && git.repo.workdir().is_some();
    let content = match (words.value("contents"), uses_files) {
        (Some(file), _) => {
            let text = match file {
                "-" => {
                    let mut text = Vec::new();
                    io::Read::read_to_end(&mut io::stdin(), &mut text)?;
                    text
                }
                file => std::fs::read(file).about(format!("Cannot stat '{file}'"))?,
            };
            Some(git.file_to_git(path.as_bstr(), text)?)
        }
        (None, true) => {
            if blame.entry(start, &path)?.is_none()
                && crate::index::Index::read(&git)?
                    .get(path.as_bstr())
                    .is_none()
            {
                return fatal(format!("no such path '{path}' in HEAD"));
            }
            let Some(mode) = git.mode_of_file(path.as_bstr()) else {
                return fatal(format!("Cannot lstat '{path}': No such file or directory"));
            };
            let side = Side {
                path: path.clone(),
                mode,
                id: None,
            };
            Some(git.content(&side)?)
        }
        (None, false) => None,
    };
    let text = match &content {
        Some(text) => text.clone(),
        None => match blame.entry(start, &path)? {
            Some((_, id)) => blame.read(id)?,
            None => {
                let name = tip.as_ref().map_or("HEAD", |tip| &tip.1);
                return fatal(format!("no such path {path} in {name}"));
            }
        },
    };
    let lines = lines_of(&text);
    let mut ranges = Vec::new();
    for value in words.values("L") {
        let range = match value.strip_prefix(':') {
            Some(name) => Err(name),
            None => Ok(value),
        };
        ranges.push(range_of(range, &lines, &path)?);
    }
    if words.value("L").is_none() {
        ranges.push(0..lines.len());
    }
    let groups: Vec<Group> = tidy(ranges)
        .into_iter()
        .map(|range| Group {
            at: range.start,
            from: range.start,
            len: range.len(),
        })
        .collect();
    let nobody = ObjectId::null(gix::hash::Kind::Sha1);
    let mut known: Vec<Origin> = Vec::new();
    let mut order: Vec<ObjectId> = Vec::new();
    match &content {
        Some(text) => {
            let mut parents = vec![start];
            if tip.is_none() {
                parents.extend(git.own_id("MERGE_HEAD"));
            }
            let id = git.id_of(text)?;
            let kept = blame.pass_on(nobody, &parents, &path, text, Some(id), groups)?;
            if !kept.is_empty() {
                order.push(nobody);
            }
            known.extend(kept.into_iter().map(|group| Origin {
                group,
                commit: nobody,
                path: path.clone(),
            }));
        }
        None => blame.add(start, path.clone(), groups)?,
    }
    while let Some((_, commit)) = blame.queue.pop_first() {
        for (name, mut groups) in blame.left.remove(&commit).unwrap_or_default() {
            groups.sort_by_key(|group| group.from);
            let kept = blame.step(commit, &name, groups)?;
            if !kept.is_empty() && !order.contains(&commit) {
                order.push(commit);
            }
            known.extend(kept.into_iter().map(|group| Origin {
                group,
                commit,
                path: name.clone(),
            }));
        }
    }
    let known = join(known);
    let mut out = io::BufWriter::with_capacity(1 << 16, io::stdout().lock());
    let mut commits: HashMap<ObjectId, Commit> = HashMap::new();
    let (now, zone) = crate::moves::now();
    let people = git.repo.open_mailmap();
    for id in &order {
        let commit = if id.is_null() {
            let person = Person {
                name: "Not Committed Yet".into(),
                email: "not.committed.yet".into(),
                time: now,
                zone,
            };
            let from = words.value("contents").unwrap_or(&word);
            Commit {
                id: *id,
                tree: *id,
                parents: vec![start],
                author: person.clone(),
                committer: person,
                message: format!("Version of {path} from {from}").into(),
                head: BString::default(),
            }
        } else {
            let mut commit = git.read_commit(*id)?;
            for person in [&mut commit.author, &mut commit.committer] {
                let known = people.resolve(gix::actor::SignatureRef {
                    name: person.name.as_bstr(),
                    email: person.email.as_bstr(),
                    time: "0 +0000",
                });
                (person.name, person.email) = (known.name, known.email);
            }
            commit
        };
        commits.insert(*id, commit);
    }
    let is_boundary = |id: ObjectId| {
        let is_root = commits[&id].parents.is_empty() || blame.shallow.contains(&id);
        blame.hidden.contains(&id) || is_root && !has("root") && !git.flag("blame.showRoot", false)
    };
    let about = |id: ObjectId, name: &BString, out: &mut dyn Write| -> Result {
        let commit = &commits[&id];
        for (role, person) in [("author", &commit.author), ("committer", &commit.committer)] {
            writeln!(out, "{role} {}", person.name)?;
            writeln!(out, "{role}-mail <{}>", person.email)?;
            writeln!(
                out,
                "{role}-time {}\n{role}-tz {:+05}",
                person.time, person.zone
            )?;
        }
        let (title, _) = title_and_body(commit.message.as_bstr());
        match title.is_empty() {
            true => writeln!(out, "summary ({id})")?,
            false => writeln!(out, "summary {title}")?,
        }
        if is_boundary(id) {
            writeln!(out, "boundary")?;
        }
        if let Some((parent, name)) = blame.before.get(&(id, name.clone())) {
            let name = crate::names::quote(name.as_bstr(), true, false);
            writeln!(out, "previous {parent} {name}")?;
        }
        Ok(())
    };
    let quoted = |name: &BString| crate::names::quote(name.as_bstr(), true, false);
    if has("incremental") {
        let mut seen = HashSet::new();
        for id in &order {
            for one in known.iter().filter(|one| one.commit == *id) {
                let group = &one.group;
                writeln!(
                    out,
                    "{id} {} {} {}",
                    group.from + 1,
                    group.at + 1,
                    group.len
                )?;
                if seen.insert(*id) {
                    about(*id, &one.path, &mut out)?;
                }
                writeln!(out, "filename {}", quoted(&one.path))?;
            }
        }
        return Ok(out.flush()?);
    }
    let write_line = |out: &mut dyn Write, line: &[u8]| -> Result {
        out.write_all(line)?;
        if !line.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
        Ok(())
    };
    if has("porcelain") || has("line-porcelain") {
        let mut names: HashMap<ObjectId, HashSet<&BString>> = HashMap::new();
        for one in &known {
            names.entry(one.commit).or_default().insert(&one.path);
        }
        let mut seen = HashSet::new();
        for one in &known {
            let (id, group) = (one.commit, &one.group);
            for step in 0..group.len {
                write!(
                    out,
                    "{id} {} {}",
                    group.from + step + 1,
                    group.at + step + 1
                )?;
                if step == 0 {
                    write!(out, " {}", group.len)?;
                }
                writeln!(out)?;
                let is_new = (step == 0 && seen.insert(id)) || has("line-porcelain");
                if is_new {
                    about(id, &one.path, &mut out)?;
                }
                if is_new || step == 0 && names[&id].len() > 1 {
                    writeln!(out, "filename {}", quoted(&one.path))?;
                }
                out.write_all(b"\t")?;
                write_line(&mut out, lines[group.at + step])?;
            }
        }
        return Ok(out.flush()?);
    }
    let mut dates = Dates::read("iso")?;
    if let Some(name) = words
        .value("date")
        .map(str::to_owned)
        .or(git.setting("blame.date"))
    {
        dates = Dates::read(&name)?;
    }
    if has("t") {
        dates.style = DateStyle::Raw;
    }
    let is_old = has("c");
    let with_email = has("show-email") || git.flag("blame.showEmail", false);
    let who = |id: ObjectId| {
        let author = &commits[&id].author;
        match with_email {
            true => format!("<{}>", author.email),
            false => author.name.to_string(),
        }
    };
    let shows_name = has("show-name") || known.iter().any(|one| one.path != path);
    let longest_name = known
        .iter()
        .map(|one| width(&quoted(&one.path).to_string()))
        .max();
    let longest_who = known
        .iter()
        .map(|one| width(&who(one.commit)))
        .max()
        .unwrap_or(0);
    let digits = |number: usize| number.to_string().len();
    let last = known
        .iter()
        .map(|one| one.group.at + one.group.len)
        .max()
        .unwrap_or(0);
    let last_from = known
        .iter()
        .map(|one| one.group.from + one.group.len)
        .max()
        .unwrap_or(0);
    let len = match (
        has("l"),
        words
            .value("abbrev")
            .and_then(|len| len.parse::<usize>().ok()),
    ) {
        (true, _) => 40,
        (_, Some(len)) => (len + 1).clamp(5, 40),
        _ => {
            let short = |one: &Origin| match one.commit.is_null() {
                true => git.short_len(),
                false => git.short(one.commit).len(),
            };
            let longest = known.iter().map(short).max().unwrap_or(0);
            longest.max(git.short_len()) + 1
        }
    };
    let room = date_width(&dates);
    for one in &known {
        let (id, group) = (one.commit, &one.group);
        let author = &commits[&id].author;
        let text = id.to_string();
        let hash = match is_boundary(id) && !is_old {
            true if has("b") => " ".repeat(len),
            true => format!("^{}", &text[..len - 1]),
            false => text[..len].to_owned(),
        };
        let date = dates.show(author.time, author.zone);
        let who = who(id);
        for step in 0..group.len {
            let line = lines[group.at + step];
            let number = group.at + step + 1;
            write!(out, "{hash}")?;
            if is_old {
                let pad = 10usize.saturating_sub(width(&who));
                write!(out, "\t({}{who}\t{date:>10}\t{number})", " ".repeat(pad))?;
                write_line(&mut out, line)?;
                continue;
            }
            if shows_name {
                let name = quoted(&one.path).to_string();
                let pad = longest_name.unwrap_or(0) - width(&name);
                write!(out, " {name}{}", " ".repeat(pad))?;
            }
            if has("show-number") {
                write!(out, " {:>1$}", group.from + step + 1, digits(last_from))?;
            }
            if !has("s") {
                let pad = longest_who - width(&who);
                let after = room.saturating_sub(width(&date));
                write!(
                    out,
                    " ({who}{} {date}{}",
                    " ".repeat(pad),
                    " ".repeat(after)
                )?;
            }
            write!(out, " {number:>0$}) ", digits(last))?;
            write_line(&mut out, line)?;
        }
    }
    out.flush()?;
    match known.is_empty() && !lines.is_empty() {
        true => Err(Stop::Status(1)),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_go_to_the_parent_unless_they_changed() {
        let whole = Group {
            at: 10,
            from: 0,
            len: 6,
        };
        // Lines 2 and 3 are new, in place of one.
        let changes = [Change {
            old: 2..3,
            new: 2..4,
        }];
        let (given, kept) = share(&[whole], &changes);
        let group = |at, from, len| Group { at, from, len };
        assert_eq!(given, [group(10, 0, 2), group(14, 3, 2)]);
        assert_eq!(kept, [group(12, 2, 2)]);
    }

    #[test]
    fn lines_after_a_change_move() {
        let later = Group {
            at: 0,
            from: 8,
            len: 2,
        };
        let changes = [Change {
            old: 1..5,
            new: 1..1,
        }];
        let (given, kept) = share(&[later], &changes);
        assert_eq!(given[0].from, 12);
        assert!(kept.is_empty());
    }
}
