//! `git notes`: texts that belong to commits without changing them.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
};

use crate::{
    commit::{Cleanup, tidy},
    index::{Entry, Index},
    repository::Git,
    stop::{About, Result, Stop, fatal},
    words::{Known, Style, Words},
};

/// Where notes are, unless the user wants others.
const USUAL: &str = "refs/notes/commits";

/// All notes of one reference.
#[derive(Default)]
pub struct Notes {
    pub name: String,
    commit: Option<ObjectId>,
    of: BTreeMap<ObjectId, ObjectId>,
    /// Other files of the tree, which stay as they are.
    others: Vec<(BString, u32, ObjectId)>,
}

/// The whole name of a reference for notes.
fn whole_name(name: &str) -> String {
    match name {
        name if name.starts_with("refs/notes/") => name.to_owned(),
        name if name.starts_with("notes/") => format!("refs/{name}"),
        name => format!("refs/notes/{name}"),
    }
}

fn usual_name(git: &Git) -> String {
    let given = std::env::var("GIT_NOTES_REF").ok();
    let given = given.or_else(|| git.setting("core.notesRef"));
    given.unwrap_or_else(|| USUAL.to_owned())
}

impl Notes {
    pub fn read(git: &Git, name: &str) -> Result<Self> {
        let commit = git.reference(name);
        let mut notes = Self {
            name: name.to_owned(),
            commit,
            ..Self::default()
        };
        let Some(commit) = commit else {
            return Ok(notes);
        };
        let tree = Index::of_tree(git, Some(git.tree_of(commit)?))?;
        for (path, entries) in &tree.files {
            let Some(entry) = entries.first() else {
                continue;
            };
            // Many notes are spread over directories, named by the first digits.
            let digits = path.replace("/", "");
            let is_note = digits.len() == 40 && entry.mode & 0o170000 == 0o100000;
            match ObjectId::from_hex(&digits) {
                Ok(id) if is_note => {
                    notes.of.insert(id, entry.id);
                }
                _ => notes.others.push((path.clone(), entry.mode, entry.id)),
            }
        }
        Ok(notes)
    }

    pub fn get(&self, id: ObjectId) -> Option<ObjectId> {
        self.of.get(&id).copied()
    }

    /// The notes to show next to commits, as options and settings ask. Each entry of `asked` is
    /// one of the options in the order that they were given, with `None` for the usual notes.
    pub fn to_show(git: &Git, asked: &[Option<&str>], with_usual: bool) -> Result<Vec<Self>> {
        let mut names: Vec<String> = Vec::new();
        if with_usual {
            names.push(usual_name(git));
            let given = std::env::var("GIT_NOTES_DISPLAY_REF").ok();
            let patterns: Vec<String> = match given {
                Some(list) => list.split(':').map(str::to_owned).collect(),
                None => git.setting("notes.displayRef").into_iter().collect(),
            };
            for pattern in patterns.iter().filter(|pattern| !pattern.is_empty()) {
                for (name, _) in git.references("refs/notes/")? {
                    let options = ristux_programs::glob::Options::default();
                    let fits = ristux_programs::glob::matches(
                        pattern.as_bytes(),
                        name.as_bytes(),
                        options,
                    );
                    if fits {
                        names.push(name);
                    }
                }
            }
        }
        names.extend(asked.iter().flatten().map(|name| whole_name(name)));
        let mut seen = std::collections::HashSet::new();
        names.retain(|name| seen.insert(name.clone()));
        names.iter().map(|name| Self::read(git, name)).collect()
    }

    /// The text for a commit as `git log` shows it, or plain.
    pub fn show(&self, git: &Git, id: ObjectId, is_plain: bool, out: &mut Vec<u8>) -> Result {
        let Some(note) = self.get(id) else {
            return Ok(());
        };
        let text = git.repo.find_object(note)?.detach().data;
        if !is_plain {
            let name = self.name.strip_prefix("refs/").unwrap_or(&self.name);
            let name = name.strip_prefix("notes/").unwrap_or(name);
            match self.name == USUAL {
                true => out.extend_from_slice(b"\nNotes:\n"),
                false => writeln!(out, "\nNotes ({name}):")?,
            }
        }
        for line in text.lines() {
            if !is_plain {
                out.extend_from_slice(b"    ");
            }
            out.extend_from_slice(line);
            out.push(b'\n');
        }
        Ok(())
    }

