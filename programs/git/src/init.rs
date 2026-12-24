//! `git init` and `git clone`.

use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
};

use gix::ObjectId;

use crate::{
    fetch::{Depth, get_objects, short},
    index::Index,
    remotes::{Spec, find, head_of},
    repository::Git,
    settings::Settings,
    stop::{About, Result, Stop, fatal},
    wire::{Far, Place, Service, Wire, is_watched, own_command, shown},
    words::{Known, Style, Words},
};

const EXCLUDE: &str = "# git ls-files --others --exclude-from=.git/info/exclude
# Lines that start with '#' are comments.
# For a project mostly in C, the following would be a good set of
# exclude patterns (uncomment them if you want to use them):
# *.[oa]
# *~
";

/// What a new repository gets.
#[derive(Default)]
struct Plan {
    is_bare: bool,
    branch: Option<String>,
    /// Nothing for the usual files, an empty path for none.
    template: Option<String>,
    separate: Option<PathBuf>,
}

fn copy_all(from: &Path, to: &Path) -> Result {
    let what = || format!("cannot copy '{}' to '{}'", from.display(), to.display());
    for entry in fs::read_dir(from).about(what())? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        // Names with a dot belong to the template itself.
        if entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir_all(&target)?;
            copy_all(&entry.path(), &target)?;
        } else if target.symlink_metadata().is_err() {
            match kind.is_symlink() {
                true => symlink(fs::read_link(entry.path())?, &target)?,
                false => drop(fs::copy(entry.path(), &target).about(what())?),
            }
        }
    }
    Ok(())
}

/// Makes a repository in a directory, or adds what is missing in one. Says whether it was there.
fn make(place: &Path, plan: &Plan) -> Result<(PathBuf, bool)> {
    let settings = Settings::here();
    fs::create_dir_all(place).about(format!("cannot mkdir {}", place.display()))?;
    let link = place.join(".git");
    let own = match (&plan.separate, plan.is_bare) {
        (Some(own), _) => own.clone(),
        (None, true) => place.to_owned(),
        (None, false) if link.is_file() => {
            let text = fs::read_to_string(&link)?;
            place.join(text.trim_start_matches("gitdir:").trim())
        }
        (None, false) => link.clone(),
    };
    let is_old = own.join("HEAD").exists();
    for name in ["objects/info", "objects/pack", "refs/heads", "refs/tags"] {
        fs::create_dir_all(own.join(name)).about(format!("cannot mkdir {}", own.display()))?;
    }
    let env = std::env::var("GIT_TEMPLATE_DIR").ok();
    let template = plan.template.clone().or(env);
    match template.or_else(|| settings.get("init.templateDir")) {
        Some(from) if from.is_empty() => {}
        Some(from) => {
            let home = std::env::var("HOME").unwrap_or_default();
            let from = match from.strip_prefix("~/") {
                Some(rest) => format!("{home}/{rest}"),
                None => from,
            };
            match Path::new(&from).is_dir() {
                true => copy_all(Path::new(&from), &own)?,
                false => eprintln!("warning: templates not found in {from}"),
            }
        }
        None => {
            for name in ["branches", "hooks", "info"] {
                fs::create_dir_all(own.join(name))?;
            }
            let about =
                "Unnamed repository; edit this file 'description' to name the repository.\n";
            for (name, text) in [("description", about), ("info/exclude", EXCLUDE)] {
                let path = own.join(name);
                if !path.exists() {
                    fs::write(path, text)?;
                }
            }
        }
    }
    if is_old {
        if let Some(branch) = &plan.branch {
            eprintln!("warning: re-init: ignored --initial-branch={branch}");
        }
    } else {
        let usual = || {
            settings
                .get("init.defaultBranch")
                .unwrap_or("master".into())
        };
        let branch = plan.branch.clone().unwrap_or_else(usual);
        if !crate::switch::is_branch_name(&branch) {
            return fatal(format!("invalid initial branch name: '{branch}'"));
        }
        fs::write(own.join("HEAD"), format!("ref: refs/heads/{branch}\n"))?;
    }
    let file = own.join("config");
    if !file.exists() {
        let mut text = format!(
            "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = {}\n",
            plan.is_bare
        );
        if !plan.is_bare {
            text += "\tlogallrefupdates = true\n";
        }
        fs::write(file, text)?;
    }
    if plan.separate.is_some() {
        fs::write(link, format!("gitdir: {}\n", own.canonicalize()?.display()))?;
    }
    Ok((own, is_old))
}

