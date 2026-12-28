//! Other repositories that this one knows, and which of their references belong to which here.

use crate::{
    fetch::{self, Fetch},
    repository::{Git, Head},
    settings::Settings,
    stop::{Result, Stop, error, fatal},
    wire::{Far, Service, Wire},
    words::{Known, Style, Words},
};

/// Which references go where, as in `+refs/heads/*:refs/remotes/origin/*`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Spec {
    /// Whether what is there may be lost.
    pub is_forced: bool,
    /// Takes away what others have chosen.
    pub is_negative: bool,
    pub from: String,
    pub to: Option<String>,
}

impl Spec {
    pub fn read(text: &str) -> Result<Self> {
        let mut spec = Self::default();
        let mut rest = text;
        if let Some(after) = rest.strip_prefix('+') {
            (spec.is_forced, rest) = (true, after);
        } else if let Some(after) = rest.strip_prefix('^') {
            (spec.is_negative, rest) = (true, after);
        }
        let (from, to) = match rest.rsplit_once(':') {
            Some((from, to)) => (from, Some(to)),
            None => (rest, None),
        };
        let stars = |text: &str| text.matches('*').count();
        let is_fine =
            stars(from) < 2 && to.is_none_or(|to| to.is_empty() || stars(to) == stars(from));
        if !is_fine || rest.contains([' ', '\\', '^', '?', '[']) && !from.contains('^') {
            return fatal(format!("invalid refspec '{text}'"));
        }
        spec.from = if from == "@" {
            "HEAD".into()
        } else {
            from.to_owned()
        };
        spec.to = to.map(str::to_owned);
        Ok(spec)
    }

    pub fn is_pattern(&self) -> bool {
        self.from.contains('*')
    }

    /// Where a reference goes, if this is about it. The name is complete.
    pub fn target(&self, name: &str) -> Option<String> {
        exchange(&self.from, self.to.as_deref().unwrap_or_default(), name)
    }

    /// The other way: which reference comes here.
    pub fn source(&self, name: &str) -> Option<String> {
        exchange(self.to.as_deref()?, &self.from, name)
    }
}

/// Puts what `*` stands for in one pattern into another one.
fn exchange(pattern: &str, other: &str, name: &str) -> Option<String> {
    let Some((start, end)) = pattern.split_once('*') else {
        return (pattern == name).then(|| other.to_owned());
    };
    let middle = name.strip_prefix(start)?.strip_suffix(end)?;
    Some(other.replacen('*', middle, 1))
}

/// Finds a reference by a short name, as in `main` or `v1`.
pub fn find<'a>(refs: &'a [Far], name: &str) -> Option<&'a Far> {
    let starts = ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"];
    let found = starts.iter().find_map(|start| {
        let full = format!("{start}{name}");
        refs.iter().find(|one| one.name == full)
    });
    found.or_else(|| {
        let full = format!("refs/remotes/{name}/HEAD");
        refs.iter().find(|one| one.name == full)
    })
}

#[derive(Debug, Clone, Default)]
pub struct Remote {
    /// Its name, or its address if it has no name.
    pub name: String,
    pub is_named: bool,
    pub urls: Vec<String>,
    pub push_urls: Vec<String>,
    pub fetch: Vec<Spec>,
    pub push: Vec<Spec>,
}

impl Remote {
    pub fn url(&self) -> &str {
        self.urls.first().map_or(&self.name, String::as_str)
    }

    /// The addresses to push to.
    pub fn targets(&self) -> Vec<String> {
        let own = if self.push_urls.is_empty() {
            &self.urls
        } else {
            &self.push_urls
        };
        match &own[..] {
            [] => vec![self.name.clone()],
            own => own.to_vec(),
        }
    }

    /// Where a reference of the other side is kept here.
    pub fn kept_as(&self, name: &str) -> Option<String> {
        if self
            .fetch
            .iter()
            .any(|spec| spec.is_negative && spec.target(name).is_some())
        {
            return None;
        }
        let specs = self.fetch.iter().filter(|spec| !spec.is_negative);
        specs
            .filter_map(|spec| spec.target(name))
            .find(|to| !to.is_empty())
    }
}

