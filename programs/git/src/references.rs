//! Commands about names of commits.

use std::io::Write;

use gix::{ObjectId, bstr::ByteSlice, objs::Kind};

use crate::{
    pretty::{Dates, Person},
    repository::Git,
    revisions::title_and_body,
    stop::{Result, Stop, error, fatal},
    words::{ABOUT_COMMITS, Known, Style, join_optional},
};

/// The time that belongs to an object, or 0.
pub fn time_of(git: &Git, id: ObjectId, field: &str) -> Result<i64> {
    let object = git.repo.find_object(id)?.detach();
    let line = |name: &str| {
        let head = object.data.split_str("\n\n").next().unwrap_or_default();
        let found = head
            .lines()
            .find_map(|line| line.strip_prefix(name.as_bytes()));
        found.map(|line| Person::read(line.as_bstr()).time)
    };
    let found = match field {
        "authordate" => line("author "),
        "committerdate" => line("committer "),
        "taggerdate" => line("tagger "),
        _ => line("tagger ").or_else(|| line("committer ")),
    };
    Ok(found.unwrap_or(0))
}

/// Fills in a format such as `%(refname:short) %(objectname)`.
pub fn fill(git: &Git, format: &str, name: &str, id: ObjectId) -> Result<String> {
    let mut out = String::new();
    let mut rest = format;
    // Whether each of the open conditions holds, and its text is wanted.
    let mut conditions: Vec<(bool, String)> = Vec::new();
    while let Some(at) = rest.find('%') {
        out += &rest[..at];
        rest = &rest[at + 1..];
        if let Some(inner) = rest.strip_prefix('(') {
            let Some(end) = inner.find(')') else {
                return fatal(format!("malformed format string %{rest}"));
            };
            let atom = &inner[..end];
            rest = &inner[end + 1..];
            match atom {
                "if" => conditions.push((true, std::mem::take(&mut out))),
                _ if atom.starts_with("if:equals=") || atom.starts_with("if:notequals=") => {
                    conditions.push((true, std::mem::take(&mut out)));
                    if let Some(last) = conditions.last_mut() {
                        last.1.push('\u{1}');
                        last.1 += &atom[3..];
                    }
                }
                "then" => {
                    let Some((is_met, before)) = conditions.last_mut() else {
                        return fatal("format: %(then) atom used without an %(if) atom");
                    };
                    *is_met = match before.split_once('\u{1}') {
                        Some((_, test)) => match test.split_once('=') {
                            Some(("equals", wanted)) => out == wanted,
                            Some((_, wanted)) => out != wanted,
                            None => false,
                        },
                        None => !out.trim().is_empty(),
                    };
                    let kept = before.split('\u{1}').next().unwrap_or_default().to_owned();
                    *before = kept;
                    out.clear();
                }
                "else" => {
                    let Some((is_met, before)) = conditions.last_mut() else {
                        return fatal("format: %(else) atom used without an %(if) atom");
                    };
                    if *is_met {
                        *before += &out;
                    }
                    *is_met = !*is_met;
                    out.clear();
                }
                "end" => {
                    let Some((is_met, before)) = conditions.pop() else {
                        return fatal("format: %(end) atom used without corresponding atom");
                    };
                    let text = std::mem::replace(&mut out, before);
                    if is_met {
                        out += &text;
                    }
                }
                atom => out += &value_of(git, atom, name, id)?,
            }
        } else if let Some(code) = rest
            .get(..2)
            .and_then(|code| u8::from_str_radix(code, 16).ok())
        {
            out.push(char::from(code));
            rest = &rest[2..];
        } else if let Some(after) = rest.strip_prefix('%') {
            out.push('%');
            rest = after;
        } else {
            out.push('%');
        }
    }
    Ok(out + rest)
}

