//! `git pull`, which fetches and then merges or rebases.

use gix::{ObjectId, bstr::ByteSlice};

use crate::{
    fetch::{self, Fetch},
    index::Index,
    merge,
    repository::{Git, Head},
    stop::{Result, Stop, fatal},
    wire::shown,
    words::{Known, Style, Words},
};

/// What is to be merged, from `FETCH_HEAD`.
struct Fetched {
    id: ObjectId,
    /// Such as `branch 'main' of ../o`.
    note: String,
}

fn fetched(git: &Git) -> Vec<Fetched> {
    let text = std::fs::read(git.own("FETCH_HEAD")).unwrap_or_default();
    let read = |line: &[u8]| {
        let line = line.to_str_lossy();
        let mut parts = line.splitn(3, '\t');
        let id = ObjectId::from_hex(parts.next()?.as_bytes()).ok()?;
        let role = parts.next()?;
        let note = parts.next()?.to_owned();
        role.is_empty().then_some(Fetched { id, note })
    };
    text.lines().filter_map(read).collect()
}

/// What the merge is called, as in `Merge branch 'main' of ../o into topic`.
fn title(git: &Git, all: &[Fetched]) -> Result<String> {
    let mut places: Vec<(&str, Vec<(&str, &str)>)> = Vec::new();
    for one in all {
        let (what, place) = one.note.rsplit_once(" of ").unwrap_or(("", &one.note));
        let (kind, name) = what.split_once(" '").unwrap_or(("", ""));
        let name = name.trim_end_matches('\'');
        match places.iter_mut().find(|known| known.0 == place) {
            Some(known) => known.1.push((kind, name)),
            None => places.push((place, vec![(kind, name)])),
        }
    }
    let mut parts = Vec::new();
    for (place, names) in places {
        let mut words = Vec::new();
        for kind in ["branch", "remote-tracking branch", "tag"] {
            let own: Vec<String> = names
                .iter()
                .filter(|one| one.0 == kind)
                .map(|one| format!("'{}'", one.1))
                .collect();
            let end = if kind == "tag" { "s" } else { "es" };
            match &own[..] {
                [] => {}
                [one] => words.push(format!("{kind} {one}")),
                [start @ .., last] => {
                    words.push(format!("{kind}{end} {} and {last}", start.join(", ")));
                }
            }
        }
        parts.push(match (words.is_empty(), place) {
            (true, _) => place.to_owned(),
            (false, ".") => words.join(", "),
            (false, _) => format!("{} of {place}", words.join(", ")),
        });
    }
    let mut title = format!("Merge {}", parts.join("; "));
    let branch = match git.head()? {
        Head::Branch(name, _) => name,
        Head::Detached(_) => "HEAD".into(),
    };
    if !matches!(branch.as_str(), "main" | "master") {
        title += &format!(" into {branch}");
    }
    Ok(title)
}

fn nothing_to_merge(git: &Git, words: &[String], rebases: bool) -> Result<Stop> {
    let what = if rebases {
        "rebase against"
    } else {
        "merge with"
    };
    let branch = git.branch()?;
    let remote = match &branch {
        Some(branch) => git.setting(&format!("branch.{branch}.remote")),
        None => None,
    };
    let merges = branch
        .as_ref()
        .and_then(|branch| git.setting(&format!("branch.{branch}.merge")));
    let candidate = if rebases {
        "rebasing against"
    } else {
        "merging with"
    };
    if words.len() > 1 {
        eprintln!(
            "There are no candidates for {candidate} among the refs that you just fetched.\n\
             Generally this means that you provided a wildcard refspec which had no\n\
             matches on the remote end."
        );
        return Ok(Stop::Status(1));
    }
    if let [name] = words
        && remote.as_ref() != Some(name)
        && branch.is_some()
    {
        eprintln!(
            "You asked to pull from the remote '{name}', but did not specify\n\
             a branch. Because this is not the default configured remote\n\
             for your current branch, you must specify a branch on the command line."
        );
        return Ok(Stop::Status(1));
    }
    let Some(branch) = branch else {
        eprintln!(
            "You are not currently on a branch.\nPlease specify which branch you want to {what}.\n\
             See git-pull(1) for details.\n\n    git pull <remote> <branch>\n"
        );
        return Ok(Stop::Status(1));
    };
    if let Some(merge) = merges {
        eprintln!(
            "Your configuration specifies to {what} the ref '{merge}'\n\
             from the remote, but no such ref was fetched."
        );
        return Ok(Stop::Status(1));
    }
    let remotes = git.remote_names();
    let remote = match &remotes[..] {
        [one] => one.as_str(),
        _ => "<remote>",
    };
    eprintln!(
        "There is no tracking information for the current branch.\n\
         Please specify which branch you want to {what}.\n\
         See git-pull(1) for details.\n\n    git pull <remote> <branch>\n\n\
         If you wish to set tracking information for this branch you can do so with:\n\n    \
         git branch --set-upstream-to={remote}/<branch> {branch}\n"
    );
    Ok(Stop::Status(1))
}

