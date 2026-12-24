//! The commands that list the files of the index and of trees, and what is said about them.

use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
};

use crate::{
    changes::{Filter, LINK, MODULE},
    index::{Entry, Index, TREE},
    names::{quote, relative},
    patch::is_binary,
    plumbing::kind_of_mode,
    repository::Git,
    state::{State, Untracked},
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

/// How a command shows names: from the current directory or the top, in quotes or as they are.
struct Names<'a> {
    git: &'a Git,
    is_full: bool,
    with_null: bool,
}

impl Names<'_> {
    fn text(&self, path: &BStr) -> BString {
        let name = match self.is_full {
            true => path.to_owned(),
            false => relative(path, self.git.prefix.as_bstr()),
        };
        match self.with_null {
            true => name,
            false => quote(name.as_bstr(), self.git.flag("core.quotePath", true), false),
        }
    }

    fn end(&self) -> u8 {
        if self.with_null { b'\0' } else { b'\n' }
    }
}

const LS_FILES: Known = Known {
    usage: "git ls-files [<options>] [<file>...]

    -z                    separate paths with the NUL character
    -t                    identify the file status with tags
    -v                    use lowercase letters for 'assume unchanged' files
    -f                    use lowercase letters for 'fsmonitor clean' files
    -c, --[no-]cached     show cached files in the output (default)
    -d, --[no-]deleted    show deleted files in the output
    -m, --[no-]modified   show modified files in the output
    -o, --[no-]others     show other files in the output
    -i, --[no-]ignored    show ignored files in the output
    -s, --[no-]stage      show staged contents' object name in the output
    -k, --[no-]killed     show files on the filesystem that need to be removed
    --[no-]directory      show 'other' directories' names only
    --[no-]eol            show line endings of files
    --[no-]empty-directory
                          don't show empty directories
    -u, --[no-]unmerged   show unmerged files in the output
    --[no-]resolve-undo   show resolve-undo information
    -x, --exclude <pattern>
                          skip files matching pattern
    -X, --exclude-from <file>
                          read exclude patterns from <file>
    --[no-]exclude-per-directory <file>
                          read additional per-directory exclude patterns in <file>
    --exclude-standard    add the standard git exclusions
    --full-name           make the output relative to the project top directory
    --[no-]recurse-submodules
                          recurse through submodules
    --[no-]error-unmatch  if any <file> is not in the index, treat this as an error
    --[no-]with-tree <tree-ish>
                          pretend that paths removed since <tree-ish> are still present
    --[no-]abbrev[=<n>]   use <n> digits to display object names
    --[no-]debug          show debugging data
    --[no-]deduplicate    suppress duplicate entries
    --[no-]sparse         show sparse directories in the presence of a sparse index
    --format <format>     format to use for the output
",
    options: "z t v f c/cached d/deleted m/modified o/others i/ignored s/stage k/killed \
              /directory /eol /empty-directory u/unmerged /resolve-undo x/exclude= \
              X/exclude-from= /exclude-per-directory= /exclude-standard /full-name \
              /recurse-submodules /error-unmatch /with-tree= /abbrev? /debug /deduplicate \
              /sparse /format=",
    style: Style::Usual,
};

/// Which kinds of line ends a text has, as `ls-files --eol` names them.
fn line_ends(content: &[u8]) -> &'static str {
    let pairs = content.find_iter("\r\n").count();
    let feeds = content.find_iter("\n").count() - pairs;
    let returns = content.find_iter("\r").count() - pairs;
    if is_binary(content) || returns > 0 {
        return "-text";
    }
    match (pairs, feeds) {
        (0, 0) => "none",
        (0, _) => "lf",
        (_, 0) => "crlf",
        _ => "mixed",
    }
}

fn said_of_ends(git: &Git, path: &BStr) -> String {
    let end = git.attribute(path, "eol");
    let text = match git.attribute(path, "text").as_deref() {
        Some("set") => "text",
        Some("unset") => return "-text".into(),
        Some("auto") => "text=auto",
        _ if end.is_some() => "text",
        _ => return String::new(),
    };
    match end {
        Some(end) => format!("{text} eol={end}"),
        None => text.into(),
    }
}

/// Fills a format such as `%(objectmode) %(path)` with the values that `value` gives.
fn fill(format: &str, value: impl Fn(&str) -> Result<Option<BString>>) -> Result<BString> {
    let mut out = BString::default();
    let mut left = format;
    while let Some(at) = left.find('%') {
        out.extend_from_slice(&left.as_bytes()[..at]);
        let rest = &left[at + 1..];
        if let Some(rest) = rest.strip_prefix('%') {
            out.push(b'%');
            left = rest;
        } else if let Some(rest) = rest.strip_prefix('n') {
            out.push(b'\n');
            left = rest;
        } else if let Some(code) = rest.strip_prefix('x').and_then(|rest| rest.get(..2))
            && let Ok(code) = u8::from_str_radix(code, 16)
        {
            out.push(code);
            left = &rest[3..];
        } else if let Some((name, after)) =
            rest.strip_prefix('(').and_then(|rest| rest.split_once(')'))
        {
            match value(name)? {
                Some(value) => out.extend_from_slice(&value),
                None => return fatal(format!("bad format: %({name})")),
            }
            left = after;
        } else {
            return fatal(format!(
                "bad format: element '{rest}' does not start with '('"
            ));
        }
    }
    out.extend_from_slice(left.as_bytes());
    Ok(out)
}

fn size_text(git: &Git, mode: u32, id: ObjectId) -> Result<String> {
    if mode == TREE || mode == MODULE {
        return Ok("-".into());
    }
    Ok(git.repo.find_header(id)?.size().to_string())
}

/// The length that `--abbrev` asks for, if it is there.
fn shorten(git: &Git, words: &Words, id: ObjectId) -> String {
    match words.options.iter().rfind(|given| given.name == "abbrev") {
        Some(given) if given.is_on => {
            let asked = given.value.as_ref().and_then(|len| len.parse().ok());
            let own = git.short(id).len();
            let len = asked.map_or(own, |len: usize| len.clamp(4, 40));
            // It has to stay the only one with this start.
            let is_enough = |len: &usize| {
                let start = &id.to_string()[..*len];
                git.find(start) == Some(id)
            };
            let len = (len..own).find(is_enough).unwrap_or(own.max(len));
            id.to_string()[..len].to_owned()
        }
        _ => id.to_string(),
    }
}

