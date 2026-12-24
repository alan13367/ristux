//! The other side of `fetch` and `push`: `git upload-pack` gives objects away, and
//! `git receive-pack` takes them in. Other computers start them through SSH.

use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, BufReader, Read, Write},
    process::Stdio,
};

use gix::{
    ObjectId,
    bstr::{BStr, ByteSlice},
    objs::Kind,
};

use crate::{
    meter::Meter,
    remotes::leads_to,
    repository::{Git, Head},
    stop::{Result, fatal},
    wire::{LARGEST, OWN_VARIABLES, Packet, Service, Steady, own_command, put},
};

/// Sends content in packets that can also carry messages.
struct Band<'a> {
    output: &'a mut dyn Write,
    kind: u8,
    buffer: Vec<u8>,
}

impl<'a> Band<'a> {
    fn new(output: &'a mut dyn Write, kind: u8) -> Self {
        Self {
            output,
            kind,
            buffer: vec![kind],
        }
    }
}

impl Write for Band<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = data.len().min(LARGEST - self.buffer.len());
        self.buffer.extend_from_slice(&data[..count]);
        if self.buffer.len() == LARGEST {
            self.flush()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buffer.len() > 1 {
            put(self.output, &self.buffer)?;
            self.buffer.clear();
            self.buffer.push(self.kind);
        }
        self.output.flush()
    }
}

fn open(words: &[String], service: Service) -> Result<(Git, bool)> {
    let mut place = None;
    let mut is_strict = false;
    let mut advertises = false;
    for word in words {
        match word.as_str() {
            "--strict" => is_strict = true,
            "--no-strict" => is_strict = false,
            "--stateless-rpc" => {}
            "--advertise-refs" | "--http-backend-info-refs" => advertises = true,
            "--self-test" => {}
            word if word.starts_with("--timeout=") => {}
            word if word.starts_with('-') && place.is_none() => {
                return fatal(format!("unknown option '{word}'"));
            }
            word => place = Some(word.to_owned()),
        }
    }
    let Some(place) = place else {
        eprintln!("usage: git-{} [--[no-]strict] <directory>", service.name());
        return Err(crate::stop::Stop::Status(129));
    };
    let home = std::env::var("HOME").unwrap_or_default();
    let path = match place.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None if place == "~" => home,
        None => place.clone(),
    };
    let Some(found) = crate::init::find_here(&path, is_strict) else {
        return fatal(format!("'{place}' does not appear to be a git repository"));
    };
    Ok((Git::at(&found)?, advertises))
}

/// All references with `HEAD` first, if it leads somewhere.
fn all_references(git: &Git) -> Result<Vec<(String, ObjectId)>> {
    let mut refs = Vec::new();
    if let Some(id) = git.head()?.id() {
        refs.push(("HEAD".to_owned(), id));
    }
    refs.extend(git.references("refs/")?);
    Ok(refs)
}

fn peeled(git: &Git, id: ObjectId) -> Result<Option<ObjectId>> {
    Ok(match git.kind(id)? {
        Kind::Tag => Some(git.peel(id)?),
        _ => None,
    })
}

/// A request for objects.
#[derive(Default)]
struct Wanted {
    wants: Vec<ObjectId>,
    /// What both sides have.
    common: Vec<ObjectId>,
    /// Where the history of the other side ends.
    ends: HashSet<ObjectId>,
    depth: Option<usize>,
    is_more: bool,
    since: Option<i64>,
    without: Vec<String>,
    with_tags: bool,
    has_deltas: bool,
}

impl Wanted {
    fn take(&mut self, git: &Git, line: &str) -> Result {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        let id = || ObjectId::from_hex(rest.as_bytes());
        match word {
            "want" => match id() {
                Ok(id) if git.repo.has_object(id) => self.wants.push(id),
                _ => return fatal(format!("upload-pack: not our ref {rest}")),
            },
            "shallow" => self.ends.extend(id()),
            "deepen" => self.depth = rest.parse().ok(),
            "deepen-since" => self.since = rest.parse().ok(),
            "deepen-not" => self.without.push(rest.to_owned()),
            "deepen-relative" => self.is_more = true,
            "include-tag" => self.with_tags = true,
            "ofs-delta" => self.has_deltas = true,
            _ => {}
        }
        Ok(())
    }