/// Shortens a name, as `:short`, `:lstrip=2`, and `:rstrip=1` ask.
fn shorten(name: &str, how: &str) -> String {
    let count = |text: &str| text.parse::<i64>().unwrap_or(0);
    let parts: Vec<&str> = name.split('/').collect();
    let left = |count: i64| match usize::try_from(count) {
        Ok(count) => count.min(parts.len()),
        Err(_) => parts.len().saturating_sub(count.unsigned_abs() as usize),
    };
    if how == "short" {
        let starts = ["refs/heads/", "refs/tags/", "refs/remotes/", "refs/"];
        let found = starts.iter().find_map(|start| name.strip_prefix(start));
        let short = found.unwrap_or(name);
        return short.strip_suffix("/HEAD").unwrap_or(short).to_owned();
    }
    if let Some(text) = how
        .strip_prefix("lstrip=")
        .or_else(|| how.strip_prefix("strip="))
    {
        return parts[left(count(text))..].join("/");
    }
    if let Some(text) = how.strip_prefix("rstrip=") {
        return parts[..parts.len() - left(count(text))].join("/");
    }
    name.to_owned()
}

fn value_of(git: &Git, atom: &str, name: &str, id: ObjectId) -> Result<String> {
    // `*` means the object that a tag leads to.
    let (atom_name, id) = match atom.strip_prefix('*') {
        Some(rest) if git.kind(id)? == Kind::Tag => (rest, git.peel(id)?),
        Some(_) => return Ok(String::new()),
        None => (atom, id),
    };
    let (field, how) = atom_name.split_once(':').unwrap_or((atom_name, ""));
    let object = git.repo.find_object(id)?.detach();
    let (head, message) = object
        .data
        .split_once_str("\n\n")
        .unwrap_or((&object.data, b""));
    let line = |name: &str| {
        let found = head
            .lines()
            .find_map(|line| line.strip_prefix(name.as_bytes()));
        found.map(|line| line.as_bstr())
    };
    let is_tag = object.kind == Kind::Tag;
    let is_commit = object.kind == Kind::Commit;
    let person = |role: &str| line(&format!("{role} ")).map(Person::read);
    let date = |person: Option<Person>| -> Result<String> {
        let Some(person) = person else {
            return Ok(String::new());
        };
        let dates = if how.is_empty() {
            Dates::usual()
        } else {
            Dates::read(how)?
        };
        Ok(dates.show(person.time, person.zone))
    };
    let email = |person: Person| match how {
        "trim" => person.email.to_string(),
        "localpart" => person
            .email
            .split_str("@")
            .next()
            .unwrap_or_default()
            .to_str_lossy()
            .into(),
        _ => format!("<{}>", person.email),
    };
    let (title, body) = title_and_body(message.as_bstr());
    let has_message = is_tag || is_commit;
    let ids = |id: ObjectId| match how.strip_prefix("short") {
        Some("") => git.short(id),
        Some(len) => {
            let len = len.trim_start_matches('=').parse().unwrap_or(7usize);
            id.to_string()[..len.clamp(4, 40)].to_owned()
        }
        None => id.to_string(),
    };
    let branch = name.strip_prefix("refs/heads/");
    Ok(match field {
        "refname" => shorten(name, how),
        "objectname" => ids(id),
        "objecttype" => object.kind.to_string(),
        "objectsize" => object.data.len().to_string(),
        "tree" if is_commit => line("tree ").unwrap_or_default().to_string(),
        "parent" if is_commit => {
            let parents = head
                .lines()
                .filter_map(|line| line.strip_prefix(b"parent "));
            let parents: Vec<String> = parents.map(|id| id.to_str_lossy().into_owned()).collect();
            parents.join(" ")
        }
        "numparent" if is_commit => head
            .lines()
            .filter(|line| line.starts_with(b"parent "))
            .count()
            .to_string(),
        "tag" if is_tag => line("tag ").unwrap_or_default().to_string(),
        "type" if is_tag => line("type ").unwrap_or_default().to_string(),
        "object" if is_tag => line("object ").unwrap_or_default().to_string(),
        "authorname" | "committername" | "taggername" => {
            let role = field.trim_end_matches("name");
            person(role).map_or(String::new(), |person| person.name.to_string())
        }
        "authoremail" | "committeremail" | "taggeremail" => {
            person(field.trim_end_matches("email")).map_or(String::new(), email)
        }
        "authordate" | "committerdate" | "taggerdate" => {
            date(person(field.trim_end_matches("date")))?
        }
        "creatordate" => date(person("tagger").or_else(|| person("committer")))?,
        "creator" | "author" | "committer" | "tagger" => {
            let role = if field == "creator" {
                if is_tag { "tagger" } else { "committer" }
            } else {
                field
            };
            line(&format!("{role} ")).unwrap_or_default().to_string()
        }
        "subject" | "contents" | "body" if !has_message => String::new(),
        "subject" => title.to_string(),
        "body" => body.to_string(),
        "contents" => match how {
            "subject" => title.to_string(),
            "body" => body.to_string(),
            _ => match how.strip_prefix("lines=") {
                Some(count) => {
                    let count = count.parse().unwrap_or(0);
                    let lines: Vec<&[u8]> = message.lines().take(count).collect();
                    lines.join(&b"\n    "[..]).to_str_lossy().into_owned()
                }
                None => message.to_str_lossy().into_owned(),
            },
        },
        "HEAD" => {
            let head = git.repo.head_name()?;
            let is_head = head.is_some_and(|head| head.as_bstr() == name);
            if is_head { "*".into() } else { " ".into() }
        }
        "upstream" => match branch.and_then(|branch| git.upstream(branch)) {
            None => String::new(),
            Some(upstream) => {
                let full = upstream.to_string();
                match how.split(',').next().unwrap_or_default() {
                    "track" | "trackshort" => {
                        let numbers = match git.reference(&full) {
                            Some(there) => Some(git.ahead_and_behind(id, there)?),
                            None => None,
                        };
                        match (numbers, how) {
                            (Some((0, 0)), "trackshort") => "=".into(),
                            (Some((_, 0)), "trackshort") => ">".into(),
                            (Some((0, _)), "trackshort") => "<".into(),
                            (Some(_), "trackshort") => "<>".into(),
                            (None, _) => "[gone]".into(),
                            (Some((0, 0)), _) => String::new(),
                            (Some((ahead, 0)), _) => format!("[ahead {ahead}]"),
                            (Some((0, behind)), _) => format!("[behind {behind}]"),
                            (Some((ahead, behind)), _) => {
                                format!("[ahead {ahead}, behind {behind}]")
                            }
                        }
                    }
                    "remotename" => {
                        let name = branch.unwrap_or_default();
                        git.setting(&format!("branch.{name}.remote"))
                            .unwrap_or_default()
                    }
                    how => shorten(&full, how),
                }
            }
        },
        "symref" => match git.repo.find_reference(name)?.target() {
            gix::refs::TargetRef::Symbolic(target) => shorten(&target.as_bstr().to_string(), how),
            gix::refs::TargetRef::Object(_) => String::new(),
        },
        "worktreepath" => match branch {
            Some(branch) => crate::worktree::user_of(git, branch)?.unwrap_or_default(),
            None => String::new(),
        },
        "color" => String::new(),
        "tree" | "parent" | "numparent" | "tag" | "type" | "object" | "push" => String::new(),
        _ => return fatal(format!("unknown field name: {atom}")),
    })
}