/// How branches that both went on come together.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    Merge,
    Rebase,
}

fn wanted_way(git: &Git, words: &Words) -> Result<Option<Way>> {
    let given = words.options.iter().rfind(|one| one.name == "rebase");
    let setting = match git.branch()? {
        Some(branch) => git.setting(&format!("branch.{branch}.rebase")),
        None => None,
    };
    let text = match given {
        Some(given) if !given.is_on => Some("false".to_owned()),
        Some(given) => Some(given.value.clone().unwrap_or("true".into())),
        None => setting.or_else(|| git.setting("pull.rebase")),
    };
    Ok(match text.as_deref() {
        None => None,
        Some("false" | "no" | "off" | "0") => Some(Way::Merge),
        Some("true" | "yes" | "on" | "1" | "interactive" | "i") => Some(Way::Rebase),
        Some("merges" | "m") => Some(Way::Rebase),
        Some(other) => return fatal(format!("invalid value for '--rebase': '{other}'")),
    })
}

/// `git pull`
pub fn run(words: &[String]) -> Result {
    const USAGE: &str = "git pull [<options>] [<repository> [<refspec>...]]\n";
    let options = format!("{} r/rebase? {}", merge::KNOWN.options, fetch::OPTIONS);
    // Options that both have must be known only once.
    let mut seen: Vec<&str> = Vec::new();
    for option in options.split_whitespace() {
        let name = option
            .split_once('/')
            .map_or(option, |parts| parts.1)
            .trim_matches(['!', '=', '?']);
        let is_known = seen.iter().any(|one| {
            one.split_once('/')
                .map_or(*one, |parts| parts.1)
                .trim_matches(['!', '=', '?'])
                == name
        });
        if !is_known && !matches!(name, "abort" | "continue" | "quit") {
            seen.push(option);
        }
    }
    let known = Known {
        usage: USAGE,
        // It lives as long as the program, which does this once.
        options: seen.join(" ").leak(),
        style: Style::Usual,
    };
    if std::env::var_os("GIT_REFLOG_ACTION").is_none() {
        let mut action = "pull".to_owned();
        for word in words {
            action += &format!(" {}", shown(word, false));
        }
        fetch::set_action(&action);
    }
    let words = known.read(words)?;
    let git = Git::with_files()?;
    let index = Index::read(&git)?;
    git.refuse_unmerged(&index, "Pulling")?;
    if git.own("MERGE_HEAD").exists() {
        return fatal(
            "You have not concluded your merge (MERGE_HEAD exists).\n\
             Please, commit your changes before you merge.",
        );
    }
    let way = wanted_way(&git, &words)?;
    let rebases = way == Some(Way::Rebase);
    let head = git.head()?;
    if rebases {
        let is_autostash = words
            .state("autostash")
            .unwrap_or_else(|| git.flag("rebase.autoStash", false));
        match head.id() {
            None if !index.files.is_empty() => {
                return fatal("Updating an unborn branch with changes added to the index.");
            }
            Some(_) if !is_autostash => crate::rebase::need_clean(&git, "pull with rebase")?,
            _ => {}
        }
    }
    let (name, specs) = match &words.operands[..] {
        [name, specs @ ..] => (name.clone(), specs),
        [] => (git.usual_remote()?, &[][..]),
    };
    let remote = git.remote(&name)?;
    if !words.operands.is_empty() || remote.is_named || name != "origin" {
        let mut fetch = Fetch::read(&git, &words, &remote, specs)?;
        // The files come right afterwards.
        fetch.may_update_head = true;
        fetch.from(&git, &remote)?;
        if fetch.is_dry {
            return Ok(());
        }
    } else {
        git.write_own("FETCH_HEAD", "")?;
    }
    let git = git.again()?;
    let all = fetched(&git);
    let [first, more @ ..] = &all[..] else {
        return Err(nothing_to_merge(&git, &words.operands, rebases)?);
    };
    let theirs = git.peel(first.id)?;
    let Some(ours) = head.id() else {
        if !more.is_empty() {
            return fatal("Cannot merge multiple branches into empty head.");
        }
        let mut index = Index::read(&git)?;
        let obstacles = git.go_to_tree(&mut index, None, Some(git.tree_of(theirs)?))?;
        if !obstacles.is_empty() {
            obstacles.report("merge");
            return Err(Stop::Status(1));
        }
        index.write(&git)?;
        return git.move_to("HEAD", theirs, "initial pull");
    };
    // The branch itself may have moved with the fetch.
    let ff = git.setting("pull.ff");
    let ff_state = words.state("ff").or(match ff.as_deref() {
        Some("false") => Some(false),
        Some("true") => Some(true),
        _ => None,
    });
    let only_ff = words.has("ff-only")
        || ff.as_deref() == Some("only") && words.state("ff").is_none() && way.is_none();
    if !more.is_empty() {
        if rebases {
            return fatal("Cannot rebase onto multiple branches.");
        }
        if only_ff {
            return fatal("Cannot fast-forward to multiple branches.");
        }
    }
    let can_ff = more.is_empty() && git.is_ancestor(ours, theirs)?;
    let is_divergent = !can_ff && !(more.is_empty() && git.is_ancestor(theirs, ours)?);
    if way.is_none() && ff_state.is_none() && !only_ff && is_divergent {
        git.hint(
            "diverging",
            "You have divergent branches and need to specify how to reconcile them.\n\
             You can do so by running one of the following commands sometime before\n\
             your next pull:\n\n  git config pull.rebase false  # merge\n  \
             git config pull.rebase true   # rebase\n  \
             git config pull.ff only       # fast-forward only\n\n\
             You can replace \"git config\" with \"git config --global\" to set a default\n\
             preference for all repositories. You can also pass --rebase, --no-rebase,\n\
             or --ff-only on the command line to override the configured default per\n\
             invocation.",
        );
        return fatal("Need to specify how to reconcile divergent branches.");
    }
    let mut words = words.clone();
    if rebases && !can_ff {
        let mut asked = Vec::new();
        for (name, option) in [
            ("quiet", "--quiet"),
            ("verbose", "--verbose"),
            ("autostash", "--autostash"),
        ] {
            if words.has(name) {
                asked.push(option.to_owned());
            }
        }
        if words.state("autostash") == Some(false) {
            asked.push("--no-autostash".into());
        }
        let way = words.value("rebase").unwrap_or_default();
        if matches!(way, "interactive" | "i") {
            asked.push("--interactive".into());
        }
        let base = match git.branch()? {
            Some(branch) => match git.upstream(&branch) {
                Some(name) => crate::rebase::fork_point(&git, &name.as_bstr().to_string(), ours)?,
                None => None,
            },
            None => None,
        };
        let base = base.unwrap_or(theirs);
        asked.extend(["--onto".into(), theirs.to_string(), base.to_string()]);
        return crate::rebase::run(&asked);
    }
    if rebases || only_ff {
        words.options.push(crate::words::Given {
            name: "ff-only",
            is_on: true,
            value: None,
        });
    }
    if let Some(is_on) = ff_state.filter(|_| words.state("ff").is_none()) {
        words.options.push(crate::words::Given {
            name: "ff",
            is_on,
            value: None,
        });
    }
    let others: Vec<(String, ObjectId)> = all
        .iter()
        .map(|one| Ok((one.id.to_string(), git.peel(one.id)?)))
        .collect::<Result<_>>()?;
    let title = title(&git, &all)?;
    merge::merge(
        &git,
        &words,
        &others,
        &title,
        &crate::sequence::action("pull"),
    )
}
