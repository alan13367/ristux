//! `git am`: makes commits from patches in mails.

use std::{
    fs,
    io::{IsTerminal, Write},
    path::PathBuf,
};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    apply::{self, Way},
    changes::{Filter, Source},
    files::Obstacles,
    index::Index,
    letter::{self, Reading, read_return},
    merge::{Favor, Labels},
    moves::{exact_time, now},
    pretty::Person,
    repository::Git,
    sequence::action,
    stop::{About, Result, Stop, fatal},
    trailers::add as add_trailer,
    words::{Known, Style, Words},
};

const KNOWN: Known = Known {
    usage: "git am [<options>] [(<mbox> | <Maildir>)...]
   or: git am [<options>] (--continue | --skip | --abort)

    -i, --[no-]interactive
                          run interactively
    -n, --no-verify       bypass pre-applypatch and applypatch-msg hooks
    --verify              opposite of --no-verify
    -3, --[no-]3way       allow fall back on 3way merging if needed
    -q, --[no-]quiet      be quiet
    -s, --[no-]signoff    add a Signed-off-by trailer to the commit message
    -u, --[no-]utf8       recode into utf8 (default)
    -k, --[no-]keep       pass -k flag to git-mailinfo
    --[no-]keep-non-patch pass -b flag to git-mailinfo
    -m, --[no-]message-id pass -m flag to git-mailinfo
    --[no-]keep-cr        pass --keep-cr flag to git-mailsplit for mbox format
    -c, --[no-]scissors   strip everything before a scissors line
    --quoted-cr <action>  pass it through git-mailinfo
    --[no-]whitespace <action>
                          pass it through git-apply
    --[no-]ignore-space-change
                          pass it through git-apply
    --[no-]ignore-whitespace
                          pass it through git-apply
    --[no-]directory <root>
                          pass it through git-apply
    --[no-]exclude <path> pass it through git-apply
    --[no-]include <path> pass it through git-apply
    -C <n>                pass it through git-apply
    -p <num>              pass it through git-apply
    --[no-]patch-format <format>
                          format the patch(es) are in
    --[no-]reject         pass it through git-apply
    --[no-]resolvemsg ... override error message when patch failure occurs
    --continue            continue applying patches after resolving a conflict
    -r, --resolved        synonyms for --continue
    --skip                skip the current patch
    --abort               restore the original branch and abort the patching operation
    --quit                abort the patching operation but keep HEAD where it is
    --show-current-patch[=(diff|raw)]
                          show the patch being applied
    --retry               try to apply current patch again
    --allow-empty         record the empty patch as an empty commit
    --[no-]committer-date-is-author-date
                          lie about committer date
    --[no-]ignore-date    use current timestamp for author date
    --[no-]rerere-autoupdate
                          update the index with reused conflict resolution if possible
    -S, --[no-]gpg-sign[=<key-id>]
                          GPG-sign commits
    --empty (stop|drop|keep)
                          how to handle empty patches
",
    options: "i/interactive n/no-verify 3/3way q/quiet s/signoff u/utf8 k/keep /keep-non-patch \
              b/binary m/message-id /keep-cr c/scissors /!quoted-cr= /whitespace= \
              /ignore-space-change /ignore-whitespace /directory= /exclude= /include= C= p= \
              /patch-format= /reject /resolvemsg= /!continue r/!resolved /!skip /!abort /!quit \
              /!show-current-patch? /!retry /!allow-empty /committer-date-is-author-date \
              /ignore-date /rerere-autoupdate S/gpg-sign? /!empty=",
    style: Style::Usual,
};

/// Where the state is while mails are applied.
const PLACE: &str = "rebase-apply";

#[derive(Clone, Copy, PartialEq, Debug)]
enum OnEmpty {
    Stop,
    Drop,
    Keep,
}

struct Mails {
    git: Git,
    /// The options for `git apply`.
    options: Vec<String>,
    merges: bool,
    is_quiet: bool,
    signs_off: bool,
    asks: bool,
    skips_hooks: bool,
    copies_date: bool,
    ignores_date: bool,
    on_empty: OnEmpty,
    advice: Option<String>,
    reading: Reading,
    next: usize,
    last: usize,
}

/// A commit in the making.
struct Draft {
    name: String,
    email: String,
    date: String,
    message: String,
}