const FOR_EACH: Known = Known {
    usage: "git for-each-ref [<options>] [<pattern>]
   or: git for-each-ref [--points-at <object>]
   or: git for-each-ref [--merged [<commit>]] [--no-merged [<commit>]]
   or: git for-each-ref [--contains [<commit>]] [--no-contains [<commit>]]",
    options: "s/shell p/perl /python /tcl /count= /format= /color? /exclude= /sort= /points-at= \
              /!merged? /!no-merged? /!contains? /!no-contains? /ignore-case /stdin /include-root-refs",
    style: Style::Usual,
};

pub fn for_each(words: &[String]) -> Result {
    let words = FOR_EACH.read(&join_optional(words, &ABOUT_COMMITS))?;
    let git = Git::open()?;
    let matches = |pattern: &str, name: &str| {
        let options = ristux_programs::glob::Options::default();
        let pattern = pattern.trim_end_matches('/');
        name == pattern
            || name.starts_with(&format!("{pattern}/"))
            || ristux_programs::glob::matches(pattern.as_bytes(), name.as_bytes(), options)
    };
    let mut found = Vec::new();
    for (name, id) in git.references("refs/")? {
        let is_wanted = words.operands.is_empty()
            || words.operands.iter().any(|pattern| matches(pattern, &name));
        let is_excluded = words
            .values("exclude")
            .any(|pattern| matches(pattern, &name));
        if !is_wanted || is_excluded {
            continue;
        }
        let tip = git.peel(id)?;
        let mut is_kept = true;
        for given in &words.options {
            let target = || -> Result<ObjectId> {
                git.peel(git.object(given.value.as_deref().unwrap_or("HEAD"))?)
            };
            is_kept &= match given.name {
                "contains" => git.is_ancestor(target()?, tip)?,
                "no-contains" => !git.is_ancestor(target()?, tip)?,
                "merged" => git.is_ancestor(tip, target()?)?,
                "no-merged" => !git.is_ancestor(tip, target()?)?,
                "points-at" => {
                    let target = target()?;
                    tip == target || id == target
                }
                _ => true,
            };
        }
        if is_kept {
            found.push((name, id));
        }
    }
    for key in words.values("sort") {
        let (is_reversed, field) = match key.strip_prefix('-') {
            Some(field) => (true, field),
            None => (false, key),
        };
        let mut keyed = Vec::new();
        for (name, id) in found {
            let key = match field {
                _ if field.ends_with("date") => (time_of(&git, id, field)?, String::new()),
                "objectsize" => (git.repo.find_object(id)?.data.len() as i64, String::new()),
                "version:refname" | "v:refname" => (0, version_key(&name)),
                field => (0, value_of(&git, field, &name, id)?),
            };
            keyed.push((key, name, id));
        }
        keyed.sort_by(|one, other| {
            let order = one.0.cmp(&other.0);
            if is_reversed { order.reverse() } else { order }
        });
        found = keyed.into_iter().map(|(_, name, id)| (name, id)).collect();
    }
    let count = words.value("count").and_then(|count| count.parse().ok());
    found.truncate(count.unwrap_or(usize::MAX));
    let format = words
        .value("format")
        .unwrap_or("%(objectname) %(objecttype)\t%(refname)");
    let mut out = Vec::new();
    for (name, id) in found {
        writeln!(out, "{}", fill(&git, format, &name, id)?)?;
    }
    std::io::stdout().write_all(&out)?;
    Ok(())
}

