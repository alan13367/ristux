//! `git format-patch`: writes commits as mails that `git am` can read.

use std::{fs, io::Write, path::PathBuf};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    changes::{Filter, Source},
    log::{OPTIONS, each, start},
    patch::Shape,
    pretty::{Commit, MailHead, Person, file_name_of, mail_head},
    repository::Git,
    revisions::{Tip, title_and_body},
    stop::{About, Result, Stop, fatal},
    trailers::add as add_trailer,
    words::{Given, Known, Style, Words},
};

const USAGE: &str = "git format-patch [<options>] [<since> | <revision-range>]

    -n, --[no-]numbered   use [PATCH n/m] even with a single patch
    -N, --no-numbered     use [PATCH] even with multiple patches
    --numbered            opposite of --no-numbered
    -s, --[no-]signoff    add a Signed-off-by trailer
    --[no-]stdout         print patches to standard out
    --[no-]cover-letter   generate a cover letter
    --[no-]numbered-files use simple number sequence for output file names
    --[no-]suffix <sfx>   use <sfx> instead of '.patch'
    --[no-]start-number <n>
                          start numbering patches at <n> instead of 1
    -v, --[no-]reroll-count <reroll-count>
                          mark the series as Nth re-roll
    --[no-]filename-max-length <n>
                          max length of output filename
    --[no-]rfc[=<rfc>]    add <rfc> (default 'RFC') before 'PATCH'
    --[no-]cover-from-description <cover-from-description-mode>
                          generate parts of a cover letter based on a branch's description
    --[no-]description-file <file>
                          use branch description from file
    --subject-prefix <prefix>
                          use [<prefix>] instead of [PATCH]
    -o, --output-directory <dir>
                          store resulting files in <dir>
    -k, --keep-subject    don't strip/add [PATCH]
    --no-binary           don't output binary diffs
    --binary              opposite of --no-binary
    --[no-]zero-commit    output all-zero hash in From header
    --[no-]ignore-if-in-upstream
                          don't include a patch matching a commit upstream
    -p, --no-stat         show patch format instead of default (patch + stat)
    --stat                opposite of --no-stat

Messaging
    --[no-]add-header <header>
                          add email header
    --[no-]to <email>     add To: header
    --[no-]cc <email>     add Cc: header
    --[no-]from[=<ident>] set From address to <ident> (or committer ident if absent)
    --[no-]in-reply-to <message-id>
                          make first mail a reply to <message-id>
    --[no-]attach[=<boundary>]
                          attach the patch
    --[no-]inline[=<boundary>]
                          inline the patch
    --[no-]thread[=<style>]
                          enable message threading, styles: shallow, deep
    --[no-]signature <signature>
                          add a signature
    --[no-]base <base-commit>
                          add prerequisite tree info to the patch series
    --[no-]signature-file <file>
                          add a signature from a file
    -q, --[no-]quiet      don't print the patch filenames
    --[no-]progress       show progress while generating patches
";

/// The name of the program in the last line of each mail.
const VERSION: &str = crate::VERSION;
const BOUNDARY: &str = "------------";

struct Series<'a> {
    git: &'a Git,
    notes: Vec<crate::notes::Notes>,
    shape: Shape,
    /// What stands between the message and the patch.
    lists: Shape,
    patterns: Vec<BString>,
    prefix: String,
    keeps_subject: bool,
    signs_off: bool,
    /// Whom the mails are from, if that is not the author.
    from: Option<Person>,
    names_author: bool,
    /// The lines below the subject.
    headers: String,
    signature: String,
    with_zero_id: bool,
    /// Whether the patch is a part of its own: its boundary, and `attachment` or `inline`.
    parts: Option<(String, &'static str)>,
    suffix: String,
    longest_name: usize,
    only_numbers: bool,
    version: Option<String>,
    directory: Option<PathBuf>,
    is_quiet: bool,
    /// The number of the last one, if they are numbered.
    total: Option<usize>,
    base: Option<String>,
    is_deep: bool,
    threads: bool,
    has_cover: bool,
    /// The mails that the next one answers.
    known_ids: Vec<String>,
    last_id: Option<String>,
}