    /// Where the notes of these objects go. A directory for two digits is worth it once each
    /// digit that can come next starts at least two notes, as Git has it.
    fn place(ids: &[ObjectId], depth: usize, levels: usize, tree: &mut Index, of: &Self) {
        let digit = |id: &ObjectId| {
            let byte = id.as_bytes()[depth / 2];
            usize::from(if depth.is_multiple_of(2) {
                byte >> 4
            } else {
                byte & 15
            })
        };
        let mut levels = levels;
        if depth.is_multiple_of(2) && depth == 2 * levels {
            let mut counts = [0; 16];
            for id in ids {
                counts[digit(id)] += 1;
            }
            levels += usize::from(counts.iter().all(|count| *count > 1));
        }
        if depth.is_multiple_of(2) && depth == 2 * levels || depth >= 38 {
            for id in ids {
                let hex = id.to_string();
                let mut path = String::new();
                for level in 0..levels {
                    path += &hex[2 * level..2 * level + 2];
                    path.push('/');
                }
                path += &hex[2 * levels..];
                tree.set(path.as_str().into(), Entry::new(0o100644, of.of[id]));
            }
            return;
        }
        for group in ids.chunk_by(|one, other| digit(one) == digit(other)) {
            Self::place(group, depth + 1, levels, tree, of);
        }
    }

    fn write_tree(&self, git: &Git) -> Result<ObjectId> {
        let mut tree = Index::of_tree(git, None)?;
        for (path, mode, id) in &self.others {
            tree.set(path.as_bstr(), Entry::new(*mode, *id));
        }
        let ids: Vec<ObjectId> = self.of.keys().copied().collect();
        Self::place(&ids, 0, 0, &mut tree, self);
        tree.write_tree(git)
    }

    fn write(&mut self, git: &Git, message: &str) -> Result {
        let tree = self.write_tree(git)?;
        let person = git.person("AUTHOR")?;
        let parents: Vec<ObjectId> = self.commit.into_iter().collect();
        let commit = git.make_commit(tree, &parents, &person, format!("{message}\n").as_bytes())?;
        git.move_to(&self.name, commit, &format!("notes: {message}"))?;
        self.commit = Some(commit);
        Ok(())
    }
}

const USAGE: &str = "git notes [--ref <notes-ref>] [list [<object>]]
   or: git notes [--ref <notes-ref>] add [-f] [--allow-empty] [--[no-]separator|--separator=<paragraph-break>] [--[no-]stripspace] [-m <msg> | -F <file> | (-c | -C) <object>] [<object>]
   or: git notes [--ref <notes-ref>] copy [-f] <from-object> <to-object>
   or: git notes [--ref <notes-ref>] append [--allow-empty] [--[no-]separator|--separator=<paragraph-break>] [--[no-]stripspace] [-m <msg> | -F <file> | (-c | -C) <object>] [<object>]
   or: git notes [--ref <notes-ref>] edit [--allow-empty] [<object>]
   or: git notes [--ref <notes-ref>] show [<object>]
   or: git notes [--ref <notes-ref>] merge [-v | -q] [-s <strategy>] <notes-ref>
   or: git notes merge --commit [-v | -q]
   or: git notes merge --abort [-v | -q]
   or: git notes [--ref <notes-ref>] remove [<object>...]
   or: git notes [--ref <notes-ref>] prune [-n] [-v]
   or: git notes [--ref <notes-ref>] get-ref

    --[no-]ref <notes-ref>
                          use notes from <notes-ref>
";

const ALL: Known = Known {
    usage: USAGE,
    options: "/ref=",
    style: Style::Usual,
};