impl Draft {
    fn title(&self) -> &str {
        self.message.lines().next().unwrap_or_default()
    }

    fn author(&self, ignores_date: bool) -> Result<Person> {
        let (time, zone) = match self.date.as_str() {
            "" => now(),
            _ if ignores_date => now(),
            date => match exact_time(date) {
                Some(found) => found,
                None => return fatal(format!("invalid date format: {date}")),
            },
        };
        Ok(Person {
            name: self.name.as_str().into(),
            email: self.email.as_str().into(),
            time,
            zone,
        })
    }
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// A path in the repository as seen from the top of the working tree.
fn shown(git: &Git, path: &std::path::Path) -> String {
    let top = git.repo.workdir().and_then(|top| top.canonicalize().ok());
    let whole = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let inner = top.and_then(|top| Some(whole.strip_prefix(top).ok()?.to_owned()));
    inner.unwrap_or(whole).display().to_string()
}

/// Reads words in quotes, as `quoted` writes them.
fn unquoted(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut inside = false;
    let mut signs = text.trim_end_matches('\n').chars();
    while let Some(sign) = signs.next() {
        match sign {
            '\'' => {
                inside = !inside;
                word.get_or_insert_default();
            }
            ' ' if !inside => words.extend(word.take()),
            '\\' if !inside => word.get_or_insert_default().extend(signs.next()),
            _ => word.get_or_insert_default().push(sign),
        }
    }
    words.extend(word);
    words
}

/// Turns a patch as Mercurial or StGit write it into a mail.
fn convert(text: &[u8], format: &str) -> Vec<u8> {
    let (mut head, mut title, mut body) = (String::new(), String::new(), Vec::new());
    let mut in_head = true;
    for line in text.split_inclusive(|byte| *byte == b'\n') {
        let shown = line.to_str_lossy();
        let shown = shown.trim_end();
        if !in_head {
            body.extend_from_slice(line);
            continue;
        }
        if format == "hg" {
            if let Some(name) = shown.strip_prefix("# User ") {
                head += &format!("From: {name}\n");
            } else if let Some(date) = shown.strip_prefix("# Date ") {
                let mut parts = date.split(' ');
                let time = parts.next().unwrap_or_default();
                let zone: i32 = parts.next().and_then(|zone| zone.parse().ok()).unwrap_or(0);
                // Mercurial counts the seconds west of Greenwich.
                let minutes = -zone / 60;
                let zone = minutes / 60 * 100 + minutes % 60;
                head += &format!("Date: @{time} {zone:+05}\n");
            } else if !shown.starts_with('#') {
                in_head = false;
                body.extend_from_slice(line);
            }
        } else if shown.is_empty() {
        } else if let Some(name) = shown.strip_prefix("Author:") {
            head += &format!("From:{name}\n");
        } else if shown.starts_with("From") || shown.starts_with("Date") {
            head += &format!("{shown}\n");
        } else if title.is_empty() {
            title = format!("Subject: {shown}\n");
        } else {
            in_head = false;
            body.extend_from_slice(line);
        }
    }
    [head.as_bytes(), title.as_bytes(), b"\n", &body].concat()
}

/// Finds out how patches are written.
fn format_of(text: &[u8]) -> Option<&'static str> {
    let mut lines = text.lines().skip_while(|line| line.trim().is_empty());
    let first = lines.next()?;
    let (second, third) = (
        lines.next().unwrap_or_default(),
        lines.next().unwrap_or_default(),
    );
    if first.starts_with(b"From ") || first.starts_with(b"From: ") {
        return Some("mbox");
    }
    if first.starts_with(b"# HG changeset patch") {
        return Some("hg");
    }
    let is_person = |line: &[u8]| {
        ["From:", "Author:", "Date:"]
            .iter()
            .any(|name| line.starts_with(name.as_bytes()))
    };
    if second.is_empty() && is_person(third) {
        return Some("stgit");
    }
    // Any headers at all make a mail.
    let is_header = |line: &[u8]| {
        let name = line.split(|sign| *sign == b':').next().unwrap_or_default();
        let is_name = !name.is_empty() && name.iter().all(|sign| (33..=126).contains(sign));
        line.contains(&b':') && is_name || line.starts_with(b" ") || line.starts_with(b"\t")
    };
    let head: Vec<&[u8]> = text
        .lines()
        .skip_while(|line| line.trim().is_empty())
        .take_while(|line| !line.is_empty())
        .collect();
    head.iter().all(|line| is_header(line)).then_some("mbox")
}