fn sha1_only(words: &Words) -> Result {
    match words.value("object-format") {
        None | Some("sha1") => {}
        Some(other) => return fatal(format!("unknown hash algorithm '{other}'")),
    }
    match words.value("ref-format") {
        None | Some("files") => Ok(()),
        Some(other) => fatal(format!("unknown ref storage format '{other}'")),
    }
}

/// `git init`
pub fn init(words: &[String]) -> Result {
    let known = Known {
        usage: "git init [-q | --quiet] [--bare] [--template=<template-directory>]
         [--separate-git-dir <git-dir>] [--object-format=<format>]
         [--ref-format=<format>]
         [-b <branch-name> | --initial-branch=<branch-name>]
         [--shared[=<permissions>]] [<directory>]",
        options: "/template= /bare /shared? q/quiet /separate-git-dir= b/initial-branch= \
                  /object-format= /ref-format=",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    if words.operands.len() > 1 {
        return Err(known.wrong(""));
    }
    sha1_only(&words)?;
    let is_bare = words.has("bare") || std::env::var("GIT_CONFIG_BARE").is_ok();
    let env = std::env::var_os("GIT_DIR").map(PathBuf::from);
    let place = match (words.operands.first(), &env) {
        (Some(place), _) => PathBuf::from(place),
        (None, Some(own)) if is_bare => own.clone(),
        _ => PathBuf::from("."),
    };
    let plan = Plan {
        is_bare,
        branch: words.value("initial-branch").map(str::to_owned),
        template: words.value("template").map(str::to_owned),
        separate: words
            .value("separate-git-dir")
            .map(PathBuf::from)
            .or(env.filter(|_| !is_bare)),
    };
    let (own, is_old) = make(&place, &plan)?;
    if !words.has("quiet") {
        let start = if is_old {
            "Reinitialized existing"
        } else {
            "Initialized empty"
        };
        println!(
            "{start} Git repository in {}/",
            own.canonicalize()?.display()
        );
    }
    Ok(())
}

/// The directory for a clone, from the address.
fn usual_place(address: &str, is_bare: bool) -> Option<String> {
    let rest = address.split_once("://").map_or(address, |parts| parts.1);
    let is_web = rest.len() != address.len();
    let rest = rest.trim_end_matches(['/', ' ']);
    let rest = rest
        .strip_suffix("/.git")
        .unwrap_or(rest)
        .trim_end_matches('/');
    let rest = match is_web && !rest.contains('/') {
        // Only the name of a computer is left.
        true => rest.rsplit('@').next()?.split(':').next()?,
        false => rest,
    };
    let last = rest.rsplit(['/', ':']).next()?;
    let last = last.strip_suffix(".git").unwrap_or(last);
    let last = last.strip_suffix(".bundle").unwrap_or(last);
    let last = last.trim();
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    Some(if is_bare {
        format!("{last}.git")
    } else {
        last.to_owned()
    })
}

/// Takes all objects of a repository on this computer, with links where that is possible.
fn link_objects(from: &Path, to: &Path, links: bool) -> Result {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from).about(format!("failed to open '{}'", from.display()))? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            link_objects(&entry.path(), &target, links)?;
        } else if !target.exists() {
            let is_temporary = entry.file_name().as_encoded_bytes().starts_with(b"tmp_");
            if is_temporary || entry.file_name() == "commit-graph" {
                continue;
            }
            if !links || fs::hard_link(entry.path(), &target).is_err() {
                fs::copy(entry.path(), &target)
                    .about(format!("failed to copy file to '{}'", target.display()))?;
            }
        }
    }
    Ok(())
}

