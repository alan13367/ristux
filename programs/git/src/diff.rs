//! `git diff`.

use std::io::Write;

use gix::ObjectId;

use crate::{
    changes::{Filter, Pair, Side, Source},
    options::with_diff_options,
    patch::Shape,
    repository::Git,
    revisions::Tip,
    stop::{Result, Stop, fatal},
    words::{Known, Style},
};

const KNOWN: Known = Known {
    usage: "git diff [<options>] [<commit>] [--] [<path>...]
   or: git diff [<options>] --cached [--merge-base] [<commit>] [--] [<path>...]
   or: git diff [<options>] [--merge-base] <commit> [<commit>...] <commit> [--] [<path>...]
   or: git diff [<options>] <commit>...<commit> [--] [<path>...]
   or: git diff [<options>] <blob> <blob>
   or: git diff [<options>] --no-index [--] <path> <path>",
    options: with_diff_options!(
        "#/!unified= /cached /staged /merge-base /no-index 1/base 2/ours 3/theirs 0 c /cc"
    ),
    style: Style::Diff,
};

pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    let git = match (words.has("no-index"), Git::open()) {
        (false, Ok(git)) => git,
        (_, git) => return without_repository(&words, git.ok()),
    };
    let mut shape = Shape::read(&git, &words)?;
    if !shape.is_chosen(&words) {
        shape.patch = true;
    }
    if shape.is_quiet {
        shape.patch = false;
    }
    let (tips, paths) = git.split_words(&words)?;
    let mut filter = Filter::new(&git, &git.patterns(&paths)?)?;
    let is_cached = words.has("cached") || words.has("staged");
    let tree = |id: ObjectId| -> Result<Source> { Ok(Source::Tree(Some(git.tree_of(id)?))) };
    let mut out = Vec::new();
    let base_of = |one: ObjectId, other: ObjectId| -> Result<ObjectId> {
        match git.repo.merge_base(one, other)? {
            Some(base) => Ok(base.detach()),
            None => fatal("no merge base found"),
        }
    };
    let shown: Vec<&Tip> = tips.iter().filter(|tip| !tip.is_hidden).collect();
    let hidden: Vec<&Tip> = tips.iter().filter(|tip| tip.is_hidden).collect();
    let (old, new) = match (&hidden[..], &shown[..]) {
        ([], []) if is_cached => {
            let head = git.head()?.id();
            let head = head.map(|id| git.tree_of(id)).transpose()?;
            (Source::Tree(head), Source::Index)
        }
        ([], []) => (Source::Index, Source::Files),
        ([], [one]) => {
            let mut id = one.id;
            if words.has("merge-base") {
                let head = git.head()?.id();
                id = base_of(id, head.unwrap_or(id))?;
            }
            let new = if is_cached {
                Source::Index
            } else {
                Source::Files
            };
            (tree(id)?, new)
        }
        // `a...b` compares with what both have in common.
        ([base, ..], [_, new]) if new.is_right => (tree(base.id)?, tree(new.id)?),
        ([old], [new]) => (tree(old.id)?, tree(new.id)?),
        ([], [old, new]) => {
            if git.is_blob(old.id) && git.is_blob(new.id) {
                let side = |tip: &Tip| Side {
                    path: tip.path().into(),
                    mode: 0o100644,
                    id: Some(tip.id),
                };
                let pair = Pair::new(Some(side(old)), Some(side(new)));
                git.show(&[pair], &shape, 0, &mut out)?;
                return finish(&out, old.id != new.id, &words, &shape);
            }
            let mut old_id = old.id;
            if words.has("merge-base") {
                old_id = base_of(old.id, new.id)?;
            }
            (tree(old_id)?, tree(new.id)?)
        }
        ([], [result, parents @ ..]) => {
            let mut by_parent = Vec::new();
            for parent in parents {
                by_parent.push(git.compare(tree(parent.id)?, tree(result.id)?, &mut filter)?);
            }
            let joined = git.joined(by_parent);
            for file in &joined {
                git.write_joined(file, true, &shape, &mut out)?;
            }
            return finish(&out, !joined.is_empty(), &words, &shape);
        }
        _ => return Err(KNOWN.wrong("")),
    };
    let mut pairs = git.compare(old, new, &mut filter)?;
    if let Some(top) = &shape.relative {
        pairs.retain(|pair| pair.path().starts_with(top.as_slice()));
    }
    if let Some(renames) = &shape.renames {
        pairs = git.find_renames(pairs, old, renames)?;
    }
    if shape.is_reversed {
        pairs.iter_mut().for_each(Pair::swap);
    }
    let pairs = git.select(pairs, &shape)?;
    if shape.is_quiet {
        return finish(&out, !pairs.is_empty(), &words, &shape);
    }
    if shape.check {
        return check(&git, &pairs, &shape);
    }
    // Files with conflicts are compared with both sides.
    let is_joined = old == Source::Index && new == Source::Files;
    print_pairs(&git, &pairs, &shape, is_joined, &mut out)?;
    finish(&out, !pairs.is_empty(), &words, &shape)
}