/// Options of `add`, `append`, and `edit`.
macro_rules! text_options {
    ($name:literal, $force:literal) => {
        concat!(
            "git notes ",
            $name,
            " [<options>] [<object>]

    -m, --message <message>
                          note contents as a string
    -F, --file <file>     note contents in a file
    -c, --reedit-message <object>
                          reuse and edit specified note object
    -C, --reuse-message <object>
                          reuse specified note object
    --[no-]allow-empty    allow storing empty note
",
            $force,
            "    --[no-]separator[=<paragraph-break>]
                          insert <paragraph-break> between paragraphs
    --[no-]stripspace     remove unnecessary whitespace
"
        )
    };
}

fn error<T>(message: impl Into<String>) -> Result<T> {
    Err(Stop::Error(message.into(), 1))
}

pub fn run(words: &[String]) -> Result {
    let mut words = words;
    let mut name = None;
    while let [first, rest @ ..] = words {
        if let Some(value) = first.strip_prefix("--ref=") {
            (name, words) = (Some(value.to_owned()), rest);
        } else if first == "--ref" && !rest.is_empty() {
            (name, words) = (Some(rest[0].clone()), &rest[1..]);
        } else {
            break;
        }
    }
    let git = Git::open()?;
    let name = name.map_or_else(|| usual_name(&git), |name| whole_name(&name));
    let command = words.first().map_or("list", String::as_str);
    let rest = words.get(1..).unwrap_or_default();
    let changes = ["add", "append", "copy", "edit", "merge", "prune", "remove"];
    if changes.contains(&command) && !name.starts_with("refs/notes/") {
        return fatal(format!(
            "refusing to {command} notes in {name} (outside of refs/notes/)"
        ));
    }
    let work = Work { git, name };
    match command {
        "list" => work.list(rest),
        "add" => work.add(rest),
        "append" => work.append(rest, "append"),
        "edit" => work.append(rest, "edit"),
        "copy" => work.copy(rest),
        "show" => work.show(rest),
        "remove" => work.remove(rest),
        "prune" => work.prune(rest),
        "merge" => work.merge(rest),
        "get-ref" => {
            if !rest.is_empty() {
                return Err(ALL.wrong("too many arguments"));
            }
            println!("{}", work.name);
            Ok(())
        }
        word if word.starts_with('-') => ALL.read(words).map(|_| ()),
        other => Err(ALL.wrong(&format!("unknown subcommand: `{other}'"))),
    }
}

struct Work {
    git: Git,
    name: String,
}

impl Work {
    fn object(&self, word: &str) -> Result<ObjectId> {
        match self.git.find(word) {
            Some(id) => Ok(id),
            None => fatal(format!("failed to resolve '{word}' as a valid ref.")),
        }
    }