impl Series<'_> {
    fn title_start(&self, number: usize) -> String {
        if self.keeps_subject {
            return String::new();
        }
        let gap = if self.prefix.is_empty() { "" } else { " " };
        match self.total {
            Some(total) => {
                let digits = total.to_string().len();
                format!("[{}{gap}{number:0digits$}/{total}]", self.prefix)
            }
            None if self.prefix.is_empty() => String::new(),
            None => format!("[{}]", self.prefix),
        }
    }

    fn file_name(&self, number: usize, title: &str) -> String {
        if self.only_numbers {
            return number.to_string();
        }
        let mut name = match &self.version {
            Some(version) => format!("{}-", file_name_of(&format!("v{version}"))),
            None => String::new(),
        };
        name += &format!("{number:04}-{title}");
        name.truncate(self.longest_name.saturating_sub(self.suffix.len() + 1));
        name + &self.suffix
    }

    /// The lines that make a mail an answer to others.
    fn thread_lines(&mut self, base: &str, committer: &Person, is_first: bool) -> String {
        let mut text = String::new();
        if self.threads {
            if let Some(last) = self.last_id.take() {
                // In a flat thread all answer the same mail, which is the cover if there is one.
                let has_common = !self.known_ids.is_empty() && !(self.has_cover && is_first);
                if self.is_deep || !has_common {
                    self.known_ids.push(last);
                }
            }
            let time = ristux_programs::dates::now();
            let id = format!("{base}.{time}.git.{}", committer.email);
            text += &format!("Message-ID: <{id}>\n");
            self.last_id = Some(id);
        }
        if let Some(last) = self.known_ids.last() {
            text += &format!("In-Reply-To: <{last}>\n");
            for (at, id) in self.known_ids.iter().enumerate() {
                let start = if at == 0 { "References: " } else { "\t" };
                text += &format!("{start}<{id}>\n");
            }
        }
        text
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        if let Some(base) = self.base.take() {
            out.extend_from_slice(base.as_bytes());
        }
        match &self.parts {
            Some((boundary, _)) => {
                out.extend_from_slice(format!("\n--{BOUNDARY}{boundary}--\n\n\n").as_bytes());
            }
            None if !self.signature.is_empty() => {
                let end = if self.signature.ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                out.extend_from_slice(format!("-- \n{}{end}\n", self.signature).as_bytes());
            }
            None => {}
        }
    }

    fn write(&self, name: &str, out: &[u8]) -> Result {
        let Some(directory) = &self.directory else {
            std::io::stdout().write_all(out)?;
            return Ok(());
        };
        let path = directory.join(name);
        let shown = path.strip_prefix(".").unwrap_or(&path).display();
        if !self.is_quiet {
            println!("{shown}");
        }
        fs::write(&path, out).about(format!("cannot open patch file {shown}"))
    }

    fn id_of(&self, id: ObjectId) -> String {
        match self.with_zero_id {
            true => "0".repeat(40),
            false => id.to_string(),
        }
    }

    fn mail(&mut self, number: usize, id: ObjectId, is_first: bool) -> Result {
        let git = self.git;
        let mut commit = git.read_commit(id)?;
        let (_, own_body) = title_and_body(commit.message.as_bstr());
        if self.signs_off {
            let who = git.person("COMMITTER")?;
            let mut message = commit.message.to_str_lossy().into_owned();
            add_trailer(
                &mut message,
                &format!("Signed-off-by: {} <{}>", who.name, who.email),
            );
            commit.message = message.into();
        }
        let (title, body) = title_and_body(commit.message.as_bstr());
        let mut title = title.to_str_lossy().into_owned();
        let first_line = commit.message.trim_start().lines().next();
        let short = file_name_of(&first_line.unwrap_or_default().to_str_lossy());
        if self.keeps_subject {
            // Then also its lines stay apart.
            let lines = commit
                .message
                .lines()
                .skip_while(|line| line.trim().is_empty());
            let lines = lines.take_while(|line| !line.trim().is_empty());
            let lines: Vec<&[u8]> = lines.map(|line| line.trim_end()).collect();
            title = lines.join(&b'\n').to_str_lossy().into_owned();
        }
        let name = self.file_name(number, &short);
        let committer = git.person("COMMITTER")?;
        let above = self.thread_lines(&id.to_string(), &committer, is_first);
        let mut below = self.headers.clone();
        if let Some((boundary, _)) = &self.parts {
            below += &format!(
                "MIME-Version: 1.0\n\
                 Content-Type: multipart/mixed; boundary=\"{BOUNDARY}{boundary}\"\n\n\
                 This is a multi-part message in MIME format.\n--{BOUNDARY}{boundary}\n\
                 Content-Type: text/plain; charset=UTF-8; format=fixed\n\
                 Content-Transfer-Encoding: 8bit\n"
            );
        }
        let from = self.from.as_ref().unwrap_or(&commit.author);
        let is_other = (&from.name, &from.email) != (&commit.author.name, &commit.author.email);
        let head = mail_head(&MailHead {
            id: self.id_of(id),
            above: &above,
            from,
            date: &commit.author,
            title: &title,
            prefix: &self.title_start(number),
            has_signs: self.parts.is_none()
                && !(commit.message.is_ascii() && (!is_other || commit.author.name.is_ascii())),
            below: &below,
        });
        let mut out = Vec::new();
        if self.directory.is_none() && !is_first {
            out.push(b'\n');
        }
        out.extend_from_slice(head.as_bytes());
        out.push(b'\n');
        let has_text = !own_body.trim().is_empty() || is_other;
        if self.parts.is_some() && has_text {
            out.push(b'\n');
        }
        if is_other || self.names_author && self.from.is_some() {
            writeln!(
                out,
                "From: {} <{}>\n",
                commit.author.name, commit.author.email
            )?;
        }
        let lines: Vec<&[u8]> = body.lines().map(|line| line.trim_end()).collect();
        let text = lines.join(&b'\n');
        if !text.trim().is_empty() {
            out.extend_from_slice(text.trim_end());
            out.push(b'\n');
        }
        self.changes(&commit, &name, &mut out)?;
        self.finish(&mut out);
        self.write(&name, &out)
    }

    fn changes(&self, commit: &Commit, name: &str, out: &mut Vec<u8>) -> Result {
        let git = self.git;
        let old = commit.parents.first().map(|id| git.tree_of(*id));
        let old = Source::Tree(old.transpose()?);
        let mut filter = Filter::new(git, &self.patterns)?;
        let mut pairs = git.compare(old, Source::Tree(Some(commit.tree)), &mut filter)?;
        if let Some(renames) = &self.shape.renames {
            pairs = git.find_renames(pairs, old, renames)?;
        }
        let pairs = git.select(pairs, &self.shape)?;
        let mut notes = Vec::new();
        for one in &self.notes {
            one.show(git, commit.id, false, &mut notes)?;
        }
        if !notes.is_empty() {
            out.extend_from_slice(b"---\n");
            out.extend_from_slice(&notes);
        }
        if pairs.is_empty() {
            return Ok(());
        }
        if self.lists.has_list() {
            out.extend_from_slice(if notes.is_empty() { b"---\n" } else { b"\n" });
            git.show(&pairs, &self.lists, 0, out)?;
        }
        out.push(b'\n');
        if let Some((boundary, kind)) = &self.parts
            && self.lists.has_list()
        {
            write!(
                out,
                "\n--{BOUNDARY}{boundary}\n\
                 Content-Type: text/x-patch; name=\"{name}\"\n\
                 Content-Transfer-Encoding: 8bit\n\
                 Content-Disposition: {kind}; filename=\"{name}\"\n\n"
            )?;
        }
        git.show(&pairs, &self.shape, 0, out)
    }

    fn cover(&mut self, words: &Words, list: &[ObjectId]) -> Result {
        let git = self.git;
        let Some(last) = list.last() else {
            return Ok(());
        };
        let committer = git.person("COMMITTER")?;
        let above = self.thread_lines("cover", &committer, true);
        let (title, text) = describe(git, words)?;
        let mut has_signs = !title.is_ascii() || !text.is_ascii();
        for id in list {
            let commit = git.read_commit(*id)?;
            has_signs |= !commit.message.is_ascii() || !commit.head.is_ascii();
        }
        let head = mail_head(&MailHead {
            id: self.id_of(*last),
            above: &above,
            from: self.from.as_ref().unwrap_or(&committer),
            date: &committer,
            title: &title,
            prefix: &self.title_start(0),
            has_signs,
            below: &self.headers,
        });
        let mut out = format!("{head}\n{text}\n\n").into_bytes();
        let mut by_person = std::collections::BTreeMap::<BString, Vec<BString>>::new();
        let mut parents = Vec::new();
        for id in list {
            let commit = git.read_commit(*id)?;
            let (title, _) = title_and_body(commit.message.as_bstr());
            let title = crate::log::listed_title(title.as_bstr()).to_owned();
            by_person.entry(commit.author.name).or_default().push(title);
            parents.extend(commit.parents.into_iter().filter(|id| !list.contains(id)));
        }
        for (name, titles) in by_person {
            writeln!(out, "{name} ({}):", titles.len())?;
            for title in titles {
                writeln!(out, "{}", wrapped(&title.to_str_lossy()))?;
            }
            out.push(b'\n');
        }
        parents.dedup();
        if let [start] = parents[..] {
            let old = Source::Tree(Some(git.tree_of(start)?));
            let mut all = Filter::new(git, &[])?;
            let pairs = git.compare(old, Source::Tree(Some(git.tree_of(*last)?)), &mut all)?;
            let renames = self.shape.renames.clone().unwrap_or_default();
            let pairs = git.find_renames(pairs, old, &renames)?;
            let lists = Shape {
                stat: true,
                summary: true,
                stat_width: Some(72),
                ..Shape::default()
            };
            git.show(&pairs, &lists, 0, &mut out)?;
            out.push(b'\n');
        }
        let parts = self.parts.take();
        self.finish(&mut out);
        self.parts = parts;
        let name = self.file_name(0, "cover-letter");
        self.write(&name, &out)
    }
}