/// `git ls-files`
pub fn ls_files(words: &[String]) -> Result {
    let words = LS_FILES.read(words)?;
    let git = Git::open()?;
    let wants = |name: &str| words.has(name);
    let shows_unmerged = wants("unmerged");
    let shows_stage = wants("stage") || shows_unmerged;
    let is_asked = ["deleted", "modified", "others", "killed", "resolve-undo"];
    let shows_known = wants("cached") || !shows_stage && !is_asked.iter().any(|name| wants(name));
    let ignored_only = wants("ignored");
    if ignored_only && !wants("others") && !wants("cached") {
        return fatal("ls-files -i must be used with either -o or -c");
    }
    let mut excludes: Vec<gix::glob::Pattern> = Vec::new();
    for text in words.values("exclude") {
        excludes.extend(gix::glob::parse(text));
    }
    for path in words.values("exclude-from") {
        let text = std::fs::read(path).about(format!("cannot use {path} as exclude file"))?;
        let lines = text.lines().filter(|line| !line.starts_with(b"#"));
        excludes.extend(lines.filter_map(gix::glob::parse));
    }
    let is_standard = wants("exclude-standard") || words.value("exclude-per-directory").is_some();
    if ignored_only && excludes.is_empty() && !is_standard {
        return fatal("ls-files --ignored needs some exclude pattern");
    }
    let is_excluded = |path: &BStr| {
        let base = path.rfind_byte(b'/').map(|at| at + 1);
        // A directory that is left out takes all in it along.
        let parts = crate::index::directories(path).map(|above| (above, true));
        parts.chain([(path, false)]).any(|(path, is_dir)| {
            let base = if is_dir {
                path.rfind_byte(b'/').map(|at| at + 1)
            } else {
                base
            };
            let last = excludes.iter().rfind(|pattern| {
                pattern.matches_repo_relative_path(
                    path,
                    base,
                    Some(is_dir),
                    gix::glob::pattern::Case::Sensitive,
                    gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
                )
            });
            last.is_some_and(|pattern| !pattern.is_negative())
        })
    };
    let names = Names {
        git: &git,
        is_full: wants("full-name"),
        with_null: wants("z"),
    };
    let mut patterns = git.patterns(&words.operands)?;
    if words.operands.is_empty() && !git.prefix.is_empty() {
        let mut here = BString::from(":(top)");
        here.extend_from_slice(&git.prefix);
        patterns.push(here);
    }
    let mut filter = Filter::new(&git, &patterns)?;
    let mut index = Index::read(&git)?;
    if let Some(word) = words.value("with-tree") {
        let tree = git.tree_of(git.object(word)?)?;
        for (path, entries) in Index::of_tree(&git, Some(tree))?.files {
            index.files.entry(path).or_insert(entries);
        }
    }
    if wants("error-unmatch") {
        let mut is_missing = false;
        for word in &words.operands {
            let mut one = Filter::new(&git, &git.patterns(std::slice::from_ref(word))?)?;
            if !index.files.keys().any(|path| one.includes(path.as_bstr())) {
                eprintln!("error: pathspec '{word}' did not match any file(s) known to git");
                is_missing = true;
            }
        }
        if is_missing {
            eprintln!("Did you forget to 'git add'?");
            return Err(Stop::Status(1));
        }
    }
    let mut out = io::BufWriter::with_capacity(1 << 16, io::stdout().lock());
    let tags = wants("t") || wants("v") || wants("f");
    let format = words.value("format");
    let ends_of = |path: &BStr, entry: Option<&Entry>| -> Result<BString> {
        let known = match entry {
            Some(entry) if entry.mode & 0o170000 == 0o100000 => {
                line_ends(&git.repo.find_object(entry.id)?.data)
            }
            _ => "",
        };
        let place = git.path_of(path)?;
        let is_file = place.symlink_metadata().is_ok_and(|it| it.is_file());
        let now = if is_file {
            line_ends(&std::fs::read(&place)?)
        } else {
            ""
        };
        let said = said_of_ends(&git, path);
        Ok(format!("i/{known:<5} w/{now:<5} attr/{said:<17}\t").into())
    };
    if wants("others") || wants("killed") {
        for (path, is_other) in others(&git, &words, is_standard, ignored_only, &index)? {
            let is_wanted = excludes.is_empty() || is_excluded(path.as_bstr()) == ignored_only;
            let bare = path.strip_suffix(b"/").unwrap_or(&path).as_bstr();
            if !is_wanted || !filter.includes(bare) {
                continue;
            }
            for (kind, letter) in [("others", '?'), ("killed", 'K')] {
                let fits = kind == "others" && is_other || kind == "killed" && !is_other;
                if !wants(kind) || !fits {
                    continue;
                }
                if tags {
                    write!(out, "{letter} ")?;
                }
                if wants("eol") {
                    out.write_all(&ends_of(path.as_bstr(), None)?)?;
                }
                out.write_all(&names.text(path.as_bstr()))?;
                out.write_all(&[names.end()])?;
            }
        }
    }
    let ignored = match ignored_only && is_standard {
        true => {
            let paths: Vec<&BStr> = index.files.keys().map(|path| path.as_bstr()).collect();
            let found = git.is_ignored(&paths)?;
            let all = paths
                .iter()
                .zip(found)
                .filter(|(_, is_ignored)| *is_ignored);
            all.map(|(path, _)| path.to_vec()).collect()
        }
        false => BTreeSet::new(),
    };
    let once = wants("deduplicate") && !tags && !shows_stage && format.is_none();
    let looks = wants("deleted") || wants("modified");
    for (path, entries) in &index.files {
        let path = path.as_bstr();
        if !shows_known && !shows_stage && !looks || !filter.includes(path) {
            continue;
        }
        if ignored_only && !ignored.contains(path.as_bytes()) && !is_excluded(path) {
            continue;
        }
        for entry in entries {
            let mut show = |letter: char| -> Result {
                if let Some(format) = format {
                    let line = fill(format, |name| {
                        Ok(Some(match name {
                            "objectmode" => format!("{:06o}", entry.mode).into(),
                            "objecttype" => kind_of_mode(entry.mode).into(),
                            "objectname" => shorten(&git, &words, entry.id).into(),
                            "objectsize" => size_text(&git, entry.mode, entry.id)?.into(),
                            "objectsize:padded" => {
                                format!("{:>7}", size_text(&git, entry.mode, entry.id)?).into()
                            }
                            "stage" => entry.stage.to_string().into(),
                            "path" => names.text(path),
                            "eolattr" => said_of_ends(&git, path).into(),
                            "eolinfo:index" => {
                                line_ends(&git.repo.find_object(entry.id)?.data).into()
                            }
                            "eolinfo:worktree" => match std::fs::read(git.path_of(path)?) {
                                Ok(text) => line_ends(&text).into(),
                                Err(_) => "".into(),
                            },
                            _ => return Ok(None),
                        }))
                    })?;
                    out.write_all(&line)?;
                    return Ok(out.write_all(&[names.end()])?);
                }
                if tags {
                    let is_low = wants("v") && entry.is_assumed;
                    let letter = if is_low {
                        letter.to_ascii_lowercase()
                    } else {
                        letter
                    };
                    write!(out, "{letter} ")?;
                }
                if shows_stage {
                    let id = shorten(&git, &words, entry.id);
                    write!(out, "{:06o} {id} {}\t", entry.mode, entry.stage)?;
                }
                if wants("eol") {
                    out.write_all(&ends_of(path, Some(entry))?)?;
                }
                out.write_all(&names.text(path))?;
                out.write_all(&[names.end()])?;
                if wants("debug") {
                    let stat = &entry.stat;
                    let flags = u32::from(entry.stage) << 12 | u32::from(entry.is_assumed) << 15;
                    writeln!(out, "  ctime: {}:{}", stat.ctime.secs, stat.ctime.nsecs)?;
                    writeln!(out, "  mtime: {}:{}", stat.mtime.secs, stat.mtime.nsecs)?;
                    writeln!(out, "  dev: {}\tino: {}", stat.dev, stat.ino)?;
                    writeln!(out, "  uid: {}\tgid: {}", stat.uid, stat.gid)?;
                    writeln!(out, "  size: {}\tflags: {flags:x}", stat.size)?;
                }
                Ok(())
            };
            let is_wanted = !shows_unmerged || entry.stage > 0;
            let mut has_shown = false;
            if (shows_known || shows_stage) && is_wanted {
                show(match entry {
                    entry if entry.stage > 0 => 'M',
                    entry if entry.is_skipped => 'S',
                    _ => 'H',
                })?;
                has_shown = true;
            }
            if looks && !entry.is_skipped && !(once && has_shown) {
                let is_there = git.is_there(path);
                if wants("deleted") && !is_there {
                    show('R')?;
                    has_shown = true;
                }
                let is_changed = !is_there || git.is_changed(path, entry, &index)?;
                if wants("modified") && is_changed && !(once && has_shown) {
                    show('C')?;
                    has_shown = true;
                }
            }
            if once && has_shown {
                break;
            }
        }
    }
    Ok(out.flush()?)
}