    fn is_limited(&self) -> bool {
        self.depth.is_some() || self.since.is_some() || !self.without.is_empty()
    }

    /// The commits to send when the history is not complete, those where it ends, and those
    /// where it does not end any more.
    fn limited(&self, git: &Git) -> Result<(Vec<ObjectId>, Vec<ObjectId>, Vec<ObjectId>)> {
        let mut hidden = HashSet::new();
        for name in &self.without {
            let Some(id) = git.find(name) else {
                return fatal(format!("upload-pack: ambiguous deepen-not: {name}"));
            };
            let mut left = vec![git.peel(id)?];
            while let Some(id) = left.pop() {
                if hidden.insert(id) {
                    left.extend(git.info(id)?.parents);
                }
            }
        }
        let own: HashSet<ObjectId> = match git.repo.shallow_commits()? {
            Some(ids) => ids.iter().copied().collect(),
            None => HashSet::new(),
        };
        let mut depth = self.depth.unwrap_or(usize::MAX);
        let mut starts = Vec::new();
        for id in &self.wants {
            let id = git.peel(*id)?;
            if git.kind(id)? == Kind::Commit {
                starts.push(id);
            }
        }
        if self.is_more && !self.ends.is_empty() {
            // The new ones are counted from where the history ended.
            starts.extend(self.ends.iter().filter(|id| git.repo.has_object(**id)));
            depth = depth.saturating_add(1);
        }
        let mut depths: HashMap<ObjectId, usize> = HashMap::new();
        let mut level: Vec<ObjectId> = starts;
        let mut count = 1;
        let mut ends = Vec::new();
        while !level.is_empty() {
            let mut next = Vec::new();
            for id in level {
                if depths.contains_key(&id) {
                    continue;
                }
                depths.insert(id, count);
                let mut is_end = own.contains(&id);
                if !is_end {
                    for parent in git.info(id)?.parents {
                        let is_old = match self.since {
                            Some(since) => git.info(parent)?.time < since,
                            None => false,
                        };
                        if count >= depth || is_old || hidden.contains(&parent) {
                            is_end = true;
                        } else {
                            next.push(parent);
                        }
                    }
                }
                if is_end {
                    ends.push(id);
                }
            }
            level = next;
            count += 1;
        }
        ends.retain(|id| {
            let parents = git.info(*id).map(|info| info.parents).unwrap_or_default();
            parents.is_empty() || !parents.iter().all(|parent| depths.contains_key(parent))
        });
        let grown = self
            .ends
            .iter()
            .filter(|id| depths.contains_key(*id) && !ends.contains(id));
        let grown = grown.copied().collect();
        Ok((depths.into_keys().collect(), ends, grown))
    }

    /// Writes the objects.
    fn send(&self, git: &Git, limited: Option<&[ObjectId]>, output: &mut dyn Write) -> Result {
        let mut objects = match limited {
            None if self.ends.is_empty() => git.objects_between(&self.wants, &self.common)?,
            commits => {
                // The other side has commits without their parents, so only what it surely has
                // counts: the files of its commits at the end.
                let chosen: Vec<ObjectId> = match commits {
                    Some(commits) => commits.to_vec(),
                    None => {
                        let mut found = Vec::new();
                        let mut left = self.wants.clone();
                        let mut seen = HashSet::new();
                        while let Some(id) = left.pop() {
                            let id = git.peel(id)?;
                            if seen.insert(id) {
                                found.push(id);
                                left.extend(git.info(id)?.parents);
                            }
                        }
                        found
                    }
                };
                let mut known = HashSet::new();
                let mut left = self.common.clone();
                while let Some(id) = left.pop() {
                    if git.repo.has_object(id) && known.insert(id) && !self.ends.contains(&id) {
                        left.extend(git.info(id)?.parents);
                    }
                }
                let new: Vec<ObjectId> = chosen
                    .into_iter()
                    .filter(|id| !known.contains(id))
                    .collect();
                let known: Vec<ObjectId> = known.into_iter().collect();
                let mut found = new.clone();
                for id in &self.wants {
                    if git.kind(*id)? == Kind::Tag {
                        found.push(*id);
                    }
                }
                found.extend(git.objects_of(&new, &known)?.into_iter().map(|one| one.0));
                found
            }
        };
        if self.with_tags {
            let sent: HashSet<ObjectId> = objects.iter().copied().collect();
            for (_, id) in git.references("refs/tags/")? {
                if let Some(commit) = peeled(git, id)?
                    && sent.contains(&commit)
                    && !sent.contains(&id)
                {
                    objects.push(id);
                }
            }
        }
        git.write_pack(objects, output, &Meter::new(false))
    }
}

