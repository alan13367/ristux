//! Bringing changes of two sides together, and `git merge`.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    num::NonZeroU8,
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
    diff::blob::InternedInput,
    merge::blob::{
        Resolution,
        builtin_driver::{
            self,
            text::{self, Conflict, ConflictStyle},
        },
    },
};

use crate::{
    changes::{Filter, LINK, MODULE, Renames, Source},
    index::{Entry, Index},
    patch::is_binary,
    repository::{Git, Head},
    revisions::title_and_body,
    stop::{Result, Stop, fatal},
    words::{Known, Style, Words},
};

type File = (u32, ObjectId);

/// What the sides are called in conflicts.
#[derive(Clone, Debug)]
pub struct Labels {
    pub base: String,
    pub ours: String,
    pub theirs: String,
}

/// Which side wins where both changed the same lines.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Favor {
    #[default]
    None,
    Ours,
    Theirs,
    Union,
}

/// What came out of bringing two sides together.
#[derive(Default, Debug)]
pub struct Merged {
    /// The files for the working tree, some of them with marks for conflicts.
    pub files: BTreeMap<BString, File>,
    /// The versions of files with conflicts: the common one, ours, and theirs.
    pub conflicts: BTreeMap<BString, [Option<File>; 3]>,
    /// What there is to say about each file.
    messages: Vec<(BString, String)>,
}

impl Merged {
    pub fn report(&mut self, out: &mut Vec<u8>) -> Result {
        self.messages.sort_by(|one, other| one.0.cmp(&other.0));
        for (_, message) in &self.messages {
            writeln!(out, "{message}")?;
        }
        Ok(())
    }

    pub fn tree(&self, git: &Git) -> Result<ObjectId> {
        let mut index = Index::of_tree(git, None)?;
        for (path, (mode, id)) in &self.files {
            index
                .files
                .insert(path.clone(), vec![Entry::new(*mode, *id)]);
        }
        index.write_tree(git)
    }
}

/// The state of a merge while files are gone through.
struct Merger<'a> {
    git: &'a Git,
    labels: &'a Labels,
    favor: Favor,
    /// How many letters the marks of conflicts have.
    marks: u8,
    merged: Merged,
}

impl Merger<'_> {
    fn say(&mut self, path: &BString, message: String) {
        self.merged.messages.push((path.clone(), message));
    }

    /// Brings the versions of one file together. The names are those that each side has for it.
    fn join(
        &mut self,
        path: &BString,
        [base, ours, theirs]: [Option<File>; 3],
        [our_name, their_name]: [&BString; 2],
    ) -> Result {
        let done = match (base, ours, theirs) {
            _ if ours == theirs => Some(ours),
            _ if ours == base => Some(theirs),
            _ if theirs == base => Some(ours),
            _ => None,
        };
        if let Some(done) = done {
            if let Some(file) = done {
                self.merged.files.insert(path.clone(), file);
            }
            return Ok(());
        }
        let (Some(our), Some(their)) = (ours, theirs) else {
            let (gone, kept, file) = match (ours, theirs) {
                (None, Some(file)) => (&self.labels.ours, &self.labels.theirs, file),
                (Some(file), None) => (&self.labels.theirs, &self.labels.ours, file),
                _ => return Ok(()),
            };
            let message = format!(
                "CONFLICT (modify/delete): {path} deleted in {gone} and modified in {kept}.  \
                 Version {kept} of {path} left in tree."
            );
            self.say(path, message);
            self.merged.files.insert(path.clone(), file);
            self.merged
                .conflicts
                .insert(path.clone(), [base, ours, theirs]);
            return Ok(());
        };
        // Whoever changed the mode wins.
        let mode = if base.is_some_and(|base| base.0 == our.0) {
            their.0
        } else {
            our.0
        };
        if our.1 == their.1 {
            self.merged.files.insert(path.clone(), (mode, our.1));
            return Ok(());
        }
        if base.is_some_and(|base| base.1 == our.1) {
            self.merged.files.insert(path.clone(), (mode, their.1));
            return Ok(());
        }
        if base.is_some_and(|base| base.1 == their.1) {
            self.merged.files.insert(path.clone(), (mode, our.1));
            return Ok(());
        }
        let is_special = |file: File| matches!(file.0, LINK | MODULE);
        let kind = if base.is_some() { "content" } else { "add/add" };
        if is_special(our) || is_special(their) {
            self.say(path, format!("CONFLICT ({kind}): Merge conflict in {path}"));
            self.merged.files.insert(path.clone(), our);
            self.merged
                .conflicts
                .insert(path.clone(), [base, ours, theirs]);
            return Ok(());
        }
        self.say(path, format!("Auto-merging {path}"));
        let read = |file: Option<File>| -> Result<Vec<u8>> {
            Ok(match file {
                Some((_, id)) => self.git.repo.find_object(id)?.detach().data,
                None => Vec::new(),
            })
        };
        let (old, one, other) = (read(base)?, read(ours)?, read(theirs)?);
        let (mut out, mut is_clean) = (Vec::new(), false);
        if is_binary(&old) || is_binary(&one) || is_binary(&other) {
            match self.favor {
                Favor::None | Favor::Union => {
                    eprintln!(
                        "warning: Cannot merge binary files: {path} ({} vs. {})",
                        self.labels.ours, self.labels.theirs
                    );
                    out = one;
                }
                Favor::Ours => (out, is_clean) = (one, true),
                Favor::Theirs => (out, is_clean) = (other, true),
            }
        } else {
            let name = |label: &str, name: &BString| match our_name == their_name {
                true => label.to_owned(),
                false => format!("{label}:{name}"),
            };
            let ours = name(&self.labels.ours, our_name);
            let theirs = name(&self.labels.theirs, their_name);
            let base = &self.labels.base;
            let labels = [ours.as_str(), base.as_str(), theirs.as_str()];
            let texts = [&one[..], &old[..], &other[..]];
            is_clean = join_text(
                conflict_style(self.git),
                texts,
                labels,
                self.favor,
                self.marks,
                &mut out,
            );
        }
        let id = self.git.repo.write_blob(out)?.detach();
        self.merged.files.insert(path.clone(), (mode, id));
        if !is_clean {
            self.say(path, format!("CONFLICT ({kind}): Merge conflict in {path}"));
            self.merged
                .conflicts
                .insert(path.clone(), [base, ours, theirs]);
        }
        Ok(())
    }
}