/// Makes numbers in a name as long as all others, so that they are in order as text.
pub fn version_key(name: &str) -> String {
    let mut key = String::new();
    let mut digits = String::new();
    for sign in name.chars().chain(['\0']) {
        if sign.is_ascii_digit() {
            digits.push(sign);
            continue;
        }
        if !digits.is_empty() {
            key += &format!("{digits:0>20}");
            digits.clear();
        }
        key.push(sign);
    }
    key
}

const SHOW: Known = Known {
    usage: "git show-ref [--head] [-d | --dereference]
                    [-s | --hash[=<n>]] [--abbrev[=<n>]] [--branches] [--tags]
                    [--] [<pattern>...]
   or: git show-ref --verify [-q | --quiet] [-d | --dereference]
                    [-s | --hash[=<n>]] [--abbrev[=<n>]]
                    [--] [<ref>...]
   or: git show-ref --exclude-existing[=<pattern>]
   or: git show-ref --exists <ref>",
    options: "/tags /heads /branches /exists /verify /head d/dereference s/hash? /abbrev? q/quiet \
              /exclude-existing?",
    style: Style::Usual,
};

pub fn show(words: &[String]) -> Result {
    let words = SHOW.read(words)?;
    let git = Git::open()?;
    let len = words.value("hash").or_else(|| words.value("abbrev"));
    let len = len
        .and_then(|len| len.parse().ok())
        .unwrap_or(match words.has("abbrev") {
            true => 7,
            false => 40usize,
        });
    let show = |id: ObjectId, name: &str| {
        let id = &id.to_string()[..len.clamp(4, 40)];
        match words.has("hash") {
            true => println!("{id}"),
            false => println!("{id} {name}"),
        }
    };
    let show_all = |id: ObjectId, name: &str| -> Result {
        if words.has("quiet") {
            return Ok(());
        }
        show(id, name);
        if words.has("dereference") && git.kind(id)? == Kind::Tag {
            show(git.peel(id)?, &format!("{name}^{{}}"));
        }
        Ok(())
    };
    if words.has("exists") {
        let name = words.operands.first().map_or("", String::as_str);
        return match git.reference(name) {
            Some(_) => Ok(()),
            None => Err(Stop::Error("reference does not exist".into(), 2)),
        };
    }
    if words.has("verify") {
        if words.operands.is_empty() {
            return fatal("--verify requires a reference");
        }
        for name in &words.operands {
            let is_full = name.starts_with("refs/") || name == "HEAD";
            let found = match name.as_str() {
                "HEAD" => git.head()?.id(),
                name if is_full => git.reference(name),
                _ => None,
            };
            match found {
                Some(id) => show_all(id, name)?,
                None if words.has("quiet") => return Err(Stop::Status(1)),
                None => return fatal(format!("'{name}' - not a valid ref")),
            }
        }
        return Ok(());
    }
    let mut is_found = false;
    if words.has("head")
        && let Some(id) = git.head()?.id()
    {
        is_found = true;
        show_all(id, "HEAD")?;
    }
    let is_branches = words.has("heads") || words.has("branches");
    for (name, id) in git.references("refs/")? {
        let is_kind = !is_branches && !words.has("tags")
            || is_branches && name.starts_with("refs/heads/")
            || words.has("tags") && name.starts_with("refs/tags/");
        let ends = |pattern: &String| name == *pattern || name.ends_with(&format!("/{pattern}"));
        if is_kind && (words.operands.is_empty() || words.operands.iter().any(ends)) {
            is_found = true;
            show_all(id, &name)?;
        }
    }
    if is_found {
        Ok(())
    } else {
        Err(Stop::Status(1))
    }
}

