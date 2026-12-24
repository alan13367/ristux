//! `git fetch` and `git ls-remote`, and how it is found out what is missing here.

use std::{
    collections::{BinaryHeap, HashSet},
    io::Write,
};

use gix::{ObjectId, bstr::ByteSlice};

use crate::{
    meter::Meter,
    remotes::{Remote, Spec, find},
    repository::Git,
    settings::Settings,
    stop::{Result, Stop, fatal},
    wire::{Content, Far, Packet, Service, Wire, is_watched, put, shown},
    words::{Known, Style, Words},
};

/// How much of the history is wanted.
#[derive(Debug, Clone, Default)]
pub struct Depth {
    pub count: Option<usize>,
    /// Counted from where the history ends now.
    pub is_more: bool,
    pub since: Option<i64>,
    pub without: Vec<String>,
}

impl Depth {
    pub fn is_usual(&self) -> bool {
        self.count.is_none() && self.since.is_none() && self.without.is_empty()
    }

    pub fn read(words: &Words) -> Result<Self> {
        let count = |name: &str| -> Result<Option<usize>> {
            let Some(word) = words.value(name) else {
                return Ok(None);
            };
            match word.parse() {
                Ok(count) if count > 0 => Ok(Some(count)),
                _ => fatal(format!("depth {word} is not a positive number")),
            }
        };
        let deepen = count("deepen")?;
        let since = words
            .value("shallow-since")
            .map(|text| crate::repository::time(text));
        Ok(Self {
            count: match words.has("unshallow") {
                true => Some(i32::MAX as usize),
                false => deepen.or(count("depth")?),
            },
            is_more: deepen.is_some(),
            since,
            without: words.values("shallow-exclude").map(str::to_owned).collect(),
        })
    }
}

/// The own commits that the other side may have as well, the newest first.
struct Haves<'a> {
    git: &'a Git,
    queue: BinaryHeap<(i64, ObjectId)>,
    seen: HashSet<ObjectId>,
    /// Those that the other side has for sure, and with them all of their parents.
    common: HashSet<ObjectId>,
}

impl<'a> Haves<'a> {
    fn new(git: &'a Git, theirs: &[Far]) -> Result<Self> {
        let mut known = Self {
            git,
            queue: BinaryHeap::new(),
            seen: HashSet::new(),
            common: HashSet::new(),
        };
        let theirs: HashSet<ObjectId> = theirs.iter().map(|one| one.id).collect();
        let mut tips: Vec<ObjectId> = git
            .references("refs/")?
            .into_iter()
            .map(|one| one.1)
            .collect();
        tips.extend(git.head()?.id());
        for id in &theirs {
            if git.repo.has_object(*id) {
                tips.push(*id);
            }
        }
        for id in tips {
            if let Ok(id) = git.peel(id)
                && known.push(id)?
                && theirs.contains(&id)
            {
                known.mark(id)?;
            }
        }
        Ok(known)
    }

    fn push(&mut self, id: ObjectId) -> Result<bool> {
        // At the end of an incomplete history, there are no parents.
        if !self.seen.contains(&id) && self.git.repo.has_object(id) {
            let Ok(info) = self.git.info(id) else {
                return Ok(false);
            };
            self.seen.insert(id);
            self.queue.push((info.time, id));
        }
        Ok(self.seen.contains(&id))
    }

    /// Notes that the other side has a commit, so that its parents are not worth a question.
    fn mark(&mut self, id: ObjectId) -> Result {
        for parent in self.git.info(id)?.parents {
            self.common.insert(parent);
        }
        Ok(())
    }

    fn next(&mut self) -> Result<Option<ObjectId>> {
        while let Some((_, id)) = self.queue.pop() {
            let is_common = self.common.contains(&id);
            for parent in self.git.info(id)?.parents {
                if is_common {
                    self.common.insert(parent);
                }
                self.push(parent)?;
            }
            if !is_common {
                return Ok(Some(id));
            }
            // Only common ones are left when the rest is common, too.
            if self.queue.iter().all(|(_, id)| self.common.contains(id)) {
                return Ok(None);
            }
        }
        Ok(None)
    }
}