/// How the user wants to see conflicts.
pub fn conflict_style(git: &Git) -> ConflictStyle {
    match git.setting("merge.conflictStyle").as_deref() {
        Some("diff3") => ConflictStyle::Diff3,
        Some("zdiff3") => ConflictStyle::ZealousDiff3,
        _ => ConflictStyle::Merge,
    }
}

/// Brings changes of a text together. Says whether that went without a conflict.
pub fn join_text(
    style: ConflictStyle,
    [ours, base, theirs]: [&[u8]; 3],
    [our_label, base_label, their_label]: [&str; 3],
    favor: Favor,
    marks: u8,
    out: &mut Vec<u8>,
) -> bool {
    let conflict = match favor {
        Favor::None => Conflict::Keep {
            style,
            marker_size: NonZeroU8::new(marks).unwrap_or(NonZeroU8::MIN),
        },
        Favor::Ours => Conflict::ResolveWithOurs,
        Favor::Theirs => Conflict::ResolveWithTheirs,
        Favor::Union => Conflict::ResolveWithUnion,
    };
    let label = |text: &'_ str| -> Option<BString> { (!text.is_empty()).then(|| text.into()) };
    let (our_label, base_label, their_label) =
        (label(our_label), label(base_label), label(their_label));
    let labels = text::Labels {
        ancestor: base_label.as_ref().map(|label| label.as_bstr()),
        current: our_label.as_ref().map(|label| label.as_bstr()),
        other: their_label.as_ref().map(|label| label.as_bstr()),
    };
    let options = text::Options {
        conflict,
        ..Default::default()
    };
    let mut input = InternedInput::new(&b""[..], &b""[..]);
    let resolution = builtin_driver::text(out, &mut input, labels, ours, base, theirs, options);
    resolution != Resolution::Conflict
}

