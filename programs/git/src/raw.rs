//! The commands that compare trees, the index, and files for scripts.

use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
    objs::Kind,
};

use crate::{
    changes::{Filter, Pair, Side, Source},
    diff::print_pairs,
    index::{Index, TREE},
    options::with_diff_options,
    patch::Shape,
    repository::Git,
    stop::{Result, Stop, fatal},
    words::{Known, Style, Words},
};

/// Adds the text about options that these commands have in common.
macro_rules! with_common_usage {
    ($own:literal) => {
        concat!(
            $own,
            "
common diff options:
  -z            output diff-raw with lines terminated with NUL.
  -p            output patch format.
  -u            synonym for -p.
  --patch-with-raw
                output both a patch and the diff-raw format.
  --stat        show diffstat instead of patch.
  --numstat     show numeric diffstat instead of patch.
  --patch-with-stat
                output a patch and prepend its diffstat.
  --name-only   show only names of changed files.
  --name-status show names and status of changed files.
  --full-index  show full object name on index lines.
  --abbrev=<n>  abbreviate object names in diff-tree header and diff-raw.
  -R            swap input file pairs.
  -B            detect complete rewrites.
  -M            detect renames.
  -C            detect copies.
  --find-copies-harder
                try unchanged files as candidate for copy detection.
  -l<n>         limit rename attempts up to <n> paths.
  -O<file>      reorder diffs according to the <file>.
  -S<string>    find filepair whose only one side contains the string.
  --pickaxe-all
                show all files diff when -S is used and hit is found.
  -a  --text    treat all files as text.
"
        )
    };
}

const DIFF_TREE: Known = Known {
    usage: with_common_usage!(
        "git diff-tree [--stdin] [-m] [-s] [-v] [--no-commit-id] [--pretty]
              [-t] [-r] [-c | --cc] [--combined-all-paths] [--root] [--merge-base]
              [<common-diff-options>] <tree-ish> [<tree-ish>] [<path>...]

  -r            diff recursively
  -c            show combined diff for merge commits
  --cc          show combined diff for merge commits removing uninteresting hunks
  --combined-all-paths
                show name of file in all parents for combined diffs
  --root        include the initial commit as diff against /dev/null
"
    ),
    options: with_diff_options!(
        "r t c /cc m v /stdin /root /!no-commit-id /pretty? /format= /merge-base /always \
         /combined-all-paths"
    ),
    style: Style::Diff,
};

const DIFF_INDEX: Known = Known {
    usage: with_common_usage!(
        "git diff-index [-m] [--cached] [--merge-base] [<common-diff-options>] <tree-ish> \
         [<path>...]
"
    ),
    options: with_diff_options!("r m c /cc /cached /merge-base /ignore-missing"),
    style: Style::Diff,
};

const DIFF_FILES: Known = Known {
    usage: with_common_usage!(
        "git diff-files [-q] [-0 | -1 | -2 | -3 | -c | --cc] [<common-diff-options>] [<path>...]
"
    ),
    options: with_diff_options!("r q 0 1/base 2/ours 3/theirs c /cc"),
    style: Style::Diff,
};

/// The output that a script gets unless it asks for another one.
fn shape_of(git: &Git, words: &Words) -> Result<Shape> {
    let mut shape = Shape::read(git, words)?;
    // Settings for people do not matter to scripts.
    if !["M", "C", "find-renames", "find-copies"]
        .iter()
        .any(|name| words.has(name))
    {
        shape.renames = None;
    }
    if !shape.is_chosen(words) && !words.has("s") {
        shape.raw = true;
    }
    if shape.is_quiet {
        shape.patch = false;
    }
    Ok(shape)
}

/// Prints what differs, with whole identifiers in lists.
fn show(
    git: &Git,
    pairs: Vec<Pair>,
    old: Source,
    shape: &Shape,
    is_joined: bool,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let mut pairs = pairs;
    if let Some(renames) = &shape.renames {
        pairs = git.find_renames(pairs, old, renames)?;
    }
    if shape.is_reversed {
        pairs.iter_mut().for_each(Pair::swap);
    }
    let pairs = git.select(pairs, shape)?;
    if shape.is_quiet {
        return Ok(!pairs.is_empty());
    }
    let is_whole = shape.raw && shape.abbreviation.is_none();
    if is_whole {
        let list = Shape {
            full_index: true,
            patch: false,
            stat: false,
            numstat: false,
            shortstat: false,
            summary: false,
            ..shape.clone()
        };
        git.show(&pairs, &list, 0, out)?;
    }
    let rest = Shape {
        raw: shape.raw && !is_whole,
        ..shape.clone()
    };
    if is_whole && rest.patch && !pairs.is_empty() {
        out.push(b'\n');
    }
    print_pairs(git, &pairs, &rest, is_joined, out)?;
    Ok(!pairs.is_empty())
}