/// Gets objects, and gives the commits where the history ends now.
pub fn get_objects(
    git: &Git,
    wire: &mut Wire,
    wanted: &[ObjectId],
    theirs: &[Far],
    depth: &Depth,
    is_quiet: bool,
    with_tags: bool,
) -> Result {
    let is_newest = wire.version == 2;
    let mut known = Haves::new(git, theirs)?;
    let shallow_file = git.repo.common_dir().join("shallow");
    let before = std::fs::read(&shallow_file).unwrap_or_default();
    let mut ends: Vec<ObjectId> = ByteSlice::lines(&before[..])
        .filter_map(|line| ObjectId::from_hex(line).ok())
        .collect();
    let mut abilities = vec![format!("agent=git/{}", crate::VERSION)];
    let mut features: Vec<&str> = vec!["thin-pack", "ofs-delta"];
    if is_quiet {
        features.push("no-progress");
    }
    if with_tags {
        features.push("include-tag");
    }
    if depth.is_more {
        features.push("deepen-relative");
    }
    if !is_newest {
        for one in ["multi_ack_detailed", "side-band-64k"] {
            if !wire.can(one) {
                return fatal(format!("the server does not support {one}"));
            }
            abilities.push(one.into());
        }
        features.retain(|one| wire.can(one));
        abilities.extend(features.iter().map(|one| (*one).to_owned()));
    }
    let mut limits = Vec::new();
    if let Some(count) = depth.count {
        limits.push(format!("deepen {count}"));
    }
    if let Some(since) = depth.since {
        limits.push(format!("deepen-since {since}"));
    }
    limits.extend(
        depth
            .without
            .iter()
            .map(|name| format!("deepen-not {name}")),
    );
    if !limits.is_empty()
        && !(is_newest && wire.can_with("fetch", "shallow") || wire.can("shallow"))
    {
        return fatal("Server does not support shallow clients");
    }
    let start = |output: &mut dyn Write| -> Result {
        if is_newest {
            put(output, b"command=fetch")?;
            for ability in abilities
                .iter()
                .map(String::as_str)
                .chain(["object-format=sha1"])
            {
                put(output, ability.as_bytes())?;
            }
            output.write_all(b"0001")?;
            for feature in &features {
                put(output, feature.as_bytes())?;
            }
        }
        for (at, id) in wanted.iter().enumerate() {
            let line = match at == 0 && !is_newest {
                true => format!("want {id} {}\n", abilities.join(" ")),
                false => format!("want {id}\n"),
            };
            put(output, line.as_bytes())?;
        }
        for id in &ends {
            put(output, format!("shallow {id}\n").as_bytes())?;
        }
        for limit in &limits {
            put(output, format!("{limit}\n").as_bytes())?;
        }
        if !is_newest {
            output.write_all(b"0000")?;
        }
        Ok(())
    };
    let mut new_ends = ends.clone();
    let mut take_end = |line: &str| {
        if let Some(id) = line
            .strip_prefix("shallow ")
            .and_then(|id| ObjectId::from_hex(id.as_bytes()).ok())
        {
            if !new_ends.contains(&id) {
                new_ends.push(id);
            }
        } else if let Some(id) = line.strip_prefix("unshallow ") {
            new_ends.retain(|end| end.to_string() != id);
        }
    };
    // Without a memory, the server has to hear everything again each time.
    let forgets = is_newest || wire.is_web();
    let mut acknowledged: Vec<ObjectId> = Vec::new();
    let mut count = 16;
    let mut in_vain = 0;
    let mut is_ready = false;
    let mut is_first = true;
    loop {
        let mut asked = Vec::new();
        while !is_ready && asked.len() < count {
            match known.next()? {
                Some(id) => asked.push(id),
                None => is_ready = true,
            }
        }
        in_vain += asked.len();
        if !acknowledged.is_empty() && in_vain > 256 {
            is_ready = true;
        }
        count = if count < 16384 {
            count * 2
        } else {
            count * 11 / 10
        };
        let is_last = is_ready;
        let mut input = wire.ask(|output| {
            if is_first || forgets {
                start(output)?;
            }
            for id in acknowledged.iter().filter(|_| forgets).chain(&asked) {
                put(output, format!("have {id}\n").as_bytes())?;
            }
            if is_last {
                put(output, b"done\n")?;
            }
            if is_newest || !is_last {
                output.write_all(b"0000")?;
            }
            Ok(())
        })?;
        // Old servers tell the new ends before all else.
        if !is_newest && !limits.is_empty() && (is_first || forgets) {
            while let Some(Packet::Data(line)) = Packet::read(&mut input)? {
                take_end(line.trim().to_str_lossy().as_ref());
            }
        }
        is_first = false;
        let mut has_pack = false;
        let mut found = Vec::new();
        loop {
            let line = match Packet::read(&mut input)? {
                Some(Packet::Data(line)) => line.trim_end().to_str_lossy().into_owned(),
                Some(Packet::Between) => continue,
                Some(_) => break,
                None => return fatal("the remote end hung up unexpectedly"),
            };
            if let Some(why) = line.strip_prefix("ERR ") {
                return fatal(format!("remote error: {why}"));
            }
            take_end(&line);
            if line == "packfile" {
                has_pack = true;
                break;
            }
            if line == "ready" {
                is_ready = true;
            }
            if let Some(rest) = line.strip_prefix("ACK ") {
                let (id, state) = rest.split_once(' ').unwrap_or((rest, ""));
                if state == "ready" {
                    is_ready = true;
                }
                if let Ok(id) = ObjectId::from_hex(id.as_bytes()) {
                    found.push(id);
                }
                // The last answer before the objects says no more about them.
                if !is_newest && is_last && state.is_empty() {
                    has_pack = true;
                    break;
                }
            } else if line == "NAK" && !is_newest {
                has_pack = is_last;
                break;
            }
        }
        if has_pack {
            let mut content = Content::new(&mut input);
            git.read_pack(&mut content, &Meter::new(!is_quiet && is_watched()))?;
            // The end of the message is left.
            std::io::copy(&mut content, &mut std::io::sink())?;
            break;
        }
        drop(input);
        for id in found {
            if !acknowledged.contains(&id) {
                in_vain = 0;
                acknowledged.push(id);
                if git.repo.has_object(id) {
                    known.mark(id)?;
                }
            }
        }
    }
    if new_ends != ends {
        ends = new_ends;
        ends.sort();
        let text: String = ends.iter().map(|id| format!("{id}\n")).collect();
        match text.is_empty() {
            true => std::fs::remove_file(&shallow_file)?,
            false => crate::moves::write_whole(&shallow_file, text.as_bytes())?,
        }
    }
    Ok(())
}