impl Git {
    /// Brings two trees together that were changed since a common one.
    pub fn merge_trees(
        &self,
        base: Option<ObjectId>,
        ours: Option<ObjectId>,
        theirs: Option<ObjectId>,
        labels: &Labels,
        favor: Favor,
        marks: u8,
    ) -> Result<Merged> {
        let names = |tree: Option<ObjectId>| -> Result<BTreeMap<BString, BString>> {
            let mut all = Filter::new(self, &[])?;
            let old = Source::Tree(base);
            let pairs = self.compare(old, Source::Tree(tree), &mut all)?;
            let pairs = self.find_renames(pairs, old, &Renames::default())?;
            let moved = |pair: &crate::changes::Pair| match (pair.letter(), &pair.old, &pair.new) {
                ('R', Some(old), Some(new)) => Some((old.path.clone(), new.path.clone())),
                _ => None,
            };
            Ok(pairs.iter().filter_map(moved).collect())
        };
        let (our_names, their_names) = (names(ours)?, names(theirs)?);
        let (old, one, other) = (
            self.files_of(base)?,
            self.files_of(ours)?,
            self.files_of(theirs)?,
        );
        let mut merger = Merger {
            git: self,
            labels,
            favor,
            marks,
            merged: Merged::default(),
        };
        // The names that were already seen on each side.
        let (mut seen_one, mut seen_other) = (BTreeSet::new(), BTreeSet::new());
        for (path, base) in &old {
            let our_path = our_names.get(path);
            let their_path = their_names.get(path);
            if our_path.is_none() && their_path.is_none() {
                continue;
            }
            let (our_name, their_name) = (our_path.unwrap_or(path), their_path.unwrap_or(path));
            let (our, their) = (one.get(our_name).copied(), other.get(their_name).copied());
            seen_one.insert(our_name.clone());
            seen_other.insert(their_name.clone());
            let base = Some(*base);
            if our_path.is_some() && their_path.is_some() && our_name != their_name {
                merger.say(
                    path,
                    format!(
                        "CONFLICT (rename/rename): {path} renamed to {our_name} in {} and to \
                         {their_name} in {}.",
                        labels.ours, labels.theirs
                    ),
                );
                let merged = &mut merger.merged;
                merged.conflicts.insert(path.clone(), [base, None, None]);
                merged.conflicts.insert(our_name.clone(), [None, our, None]);
                merged
                    .conflicts
                    .insert(their_name.clone(), [None, None, their]);
                merged
                    .files
                    .extend(our.map(|file| (our_name.clone(), file)));
                merged
                    .files
                    .extend(their.map(|file| (their_name.clone(), file)));
                continue;
            }
            let goal = our_path.or(their_path).unwrap_or(path);
            if our.is_none() || their.is_none() {
                let (mover, remover, file) = match our {
                    Some(file) => (&labels.ours, &labels.theirs, file),
                    None => (&labels.theirs, &labels.ours, their.unwrap_or_default_file()),
                };
                let message = format!(
                    "CONFLICT (rename/delete): {path} renamed to {goal} in {mover}, but deleted \
                     in {remover}."
                );
                merger.say(goal, message);
                if Some(file) != base {
                    let message = format!(
                        "CONFLICT (modify/delete): {goal} deleted in {remover} and modified in \
                         {mover}.  Version {mover} of {goal} left in tree."
                    );
                    merger.say(goal, message);
                }
                merger.merged.files.insert(goal.clone(), file);
                merger
                    .merged
                    .conflicts
                    .insert(goal.clone(), [base, our, their]);
                continue;
            }
            // The new name can be one that the other side gave to another file.
            let taken = match our_path {
                Some(_) if their_path.is_none() => other.get(goal),
                None => one.get(goal),
                _ => None,
            };
            if let Some(taken) = taken.filter(|_| !old.contains_key(goal)) {
                let sides = match our_path {
                    Some(_) => [None, our, Some(*taken)],
                    None => [None, Some(*taken), their],
                };
                seen_one.insert(goal.clone());
                seen_other.insert(goal.clone());
                merger.join(goal, sides, [goal, goal])?;
                continue;
            }
            merger.join(goal, [base, our, their], [our_name, their_name])?;
        }
        let left = |seen: &BTreeSet<BString>, files: &BTreeMap<BString, File>| {
            let names = files.keys().filter(|path| !seen.contains(*path));
            names.cloned().collect::<BTreeSet<BString>>()
        };
        let (left_one, left_other) = (left(&seen_one, &one), left(&seen_other, &other));
        let moved: BTreeSet<&BString> = our_names.keys().chain(their_names.keys()).collect();
        let mut paths: BTreeSet<&BString> = left_one.iter().chain(&left_other).collect();
        paths.extend(old.keys());
        for path in paths {
            let of = |names: &BTreeSet<BString>, files: &BTreeMap<BString, File>| {
                files.get(path).filter(|_| names.contains(path)).copied()
            };
            let base = old.get(path).filter(|_| !moved.contains(path)).copied();
            let sides = [base, of(&left_one, &one), of(&left_other, &other)];
            if sides != [None; 3] {
                merger.join(path, sides, [path, path])?;
            }
        }
        let mut merged = merger.merged;
        make_room(&mut merged, &one, labels);
        Ok(merged)
    }

    /// Brings two commits together. Those with several common ancestors get one made for them.
    pub fn merge_commits(
        &self,
        ours: ObjectId,
        theirs: ObjectId,
        labels: &Labels,
        favor: Favor,
    ) -> Result<Merged> {
        let bases = self.bases(ours, theirs)?;
        let (base, label) = match bases[..] {
            [] => (None, "empty tree".into()),
            [one] => (Some(self.tree_of(one)?), self.short(one)),
            _ => (
                Some(self.virtual_base(&bases)?),
                "merged common ancestors".into(),
            ),
        };
        let labels = Labels {
            base: label,
            ..labels.clone()
        };
        let (ours, theirs) = (Some(self.tree_of(ours)?), Some(self.tree_of(theirs)?));
        self.merge_trees(base, ours, theirs, &labels, favor, 7)
    }