    /// The one object that a command is about.
    fn only<'a>(&self, words: &'a Words, known: &Known) -> Result<(&'a str, ObjectId)> {
        let word = match &words.operands[..] {
            [] => "HEAD",
            [word] => word,
            _ => return Err(known.wrong("too many arguments")),
        };
        Ok((word, self.object(word)?))
    }

    fn read(&self) -> Result<Notes> {
        Notes::read(&self.git, &self.name)
    }

    fn list(&self, words: &[String]) -> Result {
        const KNOWN: Known = Known {
            usage: "git notes [list [<object>]]\n",
            options: "",
            style: Style::Usual,
        };
        let words = KNOWN.read(words)?;
        let notes = self.read()?;
        if words.operands.is_empty() {
            let lines = notes.of.iter().map(|(id, note)| format!("{note} {id}\n"));
            print!("{}", lines.collect::<String>());
            return Ok(());
        }
        let (_, id) = self.only(&words, &KNOWN)?;
        match notes.get(id) {
            Some(note) => println!("{note}"),
            None => return error(format!("no note found for object {id}.")),
        }
        Ok(())
    }

    fn show(&self, words: &[String]) -> Result {
        const KNOWN: Known = Known {
            usage: "git notes show [<object>]\n",
            options: "",
            style: Style::Usual,
        };
        let words = KNOWN.read(words)?;
        let (_, id) = self.only(&words, &KNOWN)?;
        match self.read()?.get(id) {
            Some(note) => crate::log::show(&[note.to_string()]),
            None => error(format!("no note found for object {id}.")),
        }
    }

    /// The text that options give, if there are any, and whether the user wants to change it.
    fn given(&self, words: &Words) -> Result<Option<(Vec<u8>, bool)>> {
        let separator = match words.state("separator") {
            Some(false) => String::new(),
            _ => match words.value("separator") {
                None => "\n".to_owned(),
                Some(text) if text.is_empty() || text.ends_with('\n') => text.to_owned(),
                Some(text) => format!("{text}\n"),
            },
        };
        let mut text: Option<Vec<u8>> = None;
        let mut is_edited = false;
        for given in &words.options {
            let value = given.value.as_deref().unwrap_or_default();
            // What was a note already stays as it is.
            let (part, tidies) = match given.name {
                "message" => (value.as_bytes().to_vec(), true),
                "file" if value == "-" => {
                    let mut text = Vec::new();
                    std::io::stdin().read_to_end(&mut text)?;
                    (text, true)
                }
                "file" => {
                    let text = std::fs::read(value).or_else(|err| {
                        let why = ristux_programs::describe(&err);
                        fatal(format!("could not open or read '{value}': {why}"))
                    })?;
                    (text, true)
                }
                "reuse-message" | "reedit-message" => {
                    is_edited |= given.name == "reedit-message";
                    let id = self.object(value)?;
                    if !self.git.is_blob(id) {
                        return fatal(format!(
                            "cannot read note data from non-blob object '{value}'."
                        ));
                    }
                    (self.git.repo.find_object(id)?.detach().data, false)
                }
                _ => continue,
            };
            let part = match words.state("stripspace").unwrap_or(tidies) {
                true => tidy(&part.to_str_lossy(), Cleanup::Whitespace).into_bytes(),
                false => part,
            };
            match &mut text {
                Some(text) => {
                    if !text.ends_with(b"\n") {
                        text.push(b'\n');
                    }
                    text.extend_from_slice(separator.as_bytes());
                    text.extend_from_slice(&part);
                }
                None => text = Some(part),
            }
        }
        Ok(text.map(|text| (text, is_edited)))
    }

    /// Lets the user write a note.
    fn edit(&self, id: ObjectId, start: &[u8]) -> Result<Vec<u8>> {
        let path = self.git.own("NOTES_EDITMSG");
        let mut text = start.to_vec();
        text.extend_from_slice(b"\n#\n# Write/edit the notes for the following object:\n#\n");
        let shown = std::process::Command::new(std::env::current_exe()?)
            .args(["show", "--stat", "--no-notes", &id.to_string()])
            .output()?;
        for line in shown.stdout.lines() {
            match line.is_empty() {
                true => text.extend_from_slice(b"#"),
                false => {
                    text.extend_from_slice(b"# ");
                    text.extend_from_slice(line);
                }
            }
            text.push(b'\n');
        }
        std::fs::write(&path, text)?;
        if self.git.edit(&path).is_err() {
            return fatal("please supply the note contents using either -m or -F option");
        }
        let text = std::fs::read(&path).about("cannot read the note")?;
        let _ = std::fs::remove_file(&path);
        Ok(tidy(&text.to_str_lossy(), Cleanup::Strip).into_bytes())
    }

    /// Sets or removes the note of an object.
    fn finish(
        &self,
        mut notes: Notes,
        id: ObjectId,
        text: &[u8],
        words: &Words,
        command: &str,
    ) -> Result {
        if text.is_empty() && !words.has("allow-empty") {
            eprintln!("Removing note for object {id}");
            if notes.of.remove(&id).is_none() {
                return Ok(());
            }
            return notes.write(
                &self.git,
                &format!("Notes removed by 'git notes {command}'"),
            );
        }
        let note = self.git.repo.write_blob(text)?.detach();
        notes.of.insert(id, note);
        notes.write(&self.git, &format!("Notes added by 'git notes {command}'"))
    }

    fn add(&self, list: &[String]) -> Result {
        const KNOWN: Known = Known {
            usage: text_options!("add", "    -f, --[no-]force      replace existing notes\n"),
            options: "m/!message= F/!file= c/!reedit-message= C/!reuse-message= /allow-empty \
                      f/force /separator? /stripspace",
            style: Style::Usual,
        };
        let words = KNOWN.read(list)?;
        let (_, id) = self.only(&words, &KNOWN)?;
        let notes = self.read()?;
        let given = self.given(&words)?;
        let old = notes.get(id);
        if old.is_some() {
            if !words.has("force") {
                if given.is_some() {
                    return error(format!(
                        "Cannot add notes. Found existing notes for object {id}. Use '-f' to \
                         overwrite existing notes"
                    ));
                }
                return self.append(list, "edit");
            }
            eprintln!("Overwriting existing notes for object {id}");
        }
        let text = match given {
            Some((text, false)) => text,
            Some((text, true)) => self.edit(id, &text)?,
            None => self.edit(id, b"")?,
        };
        self.finish(notes, id, &text, &words, "add")
    }

    /// Adds text to a note, or lets the user change it.
    fn append(&self, words: &[String], command: &str) -> Result {
        const OPTIONS: &str = "m/!message= F/!file= c/!reedit-message= C/!reuse-message= \
                               /allow-empty /separator? /stripspace";
        let known = Known {
            usage: match command {
                "append" => text_options!("append", ""),
                _ => text_options!("edit", ""),
            },
            options: OPTIONS,
            style: Style::Usual,
        };
        let words = known.read(words)?;
        let (_, id) = self.only(&words, &known)?;
        let given = self.given(&words)?;
        let is_edit = command == "edit";
        if given.is_some() && is_edit {
            eprintln!(
                "The -m/-F/-c/-C options have been deprecated for the 'edit' subcommand.\n\
                 Please use 'git notes add -f -m/-F/-c/-C' instead."
            );
        }
        let notes = self.read()?;
        let old = match notes.get(id) {
            Some(note) => self.git.repo.find_object(note)?.detach().data,
            None => Vec::new(),
        };
        let text = match given {
            Some((text, false)) => text,
            Some((text, true)) => self.edit(id, &text)?,
            None if is_edit => self.edit(id, &old)?,
            None => self.edit(id, b"")?,
        };
        let text = match is_edit || old.is_empty() {
            true => text,
            false => {
                let mut whole = old;
                if !text.is_empty() {
                    if !whole.ends_with(b"\n") {
                        whole.push(b'\n');
                    }
                    if words.state("separator") != Some(false) {
                        let separator = words.value("separator").unwrap_or("\n");
                        whole.extend_from_slice(separator.as_bytes());
                        if !separator.is_empty() && !separator.ends_with('\n') {
                            whole.push(b'\n');
                        }
                    }
                    whole.extend_from_slice(&text);
                }
                whole
            }
        };
        self.finish(notes, id, &text, &words, command)
    }

    fn copy(&self, words: &[String]) -> Result {
        const KNOWN: Known = Known {
            usage: "git notes copy [<options>] <from-object> <to-object>
   or: git notes copy --stdin [<from-object> <to-object>]...

    -f, --[no-]force      replace existing notes
    --[no-]stdin          read objects from stdin
    --[no-]for-rewrite <command>
                          load rewriting config for <command> (implies --stdin)
",
            options: "f/force /stdin /for-rewrite=",
            style: Style::Usual,
        };
        let words = KNOWN.read(words)?;
        let mut notes = self.read()?;
        let message = "Notes added by 'git notes copy'";
        if words.has("stdin") || words.has("for-rewrite") {
            if !words.operands.is_empty() {
                return Err(KNOWN.wrong("too many arguments"));
            }
            let mut is_wrong = false;
            for line in std::io::read_to_string(std::io::stdin())?.lines() {
                let mut ids = line.split(' ');
                let (Some(from), Some(to)) = (ids.next(), ids.next()) else {
                    return fatal(format!("malformed input line: '{line}'."));
                };
                let (from, to) = (self.object(from)?, self.object(to)?);
                match notes.get(from) {
                    Some(_) if notes.get(to).is_some() && !words.has("force") => {
                        eprintln!("error: failed to copy notes from '{from}' to '{to}'");
                        is_wrong = true;
                    }
                    Some(note) => {
                        notes.of.insert(to, note);
                    }
                    None => {
                        notes.of.remove(&to);
                    }
                }
            }
            notes.write(&self.git, message)?;
            return match is_wrong {
                true => Err(Stop::Status(1)),
                false => Ok(()),
            };
        }
        let (from, to) = match &words.operands[..] {
            [] => return Err(KNOWN.wrong("too few arguments")),
            [from] => (from.as_str(), "HEAD"),
            [from, to] => (from.as_str(), to.as_str()),
            _ => return Err(KNOWN.wrong("too many arguments")),
        };
        let (from, to) = (self.object(from)?, self.object(to)?);
        if notes.get(to).is_some() {
            if !words.has("force") {
                return error(format!(
                    "Cannot copy notes. Found existing notes for object {to}. Use '-f' to \
                     overwrite existing notes"
                ));
            }
            eprintln!("Overwriting existing notes for object {to}");
        }
        let Some(note) = notes.get(from) else {
            return error(format!(
                "missing notes on source object {from}. Cannot copy."
            ));
        };
        notes.of.insert(to, note);
        notes.write(&self.git, message)
    }

    fn remove(&self, words: &[String]) -> Result {
        const KNOWN: Known = Known {
            usage: "git notes remove [<object>]

    --[no-]ignore-missing attempt to remove non-existent note is not an error
    --[no-]stdin          read object names from the standard input
",
            options: "/ignore-missing /stdin",
            style: Style::Usual,
        };
        let words = KNOWN.read(words)?;
        let mut notes = self.read()?;
        let mut names = words.operands.clone();
        if names.is_empty() && !words.has("stdin") {
            names.push("HEAD".into());
        }
        if words.has("stdin") {
            let text = std::io::read_to_string(std::io::stdin())?;
            names.extend(text.lines().map(|line| line.trim_end().to_owned()));
        }
        let mut is_missing = false;
        for name in names {
            let Some(id) = self.git.find(&name) else {
                eprintln!("error: Failed to resolve '{name}' as a valid ref.");
                is_missing = true;
                continue;
            };
            match notes.of.remove(&id) {
                Some(_) => eprintln!("Removing note for object {name}"),
                None => {
                    eprintln!("Object {name} has no note");
                    is_missing |= !words.has("ignore-missing");
                }
            }
        }
        if is_missing {
            return Err(Stop::Status(1));
        }
        if notes.commit.is_some() {
            notes.write(&self.git, "Notes removed by 'git notes remove'")?;
        }
        Ok(())
    }

    fn prune(&self, words: &[String]) -> Result {
        const KNOWN: Known = Known {
            usage: "git notes prune [<options>]

    -n, --[no-]dry-run    do not remove, show only
    -v, --[no-]verbose    report pruned notes
",
            options: "n/dry-run v/verbose",
            style: Style::Usual,
        };
        let words = KNOWN.read(words)?;
        if !words.operands.is_empty() {
            return Err(KNOWN.wrong("too many arguments"));
        }
        let mut notes = self.read()?;
        let mut gone: Vec<ObjectId> = notes.of.keys().copied().collect();
        gone.retain(|id| !self.git.repo.has_object(id));
        for id in &gone {
            if words.has("dry-run") || words.has("verbose") {
                println!("{id}");
            }
            notes.of.remove(id);
        }
        if gone.is_empty() || words.has("dry-run") {
            return Ok(());
        }
        notes.write(&self.git, "Notes removed by 'git notes prune'")
    }

    /// Joins the notes of two references. Notes that both sides changed need a rule that
    /// decides, as files to edit are not supported.
    fn merge(&self, words: &[String]) -> Result {
        const KNOWN: Known = Known {
            usage: "git notes merge [<options>] <notes-ref>
   or: git notes merge --commit [<options>]
   or: git notes merge --abort [<options>]

General options
    -v, --[no-]verbose    be more verbose
    -q, --[no-]quiet      be more quiet

Merge options
    -s, --[no-]strategy <strategy>
                          resolve notes conflicts using the given strategy (manual/ours/theirs/union/cat_sort_uniq)

Committing unmerged notes
    --commit              finalize notes merge by committing unmerged notes

Aborting notes merge resolution
    --abort               abort notes merge
",
            options: "v/verbose q/quiet s/strategy= /!commit /!abort",
            style: Style::Usual,
        };
        let words = KNOWN.read(words)?;
        let git = &self.git;
        if words.has("commit") || words.has("abort") {
            return fatal("no notes merge is waiting");
        }
        let [other] = &words.operands[..] else {
            return Err(KNOWN.wrong("must specify a notes ref to merge"));
        };
        let setting = git.setting("notes.mergeStrategy");
        let strategy = words
            .value("strategy")
            .or(setting.as_deref())
            .unwrap_or("manual");
        if !["manual", "ours", "theirs", "union", "cat_sort_uniq"].contains(&strategy) {
            return Err(KNOWN.wrong(&format!("unknown -s/--strategy: {strategy}")));
        }
        let name = whole_name(other);
        let theirs = Notes::read(git, &name)?;
        let mut ours = self.read()?;
        let Some(their_commit) = theirs.commit else {
            // Nothing is there to merge.
            return Ok(());
        };
        let message = format!("Merged notes from {name} into {}", self.name);
        let base = match ours.commit {
            None => None,
            Some(own) => git.bases(own, their_commit)?.first().copied(),
        };
        if base == Some(their_commit) {
            println!("Already up to date.");
            return Ok(());
        }
        if ours.commit.is_none() || base == ours.commit {
            return git.move_to(&self.name, their_commit, &format!("notes: {message}"));
        }
        let old = match base {
            None => BTreeMap::new(),
            Some(base) => Notes::read(git, &base.to_string())?.of,
        };
        let all: std::collections::BTreeSet<ObjectId> =
            ours.of.keys().chain(theirs.of.keys()).copied().collect();
        for id in all {
            let (own, other) = (ours.get(id), theirs.get(id));
            let before = old.get(&id).copied();
            if other == before || own == other {
                continue;
            }
            if own != before && strategy == "theirs" {
                println!("Using remote notes for {id}");
            }
            if own == before || strategy == "theirs" {
                match other {
                    Some(note) => ours.of.insert(id, note),
                    None => ours.of.remove(&id),
                };
                continue;
            }
            let text = |note: Option<ObjectId>| -> Result<Vec<u8>> {
                Ok(match note {
                    Some(note) => git.repo.find_object(note)?.detach().data,
                    None => Vec::new(),
                })
            };
            let text = match strategy {
                "ours" => {
                    println!("Using local notes for {id}");
                    continue;
                }
                "manual" => {
                    return error(format!(
                        "both sides changed the note of {id}; choose a way with -s"
                    ));
                }
                "union" => {
                    println!("Concatenating local and remote notes for {id}");
                    let (one, other) = (text(own)?, text(other)?);
                    match (one.trim_end(), other.trim_start_with(|c| c == '\n')) {
                        (b"", other) => other.to_vec(),
                        (one, b"") => [one, b"\n"].concat(),
                        (one, other) => [one, b"\n\n", other].concat(),
                    }
                }
                _ => {
                    println!("Concatenating unique lines in local and remote notes for {id}");
                    let both = [text(own)?, b"\n".to_vec(), text(other)?].concat();
                    let mut lines: Vec<&[u8]> = both.lines().collect();
                    lines.retain(|line| !line.is_empty());
                    lines.sort();
                    lines.dedup();
                    lines
                        .iter()
                        .flat_map(|line| [line, &b"\n"[..]])
                        .flatten()
                        .copied()
                        .collect()
                }
            };
            ours.of.insert(id, git.repo.write_blob(text)?.detach());
        }
        let tree = ours.write_tree(git)?;
        let parents: Vec<ObjectId> = ours.commit.into_iter().chain([their_commit]).collect();
        let person = git.person("AUTHOR")?;
        let commit = git.make_commit(tree, &parents, &person, format!("{message}\n").as_bytes())?;
        git.move_to(&self.name, commit, &format!("notes: {message}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_references() {
        assert_eq!(whole_name("x"), "refs/notes/x");
        assert_eq!(whole_name("notes/x"), "refs/notes/x");
        assert_eq!(whole_name("refs/notes/x"), "refs/notes/x");
        assert_eq!(whole_name("refs/heads/x"), "refs/notes/refs/heads/x");
    }
}
