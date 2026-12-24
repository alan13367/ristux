//! Commands that only a few people use: `replace`, `hook`, `interpret-trailers`, and others.

use std::{
    fs,
    io::{Read, Write},
};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
    objs::Kind,
};

use crate::{
    repository::Git,
    stop::{About, Result, Stop, error, fatal},
    trailers::{self, Trailer},
    words::{Known, Style},
};

const REPLACE: Known = Known {
    usage: "git replace [-f] <object> <replacement>
   or: git replace [-f] --edit <object>
   or: git replace [-f] --graft <commit> [<parent>...]
   or: git replace [-f] --convert-graft-file
   or: git replace -d <object>...
   or: git replace [--format=<format>] [-l [<pattern>]]

    -l, --list            list replace refs
    -d, --delete          delete replace refs
    -e, --edit            edit existing object
    -g, --graft           change a commit's parents
    --convert-graft-file  convert existing graft file
    -f, --[no-]force      replace the ref if it exists
    --[no-]raw            do not pretty-print contents for --edit
    --[no-]format <format>
                          use this format
",
    options: "l/!list d/!delete g/!graft f/force /format=",
    style: Style::Usual,
};

const REPLACED: &str = "refs/replace/";

fn refuse<T>(why: String) -> Result<T> {
    Err(Stop::Error(why, 255))
}

pub fn replace(words: &[String]) -> Result {
    let words = REPLACE.read(words)?;
    let mut git = Git::open()?;
    // Names mean the objects themselves here.
    git.repo.objects.ignore_replacements = true;
    let name_of = |id: ObjectId| format!("{REPLACED}{id}");
    let put = |old: ObjectId, new: ObjectId| -> Result {
        let is_known = git.reference(&name_of(old)).is_some();
        if is_known && !words.has("force") {
            return refuse(format!("replace ref '{}' already exists", name_of(old)));
        }
        git.move_to(&name_of(old), new, "")
    };
    if words.has("delete") {
        if words.operands.is_empty() {
            return Err(REPLACE.stopped("-d needs at least one argument"));
        }
        let mut is_wrong = false;
        for word in &words.operands {
            let Some(full) = git.find(word).map(|id| id.to_string()) else {
                eprintln!("error: failed to resolve '{word}' as a valid ref");
                is_wrong = true;
                continue;
            };
            let name = format!("{REPLACED}{full}");
            if git.reference(&name).is_none() {
                eprintln!("error: replace ref '{full}' not found");
                is_wrong = true;
                continue;
            }
            git.remove_reference(&name)?;
            println!("Deleted replace ref '{full}'");
        }
        return if is_wrong {
            Err(Stop::Status(1))
        } else {
            Ok(())
        };
    }
    if words.has("graft") {
        let Some((word, parents)) = words.operands.split_first() else {
            return Err(REPLACE.stopped("-g needs at least one argument"));
        };
        let old = git.commit(word)?;
        let mut text = Vec::new();
        let data = git.repo.find_object(old)?.detach().data;
        let (head, message) = data.split_once_str("\n\n").unwrap_or((&data, b""));
        for line in ByteSlice::lines(head) {
            if line.starts_with(b"parent ") {
                continue;
            }
            text.extend_from_slice(line);
            text.push(b'\n');
            if line.starts_with(b"tree ") {
                for parent in parents {
                    text.extend_from_slice(format!("parent {}\n", git.commit(parent)?).as_bytes());
                }
            }
        }
        text.push(b'\n');
        text.extend_from_slice(message);
        let new = git.write_raw(Kind::Commit, &text)?;
        if new == old {
            return refuse(format!("new commit is the same as the old one: '{old}'"));
        }
        return put(old, new);
    }
    if let ([old, new], false) = (&words.operands[..], words.has("list")) {
        let find = |word: &String| match git.find(word) {
            Some(id) => Ok(id),
            None => refuse(format!("failed to resolve '{word}' as a valid ref")),
        };
        let (one, two) = (find(old)?, find(new)?);
        let (kind, other) = (git.kind(one)?, git.kind(two)?);
        if kind != other && !words.has("force") {
            return refuse(format!(
                "Objects must be of the same type.\n\
                 '{old}' points to a replaced object of type '{kind}'\n\
                 while '{new}' points to a replacement object of type '{other}'."
            ));
        }
        return put(one, two);
    }
    let pattern = match &words.operands[..] {
        [] => None,
        [pattern] if words.has("list") => Some(pattern),
        [_] => return Err(REPLACE.stopped("bad number of arguments")),
        _ => return Err(REPLACE.stopped("bad number of arguments")),
    };
    let form = words.value("format").unwrap_or("short");
    if !matches!(form, "short" | "medium" | "long") {
        return refuse(format!(
            "invalid replace format '{form}'\n\
             valid formats are 'short', 'medium' and 'long'"
        ));
    }
    for (name, new) in git.references(REPLACED)? {
        let old = &name[REPLACED.len()..];
        let options = ristux_programs::glob::Options::default();
        let fits = |pattern: &String| {
            ristux_programs::glob::matches(pattern.as_bytes(), old.as_bytes(), options)
        };
        if !pattern.is_none_or(fits) {
            continue;
        }
        match form {
            "short" => println!("{old}"),
            "medium" => println!("{old} -> {new}"),
            _ => {
                let id = ObjectId::from_hex(old.as_bytes())?;
                println!("{old} ({}) -> {new} ({})", git.kind(id)?, git.kind(new)?);
            }
        }
    }
    Ok(())
}