/// `git upload-pack`
pub fn upload(words: &[String]) -> Result {
    let _steady = Steady::new();
    let (git, _) = open(words, Service::Upload)?;
    if words.iter().any(|word| word == "--self-test") {
        // The checks of the system look whether a pack can be made.
        let refs = all_references(&git)?;
        let wants: Vec<ObjectId> = refs.iter().map(|one| one.1).collect();
        let objects = git.objects_between(&wants, &[])?;
        let mut pack = Vec::new();
        git.write_pack(objects, &mut pack, &Meter::new(false))?;
        println!(
            "git-upload-pack-self-test-ok refs={} bytes={}",
            refs.len(),
            pack.len()
        );
        return Ok(());
    }
    let mut input = BufReader::with_capacity(1 << 16, io::stdin());
    let mut output = io::BufWriter::with_capacity(1 << 16, io::stdout());
    let protocol = std::env::var("GIT_PROTOCOL").unwrap_or_default();
    let result = match protocol.split(':').any(|part| part == "version=2") {
        true => serve_newest(&git, &mut input, &mut output),
        false => serve_old(&git, &mut input, &mut output),
    };
    match result {
        Err(crate::stop::Stop::Fatal(why)) => {
            // The other side has to hear it as well.
            let _ = put(&mut output, format!("ERR {why}").as_bytes());
            let _ = output.flush();
            fatal(why)
        }
        result => result.and(Ok(output.flush()?)),
    }
}

fn serve_newest(git: &Git, input: &mut dyn BufRead, output: &mut dyn Write) -> Result {
    let agent = format!("agent=git/{}", crate::VERSION);
    let abilities = [
        "version 2",
        &agent,
        "ls-refs=unborn",
        "fetch=shallow",
        "object-format=sha1",
    ];
    for ability in abilities {
        put(output, format!("{ability}\n").as_bytes())?;
    }
    output.write_all(b"0000")?;
    output.flush()?;
    loop {
        let mut command = String::new();
        let mut arguments = Vec::new();
        let mut is_inside = false;
        loop {
            match Packet::read(input)? {
                Some(Packet::Data(line)) => {
                    let line = line.trim_end().to_str_lossy().into_owned();
                    match line.strip_prefix("command=") {
                        Some(name) => command = name.to_owned(),
                        None if is_inside => arguments.push(line),
                        None => {}
                    }
                }
                Some(Packet::Between) => is_inside = true,
                Some(_) => break,
                None => return Ok(()),
            }
        }
        match command.as_str() {
            "" => return Ok(()),
            "ls-refs" => list(git, &arguments, output)?,
            "fetch" => give(git, &arguments, output)?,
            other => return fatal(format!("unknown command '{other}'")),
        }
        output.flush()?;
    }
}

fn list(git: &Git, arguments: &[String], output: &mut dyn Write) -> Result {
    let has = |name: &str| arguments.iter().any(|one| one == name);
    let starts: Vec<&str> = arguments
        .iter()
        .filter_map(|one| one.strip_prefix("ref-prefix "))
        .collect();
    let is_wanted =
        |name: &str| starts.is_empty() || starts.iter().any(|start| name.starts_with(start));
    if let Head::Branch(name, None) = git.head()?
        && has("unborn")
        && is_wanted("HEAD")
    {
        put(
            output,
            format!("unborn HEAD symref-target:refs/heads/{name}\n").as_bytes(),
        )?;
    }
    for (name, id) in all_references(git)? {
        if !is_wanted(&name) {
            continue;
        }
        let mut line = format!("{id} {name}");
        if has("symrefs") {
            let target = match (&name[..], git.head()?) {
                ("HEAD", Head::Branch(branch, _)) => Some(format!("refs/heads/{branch}")),
                ("HEAD", _) => None,
                _ => leads_to(git, &name),
            };
            if let Some(target) = target {
                line += &format!(" symref-target:{target}");
            }
        }
        if let Some(id) = peeled(git, id)?.filter(|_| has("peel")) {
            line += &format!(" peeled:{id}");
        }
        put(output, format!("{line}\n").as_bytes())?;
    }
    Ok(output.write_all(b"0000")?)
}