fn finish(out: &[u8], differs: bool, words: &Words, shape: &Shape) -> Result {
    std::io::stdout().write_all(out)?;
    match differs && (words.has("exit-code") || shape.is_quiet) {
        true => Err(Stop::Status(1)),
        false => Ok(()),
    }
}

/// Shows only the topmost directories in which something differs, or also the ones on the way.
fn with_trees(
    git: &Git,
    pairs: Vec<Pair>,
    old: Option<ObjectId>,
    new: ObjectId,
    is_deep: bool,
) -> Result<Vec<Pair>> {
    let side = |tree: Option<ObjectId>, path: &BString| -> Result<Option<Side>> {
        let mut id = tree;
        for name in path.split_str("/") {
            let Some(tree) = id else {
                return Ok(None);
            };
            let tree = git.repo.find_tree(tree)?;
            let entries = tree.decode()?.entries;
            let found = entries
                .iter()
                .find(|entry| entry.filename == name && entry.mode.is_tree());
            id = found.map(|entry| entry.oid.to_owned());
        }
        Ok(id.map(|id| Side {
            path: path.clone(),
            mode: TREE,
            id: Some(id),
        }))
    };
    let mut found: BTreeMap<BString, Pair> = BTreeMap::new();
    for pair in pairs {
        let path = pair.path().to_owned();
        let above: Vec<BString> = crate::index::directories(path.as_bstr())
            .map(|above| above.to_owned())
            .collect();
        let above = if is_deep {
            &above[..]
        } else {
            &above[..above.len().min(1)]
        };
        for above in above {
            if !found.contains_key(above) {
                let sides = (side(old, above)?, side(Some(new), above)?);
                found.insert(above.clone(), Pair::new(sides.0, sides.1));
            }
        }
        if is_deep || above.is_empty() {
            found.insert(path, pair);
        }
    }
    Ok(found.into_values().collect())
}