/// The directory with the data of a repository on this computer.
pub fn find_here(path: &str, is_strict: bool) -> Option<PathBuf> {
    let is_one = |place: &Path| {
        place.join("HEAD").symlink_metadata().is_ok() && place.join("objects").is_dir()
    };
    let ends: &[&str] = if is_strict {
        &[""]
    } else {
        &["/.git", "", ".git/.git", ".git"]
    };
    for end in ends {
        let place = PathBuf::from(format!("{}{end}", path.trim_end_matches('/')));
        if is_one(&place) {
            return Some(place);
        }
        if place.is_file()
            && let Ok(text) = fs::read_to_string(&place)
            && let Some(link) = text.strip_prefix("gitdir:")
        {
            let place = place.parent()?.join(link.trim());
            if is_one(&place) {
                return Some(place);
            }
        }
    }
    None
}

const CLONE: Known = Known {
    usage: "git clone [<options>] [--] <repo> [<dir>]
",
    options: "v/verbose q/quiet /progress /reject-shallow n/!no-checkout /checkout /bare /mirror \
              l/local /hardlinks s/shared /recurse-submodules? /recursive? j/jobs= /template= \
              /reference= /reference-if-able= /dissociate o/origin= b/branch= /revision= \
              u/upload-pack= /depth= /shallow-since= /shallow-exclude= /single-branch /tags \
              /shallow-submodules /separate-git-dir= /object-format= /ref-format= c/config= \
              /server-option= 4/ipv4 6/ipv6 /filter= /also-filter-submodules \
              /remote-submodules /sparse /bundle-uri=",
    style: Style::Usual,
};

/// Removes what was begun, unless the clone gets ready.
struct Unfinished {
    paths: Vec<PathBuf>,
    /// A directory that was there and empty before stays.
    emptied: Vec<PathBuf>,
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_dir_all(path);
        }
        for path in &self.emptied {
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                let _ = match entry.path().is_dir() {
                    true => fs::remove_dir_all(entry.path()),
                    false => fs::remove_file(entry.path()),
                };
            }
        }
    }
}