const SYMBOLIC: Known = Known {
    usage: "git symbolic-ref [-m <reason>] <name> <ref>
   or: git symbolic-ref [-q] [--short] [--no-recurse] <name>
   or: git symbolic-ref --delete [-q] <name>",
    options: "q/quiet d/delete /short /recurse m=",
    style: Style::Usual,
};

pub fn symbolic(words: &[String]) -> Result {
    let words = SYMBOLIC.read(words)?;
    let git = Git::open()?;
    let target = |name: &str| -> Result<Option<String>> {
        let root = if name.starts_with("refs/") {
            git.repo.common_dir()
        } else {
            git.repo.git_dir()
        };
        let text = std::fs::read_to_string(root.join(name)).unwrap_or_default();
        Ok(text
            .strip_prefix("ref: ")
            .map(|target| target.trim_end().to_owned()))
    };
    match &words.operands[..] {
        [name] if words.has("delete") => {
            if name == "HEAD" {
                return fatal("deleting 'HEAD' is not allowed");
            }
            match target(name)? {
                Some(_) => git.remove_reference(name),
                None => fatal(format!("Cannot delete {name}, not a symbolic ref")),
            }
        }
        [name] => match target(name)? {
            Some(target) if words.has("short") => {
                println!("{}", shorten(&target, "short"));
                Ok(())
            }
            Some(target) => {
                println!("{target}");
                Ok(())
            }
            None if words.has("quiet") => Err(Stop::Status(1)),
            None => fatal(format!("ref {name} is not a symbolic ref")),
        },
        [name, target] => {
            if name == "HEAD" && !target.starts_with("refs/") {
                return fatal("Refusing to point HEAD outside of refs/");
            }
            git.set_symbolic(name, target)
        }
        _ => Err(SYMBOLIC.wrong("")),
    }
}

const UPDATE: Known = Known {
    usage: "git update-ref [<options>] -d <refname> [<old-oid>]
   or: git update-ref [<options>]    <refname> <new-oid> [<old-oid>]
   or: git update-ref [<options>] --stdin [-z]",
    options: "m= d /deref /no-deref z /stdin /create-reflog",
    style: Style::Usual,
};