    fn virtual_base(&self, bases: &[ObjectId]) -> Result<ObjectId> {
        let mut tree = self.tree_of(bases[0])?;
        let labels = Labels {
            base: "merged common ancestors".into(),
            ours: "Temporary merge branch 1".into(),
            theirs: "Temporary merge branch 2".into(),
        };
        for other in &bases[1..] {
            let common = self.bases(bases[0], *other)?;
            let common = common.first().map(|id| self.tree_of(*id)).transpose()?;
            let other = Some(self.tree_of(*other)?);
            let merged = self.merge_trees(common, Some(tree), other, &labels, Favor::None, 9)?;
            tree = merged.tree(self)?;
        }
        Ok(tree)
    }

    /// The best common ancestors, the oldest first.
    pub fn bases(&self, one: ObjectId, other: ObjectId) -> Result<Vec<ObjectId>> {
        let found = self.repo.merge_bases_many(one, &[other])?;
        Ok(found.into_iter().map(gix::Id::detach).collect())
    }

    pub fn is_ancestor(&self, old: ObjectId, new: ObjectId) -> Result<bool> {
        Ok(old == new || self.bases(old, new)?.contains(&old))
    }

    /// Puts the outcome into the index and the files. Gives false when changes are in the way.
    pub fn take_merged(
        &self,
        index: &mut Index,
        old: Option<ObjectId>,
        merged: &Merged,
        command: &str,
    ) -> Result<bool> {
        let tree = merged.tree(self)?;
        let obstacles = self.go_to_tree(index, old, Some(tree))?;
        if !obstacles.is_empty() {
            obstacles.report(command);
            return Ok(false);
        }
        for (path, sides) in &merged.conflicts {
            let mut entries = Vec::new();
            for (stage, side) in (1..).zip(sides) {
                entries.extend(side.map(|(mode, id)| Entry::new(mode, id).at(stage)));
            }
            index.files.insert(path.clone(), entries);
        }
        index.write(self)?;
        Ok(true)
    }

    /// Refuses to go on when the index has changes that are not in the last commit.
    pub fn staged(&self, index: &Index, tree: Option<ObjectId>) -> Result<Vec<BString>> {
        let mut committed = self.files_of(tree)?;
        let mut changed = Vec::new();
        for (path, entries) in &index.files {
            let entry = &entries[0];
            if committed.remove(path) != Some((entry.mode, entry.id)) || entry.stage > 0 {
                changed.push(path.clone());
            }
        }
        changed.extend(committed.into_keys());
        changed.sort();
        Ok(changed)
    }
}

trait OrEmpty {
    fn unwrap_or_default_file(self) -> File;
}

impl OrEmpty for Option<File> {
    fn unwrap_or_default_file(self) -> File {
        self.unwrap_or((0o100644, ObjectId::empty_blob(gix::hash::Kind::Sha1)))
    }
}

/// Gives another name to files that have the one of a directory.
fn make_room(merged: &mut Merged, ours: &BTreeMap<BString, File>, labels: &Labels) {
    let mut blocked = Vec::new();
    for path in merged.files.keys() {
        let mut start = path.clone();
        start.push(b'/');
        let mut after = merged.files.range::<BString, _>(&start..);
        if after
            .next()
            .is_some_and(|(name, _)| name.starts_with(&start))
        {
            blocked.push(path.clone());
        }
    }
    for path in blocked {
        let is_ours = ours.contains_key(&path);
        let label = if is_ours {
            &labels.ours
        } else {
            &labels.theirs
        };
        let mut name = path.clone();
        name.extend_from_slice(format!("~{}", label.replace('/', "_")).as_bytes());
        let Some(file) = merged.files.remove(&path) else {
            continue;
        };
        merged.files.insert(name.clone(), file);
        let sides = merged.conflicts.remove(&path);
        let sides = sides.unwrap_or(match is_ours {
            true => [None, Some(file), None],
            false => [None, None, Some(file)],
        });
        merged.conflicts.insert(name.clone(), sides);
        merged.messages.push((
            path.clone(),
            format!(
                "CONFLICT (file/directory): directory in the way of {path} from {label}; moving \
                 it to {name} instead."
            ),
        ));
    }
}