impl Git {
    pub fn remote_names(&self) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for (name, _) in Settings::of(self).below("remote", "url") {
            if !found.contains(&name) {
                found.push(name);
            }
        }
        found.sort();
        found
    }

    /// What is known about a remote, or about an address.
    pub fn remote(&self, name: &str) -> Result<Remote> {
        let settings = Settings::of(self);
        let all = |key: &str| settings.all(&format!("remote.{name}.{key}"));
        let is_word = !name.is_empty() && !name.contains('/');
        let mut urls = if is_word { all("url") } else { Vec::new() };
        let is_named = !urls.is_empty();
        if !is_named {
            urls = vec![name.to_owned()];
        }
        let mut push_urls = if is_named { all("pushurl") } else { Vec::new() };
        for url in &mut push_urls {
            *url = settings.address(url, false);
        }
        if push_urls.is_empty() {
            let changed: Vec<String> = urls.iter().map(|url| settings.address(url, true)).collect();
            if changed != urls {
                push_urls = changed;
            }
        }
        for url in &mut urls {
            *url = settings.address(url, false);
        }
        let specs = |key: &str| -> Result<Vec<Spec>> {
            let found = if is_named { all(key) } else { Vec::new() };
            found.iter().map(|text| Spec::read(text)).collect()
        };
        Ok(Remote {
            name: name.to_owned(),
            is_named,
            urls,
            push_urls,
            fetch: specs("fetch")?,
            push: specs("push")?,
        })
    }

    /// The branch that is checked out, if there is one.
    pub fn branch(&self) -> Result<Option<String>> {
        Ok(match self.head()? {
            Head::Branch(name, _) => Some(name),
            Head::Detached(_) => None,
        })
    }

    /// The remote to use when none is named.
    pub fn usual_remote(&self) -> Result<String> {
        if let Some(branch) = self.branch()?
            && let Some(name) = self.setting(&format!("branch.{branch}.remote"))
        {
            return Ok(name);
        }
        let names = self.remote_names();
        Ok(match &names[..] {
            [one] => one.clone(),
            _ => "origin".into(),
        })
    }

    /// Reads the settings again, after they were changed.
    pub fn again(&self) -> Result<Self> {
        let place = self.repo.workdir().unwrap_or(self.repo.git_dir());
        Ok(Self {
            prefix: self.prefix.clone(),
            ..Self::at(place)?
        })
    }

    /// The repository in a directory.
    pub fn at(place: &std::path::Path) -> Result<Self> {
        let mut repo = gix::open(place)?;
        let looks = crate::repository::compare_exactly(&mut repo);
        Ok(Self {
            repo,
            looks,
            prefix: Default::default(),
            ignores: Default::default(),
            attributes: Default::default(),
            objects: Default::default(),
        })
    }
}

const KNOWN: Known = Known {
    usage: "git remote [-v | --verbose]
   or: git remote add [-t <branch>] [-m <master>] [-f] [--tags | --no-tags] [--mirror=<fetch|push>] <name> <url>
   or: git remote rename [--[no-]progress] <old> <new>
   or: git remote remove <name>
   or: git remote set-head <name> (-a | --auto | -d | --delete | <branch>)
   or: git remote [-v | --verbose] show [-n] <name>
   or: git remote prune [-n | --dry-run] <name>
   or: git remote [-v | --verbose] update [-p | --prune] [(<group> | <remote>)...]
   or: git remote set-branches [--add] <name> <branch>...
   or: git remote get-url [--push] [--all] <name>
   or: git remote set-url [--push] <name> <newurl> [<oldurl>]
   or: git remote set-url --add <name> <newurl>
   or: git remote set-url --delete <name> <url>

    -v, --[no-]verbose    be verbose; must be placed before a subcommand
",
    options: "v/verbose",
    style: Style::Usual,
};

const ADD: Known = Known {
    usage: "git remote add [<options>] <name> <url>

    -f, --[no-]fetch      fetch the remote branches
    --[no-]tags           import all tags and associated objects when fetching
                          or do not fetch any tag at all (--no-tags)
    -t, --[no-]track <branch>
                          branch(es) to track
    -m, --[no-]master <branch>
                          master branch
    --[no-]mirror[=(push|fetch)]
                          set up remote as a mirror to push to or fetch from
",
    options: "f/fetch /tags t/track= m/master= /mirror?",
    style: Style::Usual,
};