/// `git am`
pub fn run(words: &[String]) -> Result {
    let words = KNOWN.read(words)?;
    let git = Git::open()?;
    if git.repo.workdir().is_none() {
        return fatal("this operation must be run in a work tree");
    }
    if words.has("gpg-sign") {
        return fatal("signing commits is not supported");
    }
    if words.has("binary") {
        eprintln!(
            "The -b/--binary option has been a no-op for long time, and\n\
             it will be removed. Please do not use it anymore."
        );
    }
    let place = git.own(PLACE);
    let is_running = place.join("next").exists() && place.join("last").exists();
    let commands = [
        "continue",
        "resolved",
        "skip",
        "abort",
        "quit",
        "show-current-patch",
        "retry",
        "allow-empty",
    ];
    let command = commands.into_iter().find(|name| words.has(name));
    if is_running {
        let has_input = !std::io::stdin().is_terminal();
        if !words.operands.is_empty() || command.is_none() && has_input {
            return fatal(format!(
                "previous rebase directory {} still exists but mbox given.",
                shown(&git, &place)
            ));
        }
        let mut mails = Mails::load(git, &words)?;
        return match command.unwrap_or("retry") {
            "skip" => mails.skip(),
            "abort" => mails.abort(),
            "quit" => mails.forget(),
            "show-current-patch" => mails.show(words.value("show-current-patch")),
            "retry" => mails.go(true),
            other => mails.resolve(other == "allow-empty"),
        };
    }
    if command.is_some() {
        if place.exists() && command == Some("abort") {
            // Something was left behind before it had begun.
            return fs::remove_dir_all(&place).about("cannot remove the state");
        }
        return fatal("Resolve operation not in progress, we are not resuming.");
    }
    if git.is_rebasing() {
        return fatal("cannot apply mails while a rebase is in progress");
    }
    Mails::start(git, &words)?.go(false)
}

impl Mails {
    fn new(git: Git, words: &Words) -> Result<Self> {
        let flag = |name: &str| git.flag(name, false);
        // Of these two the last one counts.
        let given = words.options.iter().rev();
        let keep = given.map(|given| (given.name, given.is_on));
        let keep = keep
            .clone()
            .find(|(name, _)| name.starts_with("keep") && *name != "keep-cr");
        let reading = Reading {
            keeps_title: keep == Some(("keep", true)),
            keeps_brackets: keep == Some(("keep-non-patch", true)),
            adds_id: words
                .state("message-id")
                .unwrap_or_else(|| flag("am.messageid")),
            cuts: words
                .state("scissors")
                .unwrap_or_else(|| flag("mailinfo.scissors")),
            reads_headers_inside: true,
            quoted_return: read_return(words.value("quoted-cr"), Some(&git))?,
        };
        let mut options = Vec::new();
        for given in &words.options {
            let (name, value) = (given.name, given.value.as_deref());
            match (name, value) {
                ("C" | "p", Some(value)) => options.push(format!("-{name}{value}")),
                ("whitespace" | "directory" | "exclude" | "include", Some(value)) => {
                    options.push(format!("--{name}={value}"));
                }
                ("ignore-space-change" | "ignore-whitespace" | "reject", _) if given.is_on => {
                    options.push(format!("--{name}"));
                }
                _ => {}
            }
        }
        Ok(Self {
            options,
            merges: words.state("3way").unwrap_or_else(|| flag("am.threeWay")),
            is_quiet: words.has("quiet"),
            signs_off: words.state("signoff").unwrap_or(false),
            asks: words.has("interactive"),
            skips_hooks: words.has("no-verify"),
            copies_date: words.has("committer-date-is-author-date"),
            ignores_date: words.has("ignore-date"),
            on_empty: match words.value("empty") {
                None | Some("stop") => OnEmpty::Stop,
                Some("drop") => OnEmpty::Drop,
                Some("keep") => OnEmpty::Keep,
                Some(other) => {
                    let why = format!("invalid value for '--empty': '{other}'");
                    return Err(Stop::Error(why, 129));
                }
            },
            advice: words.value("resolvemsg").map(str::to_owned),
            reading,
            next: 1,
            last: 0,
            git,
        })
    }