/// Makes the marks of a conflict anew, for `git checkout -m`.
pub fn restore_conflict(git: &Git, index: &mut Index, path: &BStr) -> Result {
    let entries = index.files.get(path).cloned().unwrap_or_default();
    let side = |stage: u8| entries.iter().find(|entry| entry.stage == stage);
    let (Some(ours), Some(theirs)) = (side(2), side(3)) else {
        return crate::stop::error(format!(
            "path '{path}' does not have all necessary versions"
        ));
    };
    let read = |entry: Option<&Entry>| -> Result<Vec<u8>> {
        Ok(match entry {
            Some(entry) => git.repo.find_object(entry.id)?.detach().data,
            None => Vec::new(),
        })
    };
    let (old, one, other) = (read(side(1))?, read(Some(ours))?, read(Some(theirs))?);
    let mut out = Vec::new();
    let labels = ["ours", "base", "theirs"];
    join_text(
        conflict_style(git),
        [&one, &old, &other],
        labels,
        Favor::None,
        7,
        &mut out,
    );
    let place = git.make_place(path, &mut BString::default())?;
    crate::files::put(&place, &out, ours.mode).map(drop)
}

pub const KNOWN: Known = Known {
    usage: "git merge [<options>] [<commit>...]
   or: git merge --abort
   or: git merge --continue",
    options: "/!abort /!continue /!quit n/!no-stat /stat /compact-summary /summary /log? /squash \
              /commit e/edit /cleanup= /ff /!ff-only /rerere-autoupdate /verify-signatures \
              s/strategy= X/strategy-option= m/message= F/file= v/verbose q/quiet \
              /allow-unrelated-histories /progress S/gpg-sign? /autostash /overwrite-ignore \
              /signoff /verify /into-name=",
    style: Style::Usual,
};

pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::with_files()?;
    if words.has("abort") {
        if !git.own("MERGE_HEAD").exists() {
            return fatal("There is no merge to abort (MERGE_HEAD missing).");
        }
        return crate::add::reset(&["--merge".into()]);
    }
    if words.has("continue") {
        if !git.own("MERGE_HEAD").exists() {
            return fatal("There is no merge in progress (MERGE_HEAD missing).");
        }
        return crate::commit::run(&[]);
    }
    if words.has("quit") {
        git.forget_progress();
        return Ok(());
    }
    let index = Index::read(&git)?;
    git.refuse_unmerged(&index, "Merging")?;
    if git.own("MERGE_HEAD").exists() {
        return fatal(
            "You have not concluded your merge (MERGE_HEAD exists).\n\
             Please, commit your changes before you merge.",
        );
    }
    if git.own("CHERRY_PICK_HEAD").exists() {
        return fatal(
            "You have not concluded your cherry-pick (CHERRY_PICK_HEAD exists).\n\
             Please, commit your changes before you merge.",
        );
    }
    let mut names = words.operands.clone();
    if names.is_empty() {
        let Head::Branch(branch, _) = git.head()? else {
            return fatal("No remote for the current branch.");
        };
        match git.upstream(&branch) {
            Some(name) => names.push(name.shorten().to_string()),
            None => return fatal("No remote for the current branch."),
        }
    }
    let mut others = Vec::new();
    for name in &names {
        let found = git.find(name).and_then(|id| git.peel(id).ok());
        match found {
            Some(id) => others.push((name.clone(), id)),
            None => {
                eprintln!("merge: {name} - not something we can merge");
                return Err(Stop::Status(1));
            }
        }
    }
    let message = title_for(&git, &others, words.value("into-name"))?;
    let action = crate::sequence::action(&format!("merge {}", names.join(" ")));
    merge(&git, &words, &others, &message, &action)
}

/// What a merge is called, as in `Merge branch 'feature' into other`.
fn title_for(git: &Git, others: &[(String, ObjectId)], into: Option<&str>) -> Result<String> {
    let mut kinds: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (name, _) in others {
        let is_there = |start: &str| git.reference(&format!("{start}{name}")).is_some();
        let (kind, name) = if is_there("refs/heads/") {
            ("branch", name.clone())
        } else if is_there("refs/remotes/") {
            ("remote-tracking branch", name.clone())
        } else if is_there("refs/tags/") {
            ("tag", name.clone())
        } else {
            ("commit", name.clone())
        };
        kinds.entry(kind).or_default().push(format!("'{name}'"));
    }
    let mut parts = Vec::new();
    for (kind, names) in kinds {
        parts.push(match &names[..] {
            [one] => format!("{kind} {one}"),
            [start @ .., last] => {
                let end = if kind == "branch" || kind.ends_with("branch") {
                    "es"
                } else {
                    "s"
                };
                format!("{kind}{end} {} and {last}", start.join(", "))
            }
            [] => continue,
        });
    }
    let mut title = format!("Merge {}", parts.join(", "));
    let branch = match git.head()? {
        Head::Branch(name, _) => name,
        Head::Detached(_) => "HEAD".into(),
    };
    let into = into.unwrap_or(&branch);
    if !matches!(into, "main" | "master") {
        title += &format!(" into {into}");
    }
    Ok(title)
}