fn no_such(name: &str) -> Stop {
    Stop::Error(format!("No such remote: '{name}'"), 2)
}

fn no_such_named(name: &str) -> Stop {
    Stop::Error(format!("No such remote '{name}'"), 2)
}

fn is_name(name: &str) -> bool {
    crate::switch::is_branch_name(name)
}

/// `git remote`
pub fn run(words: &[String]) -> Result {
    let at = words
        .iter()
        .position(|word| !word.starts_with('-'))
        .unwrap_or(words.len());
    let is_verbose = KNOWN.read(&words[..at])?.has("verbose");
    let git = Git::open()?;
    let Some((action, rest)) = words[at..].split_first() else {
        return list(&git, is_verbose);
    };
    let known = |usage: &'static str, options: &'static str| Known {
        usage,
        options,
        style: Style::Usual,
    };
    match action.as_str() {
        "add" => add(&git, &ADD.read(rest)?),
        "rename" => {
            let known = known(
                "git remote rename [--[no-]progress] <old> <new>\n\n    --[no-]progress       force progress reporting\n",
                "/progress",
            );
            let words = known.read(rest)?;
            match &words.operands[..] {
                [old, new] => rename(&git, old, new),
                _ => Err(known.wrong("")),
            }
        }
        "remove" | "rm" => {
            let known = known("git remote remove <name>\n", "");
            match &known.read(rest)?.operands[..] {
                [name] => remove(&git, name),
                _ => Err(known.wrong("")),
            }
        }
        "set-head" => set_head(&git, rest),
        "show" => {
            let known = known(
                "git remote show [<options>] <name>\n\n    -n                    do not query remotes\n",
                "n/!n",
            );
            let words = known.read(rest)?;
            if words.operands.is_empty() {
                return list(&git, is_verbose);
            }
            for name in &words.operands {
                show(&git, name, !words.has("n"))?;
            }
            Ok(())
        }
        "prune" => {
            let known = known(
                "git remote prune [<options>] <name>\n\n    -n, --[no-]dry-run    dry run\n",
                "n/dry-run",
            );
            let words = known.read(rest)?;
            if words.operands.is_empty() {
                return Err(known.wrong(""));
            }
            for name in &words.operands {
                prune(&git, name, words.has("dry-run"))?;
            }
            Ok(())
        }
        "update" => {
            let known = known(
                "git remote update [<options>] [<group> | <remote>]...\n\n    -p, --[no-]prune      prune remotes after fetching\n",
                "p/prune",
            );
            let words = known.read(rest)?;
            let mut asked = Vec::new();
            if words.has("prune") {
                asked.push("--prune".to_owned());
            }
            if is_verbose {
                asked.push("--verbose".into());
            }
            if words.operands.is_empty() {
                asked.push("--all".into());
            } else {
                asked.push("--multiple".into());
                asked.extend(words.operands);
            }
            fetch::run(&asked)
        }
        "set-branches" => {
            let known = known(
                "git remote set-branches <name> <branch>...
   or: git remote set-branches --add <name> <branch>...

    --[no-]add            add branch
",
                "/add",
            );
            let words = known.read(rest)?;
            let [name, branches @ ..] = &words.operands[..] else {
                eprintln!("error: no remote specified");
                return Err(known.wrong(""));
            };
            if !git.remote(name)?.is_named {
                return Err(no_such_named(name));
            }
            let key = format!("remote.{name}.fetch");
            if !words.has("add") {
                git.unset_config(&key)?;
            }
            for branch in branches {
                git.add_config(
                    &key,
                    &format!("+refs/heads/{branch}:refs/remotes/{name}/{branch}"),
                )?;
            }
            Ok(())
        }
        "get-url" => {
            let known = known(
                "git remote get-url [--push] [--all] <name>

    --[no-]push           query push URLs rather than fetch URLs
    --[no-]all            return all URLs
",
                "/push /all",
            );
            let words = known.read(rest)?;
            let [name] = &words.operands[..] else {
                return Err(known.wrong(""));
            };
            let remote = git.remote(name)?;
            if !remote.is_named {
                return Err(no_such_named(name));
            }
            let urls = if words.has("push") {
                remote.targets()
            } else {
                remote.urls
            };
            let count = if words.has("all") { urls.len() } else { 1 };
            for url in urls.iter().take(count) {
                println!("{url}");
            }
            Ok(())
        }
        "set-url" => set_url(&git, rest),
        other => Err(KNOWN.wrong(&format!("unknown subcommand: `{other}'"))),
    }
}