/// Whether tags come along.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Tags {
    /// Those that belong to what is fetched.
    #[default]
    Fitting,
    All,
    None,
}

/// What a fetch does.
#[derive(Default, Clone)]
pub struct Fetch {
    pub specs: Vec<Spec>,
    pub tags: Tags,
    pub depth: Depth,
    pub is_quiet: bool,
    pub is_verbose: bool,
    pub is_forced: bool,
    pub is_dry: bool,
    pub prunes: bool,
    pub prunes_tags: bool,
    /// Adds to `FETCH_HEAD`.
    pub appends: bool,
    pub writes_head: bool,
    pub may_update_head: bool,
    pub sets_upstream: bool,
    pub refmap: Option<Vec<Spec>>,
    pub program: Option<String>,
}

/// One reference on its way.
#[derive(Debug, Clone)]
struct Way {
    far: Far,
    to: Option<String>,
    is_forced: bool,
    role: Role,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Role {
    /// For the next merge.
    Merge,
    NotMerge,
    /// Only kept up to date on the way.
    Aside,
}

/// The lines about what changed.
struct Table<'a> {
    url: &'a str,
    width: usize,
    has_head: bool,
    is_quiet: bool,
}

impl Table<'_> {
    fn line(&mut self, sign: char, what: &str, from: &str, to: &str, why: &str) {
        if self.is_quiet && sign != '!' {
            return;
        }
        if !self.has_head {
            self.has_head = true;
            eprintln!("From {}", self.url);
        }
        let width = self.width;
        let end = if why.is_empty() {
            String::new()
        } else {
            format!("  ({why})")
        };
        eprintln!(" {sign} {what:<17} {from:<width$} -> {to}{end}");
    }
}

/// A name without what every one of its kind has in front.
pub fn short(name: &str) -> &str {
    ["refs/heads/", "refs/tags/", "refs/remotes/"]
        .iter()
        .find_map(|start| name.strip_prefix(start))
        .unwrap_or(name)
}

impl Fetch {
    /// The references here whose source is gone.
    pub fn gone(git: &Git, specs: &[Spec], refs: &[Far]) -> Result<Vec<String>> {
        let mut gone = Vec::new();
        for (name, _) in git.references("refs/")? {
            let mut sources = specs
                .iter()
                .filter_map(|spec| spec.source(&name))
                .peekable();
            if sources.peek().is_none() || crate::remotes::leads_to(git, &name).is_some() {
                continue;
            }
            if !sources.any(|source| find(refs, &source).is_some()) {
                gone.push(name);
            }
        }
        Ok(gone)
    }