/// The files that Git does not know. The flag says that nothing in the index is in their way.
fn others(
    git: &Git,
    words: &Words,
    is_standard: bool,
    ignored_only: bool,
    index: &Index,
) -> Result<Vec<(BString, bool)>> {
    git.path_of(BStr::new("x"))?;
    let in_short = words.has("directory");
    let kind = if in_short {
        Untracked::Normal
    } else {
        Untracked::All
    };
    let state = State::read(git, kind, !is_standard || ignored_only, &[])?;
    let mut found = BTreeSet::new();
    let mut add = |path: BString| -> Result {
        // A repository in the working tree counts as one, whatever is in it.
        let is_whole = in_short || !path.ends_with(b"/");
        if is_whole || git.path_of(path.as_bstr())?.join(".git").exists() {
            found.insert(path);
            return Ok(());
        }
        let mut inside = Vec::new();
        git.files_in(path.trim_end_with(|end| end == '/').as_bstr(), &mut inside)?;
        found.extend(inside);
        Ok(())
    };
    if !ignored_only || !is_standard {
        state.untracked.into_iter().try_for_each(&mut add)?;
    }
    if !is_standard || ignored_only {
        state.ignored.into_iter().try_for_each(&mut add)?;
    }
    let is_free = |path: &BString| {
        let path = path.trim_end_with(|end| end == '/').as_bstr();
        index.below(path).is_empty() && !crate::index::directories(path).any(|up| index.has(up))
    };
    let all = found.into_iter().flat_map(|path| {
        let is_free = is_free(&path);
        // What is in the way is both.
        let other = Some((path.clone(), true));
        [other, (!is_free).then_some((path, false))]
    });
    Ok(all.flatten().collect())
}

const LS_TREE: Known = Known {
    usage: "git ls-tree [<options>] <tree-ish> [<path>...]

    -d                    only show trees
    -r                    recurse into subtrees
    -t                    show trees when recursing
    -z                    terminate entries with NUL byte
    -l, --long            include object size
    --name-only           list only filenames
    --name-status         list only filenames
    --object-only         list only objects
    --[no-]full-name      use full path names
    --[no-]full-tree      list entire tree; not just current directory (implies --full-name)
    --format <format>     format to use for the output
    --[no-]abbrev[=<n>]   use <n> digits to display object names
",
    options: "d r t z l/!long /!name-only /!name-status /!object-only /full-name /full-tree \
              /!format= /abbrev?",
    style: Style::Usual,
};

struct TreeList<'a> {
    names: Names<'a>,
    words: &'a Words,
    paths: Vec<BString>,
}

impl TreeList<'_> {
    fn show(&self, tree: ObjectId, base: &BStr, out: &mut dyn Write) -> Result {
        let git = self.names.git;
        let has = |name: &str| self.words.has(name);
        let object = git.repo.find_tree(tree)?;
        for entry in object.decode()?.entries {
            let mut path = base.to_owned();
            path.extend_from_slice(entry.filename);
            let mut inside = path.clone();
            inside.push(b'/');
            let is_wanted = self.paths.is_empty()
                || self.paths.iter().any(|wanted| {
                    let bare = wanted.strip_suffix(b"/").unwrap_or(wanted);
                    bare == path.as_slice()
                        || path
                            .strip_prefix(bare)
                            .is_some_and(|rest| rest.starts_with(b"/"))
                });
            let mode = u32::from(entry.mode.value());
            let leads_on = self.paths.iter().any(|wanted| wanted.starts_with(&inside));
            let enters = mode == TREE && (leads_on || is_wanted && has("r"));
            if !is_wanted && !enters {
                continue;
            }
            let shows_trees = has("t") || has("d") && has("r");
            let is_shown = if enters {
                shows_trees
            } else {
                !has("d") || mode == TREE
            };
            if is_shown {
                self.line(mode, entry.oid.to_owned(), path.as_bstr(), out)?;
            }
            if enters {
                self.show(entry.oid.to_owned(), inside.as_bstr(), out)?;
            }
        }
        Ok(())
    }

    fn line(&self, mode: u32, id: ObjectId, path: &BStr, out: &mut dyn Write) -> Result {
        let git = self.names.git;
        let has = |name: &str| self.words.has(name);
        let kind = kind_of_mode(mode);
        let shown = shorten(git, self.words, id);
        let name = self.names.text(path);
        if let Some(format) = self.words.value("format") {
            let line = fill(format, |atom| {
                Ok(Some(match atom {
                    "objectmode" => format!("{mode:06o}").into(),
                    "objecttype" => kind.into(),
                    "objectname" => shown.as_str().into(),
                    "objectsize" => size_text(git, mode, id)?.into(),
                    "objectsize:padded" => format!("{:>7}", size_text(git, mode, id)?).into(),
                    "path" => name.clone(),
                    _ => return Ok(None),
                }))
            })?;
            out.write_all(&line)?;
        } else if has("object-only") {
            write!(out, "{shown}")?;
        } else {
            if has("long") {
                let size = size_text(git, mode, id)?;
                write!(out, "{mode:06o} {kind} {shown} {size:>7}\t")?;
            } else if !has("name-only") && !has("name-status") {
                write!(out, "{mode:06o} {kind} {shown}\t")?;
            }
            out.write_all(&name)?;
        }
        Ok(out.write_all(&[self.names.end()])?)
    }
}

/// `git ls-tree`
pub fn ls_tree(words: &[String]) -> Result {
    let words = LS_TREE.read(words)?;
    let git = Git::open()?;
    let Some((word, paths)) = words.operands.split_first() else {
        return Err(LS_TREE.wrong(""));
    };
    let Some(id) = git.find(word) else {
        return fatal(format!("Not a valid object name {word}"));
    };
    let Ok(tree) = git.tree_of(id) else {
        return fatal("not a tree object");
    };
    let is_all = words.has("full-tree");
    let mut wanted = Vec::new();
    for path in paths {
        wanted.push(match is_all {
            true => path.as_str().into(),
            false => git.name(path)?,
        });
    }
    // The top itself stands for all.
    if wanted.iter().any(|path| path.is_empty()) {
        wanted.clear();
    } else if wanted.is_empty() && !is_all && !git.prefix.is_empty() {
        wanted.push(git.prefix.clone());
    }
    let list = TreeList {
        names: Names {
            git: &git,
            is_full: is_all || words.has("full-name"),
            with_null: words.has("z"),
        },
        words: &words,
        paths: wanted,
    };
    let mut out = io::BufWriter::new(io::stdout().lock());
    list.show(tree, BStr::new(""), &mut out)?;
    Ok(out.flush()?)
}