/// The title of a commit in the list of a cover letter.
fn wrapped(title: &str) -> String {
    let mut text = String::from("  ");
    let mut column = 2;
    for (at, word) in title.split(' ').enumerate() {
        let len = ristux_programs::format::width_of(word);
        if at > 0 && column + 1 + len > 72 {
            text += "\n    ";
            column = 4;
        } else if at > 0 {
            text.push(' ');
            column += 1;
        }
        text += word;
        column += len;
    }
    text
}

/// The title and the text of the first mail, which can come from the description of the branch.
fn describe(git: &Git, words: &Words) -> Result<(String, String)> {
    let title = "*** SUBJECT HERE ***".to_owned();
    let text = "*** BLURB HERE ***".to_owned();
    let mode = words.value("cover-from-description").map(str::to_owned);
    let mode = mode.or_else(|| git.setting("format.coverFromDescription"));
    let mode = mode.unwrap_or_else(|| "message".into());
    let known = match words.value("description-file") {
        Some(path) => Some(fs::read_to_string(path).about(format!("unable to read '{path}'"))?),
        None => match git.head()? {
            crate::repository::Head::Branch(name, _) => {
                git.setting(&format!("branch.{name}.description"))
            }
            crate::repository::Head::Detached(_) => None,
        },
    };
    let known = known.filter(|known| !known.trim().is_empty() && mode != "none");
    let Some(known) = known else {
        return Ok((title, text));
    };
    let (first, rest) = title_and_body(known.as_bytes().as_bstr());
    Ok(match mode.as_str() {
        "subject" => (first.to_string(), rest.to_string().trim_end().to_owned()),
        "auto" if first.len() <= 100 => (first.to_string(), rest.to_string().trim_end().to_owned()),
        "message" | "default" | "auto" => (title, known.trim_end().to_owned()),
        other => return fatal(format!("{other}: invalid cover from description mode")),
    })
}