    fn ways(&self, git: &Git, remote: &Remote, refs: &[Far]) -> Result<Vec<Way>> {
        let mut ways: Vec<Way> = Vec::new();
        let mut add = |way: Way| {
            if !ways
                .iter()
                .any(|one| one.far.name == way.far.name && one.to == way.to)
            {
                ways.push(way);
            }
        };
        let expand = |specs: &[Spec], role: Role, needs_all: bool| -> Result<Vec<Way>> {
            let mut found = Vec::new();
            for spec in specs.iter().filter(|spec| !spec.is_negative) {
                let way = |far: &Far, to: Option<String>| Way {
                    far: far.clone(),
                    to: to.filter(|to| !to.is_empty()),
                    is_forced: spec.is_forced || self.is_forced,
                    role,
                };
                if spec.is_pattern() {
                    for far in refs.iter().filter(|far| !far.id.is_null()) {
                        if let Some(to) = spec.target(&far.name) {
                            found.push(way(far, Some(to)));
                        }
                    }
                    continue;
                }
                let from = if spec.from.is_empty() {
                    "HEAD"
                } else {
                    &spec.from
                };
                let by_id = ObjectId::from_hex(from.as_bytes()).ok().map(|id| Far {
                    name: from.to_owned(),
                    id,
                    peeled: None,
                    leads_to: None,
                });
                match find(refs, from).cloned().or(by_id) {
                    Some(far) => {
                        // A short name here is that of a branch.
                        let to = spec.to.clone().filter(|to| !to.is_empty()).map(|to| {
                            if to.starts_with("refs/") {
                                to
                            } else if to.starts_with("heads/")
                                || to.starts_with("tags/")
                                || to.starts_with("remotes/")
                            {
                                format!("refs/{to}")
                            } else {
                                format!("refs/heads/{to}")
                            }
                        });
                        found.push(way(&far, to));
                    }
                    None if needs_all => return fatal(format!("couldn't find remote ref {from}")),
                    None => {}
                }
            }
            let hides = |name: &str| {
                specs
                    .iter()
                    .any(|spec| spec.is_negative && spec.target(name).is_some())
            };
            found.retain(|way| !hides(&way.far.name));
            Ok(found)
        };
        let configured = self.refmap.as_ref().unwrap_or(&remote.fetch);
        if !self.specs.is_empty() {
            let asked = expand(&self.specs, Role::Merge, true)?;
            let names: Vec<String> = asked.iter().map(|way| way.far.name.clone()).collect();
            asked.into_iter().for_each(&mut add);
            for way in expand(configured, Role::Aside, false)? {
                if names.contains(&way.far.name) && way.to.is_some() {
                    add(way);
                }
            }
        } else if !configured.is_empty() {
            let mut merges = Vec::new();
            if let Some(branch) = git.branch()?
                && git.setting(&format!("branch.{branch}.remote")).as_deref() == Some(&remote.name)
            {
                merges = Settings::of(git).all(&format!("branch.{branch}.merge"));
            }
            let is_exact = !configured[0].is_pattern();
            for (at, mut way) in expand(configured, Role::NotMerge, true)?
                .into_iter()
                .enumerate()
            {
                let is_wanted = match merges.is_empty() {
                    true => at == 0 && is_exact,
                    false => merges
                        .iter()
                        .any(|name| find(refs, name).is_some_and(|far| far.name == way.far.name)),
                };
                if is_wanted {
                    way.role = Role::Merge;
                }
                add(way);
            }
            for name in &merges {
                if let Some(far) = find(refs, name)
                    && remote.kept_as(&far.name).is_none()
                {
                    add(Way {
                        far: far.clone(),
                        to: None,
                        is_forced: false,
                        role: Role::Merge,
                    });
                }
            }
        } else {
            let Some(far) = refs
                .iter()
                .find(|far| far.name == "HEAD" && !far.id.is_null())
            else {
                return fatal("couldn't find remote ref HEAD");
            };
            add(Way {
                far: far.clone(),
                to: None,
                is_forced: false,
                role: Role::Merge,
            });
        }
        if self.tags == Tags::All {
            for far in refs.iter().filter(|far| far.name.starts_with("refs/tags/")) {
                add(Way {
                    far: far.clone(),
                    to: Some(far.name.clone()),
                    is_forced: self.is_forced,
                    role: Role::NotMerge,
                });
            }
        }
        // One place cannot get two different things.
        for (at, way) in ways.iter().enumerate() {
            let same = ways[..at]
                .iter()
                .find(|one| one.to.is_some() && one.to == way.to);
            if let Some(same) = same {
                return fatal(format!(
                    "Cannot fetch both {} and {} to {}",
                    same.far.name,
                    way.far.name,
                    way.to.as_deref().unwrap_or_default()
                ));
            }
        }
        Ok(ways)
    }

    /// Tags that are not here, but whose commit is or comes now.
    fn fitting_tags(git: &Git, refs: &[Far], coming: &[ObjectId]) -> Vec<Way> {
        let mut found = Vec::new();
        for far in refs.iter().filter(|far| far.name.starts_with("refs/tags/")) {
            let is_there = |id: ObjectId| coming.contains(&id) || git.repo.has_object(id);
            if git.reference(&far.name).is_none()
                && (is_there(far.peeled.unwrap_or(far.id)) || is_there(far.id))
            {
                found.push(Way {
                    far: far.clone(),
                    to: Some(far.name.clone()),
                    is_forced: false,
                    role: Role::NotMerge,
                });
            }
        }
        found
    }