    fn start(git: Git, words: &Words) -> Result<Self> {
        let mut mails = Self::new(git, words)?;
        let texts = letter::read_all(&words.operands)?;
        let format = match words.value("patch-format") {
            Some(name @ ("mbox" | "mboxrd" | "stgit" | "hg")) => Some(name),
            Some(other) => {
                let why = format!("invalid value for '--patch-format': '{other}'");
                return Err(Stop::Error(why, 129));
            }
            None => match words.operands.first().map(String::as_str) {
                None | Some("-") => Some("mbox"),
                Some(name) if std::path::Path::new(name).is_dir() => Some("mbox"),
                Some(_) => texts.first().and_then(|text| format_of(text)),
            },
        };
        let Some(format) = format else {
            eprintln!("Patch format detection failed.");
            return Err(Stop::Status(128));
        };
        let git = &mails.git;
        let keeps_return = words
            .state("keep-cr")
            .unwrap_or(git.flag("am.keepcr", false));
        let mut all = Vec::new();
        for text in &texts {
            match format {
                "hg" | "stgit" => all.push(convert(text, format)),
                _ => all.extend(letter::split(text, keeps_return)),
            }
        }
        let place = git.own(PLACE);
        fs::create_dir_all(&place)
            .about(format!("failed to create directory '{}'", place.display()))?;
        for (at, mail) in all.iter().enumerate() {
            mails.write(&format!("{:04}", at + 1), mail)?;
        }
        let state = |is_on: bool| if is_on { "t\n" } else { "f\n" };
        let keep = match (mails.reading.keeps_title, mails.reading.keeps_brackets) {
            (true, _) => "t\n",
            (_, true) => "b\n",
            _ => "f\n",
        };
        let scissors = words.state("scissors").map_or("", state);
        let options: String = mails
            .options
            .iter()
            .map(|word| format!(" {}", quoted(word)))
            .collect();
        let options = match options.as_str() {
            "" => options,
            _ => options + "\n",
        };
        for (name, text) in [
            ("threeway", state(mails.merges)),
            ("quiet", state(mails.is_quiet)),
            ("sign", state(mails.signs_off)),
            ("utf8", state(words.state("utf8") != Some(false))),
            ("keep", keep),
            ("messageid", state(mails.reading.adds_id)),
            ("scissors", scissors),
            ("quoted-cr", words.value("quoted-cr").unwrap_or_default()),
            ("apply-opt", &options),
            ("applying", ""),
        ] {
            mails.write(name, text)?;
        }
        match git.head()?.id() {
            Some(id) => git.move_to("ORIG_HEAD", id, &action("am"))?,
            None => git.remove_own(&["ORIG_HEAD"]),
        }
        mails.note_head()?;
        // With these two, others see that something is going on.
        mails.write("next", "1\n")?;
        mails.write("last", format!("{}\n", all.len()))?;
        mails.last = all.len();
        Ok(mails)
    }

    /// Goes on with what an earlier run has left.
    fn load(git: Git, words: &Words) -> Result<Self> {
        let mut mails = Self::new(git, words)?;
        let text = |name: &str| {
            let text = fs::read_to_string(mails.git.own(&format!("{PLACE}/{name}")));
            text.map(|text| text.trim_end_matches('\n').to_owned())
                .unwrap_or_default()
        };
        let is_on = |name: &str| text(name) == "t";
        let number = |name: &str| match text(name).parse::<usize>() {
            Ok(number) => Ok(number),
            Err(_) => fatal(format!("could not read '.git/{PLACE}/{name}'")),
        };
        let (next, last) = (number("next")?, number("last")?);
        let merges = words.state("3way").unwrap_or_else(|| is_on("threeway"));
        let (is_quiet, signs_off) = (is_on("quiet"), is_on("sign"));
        let options = unquoted(&text("apply-opt"));
        let reading = Reading {
            keeps_title: is_on("keep"),
            keeps_brackets: text("keep") == "b",
            adds_id: is_on("messageid"),
            cuts: match text("scissors").as_str() {
                "" => mails.reading.cuts,
                state => state == "t",
            },
            reads_headers_inside: true,
            quoted_return: match text("quoted-cr").as_str() {
                "" => mails.reading.quoted_return,
                action => read_return(Some(action), None)?,
            },
        };
        (mails.next, mails.last, mails.merges) = (next, last, merges);
        mails.is_quiet |= is_quiet;
        mails.signs_off |= signs_off;
        mails.options = options;
        mails.reading = reading;
        Ok(mails)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.git.own(&format!("{PLACE}/{name}"))
    }

