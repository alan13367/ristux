//! `git push`

use std::io::BufRead;

use gix::{ObjectId, bstr::ByteSlice, objs::Kind};

use crate::{
    meter::Meter,
    remotes::{Remote, Spec, find},
    repository::{Git, Head},
    settings::Settings,
    stop::{Result, Stop, fatal},
    wire::{Content, Far, Packet, Service, Wire, is_watched, put, shown},
    words::{Known, Style, Words},
};

/// What became of a reference.
#[derive(Debug, Clone, PartialEq)]
enum State {
    /// It is sent, and nobody said anything about it yet.
    Sent,
    Done,
    Same,
    /// Refused here, with the words in brackets.
    Rejected(&'static str),
    /// Refused by the other side.
    Refused(String),
}

/// One reference to change on the other side.
#[derive(Debug, Clone)]
struct Way {
    /// As the user named it, empty to delete.
    from: String,
    /// The full name here, if it is a reference.
    own: Option<String>,
    to: String,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    is_forced: bool,
    state: State,
}

impl Way {
    /// Whether the other side gets what it had plus something new.
    fn is_forward(&self, git: &Git) -> bool {
        let (Some(old), Some(new)) = (self.old, self.new) else {
            return true;
        };
        let is_commit = |id| matches!(git.kind(id), Ok(Kind::Commit));
        git.repo.has_object(old)
            && is_commit(old)
            && is_commit(new)
            && git.is_ancestor(old, new).unwrap_or(false)
    }
}

const KNOWN: Known = Known {
    usage: "git push [<options>] [<repository> [<refspec>...]]
",
    options: "v/verbose q/quiet /repo= /all /branches /mirror d/delete /tags n/dry-run \
              /porcelain f/force /force-with-lease? /force-if-includes /recurse-submodules= \
              /thin /receive-pack= /exec= u/set-upstream /progress /prune /!no-verify /verify \
              /follow-tags /signed? /atomic o/push-option= 4/ipv4 6/ipv6",
    style: Style::Usual,
};

fn no_remote() -> Stop {
    Stop::Fatal(
        "No configured push destination.\n\
         Either specify the URL from the command-line or configure a remote repository using\n\n    \
         git remote add <name> <url>\n\nand then push using the remote name\n\n    \
         git push <name>\n"
            .into(),
    )
}

fn usual_remote(git: &Git) -> Result<String> {
    if let Some(branch) = git.branch()?
        && let Some(name) = git.setting(&format!("branch.{branch}.pushRemote"))
    {
        return Ok(name);
    }
    match git.setting("remote.pushDefault") {
        Some(name) => Ok(name),
        None => git.usual_remote(),
    }
}

/// What a push without names means.
fn usual_specs(git: &Git, remote: &Remote, sets_upstream: bool) -> Result<Vec<Spec>> {
    let way = git.setting("push.default").unwrap_or("simple".into());
    let spec = |from: &str, to: &str| {
        Ok(vec![Spec {
            from: from.to_owned(),
            to: Some(to.to_owned()),
            ..Spec::default()
        }])
    };
    if way == "nothing" {
        return fatal("You didn't specify any refspecs to push, and push.default is \"nothing\".");
    }
    if way == "matching" {
        return Ok(vec![Spec::read(":")?]);
    }
    let Head::Branch(branch, _) = git.head()? else {
        return fatal(format!(
            "You are not currently on a branch.\n\
             To push the history leading to the current (detached HEAD)\n\
             state now, use\n\n    git push {} HEAD:<name-of-remote-branch>\n",
            remote.name
        ));
    };
    let own = format!("refs/heads/{branch}");
    let merge = git.setting(&format!("branch.{branch}.merge"));
    let follows = git.setting(&format!("branch.{branch}.remote"));
    let is_same = git.usual_remote()? == remote.name;
    if way == "current" || !is_same || sets_upstream && way != "upstream" && merge.is_none() {
        return spec(&own, &own);
    }
    let Some(merge) = merge.filter(|_| follows.is_some()) else {
        if git.flag("push.autoSetupRemote", false) {
            return spec(&own, &own);
        }
        return fatal(format!(
            "The current branch {branch} has no upstream branch.\n\
             To push the current branch and set the remote as upstream, use\n\n    \
             git push --set-upstream {} {branch}\n\n\
             To have this happen automatically for branches without a tracking\n\
             upstream, see 'push.autoSetupRemote' in 'git help config'.\n",
            remote.name
        ));
    };
    if way == "simple" && merge != own {
        let there = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
        return fatal(format!(
            "The upstream branch of your current branch does not match\n\
             the name of your current branch.  To push to the upstream branch\n\
             on the remote, use\n\n    git push {name} HEAD:{there}\n\n\
             To push to the branch of the same name on the remote, use\n\n    \
             git push {name} HEAD\n\n\
             To choose either option permanently, see push.default in 'git help config'.\n\n\
             To avoid automatically configuring an upstream branch when its name\n\
             won't match the local branch, see option 'simple' of branch.autoSetupMerge\n\
             in 'git help config'.\n",
            name = remote.name
        ));
    }
    spec(&own, &merge)
}

/// The complete name of a reference here.
fn full_name(git: &Git, word: &str) -> Option<String> {
    ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"]
        .iter()
        .map(|start| format!("{start}{word}"))
        .find(|name| (name == "HEAD" || name.starts_with("refs/")) && git.reference(name).is_some())
}

/// What the words of the user mean for the references of both sides.
fn ways(git: &Git, specs: &[Spec], refs: &[Far], is_forced: bool) -> Result<Option<Vec<Way>>> {
    let mut ways: Vec<Way> = Vec::new();
    let mut is_wrong = false;
    let there = |name: &str| refs.iter().find(|far| far.name == name).map(|far| far.id);
    for spec in specs {
        let is_forced = is_forced || spec.is_forced;
        let mut add = |from: String, own: Option<String>, to: String, new: Option<ObjectId>| {
            let old = there(&to);
            ways.push(Way {
                from,
                own,
                to,
                old,
                new,
                is_forced,
                state: State::Sent,
            });
        };
        if spec.from.is_empty() && spec.to.as_deref() == Some("") {
            // `:` stands for the branches that both have.
            for (name, id) in git.references("refs/heads/")? {
                if there(&name).is_some() {
                    add(name.clone(), Some(name.clone()), name, Some(id));
                }
            }
            continue;
        }
        if spec.is_pattern() {
            let spec = Spec {
                to: spec.to.clone().or(Some(spec.from.clone())),
                ..spec.clone()
            };
            for (name, id) in git.references("refs/")? {
                if let Some(to) = spec.target(&name) {
                    add(name.clone(), Some(name), to, Some(id));
                }
            }
            continue;
        }
        if spec.from.is_empty() {
            let to = spec.to.as_deref().unwrap_or_default();
            match find(refs, to) {
                Some(far) => add(String::new(), None, far.name.clone(), None),
                None if to.starts_with("refs/") => {
                    eprintln!("warning: deleting '{to}' which does not exist");
                }
                None => {
                    eprintln!("error: unable to delete '{to}': remote ref does not exist");
                    is_wrong = true;
                }
            }
            continue;
        }
        let own = full_name(git, &spec.from);
        let id = match &own {
            Some(name) => git.reference(name).or(git.find(&spec.from)),
            None => git.find(&spec.from),
        };
        let Some(id) = id else {
            eprintln!("error: src refspec {} does not match any", spec.from);
            is_wrong = true;
            continue;
        };
        // `HEAD` stands for its branch.
        let head = match git.head()? {
            Head::Branch(name, _) if spec.from == "HEAD" => Some(format!("refs/heads/{name}")),
            _ => None,
        };
        let own = head.or(own);
        let to = match &spec.to {
            None => match own.as_ref().filter(|name| name.starts_with("refs/")) {
                Some(name) => name.clone(),
                None => {
                    eprintln!(
                        "error: The destination you provided is not a full refname (i.e.,\n\
                         starting with \"refs/\"). Give the branch a name, as in \
                         {}:refs/heads/<name>",
                        spec.from
                    );
                    is_wrong = true;
                    continue;
                }
            },
            Some(to) if to.starts_with("refs/") => to.clone(),
            Some(to) => match (find(refs, to), &own, git.kind(id)?) {
                (Some(far), ..) => far.name.clone(),
                (None, Some(own), _) if own.starts_with("refs/tags/") => format!("refs/tags/{to}"),
                (None, Some(own), _) if own.starts_with("refs/heads/") => {
                    format!("refs/heads/{to}")
                }
                (None, ..) => {
                    eprintln!(
                        "error: The destination you provided is not a full refname (i.e.,\n\
                         starting with \"refs/\"). We tried to guess what you meant by:\n\n\
                         - Looking for a ref that matches '{to}' on the remote side.\n\
                         - Checking if the <src> being pushed ('{}')\n  \
                         is a ref in \"refs/{{heads,tags}}/\". If so we add a corresponding\n  \
                         refs/{{heads,tags}}/ prefix on the remote side.\n\n\
                         Neither worked, so we gave up. You must fully qualify the ref.",
                        spec.from
                    );
                    git.hint(
                        "pushUnqualifiedRefName",
                        &format!(
                            "The <src> part of the refspec is a commit object.\n\
                             Did you mean to create a new branch by pushing to\n\
                             '{}:refs/heads/{to}'?",
                            spec.from
                        ),
                    );
                    is_wrong = true;
                    continue;
                }
            },
        };
        let from = own
            .clone()
            .filter(|_| spec.from != "HEAD")
            .unwrap_or(spec.from.clone());
        add(from, own, to, Some(id));
    }
    for (at, way) in ways.iter().enumerate() {
        if ways[..at]
            .iter()
            .any(|one| one.to == way.to && one.new != way.new)
        {
            return fatal(format!(
                "dst ref {} receives from more than one src",
                way.to
            ));
        }
    }
    let mut known: Vec<String> = Vec::new();
    ways.retain(|way| {
        let is_new = !known.contains(&way.to);
        known.push(way.to.clone());
        is_new
    });
    Ok((!is_wrong).then_some(ways))
}

/// A push of one or more references.
struct Push<'a> {
    git: &'a Git,
    remote: &'a Remote,
    words: &'a Words,
    is_quiet: bool,
    is_dry: bool,
}