pub fn update(words: &[String]) -> Result {
    let words = UPDATE.read(words)?;
    let git = Git::open()?;
    let message = words.value("m").unwrap_or_default();
    let change = |name: &str, new: Option<&str>, old: Option<&str>| -> Result {
        let is_none = |word: &str| word.is_empty() || word.chars().all(|sign| sign == '0');
        let now = if name == "HEAD" {
            git.head()?.id()
        } else {
            git.reference(name)
        };
        if let Some(old) = old {
            let wanted = if is_none(old) {
                None
            } else {
                Some(git.object(old)?)
            };
            if wanted != now {
                let why = match (now, wanted) {
                    (Some(now), Some(wanted)) => format!("is at {now} but expected {wanted}"),
                    (Some(_), None) => "reference already exists".into(),
                    _ => format!("unable to resolve reference '{name}'"),
                };
                return fatal(format!(
                    "update_ref failed for ref '{name}': cannot lock ref '{name}': {why}"
                ));
            }
        }
        match new.filter(|new| !is_none(new)) {
            Some(new) => {
                let Some(id) = git.find(new) else {
                    return fatal(format!("{new}: not a valid SHA1"));
                };
                git.move_to(name, id, message)
            }
            None if now.is_some() => git.remove_reference(name),
            None => Ok(()),
        }
    };
    if words.has("stdin") {
        let text = std::io::read_to_string(std::io::stdin())?;
        for line in text.lines() {
            let mut parts = line.split(' ');
            let command = parts.next().unwrap_or_default();
            let parts: Vec<&str> = parts.collect();
            match (command, &parts[..]) {
                ("update", [name, new, rest @ ..]) => {
                    change(name, Some(new), rest.first().copied())?
                }
                ("create", [name, new]) => change(name, Some(new), Some(""))?,
                ("delete", [name, rest @ ..]) => change(name, None, rest.first().copied())?,
                ("start" | "prepare" | "commit" | "option" | "verify", _) => {}
                _ => return fatal(format!("unknown command: {line}")),
            }
        }
        return Ok(());
    }
    match &words.operands[..] {
        [name] if words.has("d") => change(name, None, None),
        [name, old] if words.has("d") => change(name, None, Some(old)),
        [name, new] => change(name, Some(new), None),
        [name, new, old] => change(name, Some(new), Some(old)),
        _ => Err(UPDATE.wrong("")),
    }
}

const DESCRIBE: Known = Known {
    usage: "git describe [--all] [--tags] [--contains] [--abbrev=<n>] [<commit-ish>...]
   or: git describe [--all] [--tags] [--contains] [--abbrev=<n>] --dirty[=<mark>]
   or: git describe <blob>",
    options: "/contains /debug /all /tags /long /first-parent /abbrev? /exact-match /candidates= \
              /match= /exclude= /always /dirty? /broken?",
    style: Style::Usual,
};

