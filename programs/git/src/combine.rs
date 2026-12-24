//! `git merge-tree` and `git merge-file`: merges that leave the working tree alone.

use std::io::Write;

use gix::{ObjectId, bstr::ByteSlice, merge::blob::builtin_driver::text::ConflictStyle};

use crate::{
    merge::{Favor, Labels, conflict_style, join_text},
    patch::is_binary,
    repository::Git,
    stop::{Result, Stop, fatal},
    words::{Known, Style},
};

const TREE: Known = Known {
    usage: "git merge-tree [--write-tree] [<options>] <branch1> <branch2>
   or: git merge-tree [--trivial-merge] <base-tree> <branch1> <branch2>

    --write-tree          do a real merge instead of a trivial merge
    --trivial-merge       do a trivial merge only
    --[no-]messages       also show informational/conflict messages
    -z                    separate paths with the NUL character
    --name-only           list filenames without modes/oids/stages
    --allow-unrelated-histories
                          allow merging unrelated histories
    --stdin               perform multiple merges, one per line of input
    --[no-]merge-base <tree-ish>
                          specify a merge-base for the merge
    -X, --[no-]strategy-option <option=value>
                          option for selected merge strategy
",
    options: "/!write-tree /messages /!name-only /!allow-unrelated-histories /merge-base= \
              X/strategy-option=",
    style: Style::Usual,
};

pub fn tree(words: &[String]) -> Result {
    let words = TREE.read(words)?;
    let [one, two] = &words.operands[..] else {
        return Err(TREE.wrong(""));
    };
    let git = Git::open()?;
    let mut favor = Favor::None;
    for option in words.values("strategy-option") {
        favor = match option {
            "ours" => Favor::Ours,
            "theirs" => Favor::Theirs,
            option => return fatal(format!("unknown strategy option: -X{option}")),
        };
    }
    let find = |word: &str| -> Result<ObjectId> {
        match git.find(word) {
            Some(id) => Ok(id),
            None => {
                eprintln!("merge-tree: {word} - not something we can merge");
                Err(Stop::Status(1))
            }
        }
    };
    let (ours, theirs) = (find(one)?, find(two)?);
    let mut labels = Labels {
        base: "empty tree".into(),
        ours: one.clone(),
        theirs: two.clone(),
    };
    let mut merged = if let Some(word) = words.value("merge-base") {
        let base = match git.find(word) {
            Some(id) => git.tree_of(id)?,
            None => return fatal(format!("could not parse as tree '{word}'")),
        };
        labels.base = word.to_owned();
        let (ours, theirs) = (git.tree_of(ours)?, git.tree_of(theirs)?);
        git.merge_trees(Some(base), Some(ours), Some(theirs), &labels, favor, 7)?
    } else {
        let (ours, theirs) = (git.peel(ours)?, git.peel(theirs)?);
        if git.bases(ours, theirs)?.is_empty() && !words.has("allow-unrelated-histories") {
            return fatal("refusing to merge unrelated histories");
        }
        git.merge_commits(ours, theirs, &labels, favor)?
    };
    let mut out = Vec::new();
    writeln!(out, "{}", merged.tree(&git)?)?;
    let is_clean = merged.conflicts.is_empty();
    for (path, versions) in &merged.conflicts {
        let shown = git.shown(path.as_bstr());
        if words.has("name-only") {
            writeln!(out, "{shown}")?;
            continue;
        }
        for (stage, version) in (1..).zip(versions) {
            if let Some((mode, id)) = version {
                writeln!(out, "{mode:06o} {id} {stage}\t{shown}")?;
            }
        }
    }
    if words.state("messages").unwrap_or(!is_clean) {
        writeln!(out)?;
        merged.report(&mut out)?;
    }
    std::io::stdout().write_all(&out)?;
    match is_clean {
        true => Ok(()),
        false => Err(Stop::Status(1)),
    }
}

const FILE: Known = Known {
    usage: "git merge-file [<options>] [-L <name1> [-L <orig> [-L <name2>]]] <file1> <orig-file> <file2>

    -p, --[no-]stdout     send results to standard output
    --[no-]object-id      use object IDs instead of filenames
    --[no-]diff3          use a diff3 based merge
    --[no-]zdiff3         use a zealous diff3 based merge
    --[no-]ours           for conflicts, use our version
    --[no-]theirs         for conflicts, use their version
    --[no-]union          for conflicts, use a union version
    --diff-algorithm <algorithm>
                          choose a diff algorithm
    --[no-]marker-size <n>
                          for conflicts, use this marker size
    -q, --[no-]quiet      do not warn about conflicts
    -L <name>             set labels for file1/orig-file/file2
",
    options: "p/stdout /object-id /diff3 /zdiff3 /ours /theirs /union /marker-size= q/quiet L=",
    style: Style::Usual,
};

pub fn file(words: &[String]) -> Result {
    let words = FILE.read(words)?;
    let [one, base, two] = &words.operands[..] else {
        return Err(FILE.wrong(""));
    };
    let git = Git::open().ok();
    let by_id = words.has("object-id");
    let read = |path: &String| -> Result<Vec<u8>> {
        if by_id {
            let Some(git) = &git else {
                return fatal("not a git repository (or any of the parent directories): .git");
            };
            let id = git.object(path)?;
            return Ok(git.repo.find_object(id)?.detach().data);
        }
        match std::fs::read(path) {
            Ok(text) => Ok(text),
            Err(err) => {
                let why = ristux_programs::describe(&err);
                eprintln!("error: Could not stat {path}: {why}");
                Err(Stop::Status(255))
            }
        }
    };
    let texts = [read(one)?, read(base)?, read(two)?];
    for (path, text) in [one, base, two].into_iter().zip(&texts) {
        if is_binary(text) {
            eprintln!("error: Cannot merge binary files: {path}");
            return Err(Stop::Status(255));
        }
    }
    let names: Vec<&str> = words.values("L").collect();
    if names.len() > 3 {
        return Err(FILE.wrong("too many labels on the command line"));
    }
    let label =
        |at: usize, path: &'_ String| names.get(at).map_or(path.clone(), |name| (*name).into());
    let labels = [label(0, one), label(1, base), label(2, two)];
    let mut style = git.as_ref().map_or(ConflictStyle::Merge, conflict_style);
    let mut favor = Favor::None;
    for given in words.options.iter().filter(|given| given.is_on) {
        match given.name {
            "diff3" => style = ConflictStyle::Diff3,
            "zdiff3" => style = ConflictStyle::ZealousDiff3,
            "ours" => favor = Favor::Ours,
            "theirs" => favor = Favor::Theirs,
            "union" => favor = Favor::Union,
            _ => {}
        }
    }
    let marks = words
        .value("marker-size")
        .and_then(|size| size.parse().ok())
        .unwrap_or(7);
    let mut out = Vec::new();
    let is_clean = join_text(
        style,
        [&texts[0], &texts[1], &texts[2]],
        [&labels[0], &labels[1], &labels[2]],
        favor,
        marks,
        &mut out,
    );
    match (by_id, words.has("stdout"), &git) {
        (_, true, _) => std::io::stdout().write_all(&out)?,
        (true, _, Some(git)) => println!("{}", git.write_raw(gix::objs::Kind::Blob, &out)?),
        _ => std::fs::write(one, &out)?,
    }
    if is_clean {
        return Ok(());
    }
    let start = vec![b'<'; usize::from(marks)];
    let count = ByteSlice::lines(&out[..])
        .filter(|line| line.starts_with(&start))
        .count();
    Err(Stop::Status(u8::try_from(count.min(127)).unwrap_or(127)))
}