/// Whether all that is wanted builds on what both sides have.
fn is_enough(git: &Git, wanted: &Wanted) -> Result<bool> {
    if wanted.common.is_empty() {
        return Ok(false);
    }
    for want in &wanted.wants {
        let want = git.peel(*want)?;
        let mut is_reached = false;
        for id in &wanted.common {
            if git.kind(want)? != Kind::Commit || git.is_ancestor(*id, want)? {
                is_reached = true;
                break;
            }
        }
        if !is_reached {
            return Ok(false);
        }
    }
    Ok(true)
}

fn give(git: &Git, arguments: &[String], output: &mut dyn Write) -> Result {
    let mut wanted = Wanted::default();
    let mut is_done = false;
    let mut has_haves = false;
    for line in arguments {
        if line == "done" {
            is_done = true;
        } else if let Some(id) = line.strip_prefix("have ") {
            has_haves = true;
            if let Ok(id) = ObjectId::from_hex(id.as_bytes())
                && git.repo.has_object(id)
            {
                wanted.common.push(id);
            }
        } else {
            wanted.take(git, line)?;
        }
    }
    if !is_done {
        if !has_haves {
            // Nothing is there on the other side.
            is_done = true;
        } else {
            put(output, b"acknowledgments\n")?;
            if wanted.common.is_empty() {
                put(output, b"NAK\n")?;
            }
            for id in &wanted.common {
                put(output, format!("ACK {id}\n").as_bytes())?;
            }
            is_done = is_enough(git, &wanted)?;
            if is_done {
                put(output, b"ready\n")?;
                output.write_all(b"0001")?;
            }
        }
    }
    if !is_done {
        return Ok(output.write_all(b"0000")?);
    }
    let mut chosen = None;
    if wanted.is_limited() {
        let (commits, ends, grown) = wanted.limited(git)?;
        put(output, b"shallow-info\n")?;
        for id in ends.iter().filter(|id| !wanted.ends.contains(*id)) {
            put(output, format!("shallow {id}").as_bytes())?;
        }
        for id in &grown {
            put(output, format!("unshallow {id}").as_bytes())?;
        }
        output.write_all(b"0001")?;
        chosen = Some(commits);
    }
    put(output, b"packfile\n")?;
    let mut band = Band::new(output, 1);
    wanted.send(git, chosen.as_deref(), &mut band)?;
    band.flush()?;
    drop(band);
    Ok(output.write_all(b"0000")?)
}

/// Sends all references, as servers did it first.
fn advertise(git: &Git, abilities: &str, output: &mut dyn Write, with_head: bool) -> Result {
    let mut refs = all_references(git)?;
    if !with_head {
        refs.retain(|one| one.0 != "HEAD");
    }
    let zeros = ObjectId::null(gix::hash::Kind::Sha1);
    if refs.is_empty() {
        put(
            output,
            format!("{zeros} capabilities^{{}}\0{abilities}\n").as_bytes(),
        )?;
    }
    for (at, (name, id)) in refs.iter().enumerate() {
        let end = if at == 0 {
            format!("\0{abilities}")
        } else {
            String::new()
        };
        put(output, format!("{id} {name}{end}\n").as_bytes())?;
        if let Some(id) = peeled(git, *id)?.filter(|_| with_head) {
            put(output, format!("{id} {name}^{{}}\n").as_bytes())?;
        }
    }
    output.write_all(b"0000")?;
    Ok(output.flush()?)
}