    /// Fetches from one repository.
    pub fn from(&self, git: &Git, remote: &Remote) -> Result {
        let settings = Settings::of(git);
        let mut wire = Wire::open(
            remote.url(),
            Service::Upload,
            &settings,
            self.program.as_deref(),
        )?;
        let mut starts: Vec<String> = Vec::new();
        let configured = self.refmap.as_ref().unwrap_or(&remote.fetch);
        let specs = if self.specs.is_empty() {
            configured
        } else {
            &self.specs
        };
        for spec in specs.iter().filter(|spec| !spec.is_negative) {
            match spec.from.split_once('*') {
                Some((start, _)) => starts.push(start.to_owned()),
                None if spec.from.starts_with("refs/") => starts.push(spec.from.clone()),
                None => {
                    let from = if spec.from.is_empty() {
                        "HEAD"
                    } else {
                        &spec.from
                    };
                    for start in ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
                        starts.push(format!("{start}{from}"));
                    }
                }
            }
        }
        if self.tags != Tags::None {
            starts.push("refs/tags/".into());
        }
        if self.specs.is_empty() {
            starts.push("HEAD".into());
            if let Some(branch) = git.branch()? {
                starts.extend(settings.all(&format!("branch.{branch}.merge")));
            }
        }
        let refs = wire.list(&starts)?;
        let ways = self.ways(git, remote, &refs)?;
        if let Some(branch) = git.branch()?.filter(|_| !self.may_update_head) {
            let name = format!("refs/heads/{branch}");
            let is_bare = git.repo.workdir().is_none();
            if !is_bare && ways.iter().any(|way| way.to.as_ref() == Some(&name)) {
                let place = git
                    .repo
                    .workdir()
                    .map(|place| place.canonicalize())
                    .transpose()?;
                let place = place.unwrap_or_default();
                return fatal(format!(
                    "refusing to fetch into branch '{name}' checked out at '{}'",
                    place.display()
                ));
            }
        }
        let url = shown(remote.url(), true);
        let columns = std::env::var("COLUMNS")
            .ok()
            .and_then(|text| text.parse().ok());
        let columns: usize = columns.unwrap_or(80);
        let mut table = Table {
            url: &url,
            width: 10,
            has_head: false,
            is_quiet: self.is_quiet,
        };
        if self.prunes {
            let mut specs = if self.specs.is_empty() {
                remote.fetch.clone()
            } else {
                self.specs.clone()
            };
            if self.prunes_tags {
                specs.push(Spec::read("+refs/tags/*:refs/tags/*")?);
            }
            for name in Self::gone(git, &specs, &refs)? {
                if !self.is_dry {
                    git.remove_reference(&name)?;
                }
                table.line('-', "[deleted]", "(none)", short(&name), "");
                if git.references("refs/remotes/")?.is_empty() {
                    continue;
                }
                let head = format!("refs/remotes/{}/HEAD", remote.name);
                if crate::remotes::leads_to(git, &head).as_deref() == Some(&name) {
                    eprintln!("   ({head} has become dangling)");
                }
            }
        }
        let mut head_text = String::new();
        let mut is_refused = false;
        let mut take = |ways: Vec<Way>, table: &mut Table| -> Result {
            for way in &ways {
                let to = way.to.as_deref().unwrap_or("");
                let is_same = !to.is_empty() && git.reference(to) == Some(way.far.id);
                let (from, to) = (short(&way.far.name).len(), short(to).len());
                if (self.is_verbose || !is_same) && 25 + from + to < columns {
                    table.width = table.width.max(from);
                }
            }
            for role in [Role::Merge, Role::NotMerge, Role::Aside] {
                for way in ways.iter().filter(|way| way.role == role) {
                    if role != Role::Aside {
                        head_text += &head_line(way, &url);
                    }
                    is_refused |= !self.store(git, way, table)?;
                }
            }
            Ok(())
        };
        let mut ways = ways;
        let follows = self.tags == Tags::Fitting && ways.iter().any(|way| way.to.is_some());
        if follows {
            let coming: Vec<ObjectId> = ways.iter().map(|way| way.far.id).collect();
            for way in Self::fitting_tags(git, &refs, &coming) {
                if !ways.iter().any(|one| one.to == way.to) {
                    ways.push(way);
                }
            }
        }
        let mut wanted: Vec<ObjectId> = ways.iter().map(|way| way.far.id).collect();
        wanted.sort();
        wanted.dedup();
        if self.depth.is_usual() {
            wanted.retain(|id| !git.repo.has_object(*id));
        }
        if !wanted.is_empty() {
            let is_quiet = self.is_quiet || !is_watched();
            get_objects(
                git,
                &mut wire,
                &wanted,
                &refs,
                &self.depth,
                is_quiet,
                follows,
            )?;
        }
        let first = ways.clone();
        take(ways, &mut table)?;
        if follows {
            // Now more commits are here, and with them more tags fit.
            let mut more = Self::fitting_tags(git, &refs, &[]);
            more.retain(|way| !first.iter().any(|one| one.to == way.to));
            let mut wanted: Vec<ObjectId> = more.iter().map(|way| way.far.id).collect();
            wanted.retain(|id| !git.repo.has_object(*id));
            if !wanted.is_empty() {
                if wire.version < 2 && !wire.is_web() {
                    // The program there ends after it gave something.
                    let program = self.program.as_deref();
                    wire = Wire::open(remote.url(), Service::Upload, &settings, program)?;
                }
                get_objects(
                    git,
                    &mut wire,
                    &wanted,
                    &refs,
                    &Depth::default(),
                    true,
                    false,
                )?;
            }
            take(more, &mut table)?;
        }
        wire.close();
        if self.writes_head && !self.is_dry {
            let before = match self.appends {
                true => std::fs::read(git.own("FETCH_HEAD")).unwrap_or_default(),
                false => Vec::new(),
            };
            git.write_own("FETCH_HEAD", [&before[..], head_text.as_bytes()].concat())?;
        }
        if self.sets_upstream {
            let merges: Vec<&Way> = first.iter().filter(|way| way.role == Role::Merge).collect();
            match (&merges[..], git.branch()?) {
                ([way], Some(branch)) if way.far.name.starts_with("refs/heads/") => {
                    git.set_config(&format!("branch.{branch}.remote"), &remote.name)?;
                    git.set_config(&format!("branch.{branch}.merge"), &way.far.name)?;
                }
                (_, None) => eprintln!(
                    "warning: could not set upstream of HEAD to {} when it does not point to any branch.",
                    remote.name
                ),
                _ => eprintln!(
                    "warning: no source branch found;\nyou need to specify exactly one branch with the --set-upstream option"
                ),
            }
        }
        match is_refused {
            true => Err(Stop::Status(1)),
            false => Ok(()),
        }
    }

    /// Moves a reference here. Says whether that was possible.
    fn store(&self, git: &Git, way: &Way, table: &mut Table) -> Result<bool> {
        let from = short(&way.far.name);
        let id = way.far.id;
        let Some(name) = &way.to else {
            let kind = match kind_of(&way.far.name) {
                "" | "ref" => "branch",
                kind => kind,
            };
            table.line('*', kind, from, "FETCH_HEAD", "");
            return Ok(true);
        };
        let to = short(name);
        let action = crate::sequence::action("fetch");
        let set = |what: &str| -> Result<bool> {
            if !self.is_dry {
                git.move_to(name, id, &format!("{action}: {what}"))?;
            }
            Ok(true)
        };
        let Some(old) = git.reference(name) else {
            let kind = if way.far.name.starts_with("refs/tags/") {
                ("[new tag]", "storing tag")
            } else if way.far.name.starts_with("refs/heads/") {
                ("[new branch]", "storing head")
            } else {
                ("[new ref]", "storing ref")
            };
            table.line('*', kind.0, from, to, "");
            return set(kind.1);
        };
        if old == id {
            if self.is_verbose {
                table.line('=', "[up to date]", from, to, "");
            }
            return Ok(true);
        }
        if name.starts_with("refs/tags/") {
            if !way.is_forced {
                table.line('!', "[rejected]", from, to, "would clobber existing tag");
                return Ok(false);
            }
            table.line('t', "[tag update]", from, to, "");
            return set("updating tag");
        }
        let commits = (git.peel(old), git.peel(id));
        let is_forward = match commits {
            (Ok(old), Ok(id)) => git.is_ancestor(old, id).unwrap_or(false),
            _ => false,
        };
        let (one, other) = (git.short(old), git.short(id));
        if is_forward {
            table.line(' ', &format!("{one}..{other}"), from, to, "");
            return set("fast-forward");
        }
        if way.is_forced {
            table.line('+', &format!("{one}...{other}"), from, to, "forced update");
            return set("forced-update");
        }
        table.line('!', "[rejected]", from, to, "non-fast-forward");
        Ok(false)
    }
}