const HOOK: Known = Known {
    usage: "git hook run [--ignore-missing] [--to-stdin=<path>] <hook-name> [-- <hook-args>]
",
    options: "",
    style: Style::Usual,
};

const RUN: Known = Known {
    usage: "git hook run [--ignore-missing] [--to-stdin=<path>] <hook-name> [-- <hook-args>]

    --[no-]ignore-missing silently ignore missing requested <hook-name>
    --[no-]to-stdin <path>
                          file to read into hooks' stdin
",
    options: "/ignore-missing /to-stdin=",
    style: Style::Usual,
};

pub fn hook(words: &[String]) -> Result {
    let words = match words.split_first() {
        Some((first, rest)) if first == "run" => RUN.read(rest)?,
        Some((first, _)) if !first.starts_with('-') => {
            return Err(HOOK.wrong(&format!("unknown subcommand: `{first}'")));
        }
        _ => return Err(HOOK.wrong("need a subcommand")),
    };
    let Some((name, rest)) = words.operands.split_first() else {
        return Err(RUN.wrong(""));
    };
    if !rest.is_empty() && words.before_dashes != Some(1) {
        return Err(RUN.wrong(""));
    }
    let input = match words.value("to-stdin") {
        Some(path) => Some(fs::read_to_string(path).about(format!("could not open '{path}'"))?),
        None => None,
    };
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    match Git::open()?.hook_status(name, &rest, input.as_deref())? {
        Some(0) => Ok(()),
        Some(status) => Err(Stop::Status(status)),
        None if words.has("ignore-missing") => Ok(()),
        None => error(format!("cannot find a hook named {name}")),
    }
}

const TRAILERS: Known = Known {
    usage: "git interpret-trailers [--in-place] [--trim-empty]
                              [(--trailer (<key>|<key-alias>)[(=|:)<value>])...]
                              [--parse] [<file>...]

    --[no-]in-place       edit files in place
    --[no-]trim-empty     trim empty trailers
    --[no-]where <placement>
                          where to place the new trailer
    --[no-]if-exists <action>
                          action if trailer already exists
    --[no-]if-missing <action>
                          action if trailer is missing
    --[no-]only-trailers  output only the trailers
    --[no-]only-input     do not apply trailer.* configuration variables
    --[no-]unfold         reformat multiline trailer values as single-line values
    --parse               alias for --only-trailers --only-input --unfold
    --no-divider          do not treat \"---\" as the end of input
    --divider             opposite of --no-divider
    --[no-]trailer <trailer>
                          trailer(s) to add
",
    options: "/in-place /trim-empty /where= /if-exists= /if-missing= /only-trailers /only-input \
              /unfold /!parse /divider /trailer=",
    style: Style::Usual,
};