fn serve_old(git: &Git, input: &mut dyn BufRead, output: &mut dyn Write) -> Result {
    let mut abilities = "multi_ack_detailed multi_ack thin-pack side-band side-band-64k ofs-delta \
                         shallow deepen-since deepen-not deepen-relative no-progress include-tag"
        .to_owned();
    if let Head::Branch(name, Some(_)) = git.head()? {
        abilities += &format!(" symref=HEAD:refs/heads/{name}");
    }
    abilities += &format!(" object-format=sha1 agent=git/{}", crate::VERSION);
    advertise(git, &abilities, output, true)?;
    let mut wanted = Wanted::default();
    let mut chosen: Vec<String> = Vec::new();
    while let Some(Packet::Data(line)) = Packet::read(input)? {
        let line = line.trim_end().to_str_lossy().into_owned();
        let mut words = line.splitn(3, ' ');
        if chosen.is_empty() && line.starts_with("want ") {
            let (word, id) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            let more = words.next().unwrap_or("");
            chosen = more.split_ascii_whitespace().map(str::to_owned).collect();
            for one in &chosen {
                if matches!(
                    one.as_str(),
                    "include-tag" | "deepen-relative" | "ofs-delta"
                ) {
                    wanted.take(git, one)?;
                }
            }
            wanted.take(git, &format!("{word} {id}"))?;
            if chosen.is_empty() {
                chosen.push(String::new());
            }
        } else {
            wanted.take(git, &line)?;
        }
    }
    if wanted.wants.is_empty() {
        return Ok(());
    }
    let mut commits = None;
    if wanted.is_limited() {
        let (all, ends, grown) = wanted.limited(git)?;
        for id in ends.iter().filter(|id| !wanted.ends.contains(*id)) {
            put(output, format!("shallow {id}").as_bytes())?;
        }
        for id in &grown {
            put(output, format!("unshallow {id}").as_bytes())?;
        }
        output.write_all(b"0000")?;
        output.flush()?;
        commits = Some(all);
    }
    let has = |name: &str| chosen.iter().any(|one| one == name);
    let (is_detailed, is_multiple) = (has("multi_ack_detailed"), has("multi_ack"));
    let mut is_ready = false;
    loop {
        match Packet::read(input)? {
            Some(Packet::Data(line)) => {
                let line = line.trim_end().to_str_lossy().into_owned();
                if line == "done" {
                    match wanted.common.last().filter(|_| is_detailed || is_multiple) {
                        Some(last) => put(output, format!("ACK {last}\n").as_bytes())?,
                        None if wanted.common.is_empty() => put(output, b"NAK\n")?,
                        None => {}
                    }
                    break;
                }
                let Some(id) = line.strip_prefix("have ") else {
                    continue;
                };
                let Ok(id) = ObjectId::from_hex(id.as_bytes()) else {
                    continue;
                };
                if git.repo.has_object(id) {
                    let is_first = wanted.common.is_empty();
                    wanted.common.push(id);
                    is_ready = is_ready || is_enough(git, &wanted)?;
                    match (is_detailed, is_multiple) {
                        (true, _) => {
                            let state = if is_ready { "ready" } else { "common" };
                            put(output, format!("ACK {id} {state}\n").as_bytes())?;
                        }
                        (_, true) => put(output, format!("ACK {id} continue\n").as_bytes())?,
                        _ if is_first => put(output, format!("ACK {id}\n").as_bytes())?,
                        _ => {}
                    }
                } else if is_ready && (is_detailed || is_multiple) {
                    // It can stop to ask.
                    let state = if is_detailed { "ready" } else { "continue" };
                    put(output, format!("ACK {id} {state}\n").as_bytes())?;
                }
            }
            Some(_) => {
                if wanted.common.is_empty() || is_detailed || is_multiple {
                    put(output, b"NAK\n")?;
                }
                output.flush()?;
            }
            None => return Ok(()),
        }
    }
    if has("side-band-64k") || has("side-band") {
        let mut band = Band::new(output, 1);
        if !has("side-band-64k") {
            // The small packets of long ago.
            let mut pack = Vec::new();
            wanted.send(git, commits.as_deref(), &mut pack)?;
            for part in pack.chunks(990) {
                band.write_all(part)?;
                band.flush()?;
            }
        } else {
            wanted.send(git, commits.as_deref(), &mut band)?;
            band.flush()?;
        }
        drop(band);
        output.write_all(b"0000")?;
    } else {
        wanted.send(git, commits.as_deref(), output)?;
    }
    Ok(())
}