const UPDATE_INDEX: &str = "usage: git update-index [<options>] [--] [<file>...]

    -q                    continue refresh even when index needs update
    --[no-]ignore-submodules
                          refresh: ignore submodules
    --[no-]add            do not ignore new files
    --[no-]replace        let files replace directories and vice-versa
    --[no-]remove         notice files missing from worktree
    --[no-]unmerged       refresh even if index contains unmerged entries
    --refresh             refresh stat information
    --really-refresh      like --refresh, but ignore assume-unchanged setting
    --cacheinfo <mode>,<object>,<path>
                          add the specified entry to the index
    --chmod (+|-)x        override the executable bit of the listed files
    --assume-unchanged    mark files as \"not changing\"
    --no-assume-unchanged clear assumed-unchanged bit
    --skip-worktree       mark files as \"index-only\"
    --no-skip-worktree    clear skip-worktree bit
    --[no-]ignore-skip-worktree-entries
                          do not touch index-only entries
    --[no-]info-only      add to index only; do not add content to object database
    --[no-]force-remove   remove named paths even if present in worktree
    -z                    with --stdin: input lines are terminated by null bytes
    --stdin               read list of paths to be updated from standard input
    --index-info          add entries from standard input to the index
    --unresolve           repopulate stages #2 and #3 for the listed paths
    -g, --again           only update entries that differ from HEAD
    --[no-]ignore-missing ignore files missing from worktree
    --[no-]verbose        report actions to standard output
    --clear-resolve-undo  (for porcelains) forget saved unresolved conflicts
    --[no-]index-version <n>
                          write index in this format
    --[no-]show-index-version
                          report on-disk index format version
    --[no-]split-index    enable or disable split index
    --[no-]untracked-cache
                          enable/disable untracked cache
    --[no-]test-untracked-cache
                          test if the filesystem supports untracked cache
    --[no-]force-untracked-cache
                          enable untracked cache without testing the filesystem
    --[no-]force-write-index
                          write out the index even if is not flagged as changed
    --[no-]fsmonitor      enable or disable file system monitor
    --fsmonitor-valid     mark files as fsmonitor valid
    --no-fsmonitor-valid  clear fsmonitor valid bit
";

/// What `update-index` does with the files that follow.
#[derive(Default)]
struct Update {
    adds: bool,
    removes: bool,
    forces_removal: bool,
    replaces: bool,
    chmod: Option<bool>,
    assumed: Option<bool>,
    skipped: Option<bool>,
    is_quiet: bool,
    with_unmerged: bool,
    ignores_missing: bool,
    is_verbose: bool,
}

impl Update {
    fn file(&self, git: &Git, index: &mut Index, word: &str) -> Result {
        let path = git.name(word)?;
        let path = path.as_bstr();
        let wrong = |why: String| {
            eprintln!("error: {why}");
            fatal(format!("Unable to process path {path}"))
        };
        let is_marked = self.assumed.is_some() || self.skipped.is_some();
        if is_marked {
            let Some(entry) = index.files.get_mut(path).and_then(|all| all.first_mut()) else {
                return fatal(format!("Unable to mark file {path}"));
            };
            entry.is_assumed = self.assumed.unwrap_or(entry.is_assumed);
            entry.is_skipped = self.skipped.unwrap_or(entry.is_skipped);
            return Ok(());
        }
        if self.forces_removal {
            index.files.remove(path);
            self.say("remove", path);
            return Ok(());
        }
        let place = git.path_of(path)?;
        let known = index.get(path).cloned();
        if known.as_ref().is_some_and(|entry| entry.is_skipped) {
            return Ok(());
        }
        match place.symlink_metadata() {
            Err(_) if self.removes => {
                index.files.remove(path);
                self.say("remove", path);
                return Ok(());
            }
            Err(_) => return wrong(format!("{path}: does not exist and --remove not passed")),
            Ok(found) if found.is_dir() && !place.join(".git").exists() => {
                let is_module = known.as_ref().is_some_and(|entry| entry.mode == MODULE);
                if !is_module {
                    return wrong(format!(
                        "{path}: is a directory - add individual files instead"
                    ));
                }
                return Ok(());
            }
            Ok(_) => {}
        }
        if !index.has(path) && !self.adds {
            return wrong(format!(
                "{path}: cannot add to the index - missing --add option?"
            ));
        }
        let mut entry = git.add_file(path, known.as_ref())?;
        if let Some(is_program) = self.chmod {
            if entry.mode & 0o170000 != 0o100000 {
                return fatal(format!(
                    "git update-index: cannot chmod {}x '{path}'",
                    sign(is_program)
                ));
            }
            entry.mode = if is_program { 0o100755 } else { 0o100644 };
        }
        self.put(index, path, entry)?;
        self.say("add", path);
        if let Some(is_program) = self.chmod {
            self.say(&format!("chmod {}x", sign(is_program)), path);
        }
        Ok(())
    }

    fn put(&self, index: &mut Index, path: &BStr, entry: Entry) -> Result {
        let is_blocked = !index.below(path).is_empty()
            || crate::index::directories(path).any(|above| index.has(above));
        if is_blocked && !self.replaces {
            eprintln!("error: '{path}' appears as both a file and as a directory");
            return fatal(format!("Unable to process path {path}"));
        }
        index.set(path, entry);
        Ok(())
    }

    /// Puts in what is said about a file, without looking at it.
    fn given(&self, index: &mut Index, mode: &str, id: &str, path: &str) -> Result {
        let Ok(id) = ObjectId::from_hex(id.as_bytes()) else {
            return fatal(format!("git update-index: --cacheinfo cannot add {path}"));
        };
        let mode = u32::from_str_radix(mode, 8).unwrap_or(0);
        if !index.has(path.into()) && !self.adds {
            eprintln!("error: {path}: cannot add to the index - missing --add option?");
            return fatal(format!("git update-index: --cacheinfo cannot add {path}"));
        }
        if crate::files::check_name(path.into()).is_err() || !is_file_mode(mode) {
            eprintln!("error: Invalid path '{path}'");
            return fatal(format!("git update-index: --cacheinfo cannot add {path}"));
        }
        self.put(index, path.into(), Entry::new(mode, id))
    }

    fn say(&self, what: &str, path: &BStr) {
        if self.is_verbose {
            println!("{what} '{path}'");
        }
    }

    /// Reads all files again whose state does not fit, and says which have changed.
    fn refresh(&self, git: &Git, index: &mut Index, really: bool) -> Result<bool> {
        let assumed = index
            .files
            .iter()
            .filter(|(_, all)| really && all[0].is_assumed);
        let marks: Vec<BString> = assumed.map(|(path, _)| path.clone()).collect();
        let mark = |index: &mut Index, is_assumed: bool| {
            for path in &marks {
                if let Some(entry) = index.files.get_mut(path).and_then(|all| all.first_mut()) {
                    entry.is_assumed = is_assumed;
                }
            }
        };
        mark(index, false);
        let changed = git.refresh(index)?;
        mark(index, true);
        let mut is_wrong = false;
        for (path, letter) in changed {
            if letter == 'U' && self.with_unmerged || letter == 'D' && self.ignores_missing {
                continue;
            }
            let what = if letter == 'U' { "merge" } else { "update" };
            if !self.is_quiet {
                println!("{path}: needs {what}");
            }
            is_wrong |= !self.is_quiet || letter == 'U';
        }
        Ok(is_wrong)
    }

    /// Reads lines as `ls-files --stage` and `ls-tree` print them.
    fn read_lines(&self, index: &mut Index, end: u8) -> Result {
        let mut input = Vec::new();
        io::stdin().read_to_end(&mut input)?;
        for line in input
            .split(|byte| *byte == end)
            .filter(|line| !line.is_empty())
        {
            let line = line.as_bstr();
            let malformed = || fatal(format!("malformed index info {line}"));
            let Some((head, path)) = line.split_once_str("\t") else {
                return malformed();
            };
            let head = head.to_str_lossy();
            let parts: Vec<&str> = head.split(' ').collect();
            let (mode, id, stage) = match parts[..] {
                [mode, id] => (mode, id, 0),
                [mode, id, stage] if id.len() == 40 => (mode, id, stage.parse().unwrap_or(9)),
                [mode, _, id] => (mode, id, 0),
                _ => return malformed(),
            };
            let (Ok(mode), Ok(id)) = (
                u32::from_str_radix(mode, 8),
                ObjectId::from_hex(id.as_bytes()),
            ) else {
                return malformed();
            };
            if stage > 3 {
                return malformed();
            }
            let path = path.as_bstr();
            if mode == 0 {
                index.files.remove(path);
                continue;
            }
            if crate::files::check_name(path).is_err() || !is_file_mode(mode) {
                eprintln!("error: Invalid path '{path}'");
                return fatal(format!("git update-index: unable to update {path}"));
            }
            let entry = Entry::new(mode, id).at(stage);
            if stage == 0 {
                index.set(path, entry);
                continue;
            }
            let all = index.files.entry(path.to_owned()).or_default();
            all.retain(|known| known.stage != 0 && known.stage != stage);
            all.push(entry);
            all.sort_by_key(|entry| entry.stage);
        }
        Ok(())
    }
}