/// What to do with a new line, as the options before it said.
struct Added {
    name: String,
    value: String,
    place: String,
    if_exists: String,
    if_missing: String,
}

impl Added {
    fn put(self, all: &mut Vec<Trailer>) {
        let is_same_name = |one: &Trailer| {
            let name = one.name.as_deref();
            name.is_some_and(|name| name.eq_ignore_ascii_case(&self.name))
        };
        let is_late = matches!(self.place.as_str(), "end" | "after");
        let found = match is_late {
            true => all.iter().rposition(is_same_name),
            false => all.iter().position(is_same_name),
        };
        let is_same = |one: &Trailer| is_same_name(one) && one.value == self.value;
        let at = match (self.place.as_str(), found) {
            ("after", Some(found)) => found + 1,
            ("before", Some(found)) => found,
            ("start" | "before", _) => 0,
            _ => all.len(),
        };
        let new = Trailer {
            name: Some(self.name.clone()),
            value: self.value.clone(),
        };
        let Some(found) = found else {
            if self.if_missing != "donothing" {
                all.insert(at, new);
            }
            return;
        };
        let neighbor = if is_late { at.checked_sub(1) } else { Some(at) };
        let is_beside = neighbor.and_then(|at| all.get(at)).is_some_and(is_same);
        match self.if_exists.as_str() {
            "donothing" => {}
            "addifdifferent" if all.iter().any(is_same) => {}
            "addifdifferentneighbor" if is_beside => {}
            "replace" => {
                all.insert(at, new);
                all.remove(if at <= found { found + 1 } else { found });
            }
            _ => all.insert(at, new),
        }
    }
}