impl Push<'_> {
    /// Looks for what must not happen without force.
    fn check(&self, ways: &mut [Way]) -> Result {
        let leases: Vec<Option<String>> = self
            .words
            .options
            .iter()
            .filter(|one| one.name == "force-with-lease" && one.is_on)
            .map(|one| one.value.clone())
            .collect();
        for way in ways {
            if way.old == way.new {
                way.state = State::Same;
                continue;
            }
            // Only what is still as it was seen last may be lost.
            let lease = leases.iter().rev().find(|lease| {
                let name = lease
                    .as_ref()
                    .map(|text| text.split(':').next().unwrap_or(""));
                name.is_none_or(|name| way.to == name || way.to == format!("refs/heads/{name}"))
            });
            if let Some(lease) = lease {
                let expected = match lease.as_ref().and_then(|text| text.split_once(':')) {
                    Some((_, "")) => None,
                    Some((_, word)) => self.git.find(word),
                    None => match self.remote.kept_as(&way.to) {
                        Some(name) => self.git.reference(&name),
                        None => {
                            way.state = State::Rejected("stale info");
                            continue;
                        }
                    },
                };
                if expected != way.old {
                    way.state = State::Rejected("stale info");
                }
                way.is_forced = true;
                continue;
            }
            if way.is_forced {
                continue;
            }
            let (Some(old), Some(_)) = (way.old, way.new) else {
                continue;
            };
            if way.to.starts_with("refs/tags/") {
                way.state = State::Rejected("already exists");
            } else if !self.git.repo.has_object(old) {
                way.state = State::Rejected("fetch first");
            } else if !way.is_forward(self.git) {
                let is_commit = |id| matches!(self.git.kind(id), Ok(Kind::Commit));
                way.state = match way.new.is_some_and(is_commit) && is_commit(old) {
                    true => State::Rejected("non-fast-forward"),
                    false => State::Rejected("needs force"),
                };
            }
        }
        Ok(())
    }

    fn is_hook_content(&self, url: &str, ways: &[Way]) -> Result<bool> {
        if self.words.has("no-verify") || self.words.state("verify") == Some(false) {
            return Ok(true);
        }
        let zeros = ObjectId::null(gix::hash::Kind::Sha1);
        let mut text = String::new();
        for way in ways.iter().filter(|way| way.state == State::Sent) {
            let from = if way.new.is_none() {
                "(delete)"
            } else {
                &way.from
            };
            text += &format!(
                "{from} {} {} {}\n",
                way.new.unwrap_or(zeros),
                way.to,
                way.old.unwrap_or(zeros)
            );
        }
        let name = if self.remote.is_named {
            &self.remote.name
        } else {
            url
        };
        self.git.hook("pre-push", &[name, url], Some(&text))
    }

    /// Sends what is asked for, and reads what the other side says.
    fn send(&self, wire: &mut Wire, ways: &mut [Way]) -> Result {
        let sent: Vec<usize> = (0..ways.len())
            .filter(|at| ways[*at].state == State::Sent)
            .collect();
        if sent.is_empty() {
            return Ok(());
        }
        let options: Vec<&str> = self.words.values("push-option").collect();
        let mut abilities = Vec::new();
        for one in [
            "report-status",
            "side-band-64k",
            "object-format=sha1",
            "quiet",
            "atomic",
            "push-options",
        ] {
            let is_wanted = match one {
                "quiet" => self.is_quiet || !is_watched(),
                "atomic" => self.words.has("atomic"),
                "push-options" => !options.is_empty(),
                _ => true,
            };
            if is_wanted && wire.can(one.split('=').next().unwrap_or(one)) {
                abilities.push(one.to_owned());
            } else if is_wanted && matches!(one, "atomic" | "push-options") {
                return match one {
                    "atomic" => fatal("the receiving end does not support --atomic push"),
                    _ => fatal("the receiving end does not support push options"),
                };
            }
        }
        if !wire.can("delete-refs") && sent.iter().any(|at| ways[*at].new.is_none()) {
            return fatal("the receiving end does not support deleting refs");
        }
        abilities.push(format!("agent=git/{}", crate::VERSION));
        let has_band = wire.can("side-band-64k");
        let theirs: Vec<ObjectId> = wire
            .refs
            .iter()
            .map(|far| far.id)
            .filter(|id| self.git.repo.has_object(*id))
            .collect();
        let wanted: Vec<ObjectId> = sent.iter().filter_map(|at| ways[*at].new).collect();
        let objects = self.git.objects_between(&wanted, &theirs)?;
        let meter = Meter::new(!self.is_quiet && (is_watched() || self.words.has("progress")));
        let zeros = ObjectId::null(gix::hash::Kind::Sha1);
        let mut failure = None;
        let result = wire.ask(|output| {
            for (count, at) in sent.iter().enumerate() {
                let way = &ways[*at];
                let mut line = format!(
                    "{} {} {}",
                    way.old.unwrap_or(zeros),
                    way.new.unwrap_or(zeros),
                    way.to
                );
                if count == 0 {
                    line += &format!("\0 {}", abilities.join(" "));
                }
                put(output, line.as_bytes())?;
            }
            output.write_all(b"0000")?;
            if !options.is_empty() {
                for option in &options {
                    put(output, option.as_bytes())?;
                }
                output.write_all(b"0000")?;
            }
            if !wanted.is_empty()
                && let Err(stop) = self.git.write_pack(objects, output, &meter)
            {
                // The other side may have said why it does not want it.
                failure = Some(stop);
            }
            Ok(())
        });
        let mut input = result?;
        let mut lines: Vec<String> = Vec::new();
        let mut read = |input: &mut dyn BufRead| -> Result {
            while let Some(Packet::Data(line)) = Packet::read(input)? {
                lines.push(line.trim_end().to_str_lossy().into_owned());
            }
            Ok(())
        };
        let read = match has_band {
            true => {
                let mut content = Content::new(&mut input);
                let result = read(&mut content);
                // The end, and what is said after the report.
                result.and_then(|()| {
                    Ok(std::io::copy(&mut content, &mut std::io::sink()).map(|_| ())?)
                })
            }
            false => read(&mut input),
        };
        if lines.is_empty()
            && let Some(stop) = failure
        {
            return Err(stop);
        }
        read?;
        let unpacked = lines.first().and_then(|line| line.strip_prefix("unpack "));
        if let Some(why) = unpacked.filter(|state| *state != "ok") {
            eprintln!("error: remote unpack failed: {why}");
        }
        for line in &lines {
            let mut words = line.splitn(3, ' ');
            let (kind, name) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            let Some(way) = ways.iter_mut().find(|way| way.to == name) else {
                continue;
            };
            match kind {
                "ok" => way.state = State::Done,
                "ng" => way.state = State::Refused(words.next().unwrap_or("failed").to_owned()),
                _ => {}
            }
        }
        for at in sent {
            if ways[at].state == State::Sent {
                ways[at].state = State::Refused("remote failed to report status".into());
            }
        }
        Ok(())
    }

    /// Prints what became of all references.
    fn report(&self, url: &str, ways: &[Way]) {
        let is_verbose = self.words.has("verbose");
        let is_plain = self.words.has("porcelain");
        let mut has_head = false;
        let mut line = |sign: char, what: &str, way: &Way, why: &str| {
            let is_failure = sign == '!';
            if self.is_quiet && !is_failure {
                return;
            }
            let short = crate::fetch::short;
            let end = if why.is_empty() {
                String::new()
            } else {
                format!(" ({why})")
            };
            let text = if is_plain {
                format!("{sign}\t{}:{}\t{what}{end}\n", way.from, way.to)
            } else if way.new.is_none() {
                format!(" {sign} {what:<17} {}{end}\n", short(&way.to))
            } else {
                format!(
                    " {sign} {what:<17} {} -> {}{end}\n",
                    short(&way.from),
                    short(&way.to)
                )
            };
            let head = match std::mem::replace(&mut has_head, true) {
                true => String::new(),
                false => format!("To {}\n", shown(url, false)),
            };
            match is_plain {
                true => print!("{head}{text}"),
                false => eprint!("{head}{text}"),
            }
        };
        let of = |fits: fn(&State) -> bool| ways.iter().filter(move |way| fits(&way.state));
        if is_verbose || is_plain {
            for way in of(|state| *state == State::Same) {
                line('=', "[up to date]", way, "");
            }
        }
        for way in of(|state| matches!(state, State::Done | State::Sent)) {
            let git = self.git;
            match (way.old, way.new) {
                (_, None) => line('-', "[deleted]", way, ""),
                (None, Some(_)) => {
                    let what = if way.to.starts_with("refs/tags/") {
                        "[new tag]"
                    } else if way.to.starts_with("refs/heads/") {
                        "[new branch]"
                    } else {
                        "[new reference]"
                    };
                    line('*', what, way, "");
                }
                (Some(old), Some(new)) => {
                    let (one, other) = (git.short(old), git.short(new));
                    match way.is_forward(git) {
                        true => line(' ', &format!("{one}..{other}"), way, ""),
                        false => line('+', &format!("{one}...{other}"), way, "forced update"),
                    }
                }
            }
        }
        for way in ways {
            match &way.state {
                State::Rejected(why) => line('!', "[rejected]", way, why),
                State::Refused(why) if why == "remote failed to report status" => {
                    line('!', "[remote failure]", way, why);
                }
                State::Refused(why) => line('!', "[remote rejected]", way, why),
                _ => {}
            }
        }
    }

    /// Says what to do about references that were refused here.
    fn advise(&self, ways: &[Way]) -> Result {
        let reasons: Vec<(&str, &Way)> = ways
            .iter()
            .filter_map(|way| match way.state {
                State::Rejected(why) => Some((why, way)),
                _ => None,
            })
            .collect();
        let has = |why: &str| reasons.iter().any(|one| one.0 == why);
        let own = self
            .git
            .branch()?
            .map(|branch| format!("refs/heads/{branch}"));
        let is_own = |way: &Way| way.own.is_some() && Some(&way.to) == own.as_ref();
        let see = "See the 'Note about fast-forwards' in 'git push --help' for details.";
        let hint = |name: &str, text: &str| {
            if self.git.flag("advice.pushUpdateRejected", true) {
                self.git.hint(name, text);
            }
        };
        if reasons
            .iter()
            .any(|(why, way)| *why == "non-fast-forward" && is_own(way))
        {
            hint(
                "pushNonFFCurrent",
                &format!(
                    "Updates were rejected because the tip of your current branch is behind\n\
                 its remote counterpart. If you want to integrate the remote changes,\n\
                 use 'git pull' before pushing again.\n{see}"
                ),
            );
        } else if has("non-fast-forward") {
            hint(
                "pushNonFFMatching",
                &format!(
                    "Updates were rejected because a pushed branch tip is behind its remote\n\
                 counterpart. If you want to integrate the remote changes, use 'git pull'\n\
                 before pushing again.\n{see}"
                ),
            );
        } else if has("already exists") {
            hint(
                "pushAlreadyExists",
                "Updates were rejected because the tag already exists in the remote.",
            );
        } else if has("fetch first") {
            hint(
                "pushFetchFirst",
                &format!(
                    "Updates were rejected because the remote contains work that you do not\n\
                 have locally. This is usually caused by another repository pushing to\n\
                 the same ref. If you want to integrate the remote changes, use\n\
                 'git pull' before pushing again.\n{see}"
                ),
            );
        } else if has("needs force") {
            hint(
                "pushNeedsForce",
                "You cannot update a remote ref that points at a non-commit object,\n\
                 or update a remote ref to make it point at a non-commit object,\n\
                 without using the '--force' option.\n",
            );
        }
        Ok(())
    }

    fn to(&self, url: &str, specs: &[Spec], is_first: bool) -> Result<bool> {
        let git = self.git;
        let settings = Settings::of(git);
        let is_verbose = self.words.has("verbose");
        if is_verbose {
            eprintln!("Pushing to {}", shown(url, false));
        }
        let own = || git.setting(&format!("remote.{}.receivepack", self.remote.name));
        let mut is_wrong = false;
        for spec in specs
            .iter()
            .filter(|spec| !spec.is_pattern() && !spec.from.is_empty())
        {
            if full_name(git, &spec.from).is_none() && git.find(&spec.from).is_none() {
                eprintln!("error: src refspec {} does not match any", spec.from);
                is_wrong = true;
            }
        }
        let failed = || {
            eprintln!("error: failed to push some refs to '{}'", shown(url, false));
            Ok(false)
        };
        if is_wrong {
            return failed();
        }
        let program = self
            .words
            .value("receive-pack")
            .or(self.words.value("exec"));
        let program = program.map(str::to_owned).or_else(own);
        let mut wire = Wire::open(url, Service::Receive, &settings, program.as_deref())?;
        let mut specs = specs.to_vec();
        if self.words.has("mirror") {
            specs = vec![Spec::read("+refs/*:refs/*")?];
        }
        if self.words.has("prune") || self.words.has("mirror") {
            for far in &wire.refs {
                let source = specs.iter().find_map(|spec| {
                    let to = spec.to.clone().unwrap_or(spec.from.clone());
                    Spec {
                        to: Some(to),
                        ..spec.clone()
                    }
                    .source(&far.name)
                });
                if source.is_some_and(|name| git.reference(&name).is_none()) {
                    specs.push(Spec {
                        to: Some(far.name.clone()),
                        ..Spec::default()
                    });
                }
            }
        }
        if self.words.has("follow-tags") || git.flag("push.followTags", false) {
            for (name, id) in git.references("refs/tags/")? {
                let is_there = wire.refs.iter().any(|far| far.name == name);
                if !is_there && git.kind(id)? == Kind::Tag {
                    let commit = git.peel(id)?;
                    let mut is_reached = false;
                    for spec in specs
                        .iter()
                        .filter(|spec| !spec.from.is_empty() && !spec.is_pattern())
                    {
                        if let Some(tip) = git.find(&spec.from) {
                            is_reached |= git.is_ancestor(commit, git.peel(tip)?)?;
                        }
                    }
                    if is_reached {
                        specs.push(Spec::read(&format!("{name}:{name}"))?);
                    }
                }
            }
        }
        let ways = ways(
            git,
            &specs,
            &wire.refs,
            self.words.has("force") || self.words.has("mirror"),
        )?;
        let Some(mut ways) = ways else {
            wire.close();
            return failed();
        };
        self.check(&mut ways)?;
        if !self.is_hook_content(url, &ways)? {
            wire.close();
            return failed();
        }
        let is_refused = |way: &Way| matches!(way.state, State::Rejected(_) | State::Refused(_));
        if self.words.has("atomic") && ways.iter().any(is_refused) {
            for way in ways.iter_mut().filter(|way| way.state == State::Sent) {
                way.state = State::Rejected("atomic push failed");
            }
        }
        if !self.is_dry {
            self.send(&mut wire, &mut ways)?;
        }
        wire.close();
        self.report(url, &ways);
        let has_failed = ways.iter().any(is_refused);
        let mut told = String::new();
        if self.words.has("set-upstream") {
            for way in &ways {
                let is_fine = matches!(way.state, State::Done | State::Same);
                let own = way
                    .own
                    .as_deref()
                    .and_then(|name| name.strip_prefix("refs/heads/"));
                let (Some(own), Some(there)) =
                    (own.filter(|_| is_fine), way.to.strip_prefix("refs/heads/"))
                else {
                    continue;
                };
                git.set_config(&format!("branch.{own}.remote"), &self.remote.name)?;
                git.set_config(&format!("branch.{own}.merge"), &way.to)?;
                if !self.is_quiet {
                    let name = &self.remote.name;
                    told += &format!("branch '{own}' set up to track '{name}/{there}'.\n");
                }
            }
        }
        // What is known about the other side changes with it.
        if !self.is_dry && self.remote.is_named && is_first {
            for way in ways
                .iter()
                .filter(|way| matches!(way.state, State::Done | State::Same))
            {
                let Some(name) = self.remote.kept_as(&way.to) else {
                    continue;
                };
                if is_verbose {
                    eprintln!("updating local tracking ref '{name}'");
                }
                match way.new {
                    Some(new) if git.reference(&name) != Some(new) => {
                        git.move_to(&name, new, "update by push")?;
                    }
                    None if git.reference(&name).is_some() => git.remove_reference(&name)?,
                    _ => {}
                }
            }
        }
        if self.words.has("porcelain") && !has_failed {
            println!("Done");
        }
        if has_failed {
            print!("{told}");
            let result = failed();
            self.advise(&ways)?;
            return result;
        }
        if !self.is_quiet
            && !self.words.has("porcelain")
            && ways.iter().all(|way| way.state == State::Same)
        {
            eprintln!("Everything up-to-date");
        }
        print!("{told}");
        Ok(true)
    }
}

