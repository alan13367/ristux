//! Moving branches and `HEAD`, and who does it when.

use std::{fs, path::PathBuf, process::Command};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
    refs::{
        FullName, Target,
        transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog},
    },
};

use crate::{
    pretty::Person,
    repository::{Git, Head},
    stop::{About, Result, Stop, fatal},
};

fn name_of(name: &str) -> Result<FullName> {
    FullName::try_from(name)
        .map_err(|_| Stop::Fatal(format!("'{name}' is not a valid name for a reference")))
}

impl Git {
    /// The person of the environment or the settings. `role` is `AUTHOR` or `COMMITTER`.
    pub fn person(&self, role: &str) -> Result<Person> {
        let env = |what: &str| std::env::var(format!("GIT_{role}_{what}")).ok();
        let section = role.to_ascii_lowercase();
        let setting = |what: &str| {
            let own = self.setting(&format!("{section}.{what}"));
            own.or_else(|| self.setting(&format!("user.{what}")))
        };
        let clean = |text: String| -> BString {
            let is_odd = |sign: char| ".,:;<>\"\\'".contains(sign) || sign <= ' ';
            text.replace(['<', '>', '\n'], "")
                .trim_matches(is_odd)
                .into()
        };
        let email = env("EMAIL").or_else(|| setting("email"));
        let email = email.or_else(|| std::env::var("EMAIL").ok());
        let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
        let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let host = host.trim();
        let unknown = |why: String| {
            let who = if role == "AUTHOR" {
                "Author"
            } else {
                "Committer"
            };
            eprint!(
                "{who} identity unknown\n\n*** Please tell me who you are.\n\nRun\n\n  \
                 git config --global user.email \"you@example.com\"\n  \
                 git config --global user.name \"Your Name\"\n\n\
                 to set your account's default identity.\n\
                 Omit --global to set the identity only in this repository.\n\n"
            );
            fatal(why)
        };
        let email = match email {
            Some(email) => clean(email),
            None => {
                return unknown(format!(
                    "unable to auto-detect email address (got '{user}@{host}.(none)')"
                ));
            }
        };
        let name = clean(env("NAME").or_else(|| setting("name")).unwrap_or(user));
        if name.is_empty() {
            return unknown(format!("empty ident name (for <{email}>) not allowed"));
        }
        let (time, zone) = match env("DATE").filter(|date| !date.is_empty()) {
            Some(date) => match exact_time(&date) {
                Some(found) => found,
                None => return fatal(format!("invalid date format: {date}")),
            },
            None => now(),
        };
        Ok(Person {
            name,
            email,
            time,
            zone,
        })
    }

    /// Moves references. `HEAD` stands for the branch that it leads to.
    pub fn move_references(&self, moves: Vec<RefEdit>) -> Result {
        // Who did it is only written down, so someone who is not known may do it.
        let person = match self.setting("user.email").is_some()
            || std::env::var_os("GIT_COMMITTER_EMAIL").is_some()
            || std::env::var_os("EMAIL").is_some()
        {
            true => self.person("COMMITTER")?,
            false => {
                let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
                let (time, zone) = now();
                Person {
                    email: user.as_str().into(),
                    name: user.into(),
                    time,
                    zone,
                }
            }
        };
        let time = format!("{} {:+05}", person.time, person.zone);
        let signature = gix::actor::SignatureRef {
            name: person.name.as_bstr(),
            email: person.email.as_bstr(),
            time: &time,
        };
        match self.repo.edit_references_as(moves, Some(signature)) {
            Ok(_) => Ok(()),
            Err(err) => {
                use std::error::Error;
                let mut why = err.to_string();
                let mut inner = err.source();
                while let Some(err) = inner {
                    why = err.to_string();
                    inner = err.source();
                }
                fatal(why)
            }
        }
    }