/// The commit that the patches need, and the patches between it and them.
fn base_of(git: &Git, word: &str, list: &[ObjectId]) -> Result<String> {
    let Some(last) = list.last() else {
        return Ok(String::new());
    };
    let base = match word {
        "auto" => {
            let Some(upstream) = git.find("@{upstream}") else {
                return fatal(
                    "failed to get upstream, if you want to record base commit automatically,\n\
                     please use git branch --set-upstream-to to track a remote branch.\n\
                     Or you could specify base commit by --base=<base-commit-id> manually",
                );
            };
            match git.bases(git.peel(upstream)?, *last)?[..] {
                [base] => base,
                _ => return fatal("could not find exact merge base"),
            }
        }
        _ => match git.find(word) {
            Some(id) => git.peel(id)?,
            None => return fatal(format!("unknown commit {word}")),
        },
    };
    if list.contains(&base) {
        return fatal("base commit shouldn't be in revision list");
    }
    if !git.is_ancestor(base, *last)? {
        return fatal("base commit should be the ancestor of revision list");
    }
    let mut text = format!("\nbase-commit: {base}\n");
    let mut all = Filter::new(git, &[])?;
    let mut walk = crate::revisions::Walk::new(git, &mut all)?;
    walk.start(&[*last], &[base])?;
    let mut needed = Vec::new();
    while let Some(reached) = walk.next()? {
        if !list.contains(&reached.id) && reached.parents.len() < 2 {
            needed.extend(git.sum_of(reached.id)?);
        }
    }
    for sum in needed.iter().rev() {
        text += &format!("prerequisite-patch-id: {sum}\n");
    }
    Ok(text)
}