pub fn interpret_trailers(words: &[String]) -> Result {
    let words = TRAILERS.read(words)?;
    let settings = crate::settings::Settings::here();
    let is_parsing = words.has("parse");
    let setting = |name: &str, usual: &str| settings.get(name).unwrap_or(usual.into());
    let mut place = setting("trailer.where", "end");
    let mut if_exists = setting("trailer.ifexists", "addIfDifferentNeighbor");
    let mut if_missing = setting("trailer.ifmissing", "add");
    let mut added = Vec::new();
    for given in &words.options {
        let value = given.value.clone().unwrap_or_default();
        match given.name {
            "where" => {
                if !["after", "before", "end", "start"].contains(&value.as_str()) {
                    return Err(TRAILERS.wrong(&format!("unknown value '{value}' for key 'where'")));
                }
                place = value;
            }
            "if-exists" => if_exists = value,
            "if-missing" => if_missing = value,
            "trailer" if given.is_on => {
                let (name, text) = match value.find(['=', ':']) {
                    Some(at) => (value[..at].trim(), value[at + 1..].trim()),
                    None => (value.trim(), ""),
                };
                if name.is_empty() {
                    eprintln!("error: empty trailer token in trailer '{value}'");
                    continue;
                }
                let own = |key: &str| settings.get(&format!("trailer.{name}.{key}"));
                let key = own("key").unwrap_or(name.into());
                added.push((
                    key.trim_end_matches([':', ' ']).to_owned(),
                    text.to_owned(),
                    own("where").unwrap_or(place.clone()),
                    own("ifexists").unwrap_or(if_exists.clone()).to_lowercase(),
                    own("ifmissing")
                        .unwrap_or(if_missing.clone())
                        .to_lowercase(),
                ));
            }
            _ => {}
        }
    }
    let only = words.has("only-trailers") || is_parsing;
    let unfolds = words.has("unfold") || is_parsing;
    let change = |text: &str| -> String {
        // A line with `---` starts a patch, which is no part of the message.
        let mut end = text.len();
        if words.state("divider") != Some(false) {
            let mut at = 0;
            for line in text.split_inclusive('\n') {
                let rest = line.strip_prefix("---");
                if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
                {
                    end = at;
                    break;
                }
                at += line.len();
            }
        }
        let (message, after) = text.split_at(end);
        let block = trailers::block(message);
        let mut all = block.map(trailers::read).unwrap_or_default();
        for (name, value, place, if_exists, if_missing) in &added {
            Added {
                name: name.clone(),
                value: value.clone(),
                place: place.clone(),
                if_exists: if_exists.clone(),
                if_missing: if_missing.clone(),
            }
            .put(&mut all);
        }
        let mut out = String::new();
        if !only {
            let body = match block {
                Some(block) => &message[..message.rfind(block).unwrap_or(message.len())],
                None => message,
            };
            out.push_str(body);
            if !body.is_empty() && !body.ends_with('\n') {
                out.push('\n');
            }
            if block.is_none() && !out.ends_with("\n\n") {
                out.push('\n');
            }
        }
        for Trailer { name, value } in &all {
            if words.has("trim-empty") && value.is_empty() {
                continue;
            }
            let value = match unfolds {
                true => value.lines().map(str::trim).collect::<Vec<_>>().join(" "),
                false => value.clone(),
            };
            match name {
                Some(name) => out.push_str(&format!("{name}: {value}\n")),
                None if only => {}
                None => out.push_str(&format!("{value}\n")),
            }
        }
        if !only {
            out.push_str(after);
        }
        out
    };
    if words.operands.is_empty() {
        if words.has("in-place") {
            return fatal("no input file given for in-place editing");
        }
        let mut text = Vec::new();
        std::io::stdin().read_to_end(&mut text)?;
        let text = change(&String::from_utf8_lossy(&text));
        std::io::stdout().write_all(text.as_bytes())?;
    }
    for path in &words.operands {
        let what = format!("could not read input file '{path}'");
        let text = change(&String::from_utf8_lossy(&fs::read(path).about(what)?));
        match words.has("in-place") {
            true => fs::write(path, text)?,
            false => std::io::stdout().write_all(text.as_bytes())?,
        }
    }
    Ok(())
}