/// Merges commits into the current branch. `action` is what the log of `HEAD` says.
pub fn merge(
    git: &Git,
    words: &Words,
    others: &[(String, ObjectId)],
    title: &str,
    action: &str,
) -> Result {
    let is_quiet = words.has("quiet");
    let shows_stat = !words.has("no-stat")
        && words.state("stat") != Some(false)
        && git.setting("merge.stat").as_deref() != Some("false");
    let head = git.head()?;
    let mut index = Index::read(git)?;
    let Some(ours) = head.id() else {
        let [(_, id)] = others else {
            return fatal("Can merge only exactly one commit into empty head");
        };
        let obstacles = git.go_to_tree(&mut index, None, Some(git.tree_of(*id)?))?;
        if !obstacles.is_empty() {
            obstacles.report("merge");
            return Err(Stop::Status(128));
        }
        index.write(git)?;
        return git.move_to("HEAD", *id, "initial pull");
    };
    let our_tree = git.tree_of(ours)?;
    let mut left = Vec::new();
    for other in others {
        if !git.is_ancestor(other.1, ours)? {
            left.push(other.clone());
        }
    }
    let report = |id: ObjectId| -> Result {
        if !is_quiet && shows_stat {
            let mut out = Vec::new();
            git.report_changes(Some(our_tree), git.tree_of(id)?, true, &mut out)?;
            std::io::stdout().write_all(&out)?;
        }
        Ok(())
    };
    let is_squash = words.has("squash");
    let ff = git.setting("merge.ff");
    let no_ff = words.state("ff") == Some(false)
        || ff.as_deref() == Some("false") && words.state("ff").is_none();
    let only_ff =
        words.has("ff-only") || ff.as_deref() == Some("only") && words.state("ff").is_none();
    let [first, more @ ..] = &left[..] else {
        if !is_quiet {
            println!("Already up to date.");
        }
        return Ok(());
    };
    git.write_own("ORIG_HEAD", format!("{ours}\n"))?;
    if more.is_empty() && (!no_ff || is_squash) && git.is_ancestor(ours, first.1)? {
        if !is_quiet {
            println!("Updating {}..{}", git.short(ours), git.short(first.1));
        }
        let obstacles = git.go_to_tree(&mut index, Some(our_tree), Some(git.tree_of(first.1)?))?;
        if !obstacles.is_empty() {
            obstacles.report("merge");
            return Err(Stop::Status(1));
        }
        index.write(git)?;
        if !is_quiet {
            println!("Fast-forward");
        }
        if is_squash {
            if !is_quiet {
                println!("Squash commit -- not updating HEAD");
            }
            write_squash(git, ours, &left)?;
        } else {
            git.move_to("HEAD", first.1, &format!("{action}: Fast-forward"))?;
        }
        report(first.1)?;
        git.hook("post-merge", &[if is_squash { "1" } else { "0" }], None)?;
        return Ok(());
    }
    if only_ff {
        git.hint(
            "diverging",
            "Diverging branches can't be fast-forwarded, you need to either:\n\n\
             \tgit merge --no-ff\n\nor:\n\n\tgit rebase\n\n\
             Disable this message with \"git config advice.diverging false\"",
        );
        return fatal("Not possible to fast-forward, aborting.");
    }
    for (_, id) in &left {
        if git.bases(ours, *id)?.is_empty() && !words.has("allow-unrelated-histories") {
            return fatal("refusing to merge unrelated histories");
        }
    }
    let staged = git.staged(&index, Some(our_tree))?;
    if !staged.is_empty() {
        eprintln!(
            "error: Your local changes to the following files would be overwritten by merge:"
        );
        let list: Vec<String> = staged.iter().map(|path| path.to_string()).collect();
        eprintln!("  {}", list.join(" "));
        println!("Merge with strategy ort failed.");
        return Err(Stop::Status(2));
    }
    let mut favor = Favor::None;
    for option in words.values("strategy-option") {
        favor = match option {
            "ours" => Favor::Ours,
            "theirs" => Favor::Theirs,
            "patience" | "histogram" | "no-renames" | "ignore-all-space" => favor,
            "ignore-space-change" | "ignore-space-at-eol" | "renormalize" => favor,
            other => return fatal(format!("unknown strategy option: -X{other}")),
        };
    }
    let strategy = words.value("strategy");
    let mut merged = Merged {
        files: git.files_of(Some(our_tree))?,
        ..Merged::default()
    };
    let mut out = Vec::new();
    match (strategy, more) {
        (Some("ours"), _) => {}
        (Some(name), _)
            if !matches!(
                name,
                "ort" | "recursive" | "resolve" | "octopus" | "subtree"
            ) =>
        {
            eprintln!("Could not find merge strategy '{name}'.");
            eprintln!("Available strategies are: octopus ours recursive resolve subtree.");
            return Err(Stop::Status(1));
        }
        (_, []) => {
            let labels = Labels {
                base: String::new(),
                ours: "HEAD".into(),
                theirs: first.0.clone(),
            };
            merged = git.merge_commits(ours, first.1, &labels, favor)?;
            merged.report(&mut out)?;
        }
        _ => {
            let mut tree = our_tree;
            for (name, id) in &left {
                if tree == our_tree && git.is_ancestor(ours, *id)? {
                    writeln!(out, "Fast-forwarding to: {name}")?;
                    tree = git.tree_of(*id)?;
                    merged.files = git.files_of(Some(tree))?;
                    continue;
                }
                writeln!(out, "Trying simple merge with {name}")?;
                let base = git.bases(ours, *id)?.first().map(|id| git.tree_of(*id));
                let labels = Labels {
                    base: String::new(),
                    ours: "HEAD".into(),
                    theirs: name.clone(),
                };
                let theirs = Some(git.tree_of(*id)?);
                merged =
                    git.merge_trees(base.transpose()?, Some(tree), theirs, &labels, favor, 7)?;
                merged.report(&mut out)?;
                if !merged.conflicts.is_empty() {
                    writeln!(out, "Automated merge did not work.")?;
                    writeln!(out, "Should not be doing an octopus.")?;
                    writeln!(out, "Merge with strategy octopus failed.")?;
                    std::io::stdout().write_all(&out)?;
                    return Err(Stop::Status(2));
                }
                tree = merged.tree(git)?;
            }
        }
    }
    if !git.take_merged(&mut index, Some(our_tree), &merged, "merge")? {
        println!("Merge with strategy ort failed.");
        return Err(Stop::Status(2));
    }
    std::io::stdout().write_all(&out)?;
    let mut message = String::new();
    for text in words.values("message") {
        if !message.is_empty() {
            message.push('\n');
        }
        message += text;
        message.push('\n');
    }
    if let Some(name) = words.value("file") {
        message = match name {
            "-" => std::io::read_to_string(std::io::stdin())?,
            name => std::fs::read_to_string(name)?,
        };
    }
    let is_given = !message.is_empty();
    if !is_given {
        message = format!("{title}\n");
        if words.has("log") {
            message += &log_of(git, ours, &left)?;
        }
    }
    if words.has("signoff") {
        let who = git.person("COMMITTER")?;
        let line = format!("Signed-off-by: {} <{}>", who.name, who.email);
        crate::trailers::add(&mut message, &line);
    }
    let stops = !merged.conflicts.is_empty() || words.state("commit") == Some(false) || is_squash;
    if stops {
        if is_squash {
            write_squash(git, ours, &left)?;
        } else {
            let ids: String = left.iter().map(|(_, id)| format!("{id}\n")).collect();
            git.write_own("MERGE_HEAD", ids)?;
            git.write_own("MERGE_MODE", if no_ff { "no-ff" } else { "" })?;
        }
        if !merged.conflicts.is_empty() {
            if is_squash {
                message = String::from_utf8_lossy(&std::fs::read(git.own("SQUASH_MSG"))?).into();
            }
            message += &conflicts_text(merged.conflicts.keys());
        }
        if !is_squash || !merged.conflicts.is_empty() {
            git.write_own("MERGE_MSG", &message)?;
        }
        if merged.conflicts.is_empty() {
            if !is_quiet {
                eprintln!("Automatic merge went well; stopped before committing as requested");
            }
        }
        if is_squash && !is_quiet {
            println!("Squash commit -- not updating HEAD");
        }
        if merged.conflicts.is_empty() {
            return Ok(());
        }
        println!("Automatic merge failed; fix conflicts and then commit the result.");
        return Err(Stop::Status(1));
    }
    let tree = merged.tree(git)?;
    use std::io::IsTerminal;
    let is_asked = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if words.state("edit").unwrap_or(
        is_asked && !is_given && std::env::var("GIT_MERGE_AUTOEDIT").as_deref() != Ok("no"),
    ) {
        let place = git.own("MERGE_MSG");
        let comments = "\n# Please enter a commit message to explain why this merge is necessary,\n\
             # especially if it merges an updated upstream into a topic branch.\n\
             #\n\
             # Lines starting with '#' will be ignored, and an empty message aborts\n\
             # the commit.\n";
        std::fs::write(&place, format!("{message}{comments}"))?;
        git.edit(&place)?;
        let text = String::from_utf8_lossy(&std::fs::read(&place)?).into_owned();
        git.remove_own(&["MERGE_MSG"]);
        message = crate::commit::tidy(&text, crate::commit::Cleanup::Strip);
        if message.is_empty() {
            return crate::stop::error(
                "Empty commit message.\nNot committing merge; use 'git commit' to complete the merge.",
            );
        }
    } else {
        message = crate::commit::tidy(&message, crate::commit::Cleanup::Whitespace);
    }
    let mut parents = vec![ours];
    // An octopus that began with a fast forward does not need the old place.
    if left.len() > 1 && !no_ff && git.is_ancestor(ours, left[0].1)? {
        parents.clear();
    }
    parents.extend(left.iter().map(|(_, id)| *id));
    let author = git.person("AUTHOR")?;
    let id = git.make_commit(tree, &parents, &author, message.as_bytes())?;
    let strategy = match (strategy, left.len()) {
        (Some(name), _) if name != "recursive" => name,
        (_, 1) => "ort",
        _ => "octopus",
    };
    git.move_to(
        "HEAD",
        id,
        &format!("{action}: Merge made by the '{strategy}' strategy."),
    )?;
    if !is_quiet {
        println!("Merge made by the '{strategy}' strategy.");
    }
    report(id)?;
    git.hook("post-merge", &["0"], None)?;
    Ok(())
}