pub fn describe(words: &[String]) -> Result {
    let words = DESCRIBE.read(words)?;
    let git = Git::open()?;
    let mut names = words.operands.clone();
    if names.is_empty() {
        names.push("HEAD".into());
    }
    let matches = |pattern: &str, name: &str| {
        let options = ristux_programs::glob::Options::default();
        ristux_programs::glob::matches(pattern.as_bytes(), name.as_bytes(), options)
    };
    // The best name of each commit, where tags with a message are better than others.
    let mut tags: std::collections::HashMap<ObjectId, (u8, i64, String)> = Default::default();
    let start = if words.has("all") {
        "refs/"
    } else {
        "refs/tags/"
    };
    let mut has_light = false;
    for (name, id) in git.references(start)? {
        let is_annotated = git.kind(id)? == Kind::Tag;
        let rank = if is_annotated { 2 } else { 1 };
        if !is_annotated && !words.has("tags") && !words.has("all") {
            has_light = true;
            continue;
        }
        let shown = name.strip_prefix(start).unwrap_or(&name).to_owned();
        let short = name.strip_prefix("refs/tags/").unwrap_or(&shown);
        let mut wanted = words.values("match").peekable();
        if wanted.peek().is_some() && !wanted.any(|pattern| matches(pattern, short))
            || words
                .values("exclude")
                .any(|pattern| matches(pattern, short))
        {
            continue;
        }
        let time = time_of(&git, id, "creatordate")?;
        let commit = git.peel(id)?;
        let entry = tags.entry(commit).or_insert((0, 0, String::new()));
        if (rank, time) > (entry.0, entry.1) {
            *entry = (rank, time, shown);
        }
    }
    let len = match words.state("abbrev") {
        Some(false) => Some(0),
        _ => words.value("abbrev").and_then(|len| len.parse().ok()),
    };
    let short = |id: ObjectId| match len {
        Some(0) | None => git.short(id),
        Some(len) => id.to_string()[..usize::clamp(len, 4, 40)].to_owned(),
    };
    let mut end = String::new();
    if words.has("dirty") || words.has("broken") {
        let state = crate::state::State::read(&git, crate::state::Untracked::No, false, &[])?;
        if !state.is_clean() {
            end = words.value("dirty").unwrap_or("-dirty").to_owned();
        }
    }
    for name in names {
        let Some(id) = git.find(&name) else {
            return fatal(format!("Not a valid object name {name}"));
        };
        let id = git.peel(id)?;
        if words.has("contains") {
            println!(
                "{}",
                name_from_tags(&git, id, &tags_for_names(&git)?, &name, words.has("always"))?
            );
            continue;
        }
        if let Some((_, _, tag)) = tags.get(&id)
            && !words.has("long")
        {
            println!("{tag}{end}");
            continue;
        }
        if words.has("exact-match") && !tags.contains_key(&id) {
            return fatal(format!("no tag exactly matches '{id}'"));
        }
        // The nearest tag is the one with the fewest commits since.
        let mut best: Option<(usize, usize, String)> = None;
        let mut all = crate::changes::Filter::new(&git, &[])?;
        let mut walk = crate::revisions::Walk::new(&git, &mut all)?;
        walk.first_parent = words.has("first-parent");
        walk.start(&[id], &[])?;
        let mut candidates = Vec::new();
        while let Some(reached) = walk.next()? {
            if tags.contains_key(&reached.id) {
                candidates.push(reached.id);
                if candidates.len() == 10 {
                    break;
                }
            }
        }
        for (at, candidate) in candidates.iter().enumerate() {
            let mut all = crate::changes::Filter::new(&git, &[])?;
            let mut walk = crate::revisions::Walk::new(&git, &mut all)?;
            walk.first_parent = words.has("first-parent");
            walk.start(&[id], &[*candidate])?;
            let mut count = 0;
            while walk.next()?.is_some() {
                count += 1;
            }
            if best.as_ref().is_none_or(|(most, _, _)| count < *most) {
                best = Some((count, at, tags[candidate].2.clone()));
            }
        }
        match best {
            Some((_, _, tag)) if len == Some(0) => println!("{tag}{end}"),
            Some((count, _, tag)) => println!("{tag}-{count}-g{}{end}", short(id)),
            None if words.has("always") => println!("{}{end}", short(id)),
            None if tags.is_empty() && !has_light => {
                return fatal("No names found, cannot describe anything.");
            }
            None if has_light => {
                return fatal(format!(
                    "No annotated tags can describe '{id}'.\nHowever, there were unannotated \
                     tags: try --tags."
                ));
            }
            None => {
                return fatal(format!(
                    "No tags can describe '{id}'.\nTry --always, or create some tags."
                ));
            }
        }
    }
    Ok(())
}

fn tags_for_names(git: &Git) -> Result<Vec<(String, ObjectId)>> {
    let mut found = Vec::new();
    for (name, id) in git.references("refs/tags/")? {
        let is_tag = git.kind(id)? == Kind::Tag;
        let short = name["refs/tags/".len()..].to_owned();
        found.push((
            if is_tag { format!("{short}^0") } else { short },
            git.peel(id)?,
        ));
    }
    Ok(found)
}