fn list(git: &Git, is_verbose: bool) -> Result {
    for name in git.remote_names() {
        if !is_verbose {
            println!("{name}");
            continue;
        }
        let remote = git.remote(&name)?;
        println!("{name}\t{} (fetch)", remote.url());
        for url in remote.targets() {
            println!("{name}\t{url} (push)");
        }
    }
    Ok(())
}

fn add(git: &Git, words: &Words) -> Result {
    let [name, url] = &words.operands[..] else {
        return Err(ADD.wrong(""));
    };
    let mirror = words
        .options
        .iter()
        .rfind(|one| one.name == "mirror" && one.is_on);
    let mirror = mirror.map(|one| one.value.as_deref().unwrap_or("both"));
    if git.remote(name)?.is_named {
        return Err(Stop::Error(format!("remote {name} already exists."), 3));
    }
    if !is_name(name) {
        return fatal(format!("'{name}' is not a valid remote name"));
    }
    git.set_config(&format!("remote.{name}.url"), url)?;
    let key = format!("remote.{name}.fetch");
    if mirror.is_none_or(|kind| kind != "push") {
        let mut tracked: Vec<&str> = words.values("track").collect();
        if tracked.is_empty() {
            tracked.push("*");
        }
        for branch in tracked {
            let spec = match mirror {
                Some(_) if branch == "*" => "+refs/*:refs/*".to_owned(),
                Some(_) => format!("+refs/{branch}:refs/{branch}"),
                None => format!("+refs/heads/{branch}:refs/remotes/{name}/{branch}"),
            };
            git.add_config(&key, &spec)?;
        }
    }
    if mirror.is_some_and(|kind| kind != "fetch") {
        git.set_config(&format!("remote.{name}.mirror"), "true")?;
    }
    if let Some(all) = words.state("tags") {
        let word = if all { "--tags" } else { "--no-tags" };
        git.set_config(&format!("remote.{name}.tagOpt"), word)?;
    }
    if words.has("fetch") {
        eprintln!("Updating {name}");
        fetch::run(std::slice::from_ref(name))?;
    }
    if let Some(branch) = words.value("master") {
        git.set_symbolic(
            &format!("refs/remotes/{name}/HEAD"),
            &format!("refs/remotes/{name}/{branch}"),
        )?;
    }
    Ok(())
}

/// The branches here that follow a remote.
fn followers(git: &Git, name: &str) -> Vec<(String, String)> {
    let settings = Settings::of(git);
    let mut found: Vec<(String, String)> = Vec::new();
    for (branch, remote) in settings.below("branch", "remote") {
        if remote == name && !found.iter().any(|one| one.0 == branch) {
            let merge = settings
                .get(&format!("branch.{branch}.merge"))
                .unwrap_or_default();
            found.push((branch, merge));
        }
    }
    found.sort();
    found
}