/// `git diff-tree`
pub fn diff_tree(words: &[String]) -> Result {
    let words = DIFF_TREE.read(words)?;
    let git = Git::open()?;
    let shape = shape_of(&git, &words)?;
    let mut operands = words.operands.iter();
    let mut trees = Vec::new();
    let mut paths = Vec::new();
    let limit = words.before_dashes.unwrap_or(usize::MAX);
    for (at, word) in operands.by_ref().enumerate() {
        let tips = match at < limit && paths.is_empty() && trees.len() < 2 {
            true => git.read_tips(word)?,
            false => None,
        };
        match tips {
            Some(tips) => trees.extend(tips.into_iter().map(|tip| (tip.is_hidden, tip.id))),
            None if at < limit && trees.is_empty() => {
                return fatal(crate::revisions::unknown(&git, word));
            }
            None => paths.push(word.clone()),
        }
    }
    // `a..b` has the one that is left out first.
    trees.sort_by_key(|tree| !tree.0);
    let trees: Vec<ObjectId> = trees.into_iter().map(|(_, id)| id).collect();
    let mut filter = Filter::new(&git, &git.patterns(&paths)?)?;
    let mut out = Vec::new();
    // Only lists of names can show directories.
    let is_deep = words.has("r") || words.has("t");
    let is_list = shape.raw || shape.name_only || shape.name_status || shape.is_quiet;
    let is_flat = !is_deep && is_list && !shape.patch && !shape.stat && !shape.numstat;
    let mut compare = |old: Option<ObjectId>, new: ObjectId, out: &mut Vec<u8>| -> Result<bool> {
        let sources = (Source::Tree(old), Source::Tree(Some(new)));
        let mut pairs = git.compare(sources.0, sources.1, &mut filter)?;
        if is_flat || words.has("t") {
            pairs = with_trees(&git, pairs, old, new, words.has("t"))?;
        }
        show(&git, pairs, sources.0, &shape, false, out)
    };
    if let [old, new] = trees[..] {
        let mut old = old;
        if words.has("merge-base") {
            match git.repo.merge_base(old, new)? {
                Some(base) => old = base.detach(),
                None => return fatal("no merge base found"),
            }
        }
        let trees = (git.tree_of(old)?, git.tree_of(new)?);
        let differs = compare(Some(trees.0), trees.1, &mut out)?;
        return finish(&out, differs, &words, &shape);
    }
    if trees.is_empty() && !words.has("stdin") {
        return Err(DIFF_TREE.wrong(""));
    }
    let mut differs = false;
    let mut commit = |id: ObjectId, out: &mut Vec<u8>| -> Result {
        if git.kind(id)? != Kind::Commit && git.kind(git.peel(id)?)? != Kind::Commit {
            return Ok(());
        }
        let id = git.peel(id)?;
        let info = git.info(id)?;
        let has_title = !words.has("no-commit-id");
        let is_joined = words.has("c") || words.has("cc");
        let mut parts: Vec<Vec<u8>> = Vec::new();
        match &info.parents[..] {
            [] if !words.has("root") => {}
            [] => {
                let mut part = Vec::new();
                if compare(None, info.tree, &mut part)? {
                    parts.push(part);
                }
            }
            [_, _, ..] if is_joined => {
                let mut by_parent = Vec::new();
                let mut every = Filter::new(&git, &git.patterns(&paths)?)?;
                for parent in &info.parents {
                    let old = Source::Tree(Some(git.tree_of(*parent)?));
                    let new = Source::Tree(Some(info.tree));
                    by_parent.push(git.compare(old, new, &mut every)?);
                }
                let mut part = Vec::new();
                let joined = git.joined(by_parent);
                for file in &joined {
                    let path = file.path();
                    match (shape.name_only, shape.name_status) {
                        (true, _) => writeln!(part, "{path}")?,
                        (_, true) => writeln!(part, "{}\t{path}", file.letters)?,
                        _ if shape.patch => {
                            git.write_joined(file, words.has("cc"), &shape, &mut part)?;
                        }
                        _ => {
                            let sides: Vec<_> = file.parents.iter().chain([&file.result]).collect();
                            part.extend(std::iter::repeat_n(b':', file.parents.len()));
                            for (at, side) in sides.iter().enumerate() {
                                let mode = side.as_ref().map_or(0, |side| side.mode);
                                let space = if at == 0 { "" } else { " " };
                                write!(part, "{space}{mode:06o}")?;
                            }
                            for side in &sides {
                                let id = side.as_ref().and_then(|side| side.id);
                                let id = id.unwrap_or(ObjectId::null(gix::hash::Kind::Sha1));
                                write!(part, " {id}")?;
                            }
                            writeln!(part, " {}\t{path}", file.letters)?;
                        }
                    }
                }
                if !joined.is_empty() {
                    parts.push(part);
                }
            }
            [_, _, ..] if !words.has("m") => {}
            parents => {
                for parent in parents {
                    let mut part = Vec::new();
                    if compare(Some(git.tree_of(*parent)?), info.tree, &mut part)? {
                        parts.push(part);
                    }
                }
            }
        }
        differs |= !parts.is_empty();
        if parts.is_empty() && words.has("always") {
            parts.push(Vec::new());
        }
        for part in parts {
            if has_title {
                writeln!(out, "{id}")?;
            }
            out.extend_from_slice(&part);
        }
        Ok(())
    };
    let is_told = words.has("v") || words.has("pretty") || words.has("format");
    let mut one = |id: ObjectId, out: &mut Vec<u8>| -> Result {
        if !is_told {
            return commit(id, out);
        }
        std::io::stdout().write_all(out)?;
        out.clear();
        // With a message it is the same as in `git log`.
        let mut asked = vec!["--no-walk".to_owned(), "--no-ext-diff".into()];
        asked.push(match (words.value("format"), words.value("pretty")) {
            (Some(format), _) => format!("--format={format}"),
            (None, Some(name)) => format!("--pretty={name}"),
            (None, None) => "--pretty=medium".into(),
        });
        for (is_on, option) in [
            (shape.raw, "--raw"),
            (shape.raw, "--abbrev=40"),
            (shape.patch, "-p"),
            (shape.stat, "--stat"),
            (shape.numstat, "--numstat"),
            (shape.name_only, "--name-only"),
            (shape.name_status, "--name-status"),
            (words.has("s"), "-s"),
            (words.has("m"), "-m"),
            (words.has("c"), "-c"),
            (words.has("cc"), "--cc"),
        ] {
            if is_on {
                asked.push(option.into());
            }
        }
        asked.push(id.to_string());
        asked.push("--".into());
        asked.extend(paths.iter().cloned());
        crate::log::log(&asked)
    };
    for id in &trees {
        one(*id, &mut out)?;
    }
    if words.has("stdin") {
        for line in std::io::stdin().lock().lines() {
            let line = line?;
            let line = line.trim();
            let ids: Vec<Option<ObjectId>> = line
                .split_whitespace()
                .map(|word| ObjectId::from_hex(word.as_bytes()).ok())
                .collect();
            match ids[..] {
                [Some(id)] => one(id, &mut out)?,
                // What is no complete identifier goes through as it is.
                _ => writeln!(out, "{line}")?,
            }
        }
    }
    finish(&out, differs, &words, &shape)
}