/// The names of files with conflicts, for the end of a message.
pub fn conflicts_text<'a>(paths: impl Iterator<Item = &'a BString>) -> String {
    let list: String = paths.map(|path| format!("#\t{path}\n")).collect();
    format!("\n# Conflicts:\n{list}")
}

/// Describes all commits that a squash holds.
fn write_squash(git: &Git, ours: ObjectId, others: &[(String, ObjectId)]) -> Result {
    let mut text = Vec::from("Squashed commit of the following:\n");
    let mut all = Filter::new(git, &[])?;
    let mut walk = crate::revisions::Walk::new(git, &mut all)?;
    let tips: Vec<ObjectId> = others.iter().map(|(_, id)| *id).collect();
    walk.start(&tips, &[ours])?;
    let pretty = crate::pretty::Pretty::plain(git);
    while let Some(reached) = walk.next()? {
        text.push(b'\n');
        pretty.write(&reached, "", None, None, &mut text)?;
    }
    git.write_own("SQUASH_MSG", text)
}

fn log_of(git: &Git, ours: ObjectId, others: &[(String, ObjectId)]) -> Result<String> {
    let mut text = String::new();
    for (name, id) in others {
        let mut all = Filter::new(git, &[])?;
        let mut walk = crate::revisions::Walk::new(git, &mut all)?;
        walk.start(&[*id], &[ours])?;
        text += &format!("\n* {name}:\n");
        while let Some(reached) = walk.next()? {
            let commit = git.read_commit(reached.id)?;
            text += &format!("  {}\n", title_and_body(commit.message.as_bstr()).0);
        }
    }
    Ok(text)
}