/// Names a commit by the way from a later tag, as in `v1.0~3`.
fn name_from_tags(
    git: &Git,
    id: ObjectId,
    tags: &[(String, ObjectId)],
    word: &str,
    always: bool,
) -> Result<String> {
    let mut best: Option<(usize, String)> = None;
    for (name, tip) in tags {
        let mut at = Some(*tip);
        let mut steps = 0;
        while let Some(here) = at {
            if here == id {
                if best.as_ref().is_none_or(|(least, _)| steps < *least) {
                    let plain = name.trim_end_matches("^0");
                    let shown = if steps == 0 {
                        name.clone()
                    } else {
                        format!("{plain}~{steps}")
                    };
                    best = Some((steps, shown));
                }
                break;
            }
            steps += 1;
            at = git.info(here)?.parents.first().copied();
        }
    }
    match best {
        Some((_, name)) => Ok(name),
        None if always => Ok(git.short(id)),
        None => {
            let _ = word;
            fatal(format!("cannot describe '{id}'"))
        }
    }
}

pub fn reflog(words: &[String]) -> Result {
    let mut words = words.to_vec();
    match words.first().map(String::as_str) {
        Some("show") => {
            words.remove(0);
        }
        Some("exists") => {
            let git = Git::open()?;
            let name = words.get(1).map_or("", String::as_str);
            return match git.repo.common_dir().join("logs").join(name).exists() {
                true => Ok(()),
                false => Err(Stop::Status(1)),
            };
        }
        Some("list") => {
            let git = Git::open()?;
            println!("HEAD");
            for (name, _) in git.references("refs/")? {
                if git.repo.common_dir().join("logs").join(&name).exists() {
                    println!("{name}");
                }
            }
            return Ok(());
        }
        Some("delete") => {
            let git = Git::open()?;
            for word in words[1..].iter().filter(|word| !word.starts_with('-')) {
                delete_entry(&git, word)?;
            }
            return Ok(());
        }
        Some("expire") => return crate::keep::expire_logs(&words[1..]),
        _ => {}
    }
    let mut all = vec![
        "-g".to_owned(),
        "--abbrev-commit".into(),
        "--pretty=oneline".into(),
    ];
    all.append(&mut words);
    crate::log::log(&all)
}

/// Removes an entry such as `stash@{1}` from the log of a reference.
pub fn delete_entry(git: &Git, word: &str) -> Result {
    let entry = word
        .strip_suffix('}')
        .and_then(|word| word.split_once("@{"));
    let Some((name, Ok(at))) = entry.map(|(name, at)| (name, at.parse::<usize>())) else {
        return error(format!("not a reflog: {word}"));
    };
    let logs = git.repo.common_dir().join("logs");
    let places = ["", "refs/", "refs/heads/"].map(|start| logs.join(format!("{start}{name}")));
    let Some(path) = places.iter().find(|path| path.is_file()) else {
        return error(format!("no reflog for '{word}'"));
    };
    let text = std::fs::read(path)?;
    let mut lines: Vec<Vec<u8>> = text.lines().map(<[u8]>::to_vec).collect();
    if at >= lines.len() {
        return error(format!("no reflog entry for '{word}'"));
    }
    let place = lines.len() - 1 - at;
    let gone = lines.remove(place);
    // The next one starts where the removed one did.
    if let Some(next) = lines.get_mut(place) {
        next[..40].copy_from_slice(&gone[..40]);
    }
    let mut text = lines.join(&b'\n');
    if !text.is_empty() {
        text.push(b'\n');
    }
    crate::moves::write_whole(path, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_get_shorter() {
        assert_eq!(shorten("refs/heads/a/b", "short"), "a/b");
        assert_eq!(shorten("refs/remotes/origin/HEAD", "short"), "origin");
        assert_eq!(shorten("refs/heads/a/b", "lstrip=3"), "b");
        assert_eq!(shorten("refs/heads/a/b", "lstrip=-1"), "b");
        assert_eq!(shorten("refs/heads/a/b", "rstrip=2"), "refs/heads");
    }

    #[test]
    fn versions_are_in_order() {
        assert!(version_key("v1.9") < version_key("v1.10"));
    }
}