/// One reference that somebody wants to change here.
struct Asked {
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    name: String,
    why: Option<String>,
}

/// Lets the user of this repository have a say. What the program prints goes to the other side.
fn hook(
    git: &Git,
    name: &str,
    words: &[&str],
    text: &str,
    options: &[String],
    band: &mut dyn FnMut(&[u8]) -> Result,
) -> Result<bool> {
    let own = git.repo.common_dir().canonicalize()?;
    let place = match git.setting("core.hooksPath") {
        Some(path) => own.join(path),
        None => own.join("hooks"),
    };
    let path = place.join(name);
    if !git.is_program(&path) {
        return Ok(true);
    }
    let (reader, writer) = io::pipe()?;
    let mut command = std::process::Command::new(path);
    command
        .args(words)
        .current_dir(&own)
        .env("GIT_DIR", ".")
        .stdin(Stdio::piped())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    if !options.is_empty() {
        command.env("GIT_PUSH_OPTION_COUNT", options.len().to_string());
        for (at, option) in options.iter().enumerate() {
            command.env(format!("GIT_PUSH_OPTION_{at}"), option);
        }
    }
    let mut child = command.spawn()?;
    // The own ends of the pipe have to go, or it would never end.
    drop(command);
    if let Some(mut pipe) = child.stdin.take() {
        // One that does not read is fine.
        let _ = pipe.write_all(text.as_bytes());
    }
    let mut reader = reader;
    let mut buffer = [0; 4096];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        band(&buffer[..count])?;
    }
    Ok(child.wait()?.success())
}

const IN_USE: &str = "refusing to update checked out branch: {}
By default, updating the current branch in a non-bare repository
is denied, because it will make the index and work tree inconsistent
with what you pushed, and will require 'git reset --hard' to match
the work tree to HEAD.

You can set the 'receive.denyCurrentBranch' configuration variable
to 'ignore' or 'warn' in the remote repository to allow pushing into
its current branch; however, this is not recommended unless you
arranged to update its work tree to match what you pushed in some
other way.

To squelch this message and still keep the default behaviour, set
'receive.denyCurrentBranch' configuration variable to 'refuse'.
";

/// Why a reference may not change, or nothing. `say` gets longer explanations.
fn refusal(git: &Git, one: &Asked, say: &mut dyn FnMut(&[u8]) -> Result) -> Result<Option<String>> {
    let is_name = gix::validate::reference::name(BStr::new(&one.name)).is_ok();
    if !one.name.starts_with("refs/") || !is_name {
        return Ok(Some("funny refname".into()));
    }
    if one.old != git.reference(&one.name) {
        return Ok(Some("failed to update ref".into()));
    }
    let is_current = git
        .branch()?
        .is_some_and(|branch| one.name == format!("refs/heads/{branch}"));
    let branch = one.name.strip_prefix("refs/heads/").unwrap_or_default();
    let is_used = crate::worktree::user_of(git, branch)?.is_some();
    if is_used && one.new.is_some() {
        let way = git.setting("receive.denyCurrentBranch");
        match way.as_deref() {
            Some("ignore" | "false") => {}
            Some("warn") => say(b"warning: updating the current branch\n")?,
            Some("updateInstead") if is_current => {}
            Some("refuse" | "true") => return Ok(Some("branch is currently checked out".into())),
            _ => {
                let text = IN_USE.replacen("{}", &one.name, 1);
                let text: Vec<String> = text
                    .lines()
                    .enumerate()
                    .map(|(at, line)| format!("{}{line}\n", if at < 2 { "error: " } else { "" }))
                    .collect();
                say(text.concat().as_bytes())?;
                return Ok(Some("branch is currently checked out".into()));
            }
        }
    }
    let Some(new) = one.new else {
        if git.flag("receive.denyDeletes", false) && one.name.starts_with("refs/heads/") {
            return Ok(Some("deletion prohibited".into()));
        }
        let is_kept = !matches!(
            git.setting("receive.denyDeleteCurrent").as_deref(),
            Some("ignore" | "warn" | "false")
        );
        if is_current && is_kept {
            say(format!(
                "error: By default, deleting the current branch is denied, because the next\n\
                 error: 'git clone' won't result in any file checked out, causing confusion.\n\
                 error: \n\
                 error: You can set 'receive.denyDeleteCurrent' configuration variable to\n\
                 error: 'warn' or 'ignore' in the remote repository to allow deleting the\n\
                 error: current branch, with or without a warning message.\n\
                 error: \n\
                 error: To squelch this message, you can set it to 'refuse'.\n\
                 error: refusing to delete the current branch: {}\n",
                one.name
            )
            .as_bytes())?;
            return Ok(Some("deletion of the current branch prohibited".into()));
        }
        return Ok(None);
    };
    if !git.repo.has_object(new) {
        return Ok(Some("bad pack".into()));
    }
    if one.name.starts_with("refs/heads/") && git.kind(new)? != Kind::Commit {
        return Ok(Some("failed to update ref".into()));
    }
    if let Some(old) = one.old
        && one.name.starts_with("refs/heads/")
        && git.flag("receive.denyNonFastForwards", false)
        && !git.is_ancestor(old, new)?
    {
        return Ok(Some("non-fast-forward".into()));
    }
    Ok(None)
}