fn rename(git: &Git, old: &str, new: &str) -> Result {
    if !git.remote(old)?.is_named {
        return Err(no_such(old));
    }
    if git.remote(new)?.is_named {
        return Err(Stop::Error(format!("remote {new} already exists."), 3));
    }
    if !is_name(new) {
        return fatal(format!("'{new}' is not a valid remote name"));
    }
    let followers = followers(git, old);
    git.rename_section(&format!("remote.{old}"), &format!("remote.{new}"))?;
    let key = format!("remote.{new}.fetch");
    let specs = git.own_values(&key)?;
    let (before, after) = (
        format!(":refs/remotes/{old}/"),
        format!(":refs/remotes/{new}/"),
    );
    if specs.iter().any(|spec| spec.contains(&before)) {
        git.unset_config(&key)?;
        for spec in specs {
            git.add_config(&key, &spec.replace(&before, &after))?;
        }
    }
    for (branch, _) in followers {
        git.set_config(&format!("branch.{branch}.remote"), new)?;
    }
    let start = format!("refs/remotes/{old}/");
    for (name, id) in git.references(&start)? {
        let to = name.replacen(&start, &format!("refs/remotes/{new}/"), 1);
        let leads_to = leads_to(git, &name);
        let logs = git.repo.common_dir().join("logs");
        let log = std::fs::read(logs.join(&name)).ok();
        git.remove_reference(&name)?;
        match leads_to {
            Some(target) => {
                let target = target.replacen(&start, &format!("refs/remotes/{new}/"), 1);
                git.set_symbolic(&to, &target)?;
            }
            None => {
                let message = format!("remote: renamed {name} to {to}");
                git.move_to(&to, id, &message)?;
                if let Some(mut log) = log {
                    // The line about the new name goes after the old ones.
                    let place = logs.join(&to);
                    let last = std::fs::read(&place).unwrap_or_default();
                    let zeros = "0".repeat(40);
                    let last = String::from_utf8_lossy(&last).replacen(&zeros, &id.to_string(), 1);
                    log.extend_from_slice(last.as_bytes());
                    std::fs::write(place, log)?;
                }
            }
        }
    }
    Ok(())
}

/// What a symbolic reference leads to.
pub fn leads_to(git: &Git, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(git.repo.common_dir().join(name)).ok()?;
    Some(text.strip_prefix("ref: ")?.trim_end().to_owned())
}

fn remove(git: &Git, name: &str) -> Result {
    if !git.remote(name)?.is_named {
        return Err(no_such(name));
    }
    for (branch, _) in followers(git, name) {
        for key in ["remote", "merge", "pushRemote"] {
            git.unset_config(&format!("branch.{branch}.{key}"))?;
        }
    }
    for (reference, _) in git.references(&format!("refs/remotes/{name}/"))? {
        git.remove_reference(&reference)?;
    }
    // Only the directories of what is gone can be left, and only empty ones go.
    let _ = std::fs::remove_dir(git.repo.common_dir().join("refs/remotes").join(name));
    git.remove_section("remote", name)
}

fn set_url(git: &Git, rest: &[String]) -> Result {
    let known = Known {
        usage: "git remote set-url [--push] <name> <newurl> [<oldurl>]
   or: git remote set-url --add <name> <newurl>
   or: git remote set-url --delete <name> <url>

    --[no-]push           manipulate push URLs
    --[no-]add            add URL
    --[no-]delete         delete URLs
",
        options: "/push /add /delete",
        style: Style::Usual,
    };
    let words = known.read(rest)?;
    let (name, new, old) = match &words.operands[..] {
        [name, new] => (name, new, None),
        [name, new, old] if !words.has("add") && !words.has("delete") => (name, new, Some(old)),
        _ => return Err(known.wrong("")),
    };
    if !git.remote(name)?.is_named {
        return Err(no_such_named(name));
    }
    let key = format!(
        "remote.{name}.{}",
        if words.has("push") { "pushurl" } else { "url" }
    );
    if words.has("add") {
        return git.add_config(&key, new);
    }
    let known = git.own_values(&key)?;
    let pattern = if words.has("delete") { Some(new) } else { old };
    let Some(pattern) = pattern else {
        return git.set_config(&key, new);
    };
    let expression = crate::repository::extended_pattern(pattern, false)?;
    let fits = |url: &String| expression.is_match(url.as_bytes());
    if !known.iter().any(&fits) {
        return fatal(format!("No such URL found: {pattern}"));
    }
    if words.has("delete") && !words.has("push") && known.iter().all(&fits) {
        return fatal("Will not delete all non-push URLs");
    }
    git.unset_config(&key)?;
    for url in &known {
        match fits(url) {
            false => git.add_config(&key, url)?,
            true if words.has("delete") => {}
            true => git.add_config(&key, new)?,
        }
    }
    Ok(())
}