fn sign(is_on: bool) -> char {
    if is_on { '+' } else { '-' }
}

fn is_file_mode(mode: u32) -> bool {
    matches!(mode, 0o100644 | 0o100755 | LINK | MODULE)
}

/// `git update-index`
pub fn update_index(words: &[String]) -> Result {
    let usage = |why: &str| {
        if !why.is_empty() {
            eprintln!("error: {why}");
        }
        eprintln!("{UPDATE_INDEX}");
        Err(Stop::Status(129))
    };
    if words.iter().any(|word| word == "-h") {
        return usage("");
    }
    let git = Git::with_files()?;
    let mut index = Index::read(&git)?;
    let mut update = Update::default();
    let mut is_wrong = false;
    let mut ends_with_null = false;
    let mut is_after = false;
    let mut words = words.iter();
    // The order counts: each word changes what happens to the files after it.
    while let Some(word) = words.next() {
        if is_after || !word.starts_with('-') || word == "-" {
            update.file(&git, &mut index, word)?;
            continue;
        }
        match word.as_str() {
            "--" => is_after = true,
            "-q" => update.is_quiet = true,
            "-z" => ends_with_null = true,
            "--add" => update.adds = true,
            "--no-add" => update.adds = false,
            "--remove" => update.removes = true,
            "--no-remove" => update.removes = false,
            "--force-remove" => update.forces_removal = true,
            "--no-force-remove" => update.forces_removal = false,
            "--replace" => update.replaces = true,
            "--unmerged" => update.with_unmerged = true,
            "--ignore-missing" => update.ignores_missing = true,
            "--info-only" => {}
            "--verbose" => update.is_verbose = true,
            "--assume-unchanged" => update.assumed = Some(true),
            "--no-assume-unchanged" => update.assumed = Some(false),
            "--skip-worktree" => update.skipped = Some(true),
            "--no-skip-worktree" => update.skipped = Some(false),
            "--refresh" => is_wrong |= update.refresh(&git, &mut index, false)?,
            "--really-refresh" => is_wrong |= update.refresh(&git, &mut index, true)?,
            "--index-info" => {
                update.read_lines(&mut index, if ends_with_null { 0 } else { b'\n' })?;
            }
            "--stdin" => {
                let mut input = Vec::new();
                io::stdin().read_to_end(&mut input)?;
                let end = if ends_with_null || words.clone().any(|word| word == "-z") {
                    0
                } else {
                    b'\n'
                };
                for path in input
                    .split(|byte| *byte == end)
                    .filter(|path| !path.is_empty())
                {
                    update.file(&git, &mut index, &path.to_str_lossy())?;
                }
            }
            "-g" | "--again" => {
                let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
                let known = git.files_of(head)?;
                let differs = |(path, entries): (&BString, &Vec<Entry>)| {
                    let entry = entries.first().filter(|entry| entry.stage == 0)?;
                    let is_same = known.get(path) == Some(&(entry.mode, entry.id));
                    (!is_same).then(|| path.clone())
                };
                let paths: Vec<BString> = index.files.iter().filter_map(differs).collect();
                for path in paths {
                    let place = git.path_of(path.as_bstr())?;
                    update.file(&git, &mut index, &place.to_string_lossy())?;
                }
            }
            "--cacheinfo" => {
                let Some(value) = words.next() else {
                    return usage("option `cacheinfo' requires a value");
                };
                let mut parts = value.splitn(3, ',');
                match (parts.next(), parts.next(), parts.next()) {
                    (Some(mode), Some(id), Some(path)) => {
                        update.given(&mut index, mode, id, path)?;
                    }
                    _ => match (words.next(), words.next()) {
                        (Some(id), Some(path)) => update.given(&mut index, value, id, path)?,
                        _ => return usage("option 'cacheinfo' expects <mode>,<sha1>,<path>"),
                    },
                }
            }
            "--chmod=+x" => update.chmod = Some(true),
            "--chmod=-x" => update.chmod = Some(false),
            "--show-index-version" => println!("2"),
            // These only change how the index is kept.
            "--clear-resolve-undo"
            | "--split-index"
            | "--no-split-index"
            | "--untracked-cache"
            | "--no-untracked-cache"
            | "--force-untracked-cache"
            | "--force-write-index"
            | "--fsmonitor"
            | "--no-fsmonitor"
            | "--ignore-submodules" => {}
            "--index-version" => {
                words.next();
            }
            word => {
                let name = word.trim_start_matches('-');
                return usage(&match word.starts_with("--") {
                    true => format!("unknown option `{name}'"),
                    false => format!("unknown switch `{name}'"),
                });
            }
        }
    }
    index.write(&git)?;
    if is_wrong {
        Err(Stop::Status(1))
    } else {
        Ok(())
    }
}