/// Adds the files that look changed because nobody has read them since. Scripts call
/// `git update-index --refresh` to be rid of them.
fn add_doubtful(git: &Git, filter: &mut Filter<'_>, pairs: &mut Vec<Pair>) -> Result {
    let index = Index::read(git)?;
    let known: std::collections::HashSet<BString> =
        pairs.iter().map(|pair| pair.path().to_owned()).collect();
    for (path, entries) in &index.files {
        let entry = &entries[0];
        let path = path.as_bstr();
        let is_plain =
            entry.stage == 0 && !entry.is_assumed && !entry.is_skipped && !entry.is_intent;
        if !is_plain || entry.mode == crate::changes::MODULE || git.looks_same(path, entry) {
            continue;
        }
        let Some(mode) = git.mode_of_file(path).filter(|_| git.is_there(path)) else {
            continue;
        };
        if known.contains(path) || !filter.includes(path) {
            continue;
        }
        let side = |mode, id| {
            let path = path.to_owned();
            Some(Side { path, mode, id })
        };
        let mut pair = Pair::new(side(entry.mode, Some(entry.id)), side(mode, None));
        pair.score = 0;
        pairs.push(pair);
    }
    pairs.sort_by(|one, other| one.path().cmp(other.path()));
    Ok(())
}

fn is_only_names(shape: &Shape) -> bool {
    let reads = shape.patch || shape.stat || shape.numstat || shape.shortstat || shape.summary;
    !reads && !shape.check
}

/// `git diff-index`
pub fn diff_index(words: &[String]) -> Result {
    let words = DIFF_INDEX.read(words)?;
    let git = Git::open()?;
    let shape = shape_of(&git, &words)?;
    let Some((word, paths)) = words.operands.split_first() else {
        return Err(DIFF_INDEX.wrong(""));
    };
    let mut id = git.object(word)?;
    if words.has("merge-base") {
        let head = git.head()?.id().unwrap_or(id);
        match git.repo.merge_base(git.peel(id)?, head)? {
            Some(base) => id = base.detach(),
            None => return fatal("no merge base found"),
        }
    }
    let mut filter = Filter::new(&git, &git.patterns(paths)?)?;
    let old = Source::Tree(Some(git.tree_of(id)?));
    let is_cached = words.has("cached");
    let new = if is_cached {
        Source::Index
    } else {
        Source::Files
    };
    let mut pairs = git.compare(old, new, &mut filter)?;
    if words.has("m") {
        // Files that are not there count as unchanged.
        pairs.retain(|pair| {
            pair.new.is_some() || !Index::read(&git).is_ok_and(|it| it.has(pair.path()))
        });
    }
    if !is_cached && is_only_names(&shape) && !words.has("m") {
        add_doubtful(&git, &mut filter, &mut pairs)?;
    }
    let mut out = Vec::new();
    let differs = show(&git, pairs, old, &shape, false, &mut out)?;
    finish(&out, differs, &words, &shape)
}

/// `git diff-files`
pub fn diff_files(words: &[String]) -> Result {
    let words = DIFF_FILES.read(words)?;
    let git = Git::with_files()?;
    let shape = shape_of(&git, &words)?;
    let mut filter = Filter::new(&git, &git.patterns(&words.operands)?)?;
    let mut pairs = git.compare(Source::Index, Source::Files, &mut filter)?;
    if words.has("q") {
        pairs.retain(|pair| pair.new.is_some());
    }
    if is_only_names(&shape) {
        add_doubtful(&git, &mut filter, &mut pairs)?;
    }
    let mut out = Vec::new();
    let differs = show(&git, pairs, Source::Index, &shape, true, &mut out)?;
    finish(&out, differs, &words, &shape)
}

/// `git whatchanged`, which is `git log` with a list of the files.
pub fn whatchanged(words: &[String]) -> Result {
    let is_format = |word: &String| {
        ["-p", "-u", "--patch", "-s", "--no-patch"].contains(&word.as_str())
            || [
                "--stat",
                "--name-",
                "--numstat",
                "--shortstat",
                "--summary",
                "--raw",
            ]
            .iter()
            .any(|start| word.starts_with(start))
    };
    let mut asked = vec!["--only-changed".to_owned()];
    if !words.iter().any(is_format) {
        asked.push("--raw".into());
    }
    asked.extend(words.iter().cloned());
    crate::log::log(&asked)
}