fn set_head(git: &Git, rest: &[String]) -> Result {
    let known = Known {
        usage: "git remote set-head <name> (-a | --auto | -d | --delete | <branch>)

    -a, --[no-]auto       set refs/remotes/<name>/HEAD according to remote
    -d, --[no-]delete     delete refs/remotes/<name>/HEAD
",
        options: "a/auto d/delete",
        style: Style::Usual,
    };
    let words = known.read(rest)?;
    let (name, branch) = match &words.operands[..] {
        [name] => (name, None),
        [name, branch] if !words.has("auto") && !words.has("delete") => {
            (name, Some(branch.clone()))
        }
        _ => return Err(known.wrong("")),
    };
    let head = format!("refs/remotes/{name}/HEAD");
    if words.has("delete") {
        return git.remove_reference(&head);
    }
    let branch = match branch {
        Some(branch) => branch,
        None if words.has("auto") => {
            let refs = ask(git, &git.remote(name)?)?;
            match head_of(&refs) {
                Some(branch) => branch,
                None => return error("Cannot determine remote HEAD"),
            }
        }
        None => return Err(known.wrong("")),
    };
    let target = format!("refs/remotes/{name}/{branch}");
    if git.reference(&target).is_none() {
        return error(format!("Not a valid ref: {target}"));
    }
    git.set_symbolic(&head, &target)?;
    if words.has("auto") {
        println!("{name}/HEAD set to {branch}");
    }
    Ok(())
}

fn ask(git: &Git, remote: &Remote) -> Result<Vec<Far>> {
    let settings = Settings::of(git);
    let mut wire = Wire::open(remote.url(), Service::Upload, &settings, None)?;
    let refs = wire.list(&[])?;
    wire.close();
    Ok(refs)
}

/// The branch that is checked out on the other side.
pub fn head_of(refs: &[Far]) -> Option<String> {
    let head = refs.iter().find(|one| one.name == "HEAD")?;
    let name = match &head.leads_to {
        Some(name) => name.clone(),
        None => {
            // Old servers do not say it. Then the usual names come first.
            let same = |name: &str| refs.iter().any(|one| one.name == name && one.id == head.id);
            let usual = ["refs/heads/main", "refs/heads/master"];
            let usual = usual.into_iter().find(|name| same(name)).map(str::to_owned);
            usual.or_else(|| {
                let mut all = refs.iter();
                let found =
                    all.find(|one| one.id == head.id && one.name.starts_with("refs/heads/"));
                found.map(|one| one.name.clone())
            })?
        }
    };
    name.strip_prefix("refs/heads/").map(str::to_owned)
}

