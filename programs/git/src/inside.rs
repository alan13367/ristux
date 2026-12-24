//! What changed inside of a module, for `git status` and `git diff`.

use std::io::Write;

use gix::{
    ObjectId,
    bstr::{BStr, ByteSlice},
};

use crate::{
    changes::{Filter, MODULE, Pair, Side},
    patch::Shape,
    repository::Git,
    revisions::{Walk, title_and_body},
    state::{State, Untracked},
    stop::{Result, fatal},
};

/// Which changes of a module do not count. Each includes those before it.
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub enum Ignored {
    Nothing,
    Untracked,
    Dirty,
    All,
}

impl Ignored {
    pub fn read(word: Option<&str>) -> Result<Self> {
        Ok(match word {
            None | Some("all") => Self::All,
            Some("none") => Self::Nothing,
            Some("untracked") => Self::Untracked,
            Some("dirty") => Self::Dirty,
            Some(word) => return fatal(format!("bad --ignore-submodules argument: {word}")),
        })
    }
}

/// How `git diff` shows a module.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Form {
    #[default]
    Short,
    Log,
    Diff,
}

impl Form {
    pub fn read(word: Option<&str>) -> Option<Self> {
        match word {
            None | Some("log") => Some(Self::Log),
            Some("short") => Some(Self::Short),
            Some("diff") => Some(Self::Diff),
            Some(_) => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Inside {
    pub has_new: bool,
    pub is_changed: bool,
    pub has_untracked: bool,
}

impl Inside {
    pub fn is_dirty(&self) -> bool {
        self.is_changed || self.has_untracked
    }

    pub fn is_any(&self) -> bool {
        self.has_new || self.is_dirty()
    }

    /// As `git status` says it.
    pub fn text(&self) -> String {
        let parts = [
            (self.has_new, "new commits"),
            (self.is_changed, "modified content"),
            (self.has_untracked, "untracked content"),
        ];
        let parts = parts
            .iter()
            .filter(|(is_so, _)| *is_so)
            .map(|(_, text)| *text);
        parts.collect::<Vec<_>>().join(", ")
    }

    /// The letter of the short format.
    pub fn letter(&self) -> char {
        match (self.has_new, self.is_changed) {
            (true, _) => 'M',
            (_, true) => 'm',
            _ => '?',
        }
    }
}

impl Git {
    /// The repository in a module, if it is there.
    pub fn module_at(&self, path: &BStr) -> Option<Git> {
        let place = self.path_of(path).ok()?;
        place.join(".git").exists().then(|| Git::at(&place).ok())?
    }

    /// What does not count in a module. `usual` holds where nobody says anything.
    pub fn ignored_inside(&self, path: &BStr, usual: Ignored) -> Ignored {
        if let Some(asked) = self.ignores.get() {
            return asked;
        }
        let list = self.path_of(".gitmodules".into()).ok();
        let list = list.and_then(|list| {
            gix::config::File::from_path_no_includes(list, gix::config::Source::Local).ok()
        });
        let own = list.as_ref().and_then(|list| {
            let sections = list.sections_by_name("submodule")?;
            let mut own = sections.filter(|section| {
                let place = section.value("path");
                place.is_some_and(|place| place.trim_end_with(|end| end == '/') == path.as_bytes())
            });
            let section = own.next()?;
            let name = section.header().subsection_name()?.to_string();
            let setting = self.setting(&format!("submodule.{name}.ignore"));
            setting.or_else(|| Some(section.value("ignore")?.to_string()))
        });
        own.or_else(|| self.setting("diff.ignoreSubmodules"))
            .and_then(|word| Ignored::read(Some(&word)).ok())
            .unwrap_or(usual)
    }

    /// What changed in a module since a commit, as far as it counts.
    pub fn inside(&self, path: &BStr, id: ObjectId, ignored: Ignored) -> Result<Inside> {
        let mut found = Inside::default();
        let there = match ignored {
            Ignored::All => None,
            _ => self.module_at(path),
        };
        let Some(there) = there else {
            return Ok(found);
        };
        found.has_new = there.head()?.id().is_some_and(|head| head != id);
        if ignored == Ignored::Dirty {
            return Ok(found);
        }
        let untracked = match ignored {
            Ignored::Nothing => Untracked::Normal,
            _ => Untracked::No,
        };
        let state = State::read(&there, untracked, false, &[])?;
        let is_change = |path: &BStr| {
            state
                .modules
                .get(path)
                .is_none_or(|inner| inner.has_new || inner.is_changed)
        };
        found.is_changed = !state.staged.is_empty()
            || !state.unmerged.is_empty()
            || state
                .unstaged
                .iter()
                .any(|change| is_change(change.path.as_bstr()));
        let has_deeper = state.modules.values().any(|inner| inner.has_untracked);
        found.has_untracked =
            ignored == Ignored::Nothing && (!state.untracked.is_empty() || has_deeper);
        Ok(found)
    }

    /// The commit that a side of a change has for a module.
    pub fn module_id(&self, side: &Side) -> Option<ObjectId> {
        match side.id {
            Some(id) => Some(id),
            None => self.module_at(side.path.as_bstr())?.head().ok()?.id(),
        }
    }

    /// Whether only the content of a module changed, and not its commit.
    pub fn is_only_dirty(&self, pair: &Pair) -> bool {
        let (Some(old), Some(new)) = (&pair.old, &pair.new) else {
            return false;
        };
        old.mode == MODULE
            && new.mode == MODULE
            && (old.id.is_none() || new.id.is_none())
            && self.module_id(old) == self.module_id(new)
    }

    /// Shows a change of a module as the commits that came and went.
    pub fn write_module(&self, pair: &Pair, shape: &Shape, out: &mut Vec<u8>) -> Result {
        let path = pair.path();
        let module = |side: &Option<Side>| {
            let side = side.as_ref().filter(|side| side.mode == MODULE);
            side.map(|side| (self.module_id(side), side.id.is_none()))
        };
        let (old, new) = (module(&pair.old), module(&pair.new));
        let on_disk = [old, new]
            .into_iter()
            .flatten()
            .find(|(_, is_here)| *is_here);
        let mut inside = Inside::default();
        if let Some((Some(id), _)) = on_disk {
            inside = self.inside(path, id, self.ignored_inside(path, Ignored::Untracked))?;
        }
        if inside.has_untracked {
            writeln!(out, "Submodule {path} contains untracked content")?;
        }
        if inside.is_changed {
            writeln!(out, "Submodule {path} contains modified content")?;
        }
        let (old, new) = (old.and_then(|(id, _)| id), new.and_then(|(id, _)| id));
        if old == new && !(shape.modules == Form::Diff && inside.is_changed) {
            return Ok(());
        }
        let there = self.module_at(path);
        let has = |id: Option<ObjectId>| match (&there, id) {
            (_, None) => true,
            (Some(there), Some(id)) => there.repo.has_object(id),
            (None, Some(_)) => false,
        };
        let is_whole = there.is_some() && has(old) && has(new);
        let note = match (old, new) {
            (None, _) => "(new submodule)",
            (_, None) => "(submodule deleted)",
            _ if !is_whole => "(commits not present)",
            _ => "",
        };
        if old != new {
            let short = |id: Option<ObjectId>| match (&there, id) {
                (_, None) => "0".repeat(7),
                (Some(there), Some(id)) if there.repo.has_object(id) => there.short(id),
                (_, Some(id)) => id.to_string()[..7].to_owned(),
            };
            let (mut dots, mut end) = ("...", ":");
            if let (Some(there), Some(old), Some(new), true) = (&there, old, new, is_whole) {
                if there.is_ancestor(old, new)? {
                    dots = "..";
                } else if there.is_ancestor(new, old)? {
                    (dots, end) = ("..", " (rewind):");
                }
            }
            write!(out, "Submodule {path} {}{dots}{}", short(old), short(new))?;
            match note {
                "" => writeln!(out, "{end}")?,
                note => writeln!(out, " {note}")?,
            }
        }
        let Some(there) = there.filter(|_| is_whole) else {
            return Ok(());
        };
        if shape.modules == Form::Log {
            if old.is_some() && new.is_some() {
                for (_, sign, title) in between(&there, old, new)? {
                    let color = if sign == '>' { "\x1b[32m" } else { "\x1b[31m" };
                    writeln!(out, "{}", shape.paint(color, format!("  {sign} {title}")))?;
                }
            }
            return Ok(());
        }
        let mut command = crate::submodule::inner(&self.path_of(path)?);
        let color = if shape.color { "always" } else { "never" };
        command.args(["diff", "--submodule=diff", &format!("--color={color}")]);
        command.arg(format!("--src-prefix={}{path}/", shape.old_prefix));
        command.arg(format!("--dst-prefix={}{path}/", shape.new_prefix));
        let empty = there.repo.object_hash().empty_tree();
        command.arg(old.unwrap_or(empty).to_string());
        if !inside.is_changed {
            command.arg(new.unwrap_or(empty).to_string());
        }
        out.extend(
            command
                .stderr(std::process::Stdio::inherit())
                .output()?
                .stdout,
        );
        Ok(())
    }
}

/// The titles of the commits that only one of two has, the newest first, with `>` for the new one.
pub fn between(
    there: &Git,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
) -> Result<Vec<(i64, char, String)>> {
    let mut found = Vec::new();
    for (tip, other, sign) in [(new, old, '>'), (old, new, '<')] {
        let Some(tip) = tip else {
            continue;
        };
        let mut all = Filter::new(there, &[])?;
        let mut walk = Walk::new(there, &mut all)?;
        walk.first_parent = true;
        walk.start(&[tip], other.as_slice())?;
        while let Some(reached) = walk.next()? {
            let commit = there.read_commit(reached.id)?;
            let (title, _) = title_and_body(commit.message.as_bstr());
            found.push((reached.time, sign, title.to_string()));
        }
    }
    found.sort_by_key(|(time, ..)| std::cmp::Reverse(*time));
    Ok(found)
}