/// Prints the lists that were asked for, and then the changes.
pub fn print_pairs(
    git: &Git,
    pairs: &[Pair],
    shape: &Shape,
    is_joined: bool,
    out: &mut Vec<u8>,
) -> Result {
    let lists = Shape {
        patch: false,
        ..shape.clone()
    };
    git.show(pairs, &lists, 0, out)?;
    if shape.patch {
        if !out.is_empty() {
            out.push(b'\n');
        }
        let patches = Shape {
            raw: false,
            stat: false,
            numstat: false,
            shortstat: false,
            summary: false,
            name_only: false,
            name_status: false,
            ..shape.clone()
        };
        for pair in pairs {
            match (is_joined && pair.is_unmerged)
                .then(|| git.sides_of_conflict(pair))
                .transpose()?
            {
                Some(Some(file)) => git.write_joined(&file, true, shape, out)?,
                _ => git.show(std::slice::from_ref(pair), &patches, 0, out)?,
            }
        }
    }
    Ok(())
}

fn finish(out: &[u8], differs: bool, words: &crate::words::Words, shape: &Shape) -> Result {
    std::io::stdout().write_all(out)?;
    match differs && (words.has("exit-code") || shape.is_quiet) {
        true => Err(Stop::Status(1)),
        false => Ok(()),
    }
}

/// Reports space at the end of new lines, and marks of conflicts.
fn check(git: &Git, pairs: &[Pair], shape: &Shape) -> Result {
    use gix::bstr::ByteSlice;
    let mut out = Vec::new();
    for pair in pairs {
        let read = |side: &Option<Side>| match side {
            Some(side) if side.mode != 0 => git.content(side),
            _ => Ok(Vec::new()),
        };
        let (old, new) = (read(&pair.old)?, read(&pair.new)?);
        if crate::patch::is_binary(&new) {
            continue;
        }
        let (old, new) = (crate::patch::lines_of(&old), crate::patch::lines_of(&new));
        for change in shape.changes(&old, &new) {
            for at in change.new {
                let line = new[at].trim_end_with(|end| end == '\n');
                let is_mark = ["<<<<<<< ", "=======", ">>>>>>> ", "||||||| "]
                    .iter()
                    .any(|mark| line.starts_with(mark.as_bytes()))
                    && (line.len() == 7 || !line.starts_with(b"======="));
                let mut wrong = Vec::new();
                if line.trim_end().len() < line.len() {
                    wrong.push("trailing whitespace");
                }
                let indent = &line[..line.len() - line.trim_start().len()];
                if indent.contains_str(" \t") {
                    wrong.push("space before tab in indent");
                }
                let place = format!("{}:{}", pair.path(), at + 1);
                if is_mark {
                    writeln!(out, "{place}: leftover conflict marker")?;
                }
                if !wrong.is_empty() {
                    writeln!(out, "{place}: {}.", wrong.join(", "))?;
                    writeln!(out, "+{}", line.as_bstr())?;
                }
            }
        }
        let is_blank = |line: &&&[u8]| line.trim().is_empty();
        let blank = new.iter().rev().take_while(is_blank).count();
        if blank > old.iter().rev().take_while(is_blank).count() {
            let line = new.len() - blank + 1;
            writeln!(out, "{}:{line}: new blank line at EOF.", pair.path())?;
        }
    }
    std::io::stdout().write_all(&out)?;
    if out.is_empty() {
        Ok(())
    } else {
        Err(Stop::Status(2))
    }
}