/// `git write-tree`
pub fn write_tree(words: &[String]) -> Result {
    let known = Known {
        usage: "git write-tree [--missing-ok] [--prefix=<prefix>/]

    --[no-]missing-ok     allow missing objects
    --[no-]prefix <prefix>/
                          write tree object for a subdirectory <prefix>
",
        options: "/missing-ok /prefix=",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let index = Index::read(&git)?;
    if !words.has("missing-ok") {
        for (path, entries) in &index.files {
            let entry = &entries[0];
            let has_object = entry.mode == MODULE || git.repo.has_object(entry.id);
            if entry.stage == 0 && !has_object {
                eprintln!(
                    "error: invalid object {:06o} {} for '{path}'",
                    entry.mode, entry.id
                );
                return fatal("git-write-tree: error building trees");
            }
        }
    }
    let mut id = index.write_tree(&git)?;
    if let Some(prefix) = words.value("prefix").filter(|prefix| !prefix.is_empty()) {
        let missing = || fatal(format!("git-write-tree: prefix {prefix} not found"));
        for name in prefix.split('/').filter(|name| !name.is_empty()) {
            let tree = git.repo.find_tree(id)?;
            let entries = tree.decode()?.entries;
            let found = entries
                .iter()
                .find(|entry| entry.filename == name && entry.mode.is_tree());
            match found {
                Some(entry) => id = entry.oid.to_owned(),
                None => return missing(),
            }
        }
    }
    println!("{id}");
    Ok(())
}

/// `git read-tree`
pub fn read_tree(words: &[String]) -> Result {
    let known = Known {
        usage: "git read-tree [(-m [--trivial] [--aggressive] | --reset | --prefix=<prefix>)
                      [-u | -i]] [--index-output=<file>] [--no-sparse-checkout]
                      (--empty | <tree-ish1> [<tree-ish2> [<tree-ish3>]])

    --[no-]index-output <file>
                          write resulting index to <file>
    --[no-]empty          only empty the index
    -v, --[no-]verbose    be verbose

Merging
    -m                    perform a merge in addition to a read
    --[no-]trivial        3-way merge if no file level merging required
    --[no-]aggressive     3-way merge in presence of adds and removes
    --[no-]reset          same as -m, but discard unmerged entries
    --[no-]prefix <subdirectory>/
                          read the tree into the index under <subdirectory>/
    -u                    update working tree with merge result
    -i                    don't check the working tree after merging
    -n, --[no-]dry-run    don't update the index or the work tree
    --[no-]no-sparse-checkout
                          skip applying sparse checkout filter
    --[no-]debug-unpack   debug unpack-trees
    --[no-]recurse-submodules[=<checkout>]
                          control recursive updating of submodules
    -q, --[no-]quiet      suppress feedback messages
",
        options: "/index-output= /empty v/verbose m /trivial /aggressive /reset /prefix= u i \
                  n/dry-run /no-sparse-checkout /debug-unpack /recurse-submodules? q/quiet",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let mut trees = Vec::new();
    for word in &words.operands {
        let Some(id) = git.find(word) else {
            return fatal(format!("Not a valid object name {word}"));
        };
        match git.tree_of(id) {
            Ok(tree) => trees.push(tree),
            Err(_) => return fatal(format!("failed to unpack tree object {word}")),
        }
    }
    let mut index = Index::read(&git)?;
    let (merges, resets, updates) = (words.has("m"), words.has("reset"), words.has("u"));
    let prefix = words.value("prefix");
    if usize::from(merges) + usize::from(resets) + usize::from(prefix.is_some()) > 1 {
        return fatal("Which one? -m, --reset, or --prefix?");
    }
    if updates && !merges && !resets && prefix.is_none() {
        return fatal("-u is meaningless without -m, --reset, or --prefix");
    }
    if merges && let Some(path) = index.unmerged().next() {
        eprintln!("{path}: needs merge");
        return fatal("You need to resolve your current index first");
    }
    let is_only_tried = words.has("dry-run");
    let finish = |index: &Index| match is_only_tried {
        true => Ok(()),
        false => match words.value("index-output") {
            Some(path) => {
                let mut other = Index::at(&git, path.into())?;
                other.files.clone_from(&index.files);
                other.write(&git)
            }
            None => index.write(&git),
        },
    };
    let refuse = |obstacles: crate::files::Obstacles| {
        for path in &obstacles.changed {
            eprintln!("error: Entry '{path}' not uptodate. Cannot merge.");
        }
        for path in &obstacles.untracked {
            eprintln!("error: Untracked working tree file '{path}' would be overwritten by merge.");
        }
        for path in &obstacles.directories {
            eprintln!("error: Updating '{path}' would lose untracked files in it");
        }
        Err(Stop::Status(128))
    };
    if words.has("empty") {
        index.files.clear();
        return finish(&index);
    }
    if let Some(prefix) = prefix {
        let [tree] = trees[..] else {
            return fatal("--prefix needs one tree");
        };
        let mut added = Vec::new();
        for (path, (mode, id)) in git.files_of(Some(tree))? {
            let mut whole = BString::from(prefix);
            whole.extend_from_slice(&path);
            if index.has(whole.as_bstr()) {
                eprintln!("error: Entry '{whole}' overlaps with '{whole}'.  Cannot bind.");
                return Err(Stop::Status(128));
            }
            added.push((whole, mode, id));
        }
        if updates && !is_only_tried {
            let mut obstacles = crate::files::Obstacles::default();
            for (path, ..) in &added {
                git.check_place(path.as_bstr(), &index, &mut obstacles)?;
            }
            if !obstacles.is_empty() {
                return refuse(obstacles);
            }
        }
        for (path, mode, id) in added {
            let entry = match updates && !is_only_tried {
                true => git.write_file(path.as_bstr(), mode, id)?,
                false => Entry::new(mode, id),
            };
            index.set(path.as_bstr(), entry);
        }
        return finish(&index);
    }
    if !merges && !resets {
        index.files.clear();
        for tree in trees {
            for (path, (mode, id)) in git.files_of(Some(tree))? {
                index.set(path.as_bstr(), Entry::new(mode, id));
            }
        }
        return finish(&index);
    }
    // What `-u` would do can only be tried where files may be written.
    let writes = updates && !is_only_tried;
    match trees[..] {
        [] => return fatal("just how do you expect me to merge 0 trees?"),
        [tree] if resets && writes => git.reset_to_tree(&mut index, Some(tree))?,
        [.., tree] if resets && writes => git.reset_to_tree(&mut index, Some(tree))?,
        [.., tree] if resets => git.index_to_tree(&mut index, Some(tree))?,
        [tree] if writes => {
            let old = known_tree(&index);
            let new = git.files_of(Some(tree))?;
            let mut obstacles = crate::files::Obstacles::default();
            for path in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
                let (before, after) = (old.get(path), new.get(path));
                let path = path.as_bstr();
                if before == after {
                    continue;
                }
                match index.get(path) {
                    Some(entry) if git.is_there(path) && git.is_changed(path, entry, &index)? => {
                        obstacles.changed.push(path.to_owned());
                    }
                    Some(_) => {}
                    None => git.check_place(path, &index, &mut obstacles)?,
                }
                if !obstacles.is_empty() {
                    return refuse(obstacles);
                }
            }
            update_files(&git, &mut index, &old, &new)?;
        }
        [tree] => git.index_to_tree(&mut index, Some(tree))?,
        [old, new] if writes => {
            let obstacles = git.go_to_tree(&mut index, Some(old), Some(new))?;
            if !obstacles.is_empty() {
                return refuse(obstacles);
            }
        }
        [old, new] => {
            let (old, new) = (git.files_of(Some(old))?, git.files_of(Some(new))?);
            for path in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
                let (before, after) = (old.get(path), new.get(path));
                let now = index
                    .get(path.as_bstr())
                    .map(|entry| (entry.mode, entry.id));
                if before == after || now.as_ref() == after {
                    continue;
                }
                if now.as_ref() != before {
                    eprintln!("error: Entry '{path}' would be overwritten by merge. Cannot merge.");
                    return Err(Stop::Status(128));
                }
                match after {
                    Some((mode, id)) => index.set(path.as_bstr(), Entry::new(*mode, *id)),
                    None => {
                        index.files.remove(path);
                    }
                }
            }
        }
        [base, ours, theirs] => {
            let is_eager = words.has("aggressive");
            let sides = [base, ours, theirs];
            merge_three(&git, &mut index, sides, is_eager, writes)?;
        }
        _ => return fatal("I cannot read more than 3 trees"),
    }
    finish(&index)
}

type Files = std::collections::BTreeMap<BString, (u32, ObjectId)>;

/// The files of the index without conflicts.
fn known_tree(index: &Index) -> Files {
    let there = |(path, entries): (&BString, &Vec<Entry>)| {
        let entry = entries.first().filter(|entry| entry.stage == 0)?;
        Some((path.clone(), (entry.mode, entry.id)))
    };
    index.files.iter().filter_map(there).collect()
}

/// Makes the files that differ between two lists as the second one has them.
fn update_files(git: &Git, index: &mut Index, old: &Files, new: &Files) -> Result {
    for path in old.keys().filter(|path| !new.contains_key(*path)) {
        index.files.remove(path);
        git.remove_file(path.as_bstr())?;
    }
    for (path, (mode, id)) in new {
        if old.get(path) != Some(&(*mode, *id)) {
            let entry = git.write_file(path.as_bstr(), *mode, *id)?;
            index.set(path.as_bstr(), entry);
        }
    }
    Ok(())
}