pub fn unpack_file(words: &[String]) -> Result {
    let [word] = words else {
        eprintln!("usage: git unpack-file <blob>");
        return Err(Stop::Status(129));
    };
    let git = Git::open()?;
    let Some(id) = git.find(word) else {
        return fatal(format!("Not a valid object name {word}"));
    };
    if !git.is_blob(id) {
        return fatal(format!("unable to read blob object {id}"));
    }
    let text = git.repo.find_object(id)?.detach().data;
    for number in 0..100_000 {
        let name = format!(".merge_file_{number:06}");
        match fs::File::create_new(&name) {
            Ok(mut file) => {
                file.write_all(&text)?;
                println!("{name}");
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    fatal("unable to create temp-file")
}

pub fn request_pull(words: &[String]) -> Result {
    let known = Known {
        usage: "git request-pull [options] start url [end]

    -p                    show patch text as well
",
        options: "p",
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let (start, address, end) = match &words.operands[..] {
        [start, address] => (start, address, "HEAD"),
        [start, address, end] => (start, address, end.as_str()),
        _ => return Err(known.wrong("")),
    };
    let git = Git::open()?;
    let not_valid = |word: &str| {
        eprintln!("fatal: Not a valid revision: {word}");
        Stop::Status(1)
    };
    let (local, far) = end.split_once(':').unwrap_or((end, end));
    let base = match git.find(start) {
        Some(id) => git.peel(id)?,
        None => return Err(not_valid(start)),
    };
    let head = match git.find(local) {
        Some(id) => git.peel(id)?,
        None => return Err(not_valid(local)),
    };
    let Some(shared) = git.bases(base, head)?.first().copied() else {
        return fatal(format!("No commits in common between {start} and {local}"));
    };
    let ask = |words: &[&str]| -> Result<String> {
        let output = crate::wire::own_command()
            .args(words)
            .stderr(std::process::Stdio::inherit())
            .output()?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let listed = ask(&["ls-remote", address])?;
    let far = far.trim_start_matches("refs/heads/");
    let is_named = |name: &str| {
        name == far
            || ["refs/heads/", "refs/tags/"]
                .iter()
                .any(|start| name.strip_prefix(start) == Some(far))
    };
    let fits = |line: &&str| {
        let (id, name) = line.split_once('\t').unwrap_or_default();
        id == head.to_string() && is_named(name)
    };
    let is_there = listed.lines().any(|line| fits(&line));
    let (shared, head) = (shared.to_string(), head.to_string());
    if !is_there {
        eprintln!("warn: No match for commit {head} found at {address}");
        eprintln!("warn: Are you sure you pushed '{far}' there?");
    }
    let range = format!("{shared}..{head}");
    let what = "%H:%n%n  %s (%ci)%n";
    let show = |start: &str, id: &str| ask(&["log", "-1", &format!("--format={start}{what}"), id]);
    let mut out = show("The following changes since commit ", &shared)?;
    let far = if words.operands.len() < 3 { "" } else { far };
    let place = format!("{address} {far}");
    out.push_str(&format!(
        "are available in the Git repository at:\n\n  {place}\n\n"
    ));
    out.push_str(&show("for you to fetch changes up to ", &head)?);
    out.push_str(&format!("{}\n", "-".repeat(64)));
    out.push_str(&ask(&["shortlog", &range])?);
    let mut diff = vec!["diff", "-M", "--stat", "--summary"];
    diff.extend(words.has("p").then_some("-p"));
    diff.push(&range);
    out.push_str(&ask(&diff)?);
    std::io::stdout().write_all(out.as_bytes())?;
    if !is_there {
        return Err(Stop::Status(1));
    }
    Ok(())
}

/// `git mktag`: a tag from its text, as `git cat-file tag` shows it.
pub fn make_tag(words: &[String]) -> Result {
    if !words.is_empty() {
        eprintln!("usage: git mktag");
        return Err(Stop::Status(129));
    }
    let git = Git::open()?;
    let mut text = Vec::new();
    std::io::stdin().read_to_end(&mut text)?;
    let wrong = |what: &str| {
        eprintln!("error: tag input does not pass fsck: {what}");
        fatal("tag on stdin did not pass our strict fsck check")
    };
    let Some((head, _)) = text.split_once_str("\n\n") else {
        return wrong("unterminatedHeader: unterminated header");
    };
    let mut lines = ByteSlice::lines(head).map(|line| BString::from(line).to_string());
    let mut next = |name: &str| {
        lines
            .next()?
            .strip_prefix(&format!("{name} "))
            .map(str::to_owned)
    };
    let Some(id) = next("object") else {
        return wrong("missingObject: invalid format - expected 'object' line");
    };
    let Ok(id) = ObjectId::from_hex(id.as_bytes()) else {
        return wrong("badObjectSha1: invalid 'object' line format - bad sha1");
    };
    let Some(kind) = next("type") else {
        return wrong("missingTypeEntry: invalid format - expected 'type' line");
    };
    if next("tag").is_none() {
        return wrong("missingTagEntry: invalid format - expected 'tag' line");
    }
    if next("tagger").is_none() {
        return wrong("missingTaggerEntry: invalid format - expected 'tagger' line");
    }
    if !git.repo.has_object(id) {
        return fatal(format!("could not read tagged object '{id}'"));
    }
    let found = git.kind(id)?;
    if found.to_string() != kind {
        return fatal(format!(
            "object '{id}' tagged as '{kind}', but is a '{found}' type"
        ));
    }
    println!("{}", git.write_raw(Kind::Tag, &text)?);
    Ok(())
}