/// `git push`
pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    let (name, named) = match &words.operands[..] {
        [name, rest @ ..] => (name.clone(), rest),
        [] => match words.value("repo") {
            Some(name) => (name.to_owned(), &[][..]),
            None => (usual_remote(&git)?, &[][..]),
        },
    };
    let deletes = words.has("delete");
    let is_all = words.has("all") || words.has("branches");
    let is_mirror = words.has("mirror");
    if deletes && (is_all || is_mirror || words.has("tags")) {
        return fatal(
            "options '--delete' and '--all/--branches/--mirror/--tags' cannot be used together",
        );
    }
    if deletes && named.is_empty() {
        return fatal("--delete doesn't make sense without any refs");
    }
    if is_all && !named.is_empty() {
        return fatal("--all can't be combined with refspecs");
    }
    if is_mirror && !named.is_empty() {
        return fatal("--mirror can't be combined with refspecs");
    }
    if is_all && is_mirror {
        return fatal("options '--all' and '--mirror' cannot be used together");
    }
    let remote = git.remote(&name)?;
    if words.operands.is_empty() && !remote.is_named && (name == "origin" || name.is_empty()) {
        return Err(no_remote());
    }
    let mut specs = Vec::new();
    let mut rest = named.iter();
    while let Some(word) = rest.next() {
        if word == "tag" {
            let Some(tag) = rest.next() else {
                return fatal("tag shorthand without <tag>");
            };
            let sign = if deletes { ":" } else { "" };
            specs.push(Spec::read(&format!("{sign}refs/tags/{tag}"))?);
        } else if deletes {
            if word.contains(':') {
                return fatal("--delete only accepts plain target ref names");
            }
            specs.push(Spec::read(&format!(":{word}"))?);
        } else {
            specs.push(Spec::read(word)?);
        }
    }
    if words.has("tags") {
        specs.push(Spec::read("refs/tags/*")?);
    }
    if is_all {
        specs.push(Spec::read("refs/heads/*")?);
    }
    if specs.is_empty() && !is_mirror {
        specs = match remote.push.is_empty() {
            true => usual_specs(&git, &remote, words.has("set-upstream"))?,
            false => remote.push.clone(),
        };
    }
    let push = Push {
        git: &git,
        remote: &remote,
        is_quiet: words.has("quiet"),
        is_dry: words.has("dry-run"),
        words: &words,
    };
    let mut is_fine = true;
    for (at, url) in remote.targets().iter().enumerate() {
        is_fine &= push.to(url, &specs, at == 0)?;
    }
    match is_fine {
        true => Ok(()),
        false => Err(Stop::Status(1)),
    }
}