/// `git clone`
pub fn clone(words: &[String]) -> Result {
    let words = CLONE.read(words)?;
    let (address, dir) = match &words.operands[..] {
        [address] => (address, None),
        [address, dir] => (address, Some(dir.clone())),
        [] => {
            eprintln!("fatal: You must specify a repository to clone.\n");
            return Err(CLONE.wrong(""));
        }
        _ => {
            eprintln!("fatal: Too many arguments.\n");
            return Err(CLONE.wrong(""));
        }
    };
    sha1_only(&words)?;
    let is_mirror = words.has("mirror");
    let is_bare = words.has("bare") || is_mirror;
    let is_quiet = words.has("quiet");
    if is_bare && words.has("separate-git-dir") {
        return fatal("options '--bare' and '--separate-git-dir' cannot be used together");
    }
    let settings = Settings::here();
    let changed = settings.address(address, false);
    let here = match Place::of(&changed) {
        Place::Here(path) if crate::bundle::is_bundle(path.as_ref()) => None,
        Place::Here(path) => match find_here(&path, false) {
            Some(found) => Some((path, found)),
            None => return fatal(format!("repository '{address}' does not exist")),
        },
        _ => None,
    };
    let is_file = changed.starts_with("file://");
    // An own path keeps its meaning wherever the clone is.
    let source = match &here {
        Some((path, _)) if !is_file => match path.starts_with('/') {
            true => path.clone(),
            // As Git does it, with `..` and `.` as they are.
            false => format!("{}/{path}", std::env::current_dir()?.display()),
        },
        _ if crate::bundle::is_bundle(address.as_ref()) => {
            std::path::absolute(address)?.display().to_string()
        }
        _ => address.clone(),
    };
    let Some(dir) = dir.or_else(|| usual_place(address, is_bare)) else {
        return fatal("could not guess the name of the directory; please give one");
    };
    let place = PathBuf::from(dir.trim_end_matches('/'));
    let is_there = place.symlink_metadata().is_ok();
    if is_there && fs::read_dir(&place).map_or(true, |mut entries| entries.next().is_some()) {
        return fatal(format!(
            "destination path '{}' already exists and is not an empty directory.",
            place.display()
        ));
    }
    let depth = Depth::read(&words)?;
    let is_local = here.is_some() && !is_file && words.state("local") != Some(false);
    if !is_quiet {
        match is_bare {
            true => eprintln!("Cloning into bare repository '{}'...", place.display()),
            false => eprintln!("Cloning into '{}'...", place.display()),
        }
        if here.is_some() {
            crate::wire::check_protocol("file", &settings)?;
        }
    }
    if is_local {
        let options = [
            ("depth", "--depth"),
            ("shallow-since", "--shallow-since"),
            ("shallow-exclude", "--shallow-exclude"),
            ("filter", "--filter"),
        ];
        for (name, option) in options {
            if words.value(name).is_some() {
                eprintln!("warning: {option} is ignored in local clones; use file:// instead.");
            }
        }
    } else if let Some(filter) = words.value("filter") {
        eprintln!("warning: filtering with '{filter}' is not supported, ignoring");
    }
    let mut unfinished = Unfinished {
        paths: Vec::new(),
        emptied: Vec::new(),
    };
    match is_there {
        true => unfinished.emptied.push(place.clone()),
        false => unfinished.paths.push(place.clone()),
    }
    let separate = words.value("separate-git-dir").map(PathBuf::from);
    unfinished.paths.extend(separate.clone());
    let plan = Plan {
        is_bare,
        branch: None,
        template: words.value("template").map(str::to_owned),
        separate,
    };
    make(&place, &plan)?;
    let git = Git::at(&place)?;
    for setting in words.values("config") {
        let (name, value) = setting.split_once('=').unwrap_or((setting, "true"));
        git.add_config(name, value)?;
    }
    let git = git.again()?;
    let remote = match words.value("origin") {
        Some(name) => name.to_owned(),
        None => settings
            .get("clone.defaultRemoteName")
            .unwrap_or("origin".into()),
    };
    if !crate::switch::is_branch_name(&remote) {
        return fatal(format!("'{remote}' is not a valid remote name"));
    }
    let all = Settings::of(&git);
    let mut wire = Wire::open(&changed, Service::Upload, &all, words.value("upload-pack"))?;
    let refs = wire.list(&[])?;
    let head = refs.iter().find(|one| one.name == "HEAD");
    let (depth, is_shallow) = match is_local {
        true => (Depth::default(), false),
        false => (depth.clone(), !depth.is_usual()),
    };
    // What to begin with.
    let asked = words.value("branch");
    let start: Option<Far> = match asked {
        Some(name) => {
            let found = [format!("refs/heads/{name}"), format!("refs/tags/{name}")];
            let found = found
                .iter()
                .find_map(|name| refs.iter().find(|one| one.name == *name));
            match found {
                Some(found) => Some(found.clone()),
                None => {
                    return fatal(format!(
                        "Remote branch {name} not found in upstream {remote}"
                    ));
                }
            }
        }
        None => match head_of(&refs) {
            Some(branch) => find(&refs, &format!("refs/heads/{branch}")).cloned(),
            None => head.filter(|head| !head.id.is_null()).cloned(),
        },
    };
    let is_single = words
        .state("single-branch")
        .unwrap_or(is_shallow || !depth.is_usual());
    let kept = match (is_mirror, is_bare) {
        (true, _) => "refs/*".to_owned(),
        (_, true) => "refs/heads/*".into(),
        _ => format!("refs/remotes/{remote}/*"),
    };
    let from = if is_mirror { "refs/*" } else { "refs/heads/*" };
    let mut spec = Spec::read(&format!("+{from}:{kept}"))?;
    let only = start
        .as_ref()
        .filter(|_| is_single && !is_mirror)
        .map(|start| start.name.clone());
    if let Some(name) = &only {
        spec = match name.strip_prefix("refs/heads/") {
            Some(branch) => Spec::read(&format!("+{name}:{}", kept.replacen('*', branch, 1)))?,
            None => Spec::read(&format!("+{name}:{name}"))?,
        };
    }
    let has_tags = words.state("tags") != Some(false);
    let mut taken: Vec<(String, Far)> = Vec::new();
    for far in refs
        .iter()
        .filter(|far| !far.id.is_null() && far.name != "HEAD")
    {
        match spec.target(&far.name) {
            Some(to) => taken.push((to, far.clone())),
            None if has_tags && far.name.starts_with("refs/tags/") && only.is_none() => {
                taken.push((far.name.clone(), far.clone()));
            }
            None => {}
        }
    }
    let mut wanted: Vec<ObjectId> = taken.iter().map(|one| one.1.id).collect();
    wanted.extend(start.as_ref().map(|start| start.id));
    wanted.sort();
    wanted.dedup();
    let objects = git.repo.common_dir().join("objects");
    let alternates = objects.join("info/alternates");
    let mut others: Vec<PathBuf> = Vec::new();
    for name in ["reference", "reference-if-able"] {
        for path in words.values(name) {
            match find_here(path, false) {
                Some(found) => others.push(std::path::absolute(found.join("objects"))?),
                None if name == "reference" => {
                    return fatal(format!(
                        "reference repository '{path}' is not a local repository."
                    ));
                }
                None => {}
            }
        }
    }
    let is_quiet_line = is_quiet || !is_watched() && words.state("progress") != Some(true);
    if let Some((_, found)) = here.as_ref().filter(|_| is_local) {
        let common = fs::read_to_string(found.join("commondir")).unwrap_or(".".into());
        let from = found.join(common.trim()).join("objects");
        if words.has("shared") {
            others.push(from.canonicalize()?);
        } else {
            let device = |path: &Path| path.metadata().map(|facts| facts.dev()).ok();
            let links =
                words.state("hardlinks") != Some(false) && device(&from) == device(&objects);
            link_objects(&from, &objects, links)?;
            let ends = found.join(common.trim()).join("shallow");
            if ends.exists() {
                fs::copy(ends, git.repo.common_dir().join("shallow"))?;
            }
        }
    }
    if !others.is_empty() {
        let text: String = others
            .iter()
            .map(|path| format!("{}\n", path.display()))
            .collect();
        fs::write(&alternates, text)?;
    }
    let git = git.again()?;
    if !is_local && !wanted.is_empty() {
        get_objects(
            &git,
            &mut wire,
            &wanted,
            &[],
            &depth,
            is_quiet_line,
            has_tags,
        )?;
    }
    wire.close();
    if only.is_some() && has_tags {
        // Tags of what came belong to it.
        for far in refs.iter().filter(|far| far.name.starts_with("refs/tags/")) {
            if git.repo.has_object(far.id) && !taken.iter().any(|one| one.0 == far.name) {
                taken.push((far.name.clone(), far.clone()));
            }
        }
    }
    // The settings of the remote, in the order that Git has.
    let key = |name: &str| format!("remote.{remote}.{name}");
    git.set_config(&key("url"), &source)?;
    if !is_bare || is_mirror {
        let sign = if spec.is_forced { "+" } else { "" };
        let to = spec.to.clone().unwrap_or_default();
        git.add_config(&key("fetch"), &format!("{sign}{}:{to}", spec.from))?;
    }
    if is_mirror {
        git.set_config(&key("mirror"), "true")?;
    }
    if !has_tags {
        git.set_config(&key("tagOpt"), "--no-tags")?;
    }
    write_references(&git, &mut taken)?;
    let message = format!("clone: from {}", shown(&source, false));
    let far_head = match &head.and_then(|head| head.leads_to.clone()) {
        Some(name) => Some(name.clone()),
        None => head_of(&refs).map(|branch| format!("refs/heads/{branch}")),
    };
    if let Some(name) = far_head.as_ref().filter(|_| !is_bare) {
        let to = format!("refs/remotes/{remote}/{}", short(name));
        if taken.iter().any(|one| one.0 == to) {
            git.set_symbolic(&format!("refs/remotes/{remote}/HEAD"), &to)?;
        }
    }
    let follows = |branch: &str| -> Result {
        git.set_config(&format!("branch.{branch}.remote"), &remote)?;
        git.set_config(
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{branch}"),
        )
    };
    let mut detached = None;
    match &start {
        Some(start) if start.name.starts_with("refs/heads/") => {
            let branch = short(&start.name);
            git.set_symbolic("HEAD", &start.name)?;
            if !is_bare {
                git.move_to("HEAD", start.id, &message)?;
                follows(branch)?;
            }
        }
        Some(start) => {
            let id = git.peel(start.id)?;
            git.detach(id, &message)?;
            detached = Some(id);
        }
        None => {
            if let Some(name) = &far_head {
                git.set_symbolic("HEAD", name)?;
            }
            if let Some(branch) = git.again()?.branch()?.filter(|_| !is_bare) {
                follows(&branch)?;
            }
            if taken.is_empty() {
                eprintln!("warning: You appear to have cloned an empty repository.");
            }
        }
    }
    if is_local && !is_quiet {
        eprintln!("done.");
    }
    // From here on, the repository is good, whatever happens with the files.
    unfinished.paths.clear();
    unfinished.emptied.clear();
    if is_bare || words.has("no-checkout") || words.state("checkout") == Some(false) {
        return Ok(());
    }
    let git = git.again()?;
    let Some(id) = git.head()?.id() else {
        if !taken.is_empty() {
            eprintln!("warning: remote HEAD refers to nonexistent ref, unable to checkout");
        }
        return Ok(());
    };
    if let (Some(id), false) = (detached, is_quiet) {
        let word = id.to_string();
        crate::switch::advise_detached(&git, &word);
    }
    let mut index = Index::read(&git)?;
    git.go_to_tree(&mut index, None, Some(git.tree_of(id)?))?;
    index.write(&git)?;
    git.hook(
        "post-checkout",
        &[&"0".repeat(40), &id.to_string(), "1"],
        None,
    )?;
    if words.has("recurse-submodules") || words.has("recursive") {
        let chosen: Vec<&str> = words.values("recurse-submodules").collect();
        for one in if chosen.is_empty() { vec!["."] } else { chosen } {
            git.add_config("submodule.active", one)?;
        }
        let mut command = own_command();
        command.args(["submodule", "update", "--init", "--recursive"]);
        if is_quiet {
            command.arg("--quiet");
        }
        let status = command.current_dir(&place).status()?;
        if !status.success() {
            return Err(Stop::Status(1));
        }
    }
    Ok(())
}

/// Writes many references at once, all into one file.
fn write_references(git: &Git, taken: &mut Vec<(String, Far)>) -> Result {
    taken.sort_by(|one, other| one.0.cmp(&other.0));
    taken.dedup_by(|one, other| one.0 == other.0);
    if taken.is_empty() {
        return Ok(());
    }
    let mut text = "# pack-refs with: peeled fully-peeled sorted \n".to_owned();
    for (name, far) in taken {
        text += &format!("{} {name}\n", far.id);
        if let Some(id) = far.peeled {
            text += &format!("^{id}\n");
        }
    }
    crate::moves::write_whole(&git.repo.common_dir().join("packed-refs"), text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_come_from_addresses() {
        let of = |address: &str| usual_place(address, false).unwrap_or_default();
        assert_eq!(of("https://a.b/c/d.git"), "d");
        assert_eq!(of("https://a.b/c/d/"), "d");
        assert_eq!(of("git@a.b:d.git"), "d");
        assert_eq!(of("../x/.git"), "x");
        assert_eq!(of("https://u@a.b:80/"), "a.b");
        assert_eq!(usual_place("o", true).unwrap(), "o.git");
        assert_eq!(usual_place("..", false), None);
    }
}