fn kind_of(name: &str) -> &'static str {
    let kinds = [
        ("refs/heads/", "branch"),
        ("refs/tags/", "tag"),
        ("refs/remotes/", "remote-tracking branch"),
    ];
    if name == "HEAD" {
        return "";
    }
    let found = kinds.iter().find(|(start, _)| name.starts_with(start));
    found.map_or("ref", |(_, kind)| kind)
}

/// A line of `FETCH_HEAD`.
fn head_line(way: &Way, url: &str) -> String {
    let name = &way.far.name;
    let note = match kind_of(name) {
        "" => url.to_owned(),
        "ref" => format!("'{name}' of {url}"),
        kind => format!("{kind} '{}' of {url}", short(name)),
    };
    let role = if way.role == Role::Merge {
        ""
    } else {
        "not-for-merge"
    };
    format!("{}\t{role}\t{note}\n", way.far.id)
}

/// The options of `fetch`, which `pull` has as well.
pub const OPTIONS: &str = "v/verbose q/quiet /all /set-upstream a/append /atomic /upload-pack= \
    f/force m/multiple t/tags n/!no-tags j/jobs= /prefetch p/prune P/prune-tags \
    /recurse-submodules? /dry-run /write-fetch-head k/keep u/update-head-ok /progress /depth= \
    /shallow-since= /shallow-exclude= /deepen= /unshallow /refetch /update-shallow /refmap= \
    o/server-option= 4/ipv4 6/ipv6 /negotiation-tip= /negotiate-only /filter= /auto-maintenance \
    /auto-gc /show-forced-updates /write-commit-graph /stdin /porcelain";