/// Whether all that a commit needs is here.
fn is_complete(git: &Git, new: ObjectId) -> bool {
    let known: Vec<ObjectId> = match git.references("refs/") {
        Ok(refs) => refs.into_iter().map(|one| one.1).collect(),
        Err(_) => return false,
    };
    match git.objects_between(&[new], &known) {
        Ok(objects) => objects.iter().all(|id| git.repo.has_object(*id)),
        Err(_) => false,
    }
}

/// `git receive-pack`
pub fn receive(words: &[String]) -> Result {
    let _steady = Steady::new();
    let (git, _) = open(words, Service::Receive)?;
    let mut input = BufReader::with_capacity(1 << 16, io::stdin());
    let mut output = io::BufWriter::with_capacity(1 << 16, io::stdout());
    let abilities = format!(
        "report-status delete-refs side-band-64k quiet atomic ofs-delta{} object-format=sha1 agent=git/{}",
        if git.flag("receive.advertisePushOptions", false) {
            " push-options"
        } else {
            ""
        },
        crate::VERSION
    );
    advertise(&git, &abilities, &mut output, false)?;
    let mut asked: Vec<Asked> = Vec::new();
    let mut chosen: Vec<String> = Vec::new();
    while let Some(Packet::Data(line)) = Packet::read(&mut input)? {
        let (line, more) = line.split_once_str("\0").unwrap_or((&line, b""));
        if !more.is_empty() {
            let more = more.to_str_lossy();
            chosen = more.split_ascii_whitespace().map(str::to_owned).collect();
        }
        let line = line.trim_end().to_str_lossy().into_owned();
        let mut words = line.splitn(3, ' ');
        let mut id = || {
            let id = ObjectId::from_hex(words.next()?.as_bytes()).ok()?;
            Some((!id.is_null()).then_some(id))
        };
        let (Some(old), Some(new)) = (id(), id()) else {
            continue;
        };
        let name = words.next().unwrap_or("").to_owned();
        asked.push(Asked {
            old,
            new,
            name,
            why: None,
        });
    }
    if asked.is_empty() {
        return Ok(());
    }
    let has = |name: &str| chosen.iter().any(|one| one == name);
    let mut options = Vec::new();
    if has("push-options") {
        while let Some(Packet::Data(line)) = Packet::read(&mut input)? {
            options.push(line.to_str_lossy().into_owned());
        }
    }
    let has_band = has("side-band-64k");
    let mut unpacked = "ok".to_owned();
    if asked.iter().any(|one| one.new.is_some())
        && let Err(stop) = git.read_pack(&mut input, &Meter::new(false))
    {
        unpacked = match stop {
            crate::stop::Stop::Fatal(why) => why.replace('\n', " "),
            _ => "unpacker error".into(),
        };
        for one in &mut asked {
            one.why = Some("unpacker error".into());
        }
    }
    let mut say = |text: &[u8]| -> Result {
        if !has_band {
            return Ok(io::stderr().write_all(text)?);
        }
        for part in text.chunks(LARGEST - 1) {
            put(&mut output, &[b"\x02", part].concat())?;
        }
        Ok(output.flush()?)
    };
    let zeros = ObjectId::null(gix::hash::Kind::Sha1);
    let lines = |asked: &[Asked]| -> String {
        let fine = asked.iter().filter(|one| one.why.is_none());
        fine.map(|one| {
            let (old, new) = (one.old.unwrap_or(zeros), one.new.unwrap_or(zeros));
            format!("{old} {new} {}\n", one.name)
        })
        .collect()
    };
    for one in asked.iter_mut().filter(|one| one.why.is_none()) {
        if one.new.is_some_and(|new| !is_complete(&git, new)) {
            one.why = Some("missing necessary objects".into());
        }
    }
    let text = lines(&asked);
    if !text.is_empty() && !hook(&git, "pre-receive", &[], &text, &options, &mut say)? {
        for one in asked.iter_mut().filter(|one| one.why.is_none()) {
            one.why = Some("pre-receive hook declined".into());
        }
    }
    for at in 0..asked.len() {
        let one = &asked[at];
        if one.why.is_some() {
            continue;
        }
        let mut why = refusal(&git, one, &mut say)?;
        if why.is_none() {
            let (old, new) = (one.old.unwrap_or(zeros), one.new.unwrap_or(zeros));
            let (old, new) = (old.to_string(), new.to_string());
            if !hook(
                &git,
                "update",
                &[&one.name, &old, &new],
                "",
                &options,
                &mut say,
            )? {
                why = Some("hook declined".into());
            }
        }
        asked[at].why = why;
    }
    if has("atomic") && asked.iter().any(|one| one.why.is_some()) {
        for one in asked.iter_mut().filter(|one| one.why.is_none()) {
            one.why = Some("atomic push failure".into());
        }
    }
    for one in asked.iter_mut().filter(|one| one.why.is_none()) {
        if let Err(stop) = change(&git, one) {
            one.why = Some(match stop {
                crate::stop::Stop::Fatal(why) | crate::stop::Stop::Error(why, _) => why,
                crate::stop::Stop::Status(_) => "Working directory has unstaged changes".into(),
            });
        }
    }
    if has("report-status") {
        let mut report = Vec::new();
        put(&mut report, format!("unpack {unpacked}\n").as_bytes())?;
        for one in &asked {
            let line = match &one.why {
                None => format!("ok {}\n", one.name),
                Some(why) => format!("ng {} {why}\n", one.name),
            };
            put(&mut report, line.as_bytes())?;
        }
        report.extend_from_slice(b"0000");
        if has_band {
            let mut band = Band::new(&mut output, 1);
            band.write_all(&report)?;
            band.flush()?;
        } else {
            output.write_all(&report)?;
        }
        output.flush()?;
    }
    let mut say = |text: &[u8]| -> Result {
        if !has_band {
            return Ok(io::stderr().write_all(text)?);
        }
        put(&mut output, &[b"\x02", text].concat())?;
        Ok(output.flush()?)
    };
    let text = lines(&asked);
    if !text.is_empty() {
        hook(&git, "post-receive", &[], &text, &options, &mut say)?;
        let names: Vec<&str> = asked
            .iter()
            .filter(|one| one.why.is_none())
            .map(|one| one.name.as_str())
            .collect();
        hook(&git, "post-update", &names, "", &options, &mut say)?;
    }
    if has_band {
        output.write_all(b"0000")?;
    }
    Ok(output.flush()?)
}

fn change(git: &Git, one: &Asked) -> Result {
    let Some(new) = one.new else {
        return git.remove_reference(&one.name);
    };
    let is_current = git
        .branch()?
        .is_some_and(|branch| one.name == format!("refs/heads/{branch}"));
    let updates = git.setting("receive.denyCurrentBranch").as_deref() == Some("updateInstead");
    if let Some(files) = git.repo.workdir().filter(|_| is_current && updates) {
        // The files go along, but only if nobody changed them.
        let mut command = own_command();
        for name in OWN_VARIABLES {
            command.env_remove(name);
        }
        let words = ["read-tree", "-u", "-m", "HEAD", &new.to_string()].map(str::to_owned);
        let status = command
            .args(words)
            .current_dir(files)
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(crate::stop::Stop::Status(1));
        }
    }
    git.move_to(&one.name, new, "push")
}