fn show(git: &Git, name: &str, asks: bool) -> Result {
    let remote = git.remote(name)?;
    let refs = if asks { ask(git, &remote)? } else { Vec::new() };
    println!("* remote {name}\n  Fetch URL: {}", remote.url());
    for url in remote.targets() {
        println!("  Push  URL: {url}");
    }
    let head = match (asks, head_of(&refs)) {
        (false, _) => "(not queried)".into(),
        (true, Some(branch)) => branch,
        (true, None) => "(unknown)".into(),
    };
    println!("  HEAD branch: {head}");
    // The branches there, with what happened to them.
    let mut branches: Vec<(String, &str)> = Vec::new();
    let far = refs
        .iter()
        .filter_map(|one| one.name.strip_prefix("refs/heads/"));
    for branch in far {
        let kept = remote.kept_as(&format!("refs/heads/{branch}"));
        let state = match kept {
            Some(kept) if git.reference(&kept).is_some() => "tracked",
            Some(_) => "new (next fetch will store in remotes/",
            None => "ignored",
        };
        branches.push((branch.to_owned(), state));
    }
    let start = format!("refs/remotes/{name}/");
    for (kept, _) in git.references(&start)? {
        let branch = kept[start.len()..].to_owned();
        if branch != "HEAD" && !branches.iter().any(|one| one.0 == branch) {
            branches.push((branch, "stale (use 'git remote prune' to remove)"));
        }
    }
    branches.sort();
    let s =
        |count: usize, one: &'static str, more: &'static str| if count == 1 { one } else { more };
    if !branches.is_empty() {
        let end = if asks { "" } else { " (status not queried)" };
        println!("  Remote branch{}:{end}", s(branches.len(), "", "es"));
        let width = branches.iter().map(|one| one.0.len()).max().unwrap_or(0);
        for (branch, state) in &branches {
            match (asks, state.starts_with("new")) {
                (false, _) => println!("    {branch}"),
                (true, true) => println!("    {branch:width$} {state}{name})"),
                (true, false) => println!("    {branch:width$} {state}"),
            }
        }
    }
    let followers: Vec<(String, String)> = followers(git, name)
        .into_iter()
        .filter(|one| !one.1.is_empty())
        .collect();
    if !followers.is_empty() {
        println!(
            "  Local branch{} configured for 'git pull':",
            s(followers.len(), "", "es")
        );
        let width = followers.iter().map(|one| one.0.len()).max().unwrap_or(0);
        for (branch, merge) in &followers {
            let merge = merge.strip_prefix("refs/heads/").unwrap_or(merge);
            let rebases = git.setting(&format!("branch.{branch}.rebase"));
            let what = match rebases.as_deref() {
                Some("false") | None => "merges with remote",
                _ => "rebases onto remote",
            };
            println!("    {branch:width$} {what} {merge}");
        }
    }
    // What a push would do.
    let mut pushes = Vec::new();
    if !asks {
        pushes.push((
            "(matching)".to_owned(),
            "(matching)".to_owned(),
            String::new(),
        ));
    } else if remote.push.is_empty() {
        for (local, id) in git.references("refs/heads/")? {
            let Some(there) = refs.iter().find(|one| one.name == local) else {
                continue;
            };
            let state = if there.id == id {
                "up to date"
            } else if !git.repo.has_object(there.id) || !git.is_ancestor(there.id, id)? {
                "local out of date"
            } else {
                "fast-forwardable"
            };
            let short = local.trim_start_matches("refs/heads/").to_owned();
            pushes.push((short.clone(), short, format!(" ({state})")));
        }
    }
    if !pushes.is_empty() {
        let end = if asks { "" } else { " (status not queried)" };
        println!(
            "  Local ref{} configured for 'git push'{end}:",
            s(pushes.len(), "", "s")
        );
        let width = pushes.iter().map(|one| one.0.len()).max().unwrap_or(0);
        let far = pushes.iter().map(|one| one.1.len()).max().unwrap_or(0);
        for (from, to, state) in &pushes {
            match state.is_empty() {
                true => println!("    {from:width$} pushes to {to}"),
                false => println!("    {from:width$} pushes to {to:far$}{state}"),
            }
        }
    }
    Ok(())
}

fn prune(git: &Git, name: &str, is_dry: bool) -> Result {
    let remote = git.remote(name)?;
    let refs = ask(git, &remote)?;
    let gone = Fetch::gone(git, &remote.fetch, &refs)?;
    if gone.is_empty() {
        return Ok(());
    }
    println!("Pruning {name}\nURL: {}", remote.url());
    for reference in gone {
        let short = reference.trim_start_matches("refs/remotes/");
        match is_dry {
            true => println!(" * [would prune] {short}"),
            false => {
                git.remove_reference(&reference)?;
                println!(" * [pruned] {short}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_are_read() {
        let spec = Spec::read("+refs/heads/*:refs/remotes/o/*").unwrap();
        assert!(spec.is_forced && spec.is_pattern());
        assert_eq!(spec.target("refs/heads/a/b").unwrap(), "refs/remotes/o/a/b");
        assert_eq!(spec.source("refs/remotes/o/x").unwrap(), "refs/heads/x");
        assert_eq!(spec.target("refs/tags/a"), None);
        assert!(Spec::read("a*:b").is_err());
        assert!(Spec::read("a**").is_err());
        assert_eq!(Spec::read(":x").unwrap().to.unwrap(), "x");
        assert!(Spec::read("^refs/heads/x").unwrap().is_negative);
    }
}