    fn write(&self, name: &str, text: impl AsRef<[u8]>) -> Result {
        self.git.write_own(&format!("{PLACE}/{name}"), text)
    }

    /// Remembers where the branch is. When it is elsewhere later, someone else has moved it.
    fn note_head(&self) -> Result {
        let head = self.git.head()?.id();
        let head = head.map(|id| format!("{id}\n")).unwrap_or_default();
        self.write("abort-safety", head)
    }

    fn say(&self, what: &str, title: &str) {
        if !self.is_quiet {
            println!("{what}{title}");
        }
    }

    fn mail_name(&self) -> String {
        format!("{:04}", self.next)
    }

    /// The trees of the index and of the last commit are the same.
    fn staged(&self) -> Result<Vec<BString>> {
        let git = &self.git;
        let tree = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
        git.staged(&Index::read(git)?, tree)
    }

    /// Applies all mails that are left. With `resumes`, the first one was read already.
    fn go(&mut self, resumes: bool) -> Result {
        let mut resumes = resumes;
        let _ = fs::remove_file(self.path("dirtyindex"));
        let mut index = Index::read(&self.git)?;
        self.git.refresh(&mut index)?;
        index.write(&self.git)?;
        let dirty = self.staged()?;
        if !dirty.is_empty() {
            self.write("dirtyindex", "t\n")?;
            let names: Vec<String> = dirty.iter().map(BString::to_string).collect();
            return fatal(format!(
                "Dirty index: cannot apply patches (dirty: {})",
                names.join(" ")
            ));
        }
        while self.next <= self.last {
            if self.path(&self.mail_name()).exists() {
                let draft = match std::mem::take(&mut resumes) {
                    true => self.draft()?,
                    false => self.read()?,
                };
                self.apply(draft)?;
            }
            self.advance()?;
        }
        self.forget()
    }

    fn advance(&mut self) -> Result {
        for name in ["author-script", "final-commit", "patch", "info", "msg"] {
            let _ = fs::remove_file(self.path(name));
        }
        self.note_head()?;
        self.next += 1;
        self.write("next", format!("{}\n", self.next))
    }

    fn forget(&self) -> Result {
        fs::remove_dir_all(self.path("")).about("cannot remove the state")
    }

    /// Takes the next mail apart.
    fn read(&self) -> Result<Draft> {
        let mail = fs::read(self.path(&self.mail_name()))?;
        let letter = letter::read(&mail, &self.reading);
        self.write("info", letter.info())?;
        self.write("msg", &letter.message)?;
        self.write("patch", &letter.patch)?;
        let mut draft = Draft {
            name: letter.author.clone().unwrap_or_default(),
            email: letter.email.clone(),
            date: letter.date.clone().unwrap_or_default(),
            message: letter.whole_message(),
        };
        if self.signs_off {
            let who = self.git.person("COMMITTER")?;
            let line = format!("Signed-off-by: {} <{}>", who.name, who.email);
            add_trailer(&mut draft.message, &line);
        }
        self.write(
            "author-script",
            format!(
                "GIT_AUTHOR_NAME={}\nGIT_AUTHOR_EMAIL={}\nGIT_AUTHOR_DATE={}\n",
                quoted(&draft.name),
                quoted(&draft.email),
                quoted(&draft.date)
            ),
        )?;
        self.write("final-commit", &draft.message)?;
        Ok(draft)
    }

    /// The commit that an earlier run had begun with.
    fn draft(&self) -> Result<Draft> {
        let script = fs::read_to_string(self.path("author-script"));
        let Ok(script) = script else {
            return fatal(format!(
                "cannot resume: {} does not exist.",
                shown(&self.git, &self.path("author-script"))
            ));
        };
        let value = |name: &str| {
            let line = script
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
            line.and_then(|line| unquoted(line).pop())
                .unwrap_or_default()
        };
        let message = fs::read_to_string(self.path("final-commit"));
        let Ok(message) = message else {
            return fatal(format!(
                "cannot resume: {} does not exist.",
                shown(&self.git, &self.path("final-commit"))
            ));
        };
        Ok(Draft {
            name: value("GIT_AUTHOR_NAME"),
            email: value("GIT_AUTHOR_EMAIL"),
            date: value("GIT_AUTHOR_DATE"),
            message,
        })
    }

