//! The commands that look after the objects of a repository: they check, pack, and clean up.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use gix::{
    ObjectId,
    bstr::ByteSlice,
    objs::Kind,
    refs::{
        Target,
        transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog},
    },
};

use crate::{
    changes::MODULE,
    index::TREE,
    meter::Meter,
    repository::Git,
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

/// How long objects that nothing leads to stay: another command may be about to use them.
const TWO_WEEKS: Duration = Duration::from_secs(14 * 86400);

/// From how many loose objects and packs on `gc --auto` does something.
const MANY_OBJECTS: usize = 6700;
const MANY_PACKS: usize = 50;

/// The objects that have a file of their own.
pub fn loose_objects(place: &Path) -> Result<Vec<(ObjectId, PathBuf)>> {
    let mut found = Vec::new();
    for start in 0..=255u8 {
        let start = format!("{start:02x}");
        let Ok(files) = fs::read_dir(place.join(&start)) else {
            continue;
        };
        for file in files {
            let file = file?;
            let name = format!("{start}{}", file.file_name().to_string_lossy());
            if let Ok(id) = ObjectId::from_hex(name.as_bytes()) {
                found.push((id, file.path()));
            }
        }
    }
    found.sort();
    Ok(found)
}

fn place(git: &Git) -> PathBuf {
    git.repo.common_dir().join("objects")
}

/// The packs of this repository that have an index.
pub fn packs(git: &Git) -> Result<Vec<PathBuf>> {
    let Ok(files) = fs::read_dir(place(git).join("pack")) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for file in files {
        let path = file?.path();
        let is_pack = path.extension().is_some_and(|end| end == "pack");
        if is_pack && path.with_extension("idx").exists() {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

fn index_of(pack: &Path) -> Result<gix_pack::index::File> {
    let path = pack.with_extension("idx");
    Ok(gix_pack::index::File::at(path, gix::hash::Kind::Sha1)?)
}

pub fn packed_objects(git: &Git) -> Result<HashSet<ObjectId>> {
    let mut found = HashSet::new();
    for pack in packs(git)? {
        found.extend(index_of(&pack)?.iter().map(|entry| entry.oid));
    }
    Ok(found)
}

/// All objects of this repository, in the order of their names.
pub fn all_objects(git: &Git) -> Result<Vec<ObjectId>> {
    let mut found: Vec<ObjectId> = packed_objects(git)?.into_iter().collect();
    found.extend(loose_objects(&place(git))?.into_iter().map(|(id, _)| id));
    found.sort();
    found.dedup();
    Ok(found)
}

/// How much room an object takes.
pub fn size_on_disk(git: &Git, id: ObjectId) -> Result<u64> {
    for pack in packs(git)? {
        let index = index_of(&pack)?;
        if let Some(at) = index.lookup(id) {
            let start = index.pack_offset_at_index(at);
            let offsets = index.sorted_offsets();
            let next = offsets.iter().copied().find(|offset| *offset > start);
            let end = next.unwrap_or(pack.metadata()?.len().saturating_sub(20));
            return Ok(end.saturating_sub(start));
        }
    }
    let name = id.to_string();
    let path = place(git).join(&name[..2]).join(&name[2..]);
    Ok(path.metadata().map_or(0, |facts| facts.len()))
}

/// What leads to objects: references, their logs, the index, and commands in progress.
struct Starts {
    /// A name for people, and the object.
    found: Vec<(String, ObjectId)>,
}

impl Starts {
    fn read(git: &Git, with_logs: bool) -> Result<Self> {
        let mut found: Vec<(String, ObjectId)> = Vec::new();
        for (name, id) in git.references("refs/")? {
            found.push((name, id));
        }
        let common = git.repo.common_dir().to_owned();
        let mut own = vec![(git.repo.git_dir().to_owned(), git.repo.index_path())];
        // Each working tree has a last commit and an index of its own.
        if let Ok(others) = fs::read_dir(common.join("worktrees")) {
            for other in others {
                let path = other?.path();
                own.push((path.clone(), path.join("index")));
            }
        }
        own.push((common.clone(), common.join("index")));
        own.sort();
        own.dedup();
        for (dir, index) in own {
            for file in fs::read_dir(&dir).about(format!("cannot read {}", dir.display()))? {
                let file = file?;
                let name = file.file_name().to_string_lossy().into_owned();
                // `HEAD`, `ORIG_HEAD`, `MERGE_HEAD`, `FETCH_HEAD`, and others like them.
                if !name.ends_with("HEAD") && !name.starts_with("AUTO_MERGE") {
                    continue;
                }
                let text = fs::read(file.path())?;
                for line in text.lines() {
                    let id = line.get(..40).and_then(|id| ObjectId::from_hex(id).ok());
                    found.extend(id.map(|id| (name.clone(), id)));
                }
            }
            for name in ["rebase-merge", "rebase-apply", "sequencer"] {
                collect_ids(&dir.join(name), &mut found)?;
            }
            if with_logs {
                collect_logs(&dir.join("logs"), &mut found)?;
            }
            if index.exists() {
                let index = gix::index::File::at(
                    &index,
                    gix::hash::Kind::Sha1,
                    false,
                    gix::index::decode::Options::default(),
                )?;
                for entry in index.entries() {
                    if entry.mode.bits() != MODULE {
                        found.push(("index".into(), entry.id));
                    }
                }
                if let Some(tree) = index.tree() {
                    let mut left = vec![tree];
                    while let Some(tree) = left.pop() {
                        if tree.num_entries.is_some() && git.repo.has_object(tree.id) {
                            found.push(("index".into(), tree.id));
                        }
                        left.extend(&tree.children);
                    }
                }
            }
        }
        found.retain(|(_, id)| !id.is_null());
        Ok(Self { found })
    }
}

/// All identifiers in the small files of a rebase and the like.
fn collect_ids(place: &Path, found: &mut Vec<(String, ObjectId)>) -> Result {
    let Ok(files) = fs::read_dir(place) else {
        return Ok(());
    };
    for file in files {
        let path = file?.path();
        if path.is_dir() {
            continue;
        }
        let text = fs::read(&path)?;
        for word in text.split(|byte| !byte.is_ascii_hexdigit()) {
            if let Ok(id) = ObjectId::from_hex(word) {
                found.push((path.display().to_string(), id));
            }
        }
    }
    Ok(())
}

fn collect_logs(place: &Path, found: &mut Vec<(String, ObjectId)>) -> Result {
    let Ok(files) = fs::read_dir(place) else {
        return Ok(());
    };
    for file in files {
        let path = file?.path();
        if path.is_dir() {
            collect_logs(&path, found)?;
            continue;
        }
        let text = fs::read(&path)?;
        for line in text.lines() {
            for start in [0, 41] {
                let id = line.get(start..start + 40);
                if let Some(id) = id.and_then(|id| ObjectId::from_hex(id).ok()) {
                    found.push((format!("log {}", path.display()), id));
                }
            }
        }
    }
    Ok(())
}

/// The objects that an object names, with the kind that they have to have.
fn links(kind: Kind, data: &[u8]) -> Result<Vec<(ObjectId, Kind)>> {
    let mut found = Vec::new();
    match kind {
        Kind::Blob => {}
        Kind::Tree => {
            let tree = gix::objs::TreeRef::from_bytes(data, gix::hash::Kind::Sha1)?;
            for entry in tree.entries {
                match u32::from(entry.mode.value()) {
                    MODULE => {}
                    TREE => found.push((entry.oid.to_owned(), Kind::Tree)),
                    _ => found.push((entry.oid.to_owned(), Kind::Blob)),
                }
            }
        }
        Kind::Commit => {
            let commit = gix::objs::CommitRef::from_bytes(data, gix::hash::Kind::Sha1)?;
            found.push((commit.tree(), Kind::Tree));
            found.extend(commit.parents().map(|id| (id, Kind::Commit)));
        }
        Kind::Tag => {
            let tag = gix::objs::TagRef::from_bytes(data, gix::hash::Kind::Sha1)?;
            found.push((tag.target(), tag.target_kind));
        }
    }
    Ok(found)
}

/// Everything that some objects lead to. Objects that are not there are passed over.
fn reached_from(git: &Git, starts: &[ObjectId]) -> Result<HashSet<ObjectId>> {
    let shallow = shallow_commits(git)?;
    let mut seen: HashSet<ObjectId> = starts.iter().copied().collect();
    let mut left: Vec<ObjectId> = seen.iter().copied().collect();
    while let Some(id) = left.pop() {
        // The content of files leads nowhere, and there is no need to read it.
        let Ok(header) = git.repo.find_header(id) else {
            seen.remove(&id);
            continue;
        };
        if header.kind() == Kind::Blob {
            continue;
        }
        let object = git.repo.find_object(id)?;
        for (next, kind) in links(object.kind, &object.data)? {
            let is_cut = shallow.contains(&id) && kind == Kind::Commit;
            if !is_cut && seen.insert(next) {
                left.push(next);
            }
        }
    }
    Ok(seen)
}

fn shallow_commits(git: &Git) -> Result<HashSet<ObjectId>> {
    let ids = git.repo.shallow_commits()?;
    Ok(ids
        .map(|ids| ids.iter().copied().collect())
        .unwrap_or_default())
}

/// How long ago a file was written.
fn age(path: &Path) -> Duration {
    let written = path.metadata().and_then(|facts| facts.modified());
    written
        .ok()
        .and_then(|written| SystemTime::now().duration_since(written).ok())
        .unwrap_or_default()
}

/// Reads times such as `now`, `never`, and `2.weeks.ago` as an age. `None` means never.
pub fn least_age(text: &str) -> Option<Duration> {
    match text {
        "now" | "all" => Some(Duration::ZERO),
        "never" | "false" => None,
        text => {
            let (now, _) = crate::moves::now();
            let since = now.saturating_sub(crate::repository::time(text));
            Some(Duration::from_secs(u64::try_from(since).unwrap_or(0)))
        }
    }
}

/// Removes objects with a file of their own that nothing leads to, and that are old enough.
fn prune_loose(git: &Git, least: Duration, is_only_tried: bool, shows: bool) -> Result {
    let loose = loose_objects(&place(git))?;
    if loose.is_empty() {
        return Ok(());
    }
    let starts = Starts::read(git, true)?;
    let mut starts: Vec<ObjectId> = starts.found.into_iter().map(|(_, id)| id).collect();
    // Young objects keep all that they need.
    let young = loose.iter().filter(|(_, path)| age(path) < least);
    starts.extend(young.map(|(id, _)| *id));
    let kept = reached_from(git, &starts)?;
    for (id, path) in loose {
        if kept.contains(&id) || age(&path) < least {
            continue;
        }
        if is_only_tried || shows {
            let kind = git
                .kind(id)
                .map_or("unknown".into(), |kind| kind.to_string());
            println!("{id} {kind}");
        }
        if !is_only_tried {
            fs::remove_file(&path).about(format!("cannot remove {}", path.display()))?;
        }
    }
    Ok(())
}

/// Removes the files of objects that are in a pack as well.
fn prune_packed(git: &Git, is_only_tried: bool) -> Result {
    let packed = packed_objects(git)?;
    let place = place(git);
    for (id, path) in loose_objects(&place)? {
        if !packed.contains(&id) {
            continue;
        }
        if is_only_tried {
            let shown = path.strip_prefix(git.repo.workdir().unwrap_or(&place));
            println!("rm -f {}", shown.unwrap_or(&path).display());
        } else {
            fs::remove_file(&path)?;
        }
    }
    if !is_only_tried {
        remove_empty(&place);
    }
    Ok(())
}

fn remove_empty(place: &Path) {
    for start in 0..=255u8 {
        // This fails when something is in it, as it should.
        let _ = fs::remove_dir(place.join(format!("{start:02x}")));
    }
}

/// Puts all objects that something leads to into one pack, and removes those before it. Others
/// from these packs get a file of their own, so that they can become old.
fn repack(git: &Git, keeps_others: Option<Duration>, meter: &Meter) -> Result {
    // A pack that comes while this runs is not in this list, and stays.
    let old = packs(git)?;
    let is_kept = |pack: &PathBuf| {
        ["keep", "promisor"]
            .iter()
            .any(|end| pack.with_extension(end).exists())
    };
    let old: Vec<PathBuf> = old.into_iter().filter(|pack| !is_kept(pack)).collect();
    let starts = Starts::read(git, true)?;
    let mut order: Vec<ObjectId> = Vec::new();
    let mut seen = HashSet::new();
    for (_, id) in &starts.found {
        if git.repo.has_object(*id) && seen.insert(*id) {
            order.push(*id);
        }
    }
    let reached = reached_from(git, &order)?;
    if reached.is_empty() {
        return Ok(());
    }
    let own: HashSet<ObjectId> = all_objects(git)?.into_iter().collect();
    // The order of the history is good for reading. What it does not have goes to the end.
    let mut objects = Vec::with_capacity(reached.len());
    let mut seen = HashSet::with_capacity(reached.len());
    let commits: Vec<ObjectId> = order
        .iter()
        .copied()
        .filter(|id| matches!(git.kind(*id), Ok(Kind::Commit | Kind::Tag)))
        .collect();
    let ordered = git.objects_between(&commits, &[]).unwrap_or_default();
    let mut rest: Vec<ObjectId> = reached.iter().copied().collect();
    rest.sort();
    for id in ordered.into_iter().chain(rest) {
        // Objects that another repository lends stay there.
        if reached.contains(&id) && own.contains(&id) && seen.insert(id) {
            objects.push(id);
        }
    }
    if objects.is_empty() {
        return Ok(());
    }
    let count = objects.len();
    let dir = place(git).join("pack");
    fs::create_dir_all(&dir)?;
    let draft = dir.join(format!("tmp_pack_{}", std::process::id()));
    let result = (|| -> Result<Option<PathBuf>> {
        let mut file = io::BufWriter::new(fs::File::create(&draft)?);
        git.write_pack(objects.clone(), &mut file, meter)?;
        file.into_inner()
            .map_err(|err| Stop::Fatal(err.to_string()))?
            .sync_all()?;
        let mut input = io::BufReader::new(fs::File::open(&draft)?);
        git.read_pack(&mut input, &Meter::new(false))
    })();
    fs::remove_file(&draft)?;
    let Some(new) = result? else {
        return fatal("the new pack is empty");
    };
    // Nothing goes before it is certain that the new pack has everything.
    let index = index_of(&new)?;
    if let Some(id) = objects.iter().find(|id| index.lookup(id).is_none()) {
        return fatal(format!("the new pack lacks {id}; all others stay"));
    }
    if index.num_objects() as usize != count {
        return fatal("the new pack has another number of objects; all others stay");
    }
    let new = new.canonicalize()?;
    for pack in old {
        if pack.canonicalize()? == new {
            continue;
        }
        let written = pack.metadata()?.modified()?;
        let is_young = keeps_others.is_none_or(|least| age(&pack) < least);
        for entry in index_of(&pack)?.iter() {
            if index.lookup(entry.oid).is_none() && is_young {
                keep_loose(git, entry.oid, written)?;
            }
        }
        // Without its index nobody opens the pack any more.
        for end in ["idx", "rev", "bitmap", "mtimes", "pack"] {
            let path = pack.with_extension(end);
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}

/// Gives an object from a pack a file of its own, which is as old as the pack.
fn keep_loose(git: &Git, id: ObjectId, written: SystemTime) -> Result {
    use std::os::unix::fs::PermissionsExt;
    let name = id.to_string();
    let dir = place(git).join(&name[..2]);
    let path = dir.join(&name[2..]);
    if path.exists() {
        return Ok(());
    }
    let object = git.repo.find_object(id)?;
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    write!(packed, "{} {}\0", object.kind, object.data.len())?;
    packed.write_all(&object.data)?;
    fs::create_dir_all(&dir)?;
    let draft = dir.join(format!("tmp_obj_{}", std::process::id()));
    let mut file = fs::File::create(&draft)?;
    file.write_all(&packed.finish()?)?;
    file.set_modified(written)?;
    file.set_permissions(fs::Permissions::from_mode(0o444))?;
    Ok(fs::rename(&draft, &path)?)
}

/// Moves references from files of their own into one file.
fn pack_all_references(git: &Git, only_known: bool) -> Result {
    let place = git.repo.common_dir();
    let packed = fs::read_to_string(place.join("packed-refs")).unwrap_or_default();
    let known: HashMap<&str, &str> = packed
        .lines()
        .filter_map(|line| line.split_once(' ').map(|(id, name)| (name, id)))
        .collect();
    let mut edits = Vec::new();
    for (name, _) in git.references("refs/")? {
        let is_loose = fs::symlink_metadata(place.join(&name)).is_ok_and(|it| it.is_file());
        let is_wanted = !only_known || name.starts_with("refs/tags/") || known.contains_key(&*name);
        // These belong to one working tree.
        let is_own = name.starts_with("refs/bisect/") || name.starts_with("refs/worktree/");
        if !is_loose || !is_wanted || is_own {
            continue;
        }
        let Some(found) = git.repo.try_find_reference(&*name)? else {
            continue;
        };
        let found = found.detach();
        let Target::Object(id) = found.target else {
            continue;
        };
        if !git.repo.has_object(id) {
            continue;
        }
        edits.push(RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: Default::default(),
                },
                expected: PreviousValue::MustExistAndMatch(Target::Object(id)),
                new: Target::Object(id),
            },
            name: found.name,
            deref: false,
        });
    }
    if edits.is_empty() {
        return Ok(());
    }
    use gix::{lock::acquire::Fail, refs::file::transaction::PackedRefs};
    let objects = Box::new(git.repo.objects.clone());
    git.repo
        .refs
        .transaction()
        .packed_refs(PackedRefs::DeletionsAndNonSymbolicUpdatesRemoveLooseSourceReference(objects))
        .prepare(edits, Fail::Immediately, Fail::Immediately)?
        .commit(None)?;
    Ok(())
}

/// `git pack-refs`
pub fn pack_refs(words: &[String]) -> Result {
    let known = Known {
        usage:
            "git pack-refs [--all] [--no-prune] [--auto] [--include <pattern>] [--exclude <pattern>]

    --[no-]all            pack everything
    --[no-]prune          prune loose refs (default)
",
        options: "/all /prune /auto /include= /exclude=",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    pack_all_references(&Git::open()?, !words.has("all"))
}

/// `git prune`
pub fn prune(words: &[String]) -> Result {
    let known = Known {
        usage: "git prune [-n] [-v] [--progress] [--expire <time>] [--] [<head>...]

    -n, --[no-]dry-run    do not remove, show only
    -v, --[no-]verbose    report pruned objects
    --[no-]progress       show progress
    --[no-]expire <expiry-date>
                          expire objects older than <time>
    --[no-]exclude-promisor-objects
                          limit traversal to objects outside promisor packfiles
",
        options: "n/dry-run v/verbose /progress /expire= /exclude-promisor-objects",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let Some(least) = least_age(words.value("expire").unwrap_or("now")) else {
        return Ok(());
    };
    prune_loose(&git, least, words.has("dry-run"), words.has("verbose"))?;
    if words.has("dry-run") {
        return Ok(());
    }
    prune_packed(&git, false)
}

/// `git prune-packed`
pub fn prune_packed_objects(words: &[String]) -> Result {
    let known = Known {
        usage: "git prune-packed [-n | --dry-run] [-q | --quiet]

    -n, --[no-]dry-run    dry run
    -q, --[no-]quiet      be quiet
",
        options: "n/dry-run q/quiet",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    prune_packed(&Git::open()?, words.has("dry-run"))
}

/// `git repack`
pub fn repack_objects(words: &[String]) -> Result {
    let known = Known {
        usage: "git repack [-a] [-A] [-d] [-f] [-F] [-l] [-n] [-q] [-b] [-m]
                  [--window=<n>] [--depth=<n>] [--threads=<n>] [--keep-pack=<pack-name>]
                  [--write-midx] [--name-hash-version=<n>]

    -a                    pack everything in a single pack
    -A                    same as -a, and turn unreachable objects loose
    -d                    remove redundant packs, and run git-prune-packed
    -q, --[no-]quiet      be quiet
",
        options: "a A d f F l/local n q/quiet b/write-bitmap-index m/write-midx /window= /depth= \
                  /threads= /keep-pack= /cruft /cruft-expiration= /unpack-unreachable= \
                  k/keep-unreachable /window-memory= /max-pack-size= /geometric= i/delta-islands \
                  /filter= /filter-to= /pack-kept-objects",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let is_watched = io::IsTerminal::is_terminal(&io::stderr()) && !words.has("quiet");
    // With `-a` alone, objects that nothing leads to go together with the packs.
    let drops = words.has("a") && !words.has("A") && !words.has("cruft") && words.has("d");
    let drops = drops && !words.has("keep-unreachable");
    let had_any = !loose_objects(&place(&git))?.is_empty() || !packs(&git)?.is_empty();
    if !had_any {
        println!("Nothing new to pack.");
        return Ok(());
    }
    repack(
        &git,
        drops.then_some(Duration::ZERO),
        &Meter::new(is_watched),
    )?;
    if words.has("d") {
        prune_packed(&git, false)?;
    }
    Ok(())
}

/// Whether there is so much that `gc --auto` should do something.
fn is_messy(git: &Git) -> Result<bool> {
    let limit = |name: &str, usual: usize| {
        git.setting(name)
            .and_then(|text| text.parse().ok())
            .unwrap_or(usual)
    };
    let most_objects = limit("gc.auto", MANY_OBJECTS);
    let most_packs = limit("gc.autoPackLimit", MANY_PACKS);
    if most_objects == 0 {
        return Ok(false);
    }
    // One directory of 256 says enough about all of them.
    let some = fs::read_dir(place(git).join("17")).map_or(0, Iterator::count);
    let is_kept = |pack: &PathBuf| pack.with_extension("keep").exists();
    let count = packs(git)?.iter().filter(|pack| !is_kept(pack)).count();
    Ok(some > most_objects.div_ceil(256) || most_packs > 0 && count > most_packs)
}

fn clean_up(git: &Git, least: Option<Duration>, is_quiet: bool) -> Result {
    let is_watched = io::IsTerminal::is_terminal(&io::stderr()) && !is_quiet;
    let lock = git.repo.common_dir().join("gc.pid");
    let is_busy = lock.exists() && age(&lock) < Duration::from_secs(12 * 3600);
    if is_busy {
        let text = fs::read_to_string(&lock).unwrap_or_default();
        let pid = text.split(' ').next().unwrap_or_default().to_owned();
        let is_alive = pid.trim().parse::<i32>().is_ok_and(|pid| {
            // SAFETY: Signal 0 only asks whether the process is there.
            unsafe { libc::kill(pid, 0) == 0 }
        });
        if is_alive {
            return fatal(format!(
                "gc is already running on machine '{}' pid {pid} (use --force if not)",
                text.split(' ').nth(1).unwrap_or_default().trim()
            ));
        }
    }
    fs::write(&lock, format!("{} localhost", std::process::id()))?;
    let result = (|| -> Result {
        pack_all_references(git, false)?;
        repack(git, least, &Meter::new(is_watched))?;
        // The packs have changed, so all is read again.
        let git = git.again()?;
        if let Some(least) = least {
            prune_loose(&git, least, false, false)?;
        }
        prune_packed(&git, false)
    })();
    fs::remove_file(&lock)?;
    result
}

/// `git gc`
pub fn gc(words: &[String]) -> Result {
    let known = Known {
        usage: "git gc [<options>]

    -q, --[no-]quiet      suppress progress reporting
    --[no-]prune[=<date>] prune unreferenced objects
    --[no-]cruft          pack unreferenced objects separately
    --[no-]max-cruft-size <n>
                          with --cruft, limit the size of new cruft packs
    --[no-]aggressive     be more thorough (increased runtime)
    --[no-]auto           enable auto-gc mode
    --[no-]detach         perform garbage collection in the background
    --[no-]force          force running gc even if there may be another gc running
    --[no-]keep-largest-pack
                          repack all other packs except the largest pack
",
        options: "q/quiet /prune? /cruft /max-cruft-size= /aggressive /auto /detach /force \
                  /keep-largest-pack",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    if words.has("auto") {
        if !is_messy(&git)? {
            return Ok(());
        }
        if !words.has("quiet") {
            eprintln!("Auto packing the repository for optimum performance.");
            eprintln!("See \"git help gc\" for manual housekeeping.");
        }
    }
    clean_up(&git, prune_age(&git, &words), words.has("quiet"))
}

fn prune_age(git: &Git, words: &Words) -> Option<Duration> {
    if words.state("prune") == Some(false) {
        return None;
    }
    let setting = git.setting("gc.pruneExpire");
    match words.value("prune").map(str::to_owned).or(setting) {
        Some(text) => least_age(&text),
        None => Some(TWO_WEEKS),
    }
}

/// `git maintenance`
pub fn maintenance(words: &[String]) -> Result {
    let usage = "git maintenance <subcommand> [<options>]";
    let Some((name, rest)) = words.split_first() else {
        eprintln!("error: need a subcommand\nusage: {usage}\n");
        return Err(Stop::Status(129));
    };
    if name != "run" {
        return fatal(format!("maintenance {name} is not supported"));
    }
    let known = Known {
        usage: "git maintenance run [--auto] [--[no-]quiet] [--task=<task>] [--schedule]

    --[no-]auto           run tasks based on the state of the repository
    --[no-]detach         perform maintenance in the background
    --[no-]schedule <frequency>
                          run tasks based on frequency
    --[no-]quiet          do not report progress or other information over stderr
    --task <task>         run a specific task
",
        options: "/auto /detach /schedule= /quiet /task=",
        style: Style::Usual,
    };
    let words = known.read(rest)?;
    let git = Git::open()?;
    let tasks: Vec<&str> = words.values("task").collect();
    for task in &tasks {
        match *task {
            "gc" => {}
            "pack-refs" => pack_all_references(&git, false)?,
            // These only make files that speed up other things, and that nothing here reads.
            "commit-graph" | "prefetch" | "loose-objects" | "incremental-repack" => {}
            other => return Err(Stop::Error(format!("'{other}' is not a valid task"), 129)),
        }
    }
    if !tasks.is_empty() && !tasks.contains(&"gc") || words.has("auto") && !is_messy(&git)? {
        return Ok(());
    }
    clean_up(&git, Some(TWO_WEEKS), words.has("quiet"))
}

/// Removes old lines from the logs of references.
pub fn expire_logs(words: &[String]) -> Result {
    let known = Known {
        usage: "git reflog expire [--expire=<time>] [--expire-unreachable=<time>]
                          [--rewrite] [--updateref] [--stale-fix]
                          [--dry-run | -n] [--verbose] [--all [--single-worktree] | <refs>...]
",
        options: "/expire= /expire-unreachable= /rewrite /updateref /stale-fix n/dry-run \
                  /verbose /all /single-worktree",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let asked = |name: &str, setting: &str, usual: &str| {
        let text = words
            .value(name)
            .map(str::to_owned)
            .or_else(|| git.setting(setting));
        least_age(text.as_deref().unwrap_or(usual)).map(|age| age.as_secs() as i64)
    };
    let all = asked("expire", "gc.reflogExpire", "90.days.ago");
    let lost = asked(
        "expire-unreachable",
        "gc.reflogExpireUnreachable",
        "30.days.ago",
    );
    let mut names: Vec<String> = Vec::new();
    if words.has("all") {
        names.push("HEAD".into());
        names.extend(git.references("refs/")?.into_iter().map(|(name, _)| name));
    }
    for word in &words.operands {
        match crate::plumbing::full_name(&git, word) {
            Some(name) if word != "HEAD" => names.push(name),
            Some(_) => names.push("HEAD".into()),
            None => {
                return Err(Stop::Error(
                    format!("reflog could not be found: '{word}'"),
                    1,
                ));
            }
        }
    }
    let (now, _) = crate::moves::now();
    for name in names {
        let root = if name == "HEAD" {
            git.repo.git_dir()
        } else {
            git.repo.common_dir()
        };
        let path = root.join("logs").join(&name);
        let Ok(text) = fs::read(&path) else {
            continue;
        };
        let reached = match git.reference(&name) {
            Some(id) => {
                let mut every = crate::changes::Filter::new(&git, &[])?;
                let mut walk = crate::revisions::Walk::new(&git, &mut every)?;
                walk.start(&[git.peel(id)?], &[])?;
                let mut found = HashSet::new();
                while let Some(reached) = walk.next()? {
                    found.insert(reached.id);
                }
                found
            }
            None => HashSet::new(),
        };
        let stays = |line: &&[u8]| {
            let head = line.split_once_str("\t").map_or(*line, |parts| parts.0);
            let mut parts = head.rsplitn(3, |byte| *byte == b' ').skip(1);
            let time: Option<i64> = parts
                .next()
                .and_then(|time| time.to_str().ok()?.parse().ok());
            let id = line.get(41..81).and_then(|id| ObjectId::from_hex(id).ok());
            let is_reached = id.is_some_and(|id| reached.contains(&id));
            let age = now.saturating_sub(time.unwrap_or(now));
            let least = if is_reached {
                all
            } else {
                [all, lost].into_iter().flatten().min()
            };
            least.is_none_or(|least| age < least)
        };
        let kept: Vec<u8> = text
            .lines_with_terminator()
            .filter(stays)
            .flatten()
            .copied()
            .collect();
        if kept.len() != text.len() && !words.has("dry-run") {
            crate::moves::write_whole(&path, &kept)?;
        }
    }
    Ok(())
}

/// `git verify-pack`
pub fn verify_pack(words: &[String]) -> Result {
    let known = Known {
        usage: "git verify-pack [-v | --verbose] [-s | --stat-only] [--] <pack>.idx...

    -v, --[no-]verbose    verbose
    -s, --[no-]stat-only  show statistics only
",
        options: "v/verbose s/stat-only /object-format=",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    if words.operands.is_empty() {
        return Err(known.wrong(""));
    }
    let mut is_wrong = false;
    for word in &words.operands {
        let base = word
            .strip_suffix(".idx")
            .or(word.strip_suffix(".pack"))
            .unwrap_or(word);
        let shown = format!("{base}.pack");
        let checked = check_pack(
            Path::new(&shown),
            words.has("verbose"),
            words.has("stat-only"),
        );
        match checked {
            Ok(()) if words.has("verbose") => println!("{shown}: ok"),
            Ok(()) => {}
            Err(err) => {
                err.report();
                if words.has("verbose") {
                    println!("{shown}: bad");
                }
                is_wrong = true;
            }
        }
    }
    if is_wrong {
        Err(Stop::Status(1))
    } else {
        Ok(())
    }
}

fn check_pack(path: &Path, shows_all: bool, shows_sums: bool) -> Result {
    use gix_pack::data::entry::Header;
    let missing = || format!("could not open '{}' for reading", path.display());
    path.metadata().about(missing())?;
    let bundle = gix_pack::Bundle::at(path, gix::hash::Kind::Sha1)?;
    let check = gix_pack::index::verify::integrity::Options {
        verify_mode: gix_pack::index::verify::Mode::HashCrc32,
        traversal: gix_pack::index::traverse::Algorithm::DeltaTreeLookup,
        thread_limit: None,
        make_pack_lookup_cache: || gix_pack::cache::Never,
    };
    let stop = std::sync::atomic::AtomicBool::new(false);
    bundle.verify_integrity(&mut gix::progress::Discard, &stop, check)?;
    if !shows_all && !shows_sums {
        return Ok(());
    }
    let mut entries: Vec<(u64, ObjectId)> = bundle
        .index
        .iter()
        .map(|entry| (entry.pack_offset, entry.oid))
        .collect();
    entries.sort();
    let end = path.metadata()?.len() - 20;
    let at: HashMap<u64, usize> = entries
        .iter()
        .enumerate()
        .map(|(at, entry)| (entry.0, at))
        .collect();
    let by_id: HashMap<ObjectId, u64> = entries.iter().map(|(start, id)| (*id, *start)).collect();
    /// What an object is made from, and how many steps that takes.
    #[derive(Clone, Copy)]
    struct Facts {
        kind: Kind,
        depth: usize,
        base: Option<u64>,
        size: u64,
    }
    let mut known: HashMap<u64, Facts> = HashMap::new();
    for (start, _) in &entries {
        let mut chain = vec![*start];
        while let Some(start) = chain.last().copied() {
            let entry = bundle.pack.entry(start)?;
            let whole = |kind| Facts {
                kind,
                depth: 0,
                base: None,
                size: entry.decompressed_size,
            };
            let base = match entry.header {
                Header::Commit => Err(Kind::Commit),
                Header::Tree => Err(Kind::Tree),
                Header::Blob => Err(Kind::Blob),
                Header::Tag => Err(Kind::Tag),
                Header::OfsDelta { base_distance } => Ok(start.saturating_sub(base_distance)),
                Header::RefDelta { base_id } => match by_id.get(&base_id) {
                    Some(start) => Ok(*start),
                    None => return fatal(format!("base {base_id} is missing")),
                },
            };
            let facts = match base {
                Err(kind) => whole(kind),
                Ok(base) => match known.get(&base) {
                    Some(below) => Facts {
                        depth: below.depth + 1,
                        base: Some(base),
                        ..whole(below.kind)
                    },
                    None => {
                        chain.push(base);
                        continue;
                    }
                },
            };
            known.insert(start, facts);
            chain.pop();
        }
    }
    let mut lengths: BTreeMap<usize, usize> = BTreeMap::new();
    let mut out = io::BufWriter::new(io::stdout().lock());
    for (number, (start, id)) in entries.iter().enumerate() {
        let facts = known[start];
        *lengths.entry(facts.depth).or_default() += 1;
        if shows_sums {
            continue;
        }
        let next = entries.get(number + 1).map_or(end, |entry| entry.0);
        let (size, room) = (facts.size, next - start);
        write!(
            out,
            "{id} {:<6} {size} {room} {start}",
            facts.kind.to_string()
        )?;
        if let Some(base) = facts.base {
            write!(out, " {} {}", facts.depth, entries[at[&base]].1)?;
        }
        writeln!(out)?;
    }
    for (length, count) in lengths {
        let s = if count == 1 { "" } else { "s" };
        match length {
            0 => writeln!(out, "non delta: {count} object{s}")?,
            length => writeln!(out, "chain length = {length}: {count} object{s}")?,
        }
    }
    Ok(out.flush()?)
}

/// Reads an object without trusting it, and compares it with its name.
fn read_checked(
    git: &Git,
    id: ObjectId,
    path: Option<&Path>,
) -> std::result::Result<(Kind, Vec<u8>), String> {
    let (kind, data) = match path {
        Some(path) => {
            let shown = path
                .strip_prefix(git.repo.workdir().unwrap_or(path))
                .unwrap_or(path);
            let broken = |what: &str| {
                format!(
                    "{id}: object corrupt or missing: {} ({what})",
                    shown.display()
                )
            };
            let packed = fs::read(path).map_err(|err| broken(&err.to_string()))?;
            let mut data = Vec::new();
            flate2::read::ZlibDecoder::new(&packed[..])
                .read_to_end(&mut data)
                .map_err(|_| broken("cannot be unpacked"))?;
            let (head, rest) = data
                .split_once_str("\0")
                .ok_or_else(|| broken("no header"))?;
            let head = head.to_str_lossy().into_owned();
            let (kind, size) = head.split_once(' ').ok_or_else(|| broken("bad header"))?;
            let kind = Kind::from_bytes(kind.as_bytes()).map_err(|_| broken("bad type"))?;
            if size.parse() != Ok(rest.len()) {
                return Err(broken("bad size"));
            }
            (kind, rest.to_vec())
        }
        None => match git.repo.find_object(id) {
            Ok(object) => (object.kind, object.detach().data),
            Err(err) => return Err(format!("{id}: object corrupt or missing: {err}")),
        },
    };
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(format!("{kind} {}\0", data.len()).as_bytes());
    hasher.update(&data);
    match hasher.try_finalize() {
        Ok(found) if found == id => Ok((kind, data)),
        _ => Err(format!("{id}: hash mismatch")),
    }
}

/// `git fsck`
pub fn fsck(words: &[String]) -> Result {
    let known = Known {
        usage: "git fsck [--tags] [--root] [--unreachable] [--cache] [--no-reflogs]
                [--[no-]full] [--strict] [--verbose] [--lost-found]
                [--[no-]dangling] [--[no-]progress] [--connectivity-only]
                [--[no-]name-objects] [<object>...]

    -v, --[no-]verbose    be verbose
    --[no-]unreachable    show unreachable objects
    --[no-]dangling       show dangling objects
    --[no-]tags           report tags
    --[no-]root           report root nodes
    --[no-]cache          make index objects head nodes
    --[no-]reflogs        make reflogs head nodes (default)
    --[no-]full           also consider packs and alternate objects
    --[no-]connectivity-only
                          check only connectivity
    --[no-]strict         enable more strict checking
    --[no-]lost-found     write dangling objects in .git/lost-found
    --[no-]progress       show progress
    --[no-]name-objects   show verbose names for reachable objects
",
        options: "v/verbose /unreachable /dangling /tags /root /cache /reflogs /full \
                  /connectivity-only /strict /lost-found /progress /name-objects",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let has = |name: &str| words.has(name);
    let is_watched = match words.state("progress") {
        Some(is_on) => is_on,
        None => io::IsTerminal::is_terminal(&io::stderr()),
    };
    let meter = Meter::new(is_watched);
    let mut status = 0u8;
    let loose: HashMap<ObjectId, PathBuf> = loose_objects(&place(&git))?.into_iter().collect();
    let objects = all_objects(&git)?;
    let part = meter.part("Checking objects", objects.len());
    let mut links_of: HashMap<ObjectId, (Kind, Vec<(ObjectId, Kind)>)> = HashMap::new();
    for id in &objects {
        part.add(1);
        // Only the links count for `--connectivity-only`.
        if has("connectivity-only")
            && git
                .repo
                .find_header(*id)
                .is_ok_and(|header| header.kind() == Kind::Blob)
        {
            links_of.insert(*id, (Kind::Blob, Vec::new()));
            continue;
        }
        let read = read_checked(&git, *id, loose.get(id).map(PathBuf::as_path));
        let (kind, data) = match read {
            Ok(object) => object,
            Err(why) => {
                eprintln!("error: {why}");
                status |= 1;
                continue;
            }
        };
        match links(kind, &data) {
            Ok(links) => {
                if has("root")
                    && kind == Kind::Commit
                    && !links.iter().any(|link| link.1 == Kind::Commit)
                {
                    println!("root {id}");
                }
                if has("tags") && kind == Kind::Tag {
                    let name = data.lines().find_map(|line| line.strip_prefix(b"tag "));
                    let name = name.unwrap_or_default().as_bstr().to_string();
                    println!("tagged {} {} ({name}) in {id}", links[0].1, links[0].0);
                }
                links_of.insert(*id, (kind, links));
            }
            Err(_) => {
                eprintln!("error in {kind} {id}: cannot be parsed");
                status |= 1;
            }
        }
    }
    part.end();
    let mut starts = Vec::new();
    if words.operands.is_empty() {
        if git.head()?.id().is_none() {
            let name = match git.head()? {
                crate::repository::Head::Branch(name, _) => name,
                crate::repository::Head::Detached(_) => "HEAD".into(),
            };
            eprintln!("notice: HEAD points to an unborn branch ({name})");
        }
        let with_logs = words.state("reflogs") != Some(false);
        for (name, id) in Starts::read(&git, with_logs)?.found {
            let is_there = links_of.contains_key(&id) || git.repo.has_object(id);
            if !is_there && (name.starts_with("refs/") || name == "HEAD") {
                eprintln!("error: {name}: invalid sha1 pointer {id}");
                status |= 2 | 8;
            } else if !is_there && name.starts_with("log ") {
                let shown = name.rsplit_once("logs/").map_or(&*name, |parts| parts.1);
                eprintln!("error: {shown}: invalid reflog entry {id}");
                status |= 2;
            }
            if is_there {
                starts.push(id);
            }
        }
        if starts.is_empty() {
            eprintln!("notice: No default references");
        }
    }
    for word in &words.operands {
        starts.push(git.object(word)?);
    }
    // Follows all links, and reports those that lead nowhere.
    let shallow = shallow_commits(&git)?;
    let mut seen: HashSet<ObjectId> = starts.iter().copied().collect();
    let mut left = starts;
    let mut missing: BTreeMap<ObjectId, Kind> = BTreeMap::new();
    while let Some(id) = left.pop() {
        let own;
        let links = match links_of.get(&id) {
            Some((_, links)) => links,
            None => {
                // It can be one that another repository lends.
                let Ok(object) = git.repo.find_object(id) else {
                    continue;
                };
                own = links(object.kind, &object.data)?;
                &own
            }
        };
        for (next, kind) in links {
            if shallow.contains(&id) && *kind == Kind::Commit || !seen.insert(*next) {
                continue;
            }
            if !links_of.contains_key(next) && !git.repo.has_object(*next) {
                let from = links_of.get(&id).map_or(Kind::Blob, |object| object.0);
                println!("broken link from {:>7} {id}", from.to_string());
                println!("              to {:>7} {next}", kind.to_string());
                missing.insert(*next, *kind);
                continue;
            }
            left.push(*next);
        }
    }
    for (id, kind) in &missing {
        println!("missing {kind} {id}");
        status |= 2;
    }
    let lost: Vec<&ObjectId> = objects
        .iter()
        .filter(|id| !seen.contains(*id) && links_of.contains_key(*id))
        .collect();
    let mut used: HashSet<ObjectId> = HashSet::new();
    for id in &lost {
        used.extend(links_of[*id].1.iter().map(|link| link.0));
    }
    let is_quiet = words.state("dangling") == Some(false);
    for id in lost {
        let kind = links_of[id].0;
        if has("unreachable") {
            println!("unreachable {kind} {id}");
            continue;
        }
        if used.contains(id) {
            continue;
        }
        if !is_quiet {
            println!("dangling {kind} {id}");
        }
        if has("lost-found") {
            let sort = if kind == Kind::Commit {
                "commit"
            } else {
                "other"
            };
            let dir = git.repo.git_dir().join("lost-found").join(sort);
            fs::create_dir_all(&dir)?;
            let content = match kind {
                Kind::Blob => git.repo.find_object(*id)?.detach().data,
                _ => format!("{id}\n").into_bytes(),
            };
            fs::write(dir.join(id.to_string()), content)?;
        }
    }
    match status {
        0 => Ok(()),
        status => Err(Stop::Status(status.into())),
    }
}