const KNOWN: Known = Known {
    usage: "git fetch [<options>] [<repository> [<refspec>...]]
   or: git fetch [<options>] <group>
   or: git fetch --multiple [<options>] [(<repository> | <group>)...]
   or: git fetch --all [<options>]",
    options: OPTIONS,
    style: Style::Usual,
};

/// Reads references that are asked for, among them `tag <name>`.
pub fn read_specs(words: &[String]) -> Result<Vec<Spec>> {
    let mut specs = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if word == "tag" {
            let Some(name) = words.next() else {
                return fatal("you need to specify a tag name");
            };
            specs.push(Spec::read(&format!("refs/tags/{name}:refs/tags/{name}"))?);
        } else {
            specs.push(Spec::read(word)?);
        }
    }
    Ok(specs)
}

impl Fetch {
    pub fn read(git: &Git, words: &Words, remote: &Remote, specs: &[String]) -> Result<Self> {
        let own = |key: &str| git.setting(&format!("remote.{}.{key}", remote.name));
        let is_true = |text: String| matches!(text.as_str(), "true" | "yes" | "on" | "1");
        let tags = match (
            words.state("tags"),
            words.has("no-tags"),
            own("tagOpt").as_deref(),
        ) {
            (_, true, _) | (Some(false), ..) => Tags::None,
            (Some(true), ..) => Tags::All,
            (_, _, Some("--tags")) if specs.is_empty() => Tags::All,
            (_, _, Some("--no-tags")) => Tags::None,
            _ => Tags::Fitting,
        };
        let either = |name: &str, own: Option<String>, all: &str| {
            words
                .state(name)
                .or(own.map(is_true))
                .unwrap_or_else(|| git.flag(all, false))
        };
        if let Some(filter) = words.value("filter") {
            eprintln!("warning: filtering with '{filter}' is not supported, ignoring");
        }
        let refmap: Vec<&str> = words.values("refmap").collect();
        let refmap = (!refmap.is_empty()).then(|| {
            let words = refmap.iter().filter(|word| !word.is_empty());
            words
                .map(|word| Spec::read(word))
                .collect::<Result<Vec<_>>>()
        });
        Ok(Self {
            specs: read_specs(specs)?,
            tags,
            depth: Depth::read(words)?,
            is_quiet: words.has("quiet"),
            is_verbose: words.has("verbose"),
            is_forced: words.has("force"),
            is_dry: words.has("dry-run"),
            prunes: either("prune", own("prune"), "fetch.prune"),
            prunes_tags: either("prune-tags", own("pruneTags"), "fetch.pruneTags"),
            appends: words.has("append"),
            writes_head: words.state("write-fetch-head") != Some(false),
            may_update_head: words.has("update-head-ok"),
            sets_upstream: words.has("set-upstream"),
            refmap: refmap.transpose()?,
            program: words
                .value("upload-pack")
                .map(str::to_owned)
                .or_else(|| own("uploadpack")),
        })
    }
}

/// `git fetch`
pub fn run(words: &[String]) -> Result {
    if std::env::var_os("GIT_REFLOG_ACTION").is_none() {
        let mut action = "fetch".to_owned();
        for word in words {
            action += &format!(" {}", shown(word, false));
        }
        set_action(&action);
    }
    let mut words = KNOWN.read(words)?;
    if words.has("stdin") {
        for line in std::io::stdin().lines() {
            words.operands.push(line?);
        }
    }
    let git = Git::open()?;
    if words.has("unshallow") && !git.repo.is_shallow()? {
        return fatal("--unshallow on a complete repository does not make sense");
    }
    let mut remotes: Vec<String> = Vec::new();
    let mut specs: &[String] = &[];
    let group = |name: &String| -> Option<Vec<String>> {
        let known = git.setting(&format!("remotes.{name}"))?;
        Some(known.split_whitespace().map(str::to_owned).collect())
    };
    let is_all = words
        .state("all")
        .unwrap_or_else(|| words.operands.is_empty() && git.flag("fetch.all", false));
    if is_all {
        if !words.operands.is_empty() {
            return fatal("fetch --all does not take a repository argument");
        }
        remotes = git.remote_names();
    } else if words.has("multiple") {
        for name in &words.operands {
            remotes.extend(group(name).unwrap_or(vec![name.clone()]));
        }
    } else if let [name, rest @ ..] = &words.operands[..] {
        match group(name).filter(|_| rest.is_empty()) {
            Some(group) => remotes = group,
            None => remotes.push(name.clone()),
        }
        specs = rest;
    } else {
        let name = git.usual_remote()?;
        // Nothing is wrong when there is nothing to fetch from.
        if name == "origin" && !git.remote(&name)?.is_named {
            return Ok(());
        }
        remotes.push(name);
    }
    let is_one = remotes.len() == 1 && !is_all && !words.has("multiple");
    let mut has_failed = false;
    for (at, name) in remotes.iter().enumerate() {
        let remote = git.remote(name)?;
        let mut fetch = Fetch::read(&git, &words, &remote, specs)?;
        fetch.appends |= at > 0;
        if is_one {
            return fetch.from(&git, &remote);
        }
        if !fetch.is_quiet && remotes.len() > 1 {
            println!("Fetching {name}");
        }
        if let Err(stop) = fetch.from(&git, &remote) {
            stop.report();
            eprintln!("error: could not fetch {name}");
            has_failed = true;
        }
    }
    match has_failed {
        true => Err(Stop::Status(1)),
        false => Ok(()),
    }
}