/// Joins two trees with their common version. Files that both changed stay in the index in all
/// three versions.
fn merge_three(
    git: &Git,
    index: &mut Index,
    trees: [ObjectId; 3],
    is_eager: bool,
    writes: bool,
) -> Result {
    let [base, ours, theirs] = trees;
    let base = git.files_of(Some(base))?;
    let ours = git.files_of(Some(ours))?;
    let theirs = git.files_of(Some(theirs))?;
    let old = known_tree(index);
    let paths: BTreeSet<&BString> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();
    let mut joined = Index::of_tree(git, None)?;
    for path in paths {
        let sides = [base.get(path), ours.get(path), theirs.get(path)];
        let result = match sides {
            [_, Some(ours), Some(theirs)] if ours == theirs => Some(Some(ours)),
            [None, Some(one), None] | [None, None, Some(one)] => Some(Some(one)),
            [Some(base), Some(ours), Some(theirs)] if base == theirs => Some(Some(ours)),
            [Some(base), Some(ours), Some(theirs)] if base == ours => Some(Some(theirs)),
            [Some(base), one, None] | [Some(base), None, one]
                if is_eager && one.is_none_or(|one| one == base) =>
            {
                Some(None)
            }
            _ => None,
        };
        match result {
            Some(Some((mode, id))) => {
                let known = index.get(path.as_bstr());
                let known = known.filter(|entry| (entry.mode, entry.id) == (*mode, *id));
                let entry = known.cloned().unwrap_or(Entry::new(*mode, *id));
                joined.files.insert(path.clone(), vec![entry]);
            }
            Some(None) => {}
            None => {
                let stages = sides.iter().zip(1..).filter_map(|(side, stage)| {
                    let (mode, id) = (*side)?;
                    Some(Entry::new(*mode, *id).at(stage))
                });
                joined.files.insert(path.clone(), stages.collect());
            }
        }
    }
    if writes {
        // Files with a conflict stay as they are.
        let mut new = known_tree(&joined);
        for path in joined.unmerged() {
            if let Some(value) = old.get(path) {
                new.insert(path.clone(), *value);
            }
        }
        for (path, value) in &new {
            let is_new = old.get(path) != Some(value);
            if is_new
                && let Some(entry) = index.get(path.as_bstr())
                && git.is_changed(path.as_bstr(), entry, index)?
            {
                eprintln!("error: Entry '{path}' not uptodate. Cannot merge.");
                return Err(Stop::Status(128));
            }
        }
        update_files(git, index, &old, &new)?;
        for (path, entries) in &mut joined.files {
            if entries[0].stage == 0
                && let Some(entry) = index.get(path.as_bstr())
            {
                entries[0] = entry.clone();
            }
        }
    }
    index.files = joined.files;
    Ok(())
}

