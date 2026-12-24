//! `git submodule`: other repositories inside of this one.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
};

use crate::{
    changes::{Filter, MODULE},
    index::Index,
    repository::Git,
    revisions::title_and_body,
    settings::Settings,
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

const USAGE: &str = "git submodule [--quiet] [--cached]
   or: git submodule [--quiet] add [-b <branch>] [-f|--force] [--name <name>] [--reference <repository>] [--] <repository> [<path>]
   or: git submodule [--quiet] status [--cached] [--recursive] [--] [<path>...]
   or: git submodule [--quiet] init [--] [<path>...]
   or: git submodule [--quiet] deinit [-f|--force] (--all| [--] <path>...)
   or: git submodule [--quiet] update [--init [--filter=<filter-spec>]] [--remote] [-N|--no-fetch] [-f|--force] [--checkout|--merge|--rebase] [--[no-]recommend-shallow] [--reference <repository>] [--recursive] [--[no-]single-branch] [--] [<path>...]
   or: git submodule [--quiet] set-branch (--default|--branch <branch>) [--] <path>
   or: git submodule [--quiet] set-url [--] <path> <newurl>
   or: git submodule [--quiet] summary [--cached|--files] [--summary-limit <n>] [commit] [--] [<path>...]
   or: git submodule [--quiet] foreach [--recursive] <command>
   or: git submodule [--quiet] sync [--recursive] [--] [<path>...]
   or: git submodule [--quiet] absorbgitdirs [--] [<path>...]";

/// Where the outermost repository sees the current one, as `lib/`.
const ABOVE: &str = "GIT_INTERNAL_SUPER_PREFIX";

/// The options of one of the commands.
const fn known(options: &'static str) -> Known {
    Known {
        usage: USAGE,
        options,
        style: Style::Script,
    }
}

/// A line of the index for another repository.
struct Module {
    path: BString,
    /// The commit that it should be at. There is none while there is a conflict.
    id: Option<ObjectId>,
    /// What `.gitmodules` calls it.
    name: Option<String>,
}

struct Work {
    git: Git,
    top: PathBuf,
    settings: Settings,
    /// The content of `.gitmodules`.
    listed: Vec<(String, String, String)>,
    is_quiet: bool,
    above: String,
}

pub fn run(words: &[String]) -> Result {
    let mut words = words.to_vec();
    let mut is_quiet = false;
    let mut is_cached = false;
    while let Some(word) = words.first() {
        match word.as_str() {
            "-q" | "--quiet" => is_quiet = true,
            "--cached" => is_cached = true,
            "-h" | "--help" => {
                println!("usage: {USAGE}");
                return Ok(());
            }
            word if word.starts_with('-') => return Err(known("").wrong("")),
            _ => break,
        }
        words.remove(0);
    }
    let git = Git::with_files()?;
    let mut work = Work::new(git, is_quiet)?;
    let command = match words.is_empty() {
        true => "status".to_owned(),
        false => words.remove(0),
    };
    if is_cached {
        if !matches!(command.as_str(), "status" | "summary") {
            return Err(known("").wrong(""));
        }
        words.insert(0, "--cached".into());
    }
    match command.as_str() {
        "status" => work.status(&words),
        "add" => work.add(&words),
        "init" => work.init(&words),
        "deinit" => work.deinit(&words),
        "update" => work.update(&words),
        "foreach" => work.for_each(&words),
        "sync" => work.sync(&words),
        "summary" => work.summary(&words),
        "set-url" => work.set_url(&words),
        "set-branch" => work.set_branch(&words),
        "absorbgitdirs" => work.absorb(&words),
        _ => Err(known("").wrong("")),
    }
}

/// Another git for the repository in a directory, without what belongs to this one.
fn inner(path: &Path) -> Command {
    let mut command = crate::wire::own_command();
    for name in crate::wire::OWN_VARIABLES {
        // What the user set with `-c` counts here as well.
        if !name.starts_with("GIT_CONFIG") {
            command.env_remove(name);
        }
    }
    command.current_dir(path);
    command
}

/// The path of a directory as another one sees it.
fn seen_from(place: &Path, here: &Path) -> PathBuf {
    let shared = place.components().zip(here.components());
    let shared = shared.take_while(|(one, other)| one == other).count();
    let mut path = PathBuf::new();
    for _ in here.components().skip(shared) {
        path.push("..");
    }
    path.extend(place.components().skip(shared));
    path
}

/// Follows an address such as `../other` from that of this repository.
fn follow(base: &str, address: &str) -> Result<String> {
    let mut base = base.trim_end_matches('/').to_owned();
    let is_local = !base.contains(':') || base.find('/') < base.find(':');
    let is_relative = is_local && !base.starts_with('/');
    if is_relative && !base.starts_with("./") && !base.starts_with("../") {
        base = format!("./{base}");
    }
    let mut rest = address;
    let mut gap = '/';
    loop {
        if let Some(after) = rest.strip_prefix("../") {
            rest = after;
            if let Some(at) = base.rfind('/') {
                base.truncate(at);
            } else if let Some(at) = base.rfind(':') {
                base.truncate(at);
                gap = ':';
            } else if is_relative || base == "." {
                return fatal(format!("cannot strip one component off url '{base}'"));
            } else {
                base = ".".into();
            }
        } else if let Some(after) = rest.strip_prefix("./") {
            rest = after;
        } else {
            break;
        }
    }
    let whole = format!("{base}{gap}{rest}");
    let whole = whole.trim_end_matches('/');
    Ok(whole.strip_prefix("./").unwrap_or(whole).to_owned())
}

fn is_relative(address: &str) -> bool {
    address.starts_with("./") || address.starts_with("../")
}

impl Work {
    fn new(git: Git, is_quiet: bool) -> Result<Self> {
        let top = git
            .repo
            .workdir()
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        let mut work = Self {
            settings: Settings::of(&git),
            git,
            top,
            listed: Vec::new(),
            is_quiet,
            above: std::env::var(ABOVE).unwrap_or_default(),
        };
        work.read_list()?;
        Ok(work)
    }

    fn read_list(&mut self) -> Result {
        let path = self.top.join(".gitmodules");
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(_) => {
                let index = Index::read(&self.git)?;
                let entry = index.get(".gitmodules".into());
                let known = entry.map(|entry| self.git.repo.find_object(entry.id));
                known
                    .transpose()?
                    .map(|blob| blob.detach().data)
                    .unwrap_or_default()
            }
        };
        let file = gix::config::File::from_bytes_no_includes(
            &text,
            gix::config::file::Metadata::from(gix::config::Source::Local),
            Default::default(),
        );
        let Ok(file) = file else {
            return fatal(format!("bad config file {}", path.display()));
        };
        self.listed.clear();
        for section in file.sections_by_name("submodule").into_iter().flatten() {
            let Some(name) = section.header().subsection_name() else {
                continue;
            };
            for key in section.body().value_names() {
                let key = key.to_string().to_lowercase();
                if let Some(value) = section.value(&key) {
                    self.listed.push((name.to_string(), key, value.to_string()));
                }
            }
        }
        Ok(())
    }

    fn listed(&self, name: &str, key: &str) -> Option<&str> {
        let mut all = self.listed.iter().rev();
        let found = all.find(|(one, other, _)| one == name && other == key);
        found.map(|(_, _, value)| value.as_str())
    }

    fn name_of(&self, path: &BStr) -> Option<String> {
        let mut all = self.listed.iter().rev();
        let found =
            all.find(|(_, key, value)| key == "path" && value.trim_end_matches('/') == path);
        // A name such as `..` would lead out of `.git/modules`.
        let is_safe = |name: &String| !name.is_empty() && name.split('/').all(|part| part != "..");
        found.map(|(name, ..)| name.clone()).filter(is_safe)
    }

    /// The modules below some paths, or all.
    fn modules(&self, paths: &[String]) -> Result<Vec<Module>> {
        let index = Index::read(&self.git)?;
        for path in paths {
            let pattern = self.git.patterns(std::slice::from_ref(path))?;
            let mut filter = Filter::new(&self.git, &pattern)?;
            if !index
                .files
                .keys()
                .any(|path| filter.includes(path.as_bstr()))
            {
                return Err(Stop::Error(
                    format!("pathspec '{path}' did not match any file(s) known to git"),
                    1,
                ));
            }
        }
        let mut filter = Filter::new(&self.git, &self.git.patterns(paths)?)?;
        let mut found = Vec::new();
        for (path, entries) in &index.files {
            if entries.iter().any(|entry| entry.mode == MODULE) && filter.includes(path.as_bstr()) {
                let entry = index.get(path.as_bstr());
                found.push(Module {
                    path: path.clone(),
                    id: entry.map(|entry| entry.id),
                    name: self.name_of(path.as_bstr()),
                });
            }
        }
        Ok(found)
    }

    fn place(&self, module: &Module) -> Result<PathBuf> {
        self.git.path_of(module.path.as_bstr())
    }

    fn inner(&self, module: &Module) -> Result<Command> {
        Ok(inner(&self.place(module)?))
    }

    /// The name of a module that must have one.
    fn known_name<'a>(&self, module: &'a Module) -> Result<&'a str> {
        match &module.name {
            Some(name) => Ok(name),
            None => fatal(format!(
                "No url found for submodule path '{}' in .gitmodules",
                self.shown(module)
            )),
        }
    }

    /// The path of a module as the user sees it from the current directory.
    fn shown(&self, module: &Module) -> String {
        match self.above.is_empty() {
            true => {
                crate::names::relative(module.path.as_bstr(), self.git.prefix.as_bstr()).to_string()
            }
            false => format!("{}{}", self.above, module.path),
        }
    }

    fn setting(&self, name: &str, key: &str) -> Option<String> {
        self.settings.get(&format!("submodule.{name}.{key}"))
    }

    fn is_active(&self, module: &Module) -> Result<bool> {
        let Some(name) = &module.name else {
            return Ok(false);
        };
        if let Some(value) = self.setting(name, "active") {
            return Ok(matches!(value.as_str(), "true" | "yes" | "on" | "1" | ""));
        }
        let patterns = self.settings.all("submodule.active");
        if patterns.iter().any(|pattern| pattern == ".") {
            return Ok(true);
        }
        if !patterns.is_empty() {
            let patterns: Vec<BString> = patterns.into_iter().map(BString::from).collect();
            return Ok(Filter::new(&self.git, &patterns)?.includes(module.path.as_bstr()));
        }
        Ok(self.setting(name, "url").is_some())
    }

    /// The repository of a module, if it is there.
    fn open(&self, module: &Module) -> Result<Option<Git>> {
        let place = self.place(module)?;
        match place.join(".git").exists() {
            true => Ok(Git::at(&place).ok()),
            false => Ok(None),
        }
    }

    fn head_of(module: &Git) -> Option<ObjectId> {
        module.head().ok()?.id()
    }

    /// The address of a module, whose own can be relative to that of this repository.
    fn address(&self, address: &str) -> Result<String> {
        if !is_relative(address) {
            return Ok(address.to_owned());
        }
        let remote = self.git.usual_remote()?;
        let base = self.settings.get(&format!("remote.{remote}.url"));
        follow(
            &base.unwrap_or_else(|| self.top.display().to_string()),
            address,
        )
    }

    fn change_list(&self, name: &str, key: &str, value: Option<&str>) -> Result {
        let path = self.top.join(".gitmodules").display().to_string();
        let key = format!("submodule.{name}.{key}");
        let words = match value {
            Some(value) => vec!["-f".into(), path, key, value.to_owned()],
            None => vec!["-f".into(), path, "--unset".into(), key],
        };
        crate::config::run(&words)
    }

    /// Where the repository of a module is, away from its files.
    fn store(&self, name: &str) -> Result<PathBuf> {
        Ok(self
            .git
            .repo
            .common_dir()
            .canonicalize()?
            .join("modules")
            .join(name))
    }

    fn status(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet /cached /recursive").read(words)?;
        self.is_quiet |= words.has("quiet");
        for module in self.modules(&words.operands)? {
            if module.name.is_none() {
                return fatal(format!(
                    "no submodule mapping found in .gitmodules for path '{}'",
                    module.path
                ));
            }
            let path = self.shown(&module);
            let say = |text: String| {
                if !self.is_quiet {
                    println!("{text}");
                }
            };
            let Some(id) = module.id else {
                say(format!("U{} {path}", self.git.repo.object_hash().null()));
                continue;
            };
            let there = match self.is_active(&module)? {
                true => self.open(&module)?,
                false => None,
            };
            let Some(there) = there else {
                say(format!("-{id} {path}"));
                continue;
            };
            let head = Self::head_of(&there).unwrap_or(id);
            let sign = if head == id { ' ' } else { '+' };
            let id = if words.has("cached") { id } else { head };
            let name = self.describe(&module, id)?;
            let name = name.map_or(String::new(), |name| format!(" ({name})"));
            say(format!("{sign}{id} {path}{name}"));
            if words.has("recursive") {
                let mut more = vec!["status", "--recursive"];
                more.extend(words.has("cached").then_some("--cached"));
                more.extend(self.is_quiet.then_some("--quiet"));
                self.go_down(&module, &more, "failed to recurse into submodule")?;
            }
        }
        Ok(())
    }

    /// Runs `git submodule` inside a module.
    fn go_down(&self, module: &Module, words: &[&str], wrong: &str) -> Result {
        let status = self
            .inner(module)?
            .arg("submodule")
            .args(words)
            .env(ABOVE, format!("{}/", self.shown(module)))
            .status()?;
        match status.success() {
            true => Ok(()),
            false => fatal(format!("{wrong} '{}'", self.shown(module))),
        }
    }

    fn describe(&self, module: &Module, id: ObjectId) -> Result<Option<String>> {
        let ways: [&[&str]; 4] = [&[], &["--tags"], &["--contains"], &["--all", "--always"]];
        for way in ways {
            let id = id.to_string();
            let output = self
                .inner(module)?
                .arg("describe")
                .args(way)
                .arg(id)
                .output()?;
            let text = output.stdout.to_str_lossy().trim_end().to_owned();
            if output.status.success() && !text.is_empty() {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }

    fn init(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet").read(words)?;
        self.is_quiet |= words.has("quiet");
        let modules = self.modules(&words.operands)?;
        self.register(&modules, words.operands.is_empty())
    }

    /// Writes the address of each module into the settings, where the user can change it.
    fn register(&mut self, modules: &[Module], is_all: bool) -> Result {
        let only_active = is_all && !self.settings.all("submodule.active").is_empty();
        for module in modules {
            if only_active && !self.is_active(module)? {
                continue;
            }
            let name = self.known_name(module)?;
            if !self.is_active(module)? {
                self.git
                    .set_config(&format!("submodule.{name}.active"), "true")?;
            }
            if self.setting(name, "url").is_none() {
                let Some(address) = self.listed(name, "url") else {
                    return fatal(format!(
                        "No url found for submodule path '{}' in .gitmodules",
                        self.shown(module)
                    ));
                };
                let address = self.address(address)?;
                self.git
                    .set_config(&format!("submodule.{name}.url"), &address)?;
                if !self.is_quiet {
                    eprintln!(
                        "Submodule '{name}' ({address}) registered for path '{}'",
                        self.shown(module)
                    );
                }
            }
            if self.setting(name, "update").is_none()
                && let Some(way) = self.listed(name, "update")
            {
                // A program from somebody else must not run here.
                if way.starts_with('!') {
                    eprintln!("warning: command update mode suggested for submodule '{name}'");
                }
                let way = if way.starts_with('!') { "none" } else { way };
                self.git
                    .set_config(&format!("submodule.{name}.update"), way)?;
            }
        }
        self.settings = Settings::of(&self.git.again()?);
        Ok(())
    }

    /// Ties the files of a module to its repository, with paths that survive a move of both.
    fn tie(&self, path: &Path, store: &Path) -> Result {
        fs::create_dir_all(path)?;
        let path = path.canonicalize()?;
        let store = store.canonicalize()?;
        let link = format!("gitdir: {}\n", seen_from(&store, &path).display());
        fs::write(path.join(".git"), link)?;
        let status = inner(&store)
            .env("GIT_DIR", &store)
            .args(["config", "core.worktree"])
            .arg(seen_from(&path, &store))
            .status()?;
        match status.success() {
            true => Ok(()),
            false => fatal(format!("could not configure '{}'", store.display())),
        }
    }

    /// Fetches the repository of a module, or takes the one that is there from before.
    fn clone(&self, path: &Path, name: &str, address: &str, more: &[String]) -> Result {
        let store = self.store(name)?;
        if !store.join("HEAD").exists() {
            if let Some(above) = store.parent() {
                fs::create_dir_all(above)?;
            }
            let mut command = inner(&self.top);
            command.args(["clone", "--no-checkout"]);
            if self.is_quiet {
                command.arg("--quiet");
            }
            command.args(more).arg("--separate-git-dir").arg(&store);
            command.arg("--").arg(address).arg(path);
            // Others wrote the address, so it may not lead to files of this computer.
            command.env("GIT_PROTOCOL_FROM_USER", "0");
            if !command.status()?.success() {
                return fatal(format!(
                    "clone of '{address}' into submodule path '{}' failed",
                    path.display()
                ));
            }
        } else {
            // The files are gone, so what was known about them is wrong.
            let _ = fs::remove_file(store.join("index"));
        }
        self.tie(path, &store)
    }

    fn update(&mut self, words: &[String]) -> Result {
        let words = known(
            "q/quiet /init /remote N/no-fetch f/force /checkout m/merge r/rebase /recommend-shallow \
             /reference= /recursive /single-branch /depth= j/jobs= /progress /filter= \
             /require-init /dissociate",
        )
        .read(words)?;
        self.is_quiet |= words.has("quiet");
        let modules = self.modules(&words.operands)?;
        let is_all = words.operands.is_empty();
        if words.has("init") || words.has("require-init") {
            self.register(&modules, is_all)?;
        }
        let mut waiting = Vec::new();
        for module in modules {
            if module.id.is_none() {
                eprintln!("Skipping unmerged submodule {}", self.shown(&module));
                continue;
            }
            let path = self.shown(&module);
            if !self.is_active(&module)? {
                if !is_all {
                    eprintln!(
                        "Submodule path '{path}' not initialized\n\
                         Maybe you want to use 'update --init'?"
                    );
                }
                continue;
            }
            let name = self.known_name(&module)?.to_owned();
            let asked = ["checkout", "merge", "rebase"]
                .into_iter()
                .find(|way| words.has(way));
            let way = match asked
                .map(str::to_owned)
                .or_else(|| self.setting(&name, "update"))
            {
                Some(way) => way,
                None => self
                    .listed(&name, "update")
                    .unwrap_or("checkout")
                    .to_owned(),
            };
            if way == "none" {
                if !self.is_quiet {
                    println!("Skipping submodule '{path}'");
                }
                continue;
            }
            let is_new = self.open(&module)?.is_none();
            if is_new {
                let address = match self.setting(&name, "url") {
                    Some(address) => address,
                    None => match self.listed(&name, "url") {
                        Some(address) => self.address(address)?,
                        None => {
                            return fatal(format!("cannot clone submodule '{name}' without a URL"));
                        }
                    },
                };
                let is_shallow = words.state("recommend-shallow") != Some(false)
                    && self.listed(&name, "shallow") == Some("true");
                let depth = words.value("depth").or(is_shallow.then_some("1"));
                let mut more: Vec<String> = Vec::new();
                more.extend(depth.map(|depth| format!("--depth={depth}")));
                more.extend(
                    words
                        .value("reference")
                        .map(|path| format!("--reference={path}")),
                );
                more.extend(words.has("single-branch").then(|| "--single-branch".into()));
                self.clone(
                    &self.top.join(module.path.to_path_lossy()),
                    &name,
                    &address,
                    &more,
                )?;
            }
            waiting.push((module, name, way, is_new));
        }
        let mut is_wrong = false;
        for (module, name, way, is_new) in &waiting {
            // A new one has nothing yet to join with.
            let way = if *is_new { "checkout" } else { way };
            match self.update_one(module, name, way, *is_new, &words) {
                Ok(()) => {}
                // One that failed does not keep the others back, unless a merge stopped.
                Err(Stop::Error(message, 1)) => {
                    Stop::Error(message, 1).report();
                    is_wrong = true;
                }
                Err(err) => return Err(err),
            }
        }
        match is_wrong {
            true => Err(Stop::Status(1)),
            false => Ok(()),
        }
    }

    fn update_one(
        &self,
        module: &Module,
        name: &str,
        way: &str,
        is_new: bool,
        words: &Words,
    ) -> Result {
        let path = self.shown(module);
        let fetch = |more: &[&str]| -> Result<bool> {
            let mut command = self.inner(module)?;
            command.arg("fetch").env("GIT_PROTOCOL_FROM_USER", "0");
            command.args(self.is_quiet.then_some("--quiet"));
            command.args(words.value("depth").map(|depth| format!("--depth={depth}")));
            Ok(command.args(more).status()?.success())
        };
        let open = || match self.open(module)? {
            Some(there) => Ok(there),
            None => fatal(format!(
                "Unable to find current revision in submodule path '{path}'"
            )),
        };
        let fetches = words.state("fetch") != Some(false) && !words.has("no-fetch");
        let mut there = open()?;
        let mut id = module.id.unwrap_or(self.git.repo.object_hash().null());
        if words.has("remote") {
            if fetches && !fetch(&[])? {
                return fatal(format!("Unable to fetch in submodule path '{path}'"));
            }
            there = open()?;
            let remote = there.usual_remote()?;
            let setting = self.setting(name, "branch");
            let branch = match setting.or_else(|| self.listed(name, "branch").map(str::to_owned)) {
                Some(branch) if branch == "." => match self.git.branch()? {
                    Some(branch) => branch,
                    None => {
                        return fatal(format!(
                            "Submodule ({name}) branch configured to inherit branch from \
                             superproject, but the superproject is not on any branch"
                        ));
                    }
                },
                Some(branch) => branch,
                None => "HEAD".to_owned(),
            };
            id = match there.reference(&format!("refs/remotes/{remote}/{branch}")) {
                Some(id) => id,
                None => {
                    return fatal(format!(
                        "Unable to find refs/remotes/{remote}/{branch} revision in submodule path \
                         '{path}'"
                    ));
                }
            };
        }
        if is_new || Self::head_of(&there) != Some(id) || words.has("force") {
            if fetches && !there.repo.has_object(id) {
                if !fetch(&[])? && !self.is_quiet {
                    eprintln!(
                        "Unable to fetch in submodule path '{path}'; trying to directly fetch {id}:"
                    );
                }
                let remote = there.usual_remote()?;
                if !open()?.repo.has_object(id) && !fetch(&[&remote, &id.to_string()])? {
                    return fatal(format!(
                        "Fetched in submodule path '{path}', but it did not contain {id}. \
                         Direct fetching of that commit failed."
                    ));
                }
            }
            let mut command = match way.strip_prefix('!') {
                Some(program) => {
                    let mut command = Command::new("sh");
                    command.args(["-c", &format!("{program} {id}")]);
                    command.current_dir(self.place(module)?);
                    command
                }
                None => {
                    let mut command = self.inner(module)?;
                    command.arg(way);
                    match way {
                        "checkout" => {
                            command.arg("-q").args(words.has("force").then_some("-f"));
                        }
                        _ => {
                            command.args(self.is_quiet.then_some("--quiet"));
                        }
                    }
                    command.arg(id.to_string());
                    command
                }
            };
            let done = command.status()?.success();
            let (wrong, right) = match way {
                "checkout" => ("Unable to checkout", "checked out"),
                "merge" => ("Unable to merge", "merged in"),
                "rebase" => ("Unable to rebase", "rebased into"),
                _ => ("Execution of", ""),
            };
            if !done {
                return match way.strip_prefix('!') {
                    Some(program) => fatal(format!(
                        "Execution of '{program} {id}' failed in submodule path '{path}'"
                    )),
                    None if way == "checkout" => Err(Stop::Error(
                        format!("{wrong} '{id}' in submodule path '{path}'"),
                        1,
                    )),
                    None => fatal(format!("{wrong} '{id}' in submodule path '{path}'")),
                };
            }
            if !self.is_quiet {
                match way.strip_prefix('!') {
                    Some(program) => println!("Submodule path '{path}': '{program} {id}'"),
                    None => println!("Submodule path '{path}': {right} '{id}'"),
                }
            }
        }
        if words.has("recursive") {
            let mut more = vec!["update", "--recursive"];
            for name in [
                "init", "remote", "no-fetch", "force", "checkout", "merge", "rebase",
            ] {
                if words.has(name) {
                    more.push(match name {
                        "init" => "--init",
                        "remote" => "--remote",
                        "no-fetch" => "--no-fetch",
                        "force" => "--force",
                        "checkout" => "--checkout",
                        "merge" => "--merge",
                        _ => "--rebase",
                    });
                }
            }
            more.extend(self.is_quiet.then_some("--quiet"));
            self.go_down(module, &more, "Failed to recurse into submodule path")?;
        }
        Ok(())
    }

    fn add(&mut self, words: &[String]) -> Result {
        let words = known(
            "b/branch= f/force q/quiet /name= /reference= /depth= /progress /ref-format= /dissociate",
        )
        .read(words)?;
        self.is_quiet |= words.has("quiet");
        let is_forced = words.has("force");
        let (address, path) = match &words.operands[..] {
            [address] => {
                let name = address.trim_end_matches('/').trim_end_matches("/.git");
                let name = name.rsplit(['/', ':']).next().unwrap_or(name);
                (address, name.trim_end_matches(".git").to_owned())
            }
            [address, path] => (address, path.clone()),
            _ => return Err(known("").wrong("")),
        };
        let real = if is_relative(address) {
            if !self.git.prefix.is_empty() {
                return fatal(
                    "Relative path can only be used from the toplevel of the working tree",
                );
            }
            self.address(address)?
        } else if address.starts_with('/') || address.contains(':') {
            address.clone()
        } else {
            return fatal(format!(
                "repo URL: '{address}' must be absolute or begin with ./|../"
            ));
        };
        let path = self.git.name(path.trim_end_matches('/'))?;
        let place = self.git.path_of(path.as_bstr())?;
        let index = Index::read(&self.git)?;
        let inside = |other: &BString| {
            other.starts_with(path.as_slice()) && other.get(path.len()) == Some(&b'/')
        };
        if index.has(path.as_bstr()) || index.files.keys().any(inside) {
            let is_module = index
                .get(path.as_bstr())
                .is_some_and(|entry| entry.mode == MODULE);
            if !is_forced {
                return fatal(format!("'{path}' already exists in the index"));
            }
            if !is_module {
                return fatal(format!(
                    "'{path}' already exists in the index and is not a submodule"
                ));
            }
        }
        let has_own = place.join(".git").exists();
        if has_own
            && Git::at(&place)
                .ok()
                .as_ref()
                .and_then(Self::head_of)
                .is_none()
        {
            return fatal(format!("'{path}' does not have a commit checked out"));
        }
        if !is_forced && self.git.is_ignored(&[path.as_bstr()])?.contains(&true) {
            eprintln!("The following paths are ignored by one of your .gitignore files:\n{path}");
            self.git.hint(
                "addIgnoredFile",
                "Use -f if you really want to add them.\n\
                 Disable this message with \"git config advice.addIgnoredFile false\"",
            );
            return Err(Stop::Status(1));
        }
        let name = words
            .value("name")
            .map_or_else(|| path.to_string(), str::to_owned);
        if name.is_empty() || name.split('/').any(|part| part == "..") {
            return fatal(format!("'{name}' is not a valid submodule name"));
        }
        if place.is_dir() {
            if !has_own {
                return fatal(format!(
                    "'{path}' already exists and is not a valid git repo"
                ));
            }
            println!("Adding existing repo at '{path}' to the index");
        } else {
            let store = self.store(&name)?;
            if store.exists() {
                if !is_forced {
                    let old = Git::at(&store)?;
                    let settings = Settings::of(&old);
                    eprintln!("A git directory for '{name}' is found locally with remote(s):");
                    for remote in old.remote_names() {
                        let address = settings.get(&format!("remote.{remote}.url"));
                        eprintln!("  {remote}\t{}", address.unwrap_or_default());
                    }
                    return fatal(format!(
                        "If you want to reuse this local git directory instead of cloning again from\n  \
                         {real}\n\
                         use the '--force' option. If the local git directory is not the correct repo\n\
                         or you are unsure what this means choose another name with the '--name' option."
                    ));
                }
                println!("Reactivating local git directory for submodule '{name}'");
            }
            let mut more: Vec<String> = Vec::new();
            more.extend(words.value("depth").map(|depth| format!("--depth={depth}")));
            more.extend(
                words
                    .value("reference")
                    .map(|path| format!("--reference={path}")),
            );
            self.clone(&self.top.join(path.to_path_lossy()), &name, &real, &more)?;
            let mut command = inner(&place);
            command.args(["checkout", "-f", "-q"]);
            if let Some(branch) = words.value("branch") {
                command.args(["-B", branch, &format!("origin/{branch}")]);
            }
            if !command.status()?.success() {
                return fatal(format!("unable to checkout submodule '{path}'"));
            }
        }
        self.git
            .set_config(&format!("submodule.{name}.url"), &real)?;
        self.change_list(&name, "path", Some(&path.to_string()))?;
        self.change_list(&name, "url", Some(address))?;
        if let Some(branch) = words.value("branch") {
            self.change_list(&name, "branch", Some(branch))?;
        }
        let mut index = Index::read(&self.git)?;
        for path in [path.as_bstr(), ".gitmodules".into()] {
            let entry = self.git.add_file(path, None)?;
            index.set(path, entry);
        }
        index.write(&self.git)?;
        self.read_list()?;
        self.settings = Settings::of(&self.git.again()?);
        let module = Module {
            path,
            id: None,
            name: Some(name.clone()),
        };
        if self.settings.all("submodule.active").is_empty() || !self.is_active(&module)? {
            self.git
                .set_config(&format!("submodule.{name}.active"), "true")?;
        }
        Ok(())
    }

    fn deinit(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet f/force /all").read(words)?;
        self.is_quiet |= words.has("quiet");
        if words.has("all") && !words.operands.is_empty() {
            eprintln!("error: pathspec and --all are incompatible");
            return Err(known("").wrong(""));
        }
        if !words.has("all") && words.operands.is_empty() {
            return fatal("Use '--all' if you really want to deinitialize all submodules");
        }
        for module in self.modules(&words.operands)? {
            let Some(name) = &module.name else {
                continue;
            };
            let shown = self.shown(&module);
            let place = self.place(&module)?;
            if place.is_dir() {
                if place.join(".git").is_dir() {
                    if !self.is_quiet {
                        eprintln!(
                            "warning: Submodule work tree '{shown}' contains a .git directory. \
                             This will be replaced with a .git file by using absorbgitdirs."
                        );
                    }
                    self.absorb_one(&module)?;
                }
                if !words.has("force") {
                    let status = inner(&self.top)
                        .args(["rm", "-qn"])
                        .arg(module.path.to_path_lossy().as_ref())
                        .status()?;
                    if !status.success() {
                        return fatal(format!(
                            "Submodule work tree '{shown}' contains local modifications; use '-f' \
                             to discard them"
                        ));
                    }
                }
                fs::remove_dir_all(&place)
                    .about(format!("Could not remove submodule work tree '{shown}'"))?;
                if !self.is_quiet {
                    println!("Cleared directory '{shown}'");
                }
            }
            fs::create_dir_all(&place)?;
            if self.setting(name, "url").is_some() {
                let address = self.listed(name, "url").unwrap_or_default().to_owned();
                self.git.remove_section("submodule", name)?;
                if !self.is_quiet {
                    println!("Submodule '{name}' ({address}) unregistered for path '{shown}'");
                }
            }
        }
        Ok(())
    }

    fn for_each(&mut self, words: &[String]) -> Result {
        // The options end where the command starts.
        let mut rest = words;
        let mut is_deep = false;
        while let [first, more @ ..] = rest {
            match first.as_str() {
                "-q" | "--quiet" => self.is_quiet = true,
                "--recursive" => is_deep = true,
                "--" => {
                    rest = more;
                    break;
                }
                word if word.starts_with('-') => return Err(known("").wrong("")),
                _ => break,
            }
            rest = more;
        }
        for module in self.modules(&[])? {
            if self.open(&module)?.is_none() {
                continue;
            }
            let Some(name) = &module.name else {
                return fatal(format!(
                    "No url found for submodule path '{}' in .gitmodules",
                    self.shown(&module)
                ));
            };
            let shown = self.shown(&module);
            if !self.is_quiet {
                println!("Entering '{shown}'");
            }
            if let Some((command, more)) = rest.split_first() {
                let mut shell = Command::new("sh");
                shell.current_dir(self.place(&module)?);
                for name in crate::wire::OWN_VARIABLES {
                    shell.env_remove(name);
                }
                if more.is_empty() {
                    let id = module.id.map(|id| id.to_string()).unwrap_or_default();
                    shell
                        .env("name", name)
                        .env("sm_path", module.path.to_path_lossy().as_ref())
                        .env("displaypath", &shown)
                        .env("sha1", id)
                        .env("toplevel", &self.top);
                    let path = crate::wire::quoted(&module.path.to_str_lossy());
                    shell.args(["-c", &format!("path={path}; {command}")]);
                } else {
                    shell
                        .args(["-c", &format!("{command} \"$@\""), command])
                        .args(more);
                }
                if !shell.status()?.success() {
                    return fatal(format!(
                        "run_command returned non-zero status for {shown}\n."
                    ));
                }
            }
            if is_deep {
                let mut more = vec!["foreach", "--recursive"];
                more.extend(self.is_quiet.then_some("--quiet"));
                more.push("--");
                more.extend(rest.iter().map(String::as_str));
                self.go_down(
                    &module,
                    &more,
                    "run_command returned non-zero status while recursing in the nested \
                     submodules of",
                )?;
            }
        }
        Ok(())
    }

    fn sync(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet /recursive").read(words)?;
        self.is_quiet |= words.has("quiet");
        for module in self.modules(&words.operands)? {
            self.sync_one(&module, words.has("recursive"))?;
        }
        Ok(())
    }

    /// Takes over an address that changed in `.gitmodules`.
    fn sync_one(&self, module: &Module, is_deep: bool) -> Result {
        let Some(name) = module
            .name
            .as_ref()
            .filter(|_| self.is_active(module).unwrap_or(false))
        else {
            return Ok(());
        };
        let address = self.listed(name, "url").unwrap_or_default().to_owned();
        // From inside of the module the way is longer.
        let (own, inner) = match is_relative(&address) {
            true => {
                let own = self.address(&address)?;
                let ups = "../".repeat(module.path.split_str("/").count());
                let is_path = own.starts_with("../") || own.starts_with("./");
                let inner = if is_path {
                    format!("{ups}{own}")
                } else {
                    own.clone()
                };
                (own, inner)
            }
            false => (address.clone(), address),
        };
        if !self.is_quiet {
            println!("Synchronizing submodule url for '{}'", self.shown(module));
        }
        self.git
            .set_config(&format!("submodule.{name}.url"), &own)?;
        let Some(there) = self.open(module)? else {
            return Ok(());
        };
        let remote = there.usual_remote()?;
        there.set_config(&format!("remote.{remote}.url"), &inner)?;
        if is_deep {
            let mut more = vec!["sync", "--recursive"];
            more.extend(self.is_quiet.then_some("--quiet"));
            self.go_down(module, &more, "failed to recurse into submodule")?;
        }
        Ok(())
    }

    fn only(&self, path: &str) -> Result<Module> {
        let name = self.git.name(path.trim_end_matches('/'))?;
        match self.name_of(name.as_bstr()) {
            Some(found) => Ok(Module {
                path: name,
                id: None,
                name: Some(found),
            }),
            None => fatal(format!(
                "no submodule mapping found in .gitmodules for path '{path}'"
            )),
        }
    }

    fn set_url(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet").read(words)?;
        self.is_quiet |= words.has("quiet");
        let [path, address] = &words.operands[..] else {
            let known = Known {
                usage: "git submodule set-url [--quiet] <path> <newurl>

    -q, --[no-]quiet      suppress output for setting url of a submodule
",
                options: "",
                style: Style::Usual,
            };
            return Err(known.wrong(""));
        };
        let module = self.only(path)?;
        self.change_list(self.known_name(&module)?, "url", Some(address))?;
        self.read_list()?;
        self.sync_one(&module, false)
    }

    fn set_branch(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet d/default b/branch=").read(words)?;
        let branch = words.value("branch");
        if branch.is_none() && !words.has("default") {
            return fatal("--branch or --default required");
        }
        if branch.is_some() && words.has("default") {
            return fatal("options '--branch' and '--default' cannot be used together");
        }
        let [path] = &words.operands[..] else {
            return Err(known("").wrong(""));
        };
        let module = self.only(path)?;
        self.change_list(self.known_name(&module)?, "branch", branch)
    }

    fn absorb(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet").read(words)?;
        self.is_quiet |= words.has("quiet");
        for module in self.modules(&words.operands)? {
            self.absorb_one(&module)?;
        }
        Ok(())
    }

    /// Moves the repository of a module out of its files.
    fn absorb_one(&self, module: &Module) -> Result {
        let place = self.place(module)?;
        let old = place.join(".git");
        if !old.exists() {
            return Ok(());
        }
        if old.is_dir() {
            let Some(name) = &module.name else {
                return fatal(format!(
                    "could not lookup name for submodule '{}'",
                    module.path
                ));
            };
            let new = self.store(name)?;
            if new.exists() {
                return fatal(format!(
                    "could not move '{}' to '{}'",
                    old.display(),
                    new.display()
                ));
            }
            let old = old.canonicalize()?;
            if !self.is_quiet {
                eprintln!(
                    "Migrating git directory of '{}{}' from\n'{}' to\n'{}'",
                    self.above,
                    module.path,
                    old.display(),
                    new.display()
                );
            }
            if let Some(above) = new.parent() {
                fs::create_dir_all(above)?;
            }
            fs::rename(&old, &new).about(format!(
                "could not migrate git directory from '{}'",
                old.display()
            ))?;
            self.tie(&place, &new)?;
        }
        let mut command = self.inner(module)?;
        command.args(["submodule", "absorbgitdirs"]);
        command.env(ABOVE, format!("{}{}/", self.above, module.path));
        match command.status()?.success() {
            true => Ok(()),
            false => fatal(format!(
                "could not recurse into submodule '{}'",
                module.path
            )),
        }
    }

    fn summary(&mut self, words: &[String]) -> Result {
        let words = known("q/quiet /cached /files n/summary-limit= /for-status").read(words)?;
        if words.has("cached") && words.has("files") {
            return fatal("options '--cached' and '--files' cannot be used together");
        }
        let limit = words
            .value("summary-limit")
            .and_then(|limit| limit.parse::<i64>().ok());
        let limit = usize::try_from(limit.unwrap_or(-1)).unwrap_or(usize::MAX);
        let mut paths = words.operands.clone();
        // The first word can be a commit.
        let start = paths.first().and_then(|word| self.git.find(word));
        let start = start.filter(|_| words.before_dashes != Some(0));
        if start.is_some() {
            paths.remove(0);
        }
        let start = match start {
            Some(id) => Some(id),
            None => self.git.head()?.id(),
        };
        let index = Index::read(&self.git)?;
        let old = match (words.has("files"), start) {
            (true, _) => Index::read(&self.git)?,
            (false, id) => {
                let tree = id.map(|id| self.git.tree_of(id)).transpose()?;
                Index::of_tree(&self.git, tree)?
            }
        };
        let mut filter = Filter::new(&self.git, &self.git.patterns(&paths)?)?;
        let mut all: Vec<&BString> = old.files.keys().chain(index.files.keys()).collect();
        all.sort();
        all.dedup();
        for path in all {
            if !filter.includes(path.as_bstr()) {
                continue;
            }
            let of = |index: &Index| {
                index
                    .get(path.as_bstr())
                    .map(|entry| (entry.mode, entry.id))
            };
            let before = of(&old);
            let mut after = of(&index);
            let module = Module {
                path: path.clone(),
                id: None,
                name: self.name_of(path.as_bstr()),
            };
            let is_module =
                |side: Option<(u32, ObjectId)>| side.is_some_and(|(mode, _)| mode == MODULE);
            if !is_module(before) && !is_module(after) {
                continue;
            }
            let there = self.open(&module)?;
            if !words.has("cached")
                && is_module(after)
                && let Some(head) = there.as_ref().and_then(Self::head_of)
            {
                after = Some((MODULE, head));
            }
            if before == after {
                continue;
            }
            self.show_change(&module, there.as_ref(), before, after, limit)?;
        }
        Ok(())
    }

    fn show_change(
        &self,
        module: &Module,
        there: Option<&Git>,
        before: Option<(u32, ObjectId)>,
        after: Option<(u32, ObjectId)>,
        limit: usize,
    ) -> Result {
        let shown = self.shown(module);
        let commit = |side: Option<(u32, ObjectId)>| {
            side.filter(|(mode, _)| *mode == MODULE).map(|(_, id)| id)
        };
        let short = |side: Option<(u32, ObjectId)>| match (side, there) {
            (Some((MODULE, id)), Some(there)) => there.short(id),
            (Some((_, id)), _) => id.to_string()[..7].to_owned(),
            (None, _) => "0".repeat(7),
        };
        let (old, new) = (commit(before), commit(after));
        let (from, to) = (short(before), short(after));
        // Only one that is here can tell more.
        let Some(there) = there else {
            if after.is_none() {
                println!("* {shown} {from}...{to}:\n");
            }
            return Ok(());
        };
        let missing: Vec<ObjectId> = [old, new]
            .into_iter()
            .flatten()
            .filter(|id| !there.repo.has_object(*id))
            .collect();
        let is_change = matches!((before, after), (Some((a, _)), Some((b, _))) if a != b);
        let head = match is_change {
            true => {
                let kind = |id: Option<ObjectId>| if id.is_some() { "submodule" } else { "blob" };
                format!("* {shown} {from}({})->{to}({})", kind(old), kind(new))
            }
            false => format!("* {shown} {from}...{to}"),
        };
        if !missing.is_empty() {
            println!("{head}:");
            let ids: Vec<String> = missing.iter().map(ObjectId::to_string).collect();
            println!(
                "  Warn: {shown} doesn't contain commit{} {}\n",
                if ids.len() > 1 { "s" } else { "" },
                ids.join(" and ")
            );
            return Ok(());
        }
        let mut lines: Vec<(i64, String)> = Vec::new();
        let mut count = 0;
        for (tip, other, sign) in [(new, old, '>'), (old, new, '<')] {
            let Some(tip) = tip else {
                continue;
            };
            let mut all = Filter::new(there, &[])?;
            let mut walk = crate::revisions::Walk::new(there, &mut all)?;
            walk.first_parent = true;
            walk.start(&[tip], other.as_slice())?;
            while let Some(reached) = walk.next()? {
                let commit = there.read_commit(reached.id)?;
                let (title, _) = title_and_body(commit.message.as_bstr());
                count += 1;
                // Of a new one, only the last commit matters.
                if other.is_some() || count == 1 {
                    lines.push((reached.time, format!("  {sign} {title}")));
                }
            }
        }
        lines.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
        println!("{head} ({count}):");
        for (_, line) in lines.iter().take(limit) {
            println!("{line}");
        }
        println!();
        Ok(())
    }
}

/// Refuses to change a `.gitmodules` that the user is changing.
pub fn check_list(git: &Git, index: &Index) -> Result {
    let name = BStr::new(".gitmodules");
    match index.get(name) {
        Some(entry) if git.is_there(name) && git.is_changed(name, entry, index)? => {
            fatal("please stage your changes to .gitmodules or stash them to proceed")
        }
        None if index.has(name) => {
            fatal("Cannot change unmerged .gitmodules, resolve merge conflicts first")
        }
        _ => Ok(()),
    }
}

/// Saves the repository of a module whose files are about to go.
pub fn absorb_at(git: &Git, path: &BStr) -> Result {
    let work = Work::new(git.again()?, false)?;
    if git.path_of(path)?.join(".git").is_dir() {
        let module = Module {
            path: path.to_owned(),
            id: None,
            name: work.name_of(path),
        };
        work.absorb_one(&module)?;
    }
    Ok(())
}

/// Tells `.gitmodules`, and the module itself, where a module went, or that it is gone.
pub fn change_path(git: &Git, index: &mut Index, old: &BStr, new: Option<&BStr>) -> Result {
    let list = BStr::new(".gitmodules");
    if !git.is_there(list) {
        return Ok(());
    }
    let work = Work::new(git.again()?, false)?;
    let Some(name) = work.name_of(old) else {
        eprintln!("warning: Could not find section in .gitmodules where path={old}");
        return Ok(());
    };
    match new {
        Some(new) => {
            work.change_list(&name, "path", Some(&new.to_string()))?;
            let store = work.store(&name)?;
            let place = git.path_of(new)?;
            if store.exists() && place.join(".git").is_file() {
                work.tie(&place, &store)?;
            }
        }
        None => {
            let file = git.path_of(list)?.display().to_string();
            let section = format!("submodule.{name}");
            let words = ["-f", &file, "--remove-section", &section].map(str::to_owned);
            crate::config::run(&words)?;
        }
    }
    let entry = git.add_file(list, index.get(list))?;
    index.set(list, entry);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_followed() {
        let follow = |base: &str, address: &str| follow(base, address).unwrap();
        assert_eq!(follow("https://a.b/c/d.git", "../e"), "https://a.b/c/e");
        assert_eq!(follow("git@a.b:c/d", "../../e"), "git@a.b:e");
        assert_eq!(follow("/x/y/", "./z/"), "/x/y/z");
        assert_eq!(follow("../x/y", "../z"), "../x/z");
    }

    #[test]
    fn paths_from_elsewhere() {
        let seen = |place: &str, here: &str| seen_from(Path::new(place), Path::new(here));
        assert_eq!(
            seen("/r/.git/modules/a", "/r/a"),
            Path::new("../.git/modules/a")
        );
        assert_eq!(seen("/r/a", "/r/.git/modules/a"), Path::new("../../../a"));
    }
}