const BASE: Known = Known {
    usage: "git merge-base [-a | --all] <commit> <commit>...
   or: git merge-base [-a | --all] --octopus <commit>...
   or: git merge-base --is-ancestor <commit> <commit>
   or: git merge-base --independent <commit>...
   or: git merge-base --fork-point <ref> [<commit>]",
    options: "a/all /octopus /independent /is-ancestor /fork-point",
    style: Style::Usual,
};

pub fn base(words: &[String]) -> Result {
    let words = BASE.read(words)?;
    let git = Git::open()?;
    let mut ids = Vec::new();
    for word in &words.operands {
        match git.find(word) {
            Some(id) => ids.push(git.peel(id)?),
            None => return fatal(format!("Not a valid object name {word}")),
        }
    }
    if words.has("is-ancestor") {
        let [old, new] = ids[..] else {
            return fatal("--is-ancestor takes exactly two commits");
        };
        return match git.is_ancestor(old, new)? {
            true => Ok(()),
            false => Err(Stop::Status(1)),
        };
    }
    if words.has("independent") {
        for (at, id) in ids.iter().enumerate() {
            let mut is_reached = ids[..at].contains(id);
            for other in ids.iter().filter(|other| *other != id) {
                is_reached |= git.is_ancestor(*id, *other)?;
            }
            if !is_reached {
                println!("{id}");
            }
        }
        return Ok(());
    }
    if words.has("fork-point") && ids.len() == 1 {
        ids.extend(git.head()?.id());
    }
    let [first, others @ ..] = &ids[..] else {
        return Err(BASE.wrong(""));
    };
    if others.is_empty() {
        return Err(BASE.wrong(""));
    }
    let found: Vec<ObjectId> = if words.has("octopus") {
        let mut found = vec![*first];
        for other in others {
            found = match found.first() {
                Some(one) => git.bases(*one, *other)?,
                None => Vec::new(),
            };
        }
        found
    } else {
        let bases = git.repo.merge_bases_many(*first, others)?;
        bases.into_iter().map(gix::Id::detach).collect()
    };
    if found.is_empty() {
        return Err(Stop::Status(1));
    }
    let count = if words.has("all") { found.len() } else { 1 };
    for id in &found[..count] {
        println!("{id}");
    }
    Ok(())
}