/// `git commit-tree`
pub fn commit_tree(words: &[String]) -> Result {
    let known = Known {
        usage: "git commit-tree <tree> [(-p <parent>)...]
   or: git commit-tree [(-p <parent>)...] [-S[<keyid>]] [(-m <message>)...]
                       [(-F <file>)...] <tree>

    -p <parent>           id of a parent commit object
    -m <message>          commit message
    -F <file>             read commit log message from file
    -S, --[no-]gpg-sign[=<key-id>]
                          GPG sign commit
",
        options: "p= m= F= S/gpg-sign?",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let [tree] = &words.operands[..] else {
        return Err(known.wrong(""));
    };
    let mut parents: Vec<ObjectId> = Vec::new();
    let mut message = String::new();
    let mut has_message = false;
    for given in &words.options {
        let value = given.value.as_deref().unwrap_or_default();
        match given.name {
            "p" => {
                let Some(id) = git.find(value) else {
                    return fatal(format!("not a valid object name {value}"));
                };
                let id = git.commit(&id.to_string())?;
                if parents.contains(&id) {
                    eprintln!("error: duplicate parent {id} ignored");
                } else {
                    parents.push(id);
                }
            }
            "m" | "F" => {
                if !message.is_empty() {
                    message.push('\n');
                }
                match (given.name, value) {
                    ("m", text) => message.push_str(text),
                    (_, "-") => {
                        io::stdin().read_to_string(&mut message)?;
                    }
                    (_, path) => {
                        let text = std::fs::read_to_string(path);
                        message.push_str(
                            &text.about(format!("git commit-tree: failed to open '{path}'"))?,
                        );
                    }
                }
                if !message.ends_with('\n') {
                    message.push('\n');
                }
                has_message = true;
            }
            _ => {}
        }
    }
    let Some(tree_id) = git.find(tree) else {
        return fatal(format!("not a valid object name {tree}"));
    };
    let kind = git.kind(tree_id)?;
    if kind != gix::objs::Kind::Tree {
        // A commit leads to a tree, but this command wants the tree itself.
        return fatal(format!("{tree_id} is not a valid 'tree' object"));
    }
    if !has_message {
        io::stdin().read_to_string(&mut message)?;
    }
    let author = git.person("AUTHOR")?;
    println!(
        "{}",
        git.make_commit(tree_id, &parents, &author, message.as_bytes())?
    );
    Ok(())
}

/// `git mktree`
pub fn make_tree(words: &[String]) -> Result {
    let known = Known {
        usage: "git mktree [-z] [--missing] [--batch]

    -z                    input is NUL terminated
    --[no-]missing        allow missing objects
    --[no-]batch          allow creation of more than one tree
",
        options: "z /missing /batch",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let mut input = Vec::new();
    io::stdin().read_to_end(&mut input)?;
    let end = if words.has("z") { 0 } else { b'\n' };
    let input = input.strip_suffix(&[end]).unwrap_or(&input);
    let mut entries: Vec<(Vec<u8>, u32, BString, ObjectId)> = Vec::new();
    let write = |entries: &mut Vec<(Vec<u8>, u32, BString, ObjectId)>| -> Result {
        entries.sort();
        let mut data = Vec::new();
        for (_, mode, name, id) in entries.drain(..) {
            write!(data, "{mode:o} {name}\0")?;
            data.extend_from_slice(id.as_bytes());
        }
        println!("{}", git.write_raw(gix::objs::Kind::Tree, &data)?);
        Ok(())
    };
    let mut lines = input.split(|byte| *byte == end).peekable();
    let is_empty = input.is_empty();
    while let Some(line) = lines.next().filter(|_| !is_empty) {
        if line.is_empty() && words.has("batch") {
            write(&mut entries)?;
            if lines.peek().is_none() {
                return Ok(());
            }
            continue;
        }
        let line = line.as_bstr();
        let malformed = || fatal(format!("input format error: {line}"));
        let Some((head, name)) = line.split_once_str("\t") else {
            return malformed();
        };
        let head = head.to_str_lossy();
        let [mode, kind, id] = head.split(' ').collect::<Vec<_>>()[..] else {
            return malformed();
        };
        // `ls-tree -l` has the size after the name of the object.
        let id = id.split_whitespace().next().unwrap_or_default();
        let (Ok(mode), Ok(id)) = (
            u32::from_str_radix(mode, 8),
            ObjectId::from_hex(id.as_bytes()),
        ) else {
            return malformed();
        };
        if name.contains(&b'/') {
            return fatal(format!("path {} contains slash", name.as_bstr()));
        }
        if kind_of_mode(mode) != kind {
            return fatal(format!(
                "entry '{}' object type ({kind}) doesn't match mode type ({})",
                name.as_bstr(),
                kind_of_mode(mode)
            ));
        }
        if mode != MODULE && !words.has("missing") && !git.repo.has_object(id) {
            return fatal(format!(
                "entry '{}' object {id} is unavailable",
                name.as_bstr()
            ));
        }
        let mut order = name.to_vec();
        if mode == TREE {
            order.push(b'/');
        }
        entries.push((order, mode, name.into(), id));
    }
    write(&mut entries)
}

/// The paths that a command got as words or, with `--stdin`, as lines.
fn paths_of(words: &Words, operands: &[String]) -> Result<Vec<String>> {
    if !words.has("stdin") {
        return Ok(operands.to_vec());
    }
    let mut input = Vec::new();
    io::stdin().read_to_end(&mut input)?;
    let end = if words.has("z") { 0 } else { b'\n' };
    let lines = input
        .split(|byte| *byte == end)
        .filter(|line| !line.is_empty());
    Ok(lines.map(|line| line.to_str_lossy().into_owned()).collect())
}

/// `git check-ignore`
pub fn check_ignore(words: &[String]) -> Result {
    let known = Known {
        usage: "git check-ignore [<options>] <pathname>...
   or: git check-ignore [<options>] --stdin

    -q, --[no-]quiet      suppress progress reporting
    -v, --[no-]verbose    be verbose

    --[no-]stdin          read file names from stdin
    -z                    terminate input and output records by a NUL character
    -n, --[no-]non-matching
                          show non-matching input paths
    --no-index            ignore index when checking
    --index               opposite of --no-index
",
        options: "q/quiet v/verbose /stdin z n/non-matching /index",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let (is_quiet, is_verbose) = (words.has("quiet"), words.has("verbose"));
    if words.has("stdin") && !words.operands.is_empty() {
        return fatal("cannot specify pathnames with --stdin");
    }
    if words.has("z") && !words.has("stdin") {
        return fatal("-z only makes sense with --stdin");
    }
    if words.operands.is_empty() && !words.has("stdin") {
        return fatal("no path specified");
    }
    if is_quiet && words.operands.len() != 1 {
        return fatal("--quiet is only valid with a single pathname");
    }
    if is_quiet && is_verbose {
        return fatal("cannot have both --quiet and --verbose");
    }
    if words.has("non-matching") && !is_verbose {
        return fatal("--non-matching is only valid with --verbose");
    }
    let index = git.index_now()?;
    let source = gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped;
    let mut stack = git.repo.excludes(&index, None, source)?;
    let known_files = Index::read(&git)?;
    let top = git
        .repo
        .workdir()
        .map(|top| top.to_owned())
        .unwrap_or_default();
    let mut has_any = false;
    let mut out = io::BufWriter::new(io::stdout().lock());
    for word in paths_of(&words, &words.operands)? {
        let path = git.name(&word)?;
        let bare = path.trim_end_with(|end| end == '/').as_bstr();
        let checks_index = words.state("index") != Some(false);
        let is_known =
            checks_index && (known_files.has(bare) || !known_files.below(bare).is_empty());
        let mut found: Option<(String, usize, String, bool)> = None;
        if !is_known && !bare.is_empty() {
            let is_dir = path.ends_with(b"/") || git.path_of(bare)?.is_dir();
            let mode = is_dir.then_some(gix::index::entry::Mode::DIR);
            let entry = stack.at_entry(bare, mode)?;
            if let Some(it) = entry.matching_exclude_pattern() {
                let source = it.source.unwrap_or(std::path::Path::new(""));
                let source = source.strip_prefix(&top).unwrap_or(source);
                let source = source.strip_prefix("./").unwrap_or(source);
                found = Some((
                    source.display().to_string(),
                    it.sequence_number,
                    it.pattern.to_string(),
                    it.pattern.is_negative(),
                ));
            }
        }
        if !is_verbose && found.as_ref().is_some_and(|found| found.3) {
            found = None;
        }
        has_any |= found.is_some();
        if is_quiet || found.is_none() && !words.has("non-matching") {
            continue;
        }
        let shown = match words.has("z") {
            true => BString::from(word.as_str()),
            false => quote(
                word.as_str().into(),
                git.flag("core.quotePath", true),
                false,
            ),
        };
        match (is_verbose, words.has("z"), found) {
            (false, false, _) => writeln!(out, "{shown}")?,
            (false, true, _) => write!(out, "{shown}\0")?,
            (true, false, None) => writeln!(out, "::\t{shown}")?,
            (true, true, None) => write!(out, "\0\0\0{shown}\0")?,
            (true, false, Some((source, line, pattern, _))) => {
                writeln!(out, "{source}:{line}:{pattern}\t{shown}")?;
            }
            (true, true, Some((source, line, pattern, _))) => {
                write!(out, "{source}\0{line}\0{pattern}\0{shown}\0")?;
            }
        }
    }
    out.flush()?;
    if has_any {
        Ok(())
    } else {
        Err(Stop::Status(1))
    }
}

/// `git check-attr`
pub fn check_attr(words: &[String]) -> Result {
    use gix::attrs::StateRef;
    let known = Known {
        usage: "git check-attr [--source <tree-ish>] [-a | --all | <attr>...] [--] <pathname>...
   or: git check-attr --stdin [-z] [--source <tree-ish>] [-a | --all | <attr>...]

    -a, --[no-]all        report all attributes set on file
    --[no-]cached         use .gitattributes only from the index
    --[no-]stdin          read file names from stdin
    -z                    terminate input and output records by a NUL character
    --[no-]source <tree-ish>
                          which tree-ish to check attributes at
",
        options: "a/all /cached /stdin z /source=",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let is_all = words.has("all");
    let count = match (is_all, words.before_dashes) {
        (true, _) => 0,
        (false, Some(count)) => count,
        (false, None) if words.has("stdin") => words.operands.len(),
        (false, None) => words.operands.len().min(1),
    };
    let (names, paths) = words.operands.split_at(count);
    if !is_all && names.is_empty() {
        return Err(known.wrong("No attribute specified"));
    }
    if words.has("stdin") && !paths.is_empty() {
        return Err(known.wrong("Can't specify files with --stdin"));
    }
    if !words.has("stdin") && paths.is_empty() {
        return Err(known.wrong("No file specified"));
    }
    for name in names {
        let is_fine = !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte));
        if !is_fine || name.is_empty() {
            return Err(Stop::Error(
                format!("{name}: not a valid attribute name"),
                255,
            ));
        }
    }
    let index = match words.value("source") {
        Some(word) => git.repo.index_from_tree(&git.tree_of(git.object(word)?)?)?,
        None => git.index_now()?,
    };
    use gix::worktree::stack::state::attributes::Source;
    let only_index = words.has("cached") || words.has("source");
    let source = match only_index || git.repo.workdir().is_none() {
        true => Source::IdMapping,
        false => Source::WorktreeThenIdMapping,
    };
    let mut stack = git.repo.attributes_only(&index, source)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    for word in paths_of(&words, paths)? {
        let path = git.name(&word)?;
        let mut values: Vec<(String, String)> = Vec::new();
        let value = |state: StateRef<'_>| -> String {
            match state {
                StateRef::Set => "set".into(),
                StateRef::Unset => "unset".into(),
                StateRef::Value(value) => value.as_bstr().to_string(),
                StateRef::Unspecified => "unspecified".into(),
            }
        };
        if is_all {
            let mut found = stack.attribute_matches();
            stack
                .at_entry(path.as_bstr(), None)?
                .matching_attributes(&mut found);
            for one in found.iter() {
                if one.assignment.state != StateRef::Unspecified {
                    let name = one.assignment.name.as_str().to_owned();
                    values.push((name, value(one.assignment.state)));
                }
            }
        } else {
            let names = names.iter().map(String::as_str);
            let mut found = stack.selected_attribute_matches(names);
            stack
                .at_entry(path.as_bstr(), None)?
                .matching_attributes(&mut found);
            for one in found.iter_selected() {
                let name = one.assignment.name.as_str().to_owned();
                values.push((name, value(one.assignment.state)));
            }
        }
        for (name, value) in values {
            match words.has("z") {
                true => write!(out, "{word}\0{name}\0{value}\0")?,
                false => {
                    let shown = quote(
                        word.as_str().into(),
                        git.flag("core.quotePath", true),
                        false,
                    );
                    writeln!(out, "{shown}: {name}: {value}")?;
                }
            }
        }
    }
    Ok(out.flush()?)
}