    pub fn move_to(&self, name: &str, id: ObjectId, message: &str) -> Result {
        self.move_references(vec![RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: name == "refs/stash",
                    message: message.into(),
                },
                expected: PreviousValue::Any,
                new: Target::Object(id),
            },
            name: name_of(name)?,
            deref: name == "HEAD",
        }])
    }

    /// Leads `HEAD` to a commit, and away from its branch.
    pub fn detach(&self, id: ObjectId, message: &str) -> Result {
        self.move_references(vec![RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: message.into(),
                },
                expected: PreviousValue::Any,
                new: Target::Object(id),
            },
            name: name_of("HEAD")?,
            deref: false,
        }])
    }

    /// Leads `HEAD` to a branch, which may have no commit yet.
    pub fn attach(&self, branch: &str, message: &str) -> Result {
        let name = format!("refs/heads/{branch}");
        self.set_symbolic("HEAD", &name)?;
        if !message.is_empty()
            && let Head::Branch(_, Some(id)) = self.head()?
        {
            self.log_move(id, message)?;
        }
        Ok(())
    }

    pub fn set_symbolic(&self, name: &str, target: &str) -> Result {
        let root = match name.starts_with("refs/") {
            true => self.repo.common_dir(),
            false => self.repo.git_dir(),
        };
        let path = root.join(name);
        if let Some(above) = path.parent() {
            fs::create_dir_all(above)?;
        }
        write_whole(&path, format!("ref: {target}\n").as_bytes())
    }

    /// Writes down that `HEAD` moved from its last place.
    pub fn log_move(&self, id: ObjectId, message: &str) -> Result {
        use std::io::Write;
        let path = self.repo.git_dir().join("logs/HEAD");
        if let Some(above) = path.parent() {
            fs::create_dir_all(above)?;
        }
        let before = fs::read(&path).unwrap_or_default();
        let last = before.lines().last().and_then(|line| line.get(41..81));
        let last = last.and_then(|id| ObjectId::from_hex(id).ok());
        let last = last.unwrap_or(self.repo.object_hash().null());
        let person = self.person("COMMITTER").or_else(|_| {
            let (time, zone) = now();
            Ok::<_, Stop>(Person {
                name: "root".into(),
                email: "root".into(),
                time,
                zone,
            })
        })?;
        if let Some(above) = path.parent() {
            fs::create_dir_all(above)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let gap = if message.is_empty() { "" } else { "\t" };
        writeln!(
            file,
            "{last} {id} {} <{}> {} {:+05}{gap}{message}",
            person.name, person.email, person.time, person.zone
        )?;
        Ok(())
    }

    pub fn remove_reference(&self, name: &str) -> Result {
        self.move_references(vec![RefEdit {
            change: Change::Delete {
                expected: PreviousValue::Any,
                log: RefLog::AndReference,
            },
            name: name_of(name)?,
            deref: false,
        }])?;
        Ok(())
    }

    /// The object that a reference has, if it is there.
    pub fn reference(&self, name: &str) -> Option<ObjectId> {
        let mut found = self.repo.try_find_reference(name).ok()??;
        // Only the exact name counts.
        if found.name().as_bstr() != name {
            return None;
        }
        match found.try_id() {
            Some(id) => Some(id.detach()),
            None => found.follow_to_object().ok().map(gix::Id::detach),
        }
    }

    /// A file of the repository itself, such as `MERGE_MSG`.
    pub fn own(&self, name: &str) -> PathBuf {
        self.repo.git_dir().join(name)
    }

    pub fn write_own(&self, name: &str, text: impl AsRef<[u8]>) -> Result {
        write_whole(&self.own(name), text.as_ref())
    }

    pub fn remove_own(&self, names: &[&str]) {
        for name in names {
            let path = self.own(name);
            // Most of them are not there.
            let _ = match path.is_dir() {
                true => fs::remove_dir_all(path),
                false => fs::remove_file(path),
            };
        }
    }

    /// The commit in a file such as `MERGE_HEAD`.
    pub fn own_id(&self, name: &str) -> Option<ObjectId> {
        let text = fs::read(self.own(name)).ok()?;
        ObjectId::from_hex(text.lines().next()?.trim()).ok()
    }

    /// Runs a program of the user, if there is one for this occasion. Says whether it was
    /// content.
    pub fn hook(&self, name: &str, words: &[&str], input: Option<&str>) -> Result<bool> {
        let status = self.hook_status(name, words, input)?;
        Ok(status.is_none_or(|status| status == 0))
    }

    /// The same, but says how the hook ended, if there is one.
    pub fn hook_status(
        &self,
        name: &str,
        words: &[&str],
        input: Option<&str>,
    ) -> Result<Option<u8>> {
        use std::io::Write;
        let place = match self.setting("core.hooksPath") {
            Some(path) => self
                .repo
                .workdir()
                .unwrap_or(self.repo.git_dir())
                .join(path),
            None => self.repo.common_dir().join("hooks"),
        };
        let path = place.join(name);
        if !self.is_program(&path) {
            return Ok(None);
        }
        let mut command = Command::new(path.canonicalize()?);
        command.args(words);
        command.current_dir(self.repo.workdir().unwrap_or(self.repo.git_dir()));
        command.env("GIT_DIR", self.repo.git_dir().canonicalize()?);
        if self.repo.workdir().is_some() {
            command.env(
                "GIT_INDEX_FILE",
                self.repo.index_path().canonicalize().unwrap_or_default(),
            );
        }
        // What it says belongs to the messages.
        command.stdout(std::io::stderr());
        if input.is_some() {
            command.stdin(std::process::Stdio::piped());
        }
        let what = format!("cannot run {}", path.display());
        let mut child = command.spawn().about(&what)?;
        if let (Some(text), Some(mut pipe)) = (input, child.stdin.take()) {
            // One that does not read is fine.
            let _steady = crate::wire::Steady::new();
            let _ = pipe.write_all(text.as_bytes());
        }
        let status = child.wait().about(&what)?.code();
        Ok(Some(
            status
                .and_then(|status| u8::try_from(status).ok())
                .unwrap_or(1),
        ))
    }

    /// Lets the user change a file.
    pub fn edit(&self, path: &std::path::Path) -> Result {
        let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let is_dumb = env("TERM").is_none_or(|term| term == "dumb");
        let editor = env("GIT_EDITOR").or_else(|| self.setting("core.editor"));
        let editor = editor.or_else(|| env("VISUAL").filter(|_| !is_dumb));
        let editor = editor.or_else(|| env("EDITOR"));
        let Some(editor) = editor.or_else(|| (!is_dumb).then(|| "vi".into())) else {
            eprintln!("error: Terminal is dumb, but EDITOR unset");
            return Err(Stop::Status(1));
        };
        if editor == ":" {
            return Ok(());
        }
        let mut command = Command::new("sh");
        command
            .args(["-c", &format!("{editor} \"$@\""), &editor])
            .arg(path);
        if let Ok(place) = self.repo.git_dir().canonicalize() {
            command.env("GIT_DIR", place);
        }
        if command.status()?.success() {
            return Ok(());
        }
        eprintln!("error: There was a problem with the editor '{editor}'.");
        Err(Stop::Status(1))
    }
}