    fn has_patch(&self) -> bool {
        let facts = fs::metadata(self.path("patch"));
        facts.is_ok_and(|facts| facts.len() > 0)
    }

    fn way(&self) -> Result<Way> {
        let mut words = vec!["--index".to_owned()];
        words.extend(self.options.iter().cloned());
        apply::way(Some(&self.git), &words)
    }

    fn apply(&mut self, mut draft: Draft) -> Result {
        if self.asks && !self.ask(&mut draft)? {
            return Ok(());
        }
        let has_patch = self.has_patch();
        if !has_patch {
            match self.on_empty {
                OnEmpty::Drop => {
                    self.say("Skipping: ", draft.title());
                    return Ok(());
                }
                OnEmpty::Keep => self.say("Creating an empty commit: ", draft.title()),
                OnEmpty::Stop => {
                    println!("Patch is empty.");
                    return self.ask_for_help();
                }
            }
        }
        if !self.skips_hooks {
            let path = self.path("final-commit").canonicalize()?;
            let path = path.to_string_lossy();
            if !self.git.hook("applypatch-msg", &[&path], None)? {
                return Err(Stop::Status(1));
            }
            // The hook may have changed the message.
            draft.message = fs::read_to_string(self.path("final-commit"))?;
        }
        if !has_patch {
            return self.commit(&draft);
        }
        self.say("Applying: ", draft.title());
        let path = self.path("patch");
        let texts = [(shown(&self.git, &path), fs::read(&path)?)];
        let mut way = self.way()?;
        // Complaints come when the second way does not work either.
        way.is_quiet = self.merges;
        way.is_verbose &= !self.merges;
        let mut is_done = match apply::apply(Some(&self.git), &texts, &way) {
            Ok(is_done) => is_done,
            Err(err) => {
                if !self.merges {
                    err.report();
                }
                false
            }
        };
        if !is_done && self.merges {
            is_done = self.merge(&texts[0].1, &draft)?;
            if is_done && self.staged()?.is_empty() {
                self.say("No changes -- Patch already applied.", "");
                return Ok(());
            }
        }
        if !is_done {
            println!("Patch failed at {} {}", self.mail_name(), draft.title());
            if self.git.flag("advice.amWorkDir", true) {
                eprintln!("hint: Use 'git am --show-current-patch=diff' to see the failed patch");
            }
            return self.ask_for_help();
        }
        self.commit(&draft)
    }