/// Sets what the log of references says about this program and those that it starts.
pub fn set_action(action: &str) {
    // SAFETY: No other thread runs yet that could read the variables.
    unsafe { std::env::set_var("GIT_REFLOG_ACTION", action) };
}

/// `git ls-remote`
pub fn list(words: &[String]) -> Result {
    let known = Known {
        usage: "git ls-remote [--branches] [--tags] [--refs] [--upload-pack=<exec>]
              [-q | --quiet] [--exit-code] [--get-url] [--sort=<key>]
              [--symref] [<repository> [<patterns>...]]",
        options: "q/quiet /upload-pack= t/tags b/branches h/heads /refs /get-url /sort= \
                  /exit-code /symref o/server-option=",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open().ok();
    let (name, patterns) = match &words.operands[..] {
        [name, patterns @ ..] => (name.clone(), patterns),
        [] => match &git {
            Some(git) => (git.usual_remote()?, &[][..]),
            None => return fatal("No remote configured to list refs from."),
        },
    };
    let settings = Settings::here();
    let remote = match &git {
        Some(git) => git.remote(&name)?,
        None => Remote {
            urls: vec![settings.address(&name, false)],
            name: name.clone(),
            ..Remote::default()
        },
    };
    if words.operands.is_empty() && !remote.is_named {
        return fatal("No remote configured to list refs from.");
    }
    if words.has("get-url") {
        println!("{}", remote.url());
        return Ok(());
    }
    let mut starts = Vec::new();
    if words.has("tags") {
        starts.push("refs/tags/".to_owned());
    }
    if words.has("branches") || words.has("heads") {
        starts.push("refs/heads/".into());
    }
    let mut wire = Wire::open(
        remote.url(),
        Service::Upload,
        &settings,
        words.value("upload-pack"),
    )?;
    let refs = wire.list(&starts)?;
    wire.close();
    if words.operands.is_empty() && !words.has("quiet") {
        eprintln!("From {}", shown(remote.url(), false));
    }
    let mut lines = Vec::new();
    for far in refs.iter().filter(|far| !far.id.is_null()) {
        let is_chosen = starts.is_empty() || starts.iter().any(|start| far.name.starts_with(start));
        if !is_chosen || words.has("refs") && !far.name.starts_with("refs/") {
            continue;
        }
        lines.push((far.name.clone(), far.id, far.leads_to.clone()));
        if let Some(id) = far.peeled.filter(|_| !words.has("refs")) {
            lines.push((format!("{}^{{}}", far.name), id, None));
        }
    }
    lines.retain(|(name, ..)| {
        let full = format!("/{name}");
        patterns.is_empty()
            || patterns.iter().any(|pattern| {
                // A pattern fits the end of a name, but only whole parts of it.
                let glob = format!("*/{pattern}");
                gix::glob::wildmatch(
                    glob.as_bytes().as_bstr(),
                    full.as_bytes().as_bstr(),
                    gix::glob::wildmatch::Mode::empty(),
                )
            })
    });
    match words.value("sort") {
        Some("refname") => lines.sort(),
        Some("-refname") => {
            lines.sort();
            lines.reverse();
        }
        Some("version:refname" | "v:refname") => {
            lines.sort_by_key(|one| crate::references::version_key(&one.0));
        }
        Some("-version:refname" | "-v:refname") => {
            lines.sort_by_key(|one| crate::references::version_key(&one.0));
            lines.reverse();
        }
        Some(key) => return fatal(format!("unknown field name: {key}")),
        None => {}
    }
    for (name, id, leads_to) in &lines {
        if let Some(target) = leads_to.as_ref().filter(|_| words.has("symref")) {
            println!("ref: {target}\t{name}");
        }
        println!("{id}\t{name}");
    }
    match lines.is_empty() && words.has("exit-code") {
        true => Err(Stop::Status(2)),
        false => Ok(()),
    }
}