/// The time, and the zone as in `+0200`.
pub fn now() -> (i64, i32) {
    let time = ristux_programs::dates::now();
    let minutes = (ristux_programs::dates::parts(time, false).tm_gmtoff / 60) as i32;
    (time, minutes / 60 * 100 + minutes % 60)
}

/// Reads a time that has to be right, such as `@1700000000 +0100` or `2026-01-02 03:04:05`.
pub fn exact_time(text: &str) -> Option<(i64, i32)> {
    let text = text.trim().trim_start_matches('@');
    let zoned = gix::date::ZonedDateTime::try_from(std::time::SystemTime::now()).ok();
    let found = gix::date::parse(text, zoned).ok()?;
    let is_number = text.bytes().all(|byte| byte.is_ascii_digit());
    let offset = match is_number {
        // Nothing in it says where, so it is here.
        true => ristux_programs::dates::parts(found.seconds, false).tm_gmtoff as i32,
        false => found.offset,
    };
    let minutes = offset / 60;
    Some((found.seconds, minutes / 60 * 100 + minutes % 60))
}

/// Writes a file so that nobody sees half of it.
pub fn write_whole(path: &std::path::Path, text: &[u8]) -> Result {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".new{}", std::process::id()));
    let new = PathBuf::from(name);
    fs::write(&new, text).about(format!("cannot write {}", path.display()))?;
    fs::rename(&new, path).about(format!("cannot write {}", path.display()))
}