    /// Applies a patch to the files that it was made for, and merges the result.
    fn merge(&self, text: &[u8], draft: &Draft) -> Result<bool> {
        let git = &self.git;
        let source = shown(git, &self.path("patch"));
        let trees = match apply::apply_to_known(git, &source, text, &self.way()?) {
            Ok(trees) => trees,
            Err(Stop::Error(why, _)) => {
                eprintln!("error: {why}");
                eprintln!("error: could not build fake ancestor");
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        self.say("Using index info to reconstruct a base tree...", "");
        let ours = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
        if !self.is_quiet {
            let mut all = Filter::new(git, &[])?;
            let pairs = git.compare(Source::Tree(ours), Source::Tree(Some(trees.0)), &mut all)?;
            for pair in pairs {
                if let letter @ ('A' | 'M') = pair.letter() {
                    println!("{letter}\t{}", pair.path());
                }
            }
        }
        let Some(theirs) = trees.1 else {
            eprintln!(
                "error: Did you hand edit your patch?\n\
                 It does not apply to blobs recorded in its index."
            );
            return Ok(false);
        };
        self.say("Falling back to patching base and 3-way merge...", "");
        let labels = Labels {
            base: "constructed fake ancestor".into(),
            ours: "HEAD".into(),
            theirs: draft.title().into(),
        };
        let mut merged =
            git.merge_trees(Some(trees.0), ours, Some(theirs), &labels, Favor::None, 7)?;
        let mut index = Index::read(git)?;
        let mut out = Vec::new();
        merged.report(&mut out)?;
        // Git still uses its older way to merge here, which writes this with one space.
        let out = out.replace(".  Version ", ". Version ");
        if !self.is_quiet {
            std::io::stdout().write_all(&out)?;
        }
        let is_written = git.take_merged(&mut index, ours, &merged, "merge")?;
        if !is_written || !merged.conflicts.is_empty() {
            eprintln!("error: Failed to merge in the changes.");
            return Ok(false);
        }
        Ok(true)
    }

    fn ask_for_help<T>(&self) -> Result<T> {
        if let Some(advice) = &self.advice {
            println!("{advice}");
            return Err(Stop::Status(128));
        }
        let command = if self.asks { "git am -i" } else { "git am" };
        let mut text = format!(
            "When you have resolved this problem, run \"{command} --continue\".\n\
             If you prefer to skip this patch, run \"{command} --skip\" instead.\n"
        );
        if !self.has_patch() && self.staged()?.is_empty() {
            text += &format!(
                "To record the empty patch as an empty commit, run \"{command} --allow-empty\".\n"
            );
        }
        text += &format!(
            "To restore the original branch and stop patching, run \"{command} --abort\"."
        );
        if self.git.setting("advice.mergeConflict").is_none() {
            text += "\nDisable this message with \"git config advice.mergeConflict false\"";
        }
        self.git.hint("mergeConflict", &text);
        Err(Stop::Status(128))
    }

    fn commit(&self, draft: &Draft) -> Result {
        let git = &self.git;
        if !self.skips_hooks && !git.hook("pre-applypatch", &[], None)? {
            return Err(Stop::Status(1));
        }
        let tree = Index::read(git)?.write_tree(git)?;
        let parent = git.head()?.id();
        if parent.is_none() && !self.is_quiet {
            eprintln!("applying to an empty history");
        }
        let author = draft.author(self.ignores_date)?;
        let mut when = git.person("COMMITTER")?;
        if self.copies_date {
            (when.time, when.zone) = (author.time, author.zone);
        }
        let parents: Vec<ObjectId> = parent.into_iter().collect();
        let message = draft.message.as_bytes();
        let id = git.make_commit_at(tree, &parents, &author, message, &when)?;
        git.move_to("HEAD", id, &format!("{}: {}", action("am"), draft.title()))?;
        git.hook("post-applypatch", &[], None)?;
        Ok(())
    }

    /// Makes a commit of what the user has put right.
    fn resolve(&mut self, takes_empty: bool) -> Result {
        let draft = self.draft()?;
        self.say("Applying: ", draft.title());
        if self.staged()?.is_empty() {
            if takes_empty && !self.has_patch() {
                println!("No changes - recorded it as an empty commit.");
            } else {
                println!(
                    "No changes - did you forget to use 'git add'?\n\
                     If there is nothing left to stage, chances are that something else\n\
                     already introduced the same changes; you might want to skip this patch."
                );
                return self.ask_for_help();
            }
        }
        if Index::read(&self.git)?.unmerged().next().is_some() {
            println!(
                "You still have unmerged paths in your index.\n\
                 You should 'git add' each file with resolved conflicts to mark them as such.\n\
                 You might run `git rm` on a file to accept \"deleted by them\" for it."
            );
            return self.ask_for_help();
        }
        self.commit(&draft)?;
        self.advance()?;
        self.go(false)
    }

    /// Undoes what a patch did to the index and to those files, and goes to another commit.
    fn clean(&self, target: Option<ObjectId>) -> Result {
        let git = &self.git;
        let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
        let target = target.map(|id| git.tree_of(id)).transpose()?;
        let mut index = Index::read(git)?;
        let known = git.files_of(head)?;
        for path in git.staged(&index, head)? {
            match known.get(&path) {
                Some((mode, id)) => {
                    let entry = git.write_file(path.as_bstr(), *mode, *id)?;
                    index.set(path.as_bstr(), entry);
                }
                None => {
                    git.remove_file(path.as_bstr())?;
                    index.files.remove(&path);
                }
            }
        }
        index.write(git)?;
        if target != head {
            let obstacles: Obstacles = git.go_to_tree(&mut index, head, target)?;
            if !obstacles.is_empty() {
                for path in &obstacles.changed {
                    eprintln!("error: Entry '{path}' not uptodate. Cannot merge.");
                }
                let rest = Obstacles {
                    changed: Vec::new(),
                    ..obstacles
                };
                if !rest.is_empty() {
                    rest.report("am");
                }
                return fatal("failed to clean index");
            }
            index.write(git)?;
        }
        Ok(())
    }

    fn skip(&mut self) -> Result {
        self.clean(self.git.head()?.id())?;
        self.advance()?;
        self.go(false)
    }

    fn abort(&self) -> Result {
        let git = &self.git;
        let head = git.head()?.id();
        let safe = fs::read_to_string(self.path("abort-safety")).unwrap_or_default();
        if self.path("dirtyindex").exists() {
            return self.forget();
        }
        if safe.trim() != head.map(|id| id.to_string()).unwrap_or_default() {
            eprintln!(
                "warning: You seem to have moved HEAD since the last 'am' failure.\n\
                 Not rewinding to ORIG_HEAD"
            );
            return self.forget();
        }
        let old = git.own_id("ORIG_HEAD");
        self.clean(old)?;
        match (old, git.head()?) {
            (Some(old), _) => git.move_to("HEAD", old, "am --abort")?,
            (None, crate::repository::Head::Branch(name, Some(_))) => {
                git.remove_reference(&format!("refs/heads/{name}"))?;
            }
            _ => {}
        }
        self.forget()
    }

    fn show(&self, what: Option<&str>) -> Result {
        let name = match what {
            None | Some("raw") => self.mail_name(),
            Some("diff") => "patch".into(),
            Some(other) => {
                let why = format!("invalid value for '--show-current-patch': '{other}'");
                return Err(Stop::Error(why, 129));
            }
        };
        let text = fs::read(self.path(&name)).about(format!("failed to read '{name}'"))?;
        std::io::stdout().write_all(&text)?;
        Ok(())
    }

    /// Lets the user decide about a mail. Says whether it is applied.
    fn ask(&mut self, draft: &mut Draft) -> Result<bool> {
        if !std::io::stdin().is_terminal() {
            return fatal("cannot be interactive without stdin connected to a terminal.");
        }
        loop {
            print!(
                "Commit Body is:\n--------------------------\n{}--------------------------\n\
                 Apply? [y]es/[n]o/[e]dit/[v]iew patch/[a]ccept all: ",
                draft.message
            );
            std::io::stdout().flush()?;
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer)? == 0 {
                return fatal("unable to read from stdin; aborting");
            }
            match answer.chars().next().map(|sign| sign.to_ascii_lowercase()) {
                Some('y') => return Ok(true),
                Some('n') => return Ok(false),
                Some('a') => {
                    self.asks = false;
                    return Ok(true);
                }
                Some('e') => {
                    let path = self.path("final-commit");
                    self.git.edit(&path)?;
                    draft.message = fs::read_to_string(&path)?;
                }
                Some('v') => {
                    let patch = fs::read(self.path("patch"))?;
                    std::io::stdout().write_all(&patch)?;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_kept_in_quotes() {
        let words = ["-C1", "--exclude=it's a b"];
        let text: String = words
            .iter()
            .map(|word| format!(" {}", quoted(word)))
            .collect();
        assert_eq!(unquoted(&text), words);
        assert!(unquoted("\n").is_empty());
    }

    #[test]
    fn formats_are_told_apart() {
        assert_eq!(format_of(b"\nFrom 1 2\n"), Some("mbox"));
        assert_eq!(format_of(b"X-A: b\nSubject: c\n\ntext"), Some("mbox"));
        assert_eq!(format_of(b"# HG changeset patch\n"), Some("hg"));
        assert_eq!(format_of(b"Title\n\nFrom: a\n"), Some("stgit"));
        assert_eq!(format_of(b"garbage\n"), None);
    }

    #[test]
    fn patches_of_mercurial_become_mails() {
        let text = b"# HG changeset patch\n# User A <a@b>\n# Date 100 -3600\n# Node ID 1\nT\n\nB\n";
        let mail = convert(text, "hg");
        assert_eq!(mail, b"From: A <a@b>\nDate: @100 +0100\n\nT\n\nB\n");
    }
}