fn cannot<T>(one: &str, other: &str) -> Result<T> {
    fatal(format!(
        "options '{one}' and '{other}' cannot be used together"
    ))
}

/// Which commits become mails, the oldest one first.
fn commits(git: &Git, words: &Words) -> Result<(Vec<ObjectId>, Vec<BString>)> {
    let mut words = words.clone();
    words.options.push(Given {
        name: "max-parents",
        is_on: true,
        value: Some("1".into()),
    });
    let (mut tips, paths) = start(git, &words)?;
    if let [tip] = &mut tips[..]
        && !tip.is_hidden
        && !words.has("max-count")
        && !words.has("root")
    {
        // One commit alone is where the series starts.
        tip.is_hidden = true;
        tips.push(Tip {
            word: "HEAD".into(),
            id: git.commit("HEAD")?,
            is_hidden: false,
            is_right: false,
        });
    }
    let patterns = git.patterns(&paths)?;
    let mut list = Vec::new();
    each(git, &words, &tips, &patterns, None, |reached, _, _| {
        list.push(reached.id);
        Ok((true, None))
    })?;
    list.reverse();
    if words.has("ignore-if-in-upstream") {
        let pick = |is_hidden: bool| -> Result<Vec<ObjectId>> {
            let tips = tips.iter().filter(|tip| tip.is_hidden == is_hidden);
            tips.map(|tip| git.peel(tip.id)).collect()
        };
        let (shown, hidden) = (pick(false)?, pick(true)?);
        if shown.len() != 1 || hidden.len() != 1 {
            return fatal("need exactly one range");
        }
        let mut all = Filter::new(git, &[])?;
        let mut walk = crate::revisions::Walk::new(git, &mut all)?;
        walk.start(&hidden, &shown)?;
        let mut known = std::collections::HashSet::new();
        while let Some(reached) = walk.next()? {
            known.extend(git.sum_of(reached.id)?);
        }
        let mut kept = Vec::new();
        for id in list {
            if !git.sum_of(id)?.is_some_and(|sum| known.contains(&sum)) {
                kept.push(id);
            }
        }
        list = kept;
    }
    Ok((list, patterns))
}

/// Addresses in one header, each on its own line.
fn addresses(name: &str, all: &[String]) -> String {
    match all {
        [] => String::new(),
        _ => format!("{name}: {}\n", all.join(",\n    ")),
    }
}