/// Compares two files or directories that belong to no repository.
fn without_repository(words: &crate::words::Words, git: Option<Git>) -> Result {
    let [old, new] = &words.operands[..] else {
        if git.is_none() && !words.has("no-index") {
            eprintln!(
                "warning: Not a git repository. Use --no-index to compare two paths outside a working tree"
            );
        }
        eprintln!("usage: git diff --no-index [<options>] <path> <path>");
        return Err(Stop::Status(129));
    };
    // Objects need a place, even if nothing is kept.
    let place = std::env::temp_dir().join(format!("git-diff-{}", std::process::id()));
    let git = match git {
        Some(git) => git,
        None => {
            let repo = gix::init_bare(&place)?;
            Git {
                repo,
                prefix: Default::default(),
            }
        }
    };
    let result = compare_paths(&git, old, new, words);
    if place.exists() {
        std::fs::remove_dir_all(&place)?;
    }
    result
}

fn compare_paths(git: &Git, old: &str, new: &str, words: &crate::words::Words) -> Result {
    use std::path::Path;
    let mut shape = Shape::read(git, words)?;
    if !shape.is_chosen(words) {
        shape.patch = true;
    }
    fn collect(root: &Path, inner: &Path, found: &mut Vec<std::path::PathBuf>) -> Result {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(root.join(inner))? {
            names.push(entry?.file_name());
        }
        names.sort();
        for name in names {
            let path = inner.join(name);
            match root.join(&path).is_dir() {
                true => collect(root, &path, found)?,
                false => found.push(path),
            }
        }
        Ok(())
    }
    for path in [old, new] {
        if path != "/dev/null" && std::fs::symlink_metadata(path).is_err() {
            return Err(Stop::Error(format!("Could not access '{path}'"), 1));
        }
    }
    let mut names = Vec::new();
    if Path::new(old).is_dir() && Path::new(new).is_dir() {
        collect(Path::new(old), Path::new(""), &mut names)?;
        collect(Path::new(new), Path::new(""), &mut names)?;
        names.sort();
        names.dedup();
    } else {
        names.push(Default::default());
    }
    let mut pairs = Vec::new();
    for name in names {
        let side = |root: &str| -> Result<Option<Side>> {
            use std::os::unix::fs::PermissionsExt;
            let path = match name.as_os_str().is_empty() {
                true => root.into(),
                false => Path::new(root).join(&name),
            };
            if !path.is_file() {
                return Ok(None);
            }
            let is_program = path.metadata()?.permissions().mode() & 0o100 != 0;
            let id = git.repo.write_blob(std::fs::read(&path)?)?.detach();
            Ok(Some(Side {
                path: gix::path::into_bstr(path)?.into_owned(),
                mode: if is_program { 0o100755 } else { 0o100644 },
                id: Some(id),
            }))
        };
        let (old, new) = (side(old)?, side(new)?);
        let is_same = matches!((&old, &new), (Some(old), Some(new))
            if old.id == new.id && old.mode == new.mode);
        if !is_same {
            pairs.push(Pair::new(old, new));
        }
    }
    let mut out = Vec::new();
    let pairs = git.select(pairs, &shape)?;
    if !shape.is_quiet {
        git.show(&pairs, &shape, 0, &mut out)?;
    }
    std::io::stdout().write_all(&out)?;
    if pairs.is_empty() {
        Ok(())
    } else {
        Err(Stop::Status(1))
    }
}