/// `git format-patch`
pub fn format(words: &[String]) -> Result {
    let options = format!(
        "n/numbered N/!no-numbered s/signoff /stdout /cover-letter /numbered-files /suffix= \
         /start-number= v/reroll-count= /filename-max-length= /rfc? /cover-from-description= \
         /description-file= /!subject-prefix= o/!output-directory= k/!keep-subject /zero-commit \
         /ignore-if-in-upstream p/!no-stat /add-header= /to= /cc= /from? /in-reply-to= /attach? \
         /inline? /thread? /signature= /base= /signature-file= q/quiet /progress /always \
         /force-in-body-from /encode-email-headers /interdiff= /range-diff= /creation-factor= \
         {OPTIONS}"
    );
    let known = Known {
        usage: USAGE,
        // The process ends soon, and there is only one of these.
        options: Box::leak(options.into_boxed_str()),
        style: Style::Usual,
    };
    let words = known.read(words)?;
    let git = Git::open()?;
    let has = |name: &str| words.has(name);
    let setting = |name: &str| git.setting(&format!("format.{name}"));
    let choice = |name: &str, key: &str| match words.state(name) {
        Some(is_on) => is_on,
        None => git.flag(&format!("format.{key}"), false),
    };
    if has("keep-subject") {
        if has("numbered") {
            return cannot("-n", "-k");
        }
        if has("subject-prefix") || has("rfc") {
            return cannot("--subject-prefix/--rfc", "-k");
        }
    }
    if has("stdout") && has("output-directory") {
        return cannot("--stdout", "--output-directory");
    }
    for name in ["interdiff", "range-diff"] {
        if has(name) {
            return fatal(format!("--{name} is not supported"));
        }
    }
    let number = |name: &str| match words.value(name).map(str::parse::<usize>) {
        None => Ok(None),
        Some(Ok(number)) => Ok(Some(number)),
        Some(Err(_)) => Err(Stop::Error(
            format!("option `{name}' expects a numerical value"),
            129,
        )),
    };
    let first = number("start-number")?.unwrap_or(1);
    let (list, patterns) = commits(&git, &words)?;
    let has_cover = match words.state("cover-letter") {
        Some(is_on) => is_on,
        None => match setting("coverLetter").as_deref() {
            Some("auto") => list.len() > 1,
            _ => git.flag("format.coverLetter", false),
        },
    };
    let numbers = match () {
        () if has("keep-subject") || has("no-numbered") => false,
        () if has("numbered") => true,
        () => match setting("numbered").as_deref() {
            None | Some("auto") => list.len() > 1 || has_cover,
            Some(_) => git.flag("format.numbered", false),
        },
    };
    let mut prefix = words.value("subject-prefix").map(str::to_owned);
    if prefix.is_none() {
        prefix = setting("subjectPrefix");
    }
    let mut prefix = prefix.unwrap_or_else(|| "PATCH".into());
    if has("rfc") {
        let word = words.value("rfc").unwrap_or("RFC");
        prefix = match word.strip_prefix('-') {
            Some(word) => format!("{prefix} {word}"),
            None => format!("{word} {prefix}"),
        };
    }
    let version = words.value("reroll-count").map(str::to_owned);
    if let Some(version) = &version {
        prefix += &format!(" v{version}");
    }
    // Lists given with `--no-to` and the like start again.
    let collect = |name: &str, key: &str| {
        let mut all: Vec<String> = setting(key).into_iter().collect();
        for given in words.options.iter().filter(|given| given.name == name) {
            match &given.value {
                Some(value) if given.is_on => all.push(value.clone()),
                _ => all.clear(),
            }
        }
        all
    };
    let mut headers = String::new();
    for line in collect("add-header", "headers") {
        headers += line.trim_end();
        headers.push('\n');
    }
    headers += &addresses("To", &collect("to", "to"));
    headers += &addresses("Cc", &collect("cc", "cc"));
    let person = |text: &str| {
        let found = Person::read(text.as_bytes().as_bstr());
        match found.email.is_empty() {
            true => fatal(format!("invalid ident line: {text}")),
            false => Ok(found),
        }
    };
    let from = match (words.state("from"), words.value("from")) {
        (Some(false), _) => None,
        (Some(true), Some(text)) => Some(person(text)?),
        (Some(true), None) => Some(git.person("COMMITTER")?),
        (None, _) => match setting("from") {
            None => None,
            Some(text) if text.contains('<') => Some(person(&text)?),
            Some(_) if git.flag("format.from", false) => Some(git.person("COMMITTER")?),
            Some(_) => None,
        },
    };
    let signature = match (words.state("signature"), words.value("signature-file")) {
        (Some(false), _) => String::new(),
        (Some(true), _) => words.value("signature").unwrap_or_default().to_owned(),
        (None, Some(path)) => {
            fs::read_to_string(path).about(format!("unable to read signature file '{path}'"))?
        }
        (None, None) => match (setting("signature"), setting("signatureFile")) {
            (Some(text), _) => text,
            (None, Some(path)) => fs::read_to_string(&path)
                .about(format!("unable to read signature file '{path}'"))?,
            (None, None) => VERSION.into(),
        },
    };
    let boundary = |name: &str| words.value(name).unwrap_or(VERSION).to_owned();
    let parts = match () {
        () if has("inline") => Some((boundary("inline"), "inline")),
        () if has("attach") => Some((boundary("attach"), "attachment")),
        () if words.state("attach") == Some(false) => None,
        () => setting("attach").map(|text| {
            let text = if text.is_empty() {
                VERSION.into()
            } else {
                text
            };
            (text, "attachment")
        }),
    };
    let thread = match (words.state("thread"), words.value("thread")) {
        (Some(false), _) => None,
        (Some(true), value) => Some(value.unwrap_or("shallow").to_owned()),
        (None, _) => match setting("thread") {
            Some(text) if text == "deep" || text == "shallow" => Some(text),
            _ => git.flag("format.thread", false).then(|| "shallow".into()),
        },
    };
    let mut shape = Shape::read(&git, &words)?;
    shape.color = false;
    shape.binary = words.state("binary") != Some(false);
    shape.stat_width.get_or_insert(72);
    if !words.has("no-prefix") && !words.has("src-prefix") && !words.has("dst-prefix") {
        let without = git.flag("format.noprefix", false);
        let prefix = |text: &str| {
            if without {
                String::new()
            } else {
                text.to_owned()
            }
        };
        (shape.old_prefix, shape.new_prefix) = (prefix("a/"), prefix("b/"));
    }
    if has("name-only") || has("name-status") || has("check") {
        let name = ["name-only", "name-status", "check"];
        let name = name.into_iter().find(|name| has(name)).unwrap_or_default();
        return fatal(format!("--{name} does not make sense"));
    }
    let mut lists = Shape {
        patch: false,
        ..shape.clone()
    };
    if !lists.has_list() && !has("no-stat") {
        (lists.stat, lists.summary) = (true, true);
    }
    shape = Shape {
        patch: true,
        raw: false,
        stat: false,
        numstat: false,
        shortstat: false,
        summary: false,
        ..shape
    };
    let directory = match has("stdout") {
        true => None,
        false => {
            let place = words.value("output-directory").map(str::to_owned);
            let place = place.or_else(|| setting("outputDirectory"));
            let place = PathBuf::from(place.unwrap_or_else(|| ".".into()));
            if !list.is_empty() {
                fs::create_dir_all(&place)
                    .about(format!("could not create directory '{}'", place.display()))?;
            }
            Some(place)
        }
    };
    let base = match words.state("base") {
        Some(false) => None,
        Some(true) => words.value("base").map(str::to_owned),
        None => git
            .flag("format.useAutoBase", false)
            .then(|| "auto".to_owned()),
    };
    let base = base.map(|word| base_of(&git, &word, &list)).transpose()?;
    let answered = words.value("in-reply-to").map(|id| {
        let id = id.trim().trim_start_matches('<').trim_end_matches('>');
        id.to_owned()
    });
    let longest_name = match number("filename-max-length")? {
        Some(most) => most,
        None => match setting("filenameMaxLength").map(|text| text.parse()) {
            Some(Ok(most)) => most,
            _ => 64,
        },
    };
    let suffix = words.value("suffix").map(str::to_owned);
    let mut series = Series {
        git: &git,
        notes: crate::log::notes_for(&git, &words, false)?,
        shape,
        lists,
        patterns,
        prefix,
        keeps_subject: has("keep-subject"),
        signs_off: choice("signoff", "signOff"),
        from,
        names_author: choice("force-in-body-from", "forceInBodyFrom"),
        headers,
        signature,
        with_zero_id: has("zero-commit"),
        parts,
        suffix: suffix
            .or_else(|| setting("suffix"))
            .unwrap_or_else(|| ".patch".into()),
        longest_name,
        only_numbers: has("numbered-files"),
        version,
        directory,
        is_quiet: has("quiet"),
        total: numbers.then(|| list.len() + first - 1),
        base,
        is_deep: thread.as_deref() == Some("deep"),
        threads: thread.is_some(),
        has_cover,
        known_ids: answered.into_iter().collect(),
        last_id: None,
    };
    if has_cover {
        series.cover(&words, &list)?;
    }
    for (at, id) in list.iter().enumerate() {
        series.mail(first + at, *id, at == 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_go_on_in_the_next_line() {
        assert_eq!(wrapped("a b"), "  a b");
        let long = format!("{} end", "a".repeat(68));
        assert_eq!(wrapped(&long), format!("  {}\n    end", "a".repeat(68)));
    }
}
