//! How commits and dates are written.

use std::fmt::Write;

use gix::{
    ObjectId,
    bstr::{BStr, BString, ByteSlice},
};
use ristux_programs::{dates, format::width_of};

use crate::{
    patch::{GREEN, RED, YELLOW},
    repository::Git,
    revisions::{Decorations, Reached, title_and_body},
    stop::{Result, fatal},
};

const RESET: &str = "\x1b[m";
const BLUE: &str = "\x1b[34m";

#[derive(Clone, PartialEq, Debug)]
pub enum DateStyle {
    Usual,
    Iso,
    StrictIso,
    Mail,
    Short,
    Raw,
    Unix,
    Relative,
    Custom(String),
}

/// How dates are shown, and whether in the time zone of the reader.
#[derive(Clone, PartialEq, Debug)]
pub struct Dates {
    pub style: DateStyle,
    pub is_local: bool,
}

const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

impl Dates {
    pub fn usual() -> Self {
        Self {
            style: DateStyle::Usual,
            is_local: false,
        }
    }

    pub fn read(name: &str) -> Result<Self> {
        if let Some(format) = name.strip_prefix("format:") {
            return Ok(Self::custom(format, false));
        }
        if let Some(format) = name.strip_prefix("format-local:") {
            return Ok(Self::custom(format, true));
        }
        let (word, is_local) = match name.strip_suffix("-local") {
            Some(word) => (word, true),
            None if name == "local" => ("default", true),
            None => (name, false),
        };
        let style = match word {
            "default" | "normal" | "human" | "auto" => DateStyle::Usual,
            "iso" | "iso8601" => DateStyle::Iso,
            "iso-strict" | "iso8601-strict" => DateStyle::StrictIso,
            "rfc" | "rfc2822" => DateStyle::Mail,
            "short" => DateStyle::Short,
            "raw" => DateStyle::Raw,
            "unix" => DateStyle::Unix,
            "relative" => DateStyle::Relative,
            _ => return fatal(format!("unknown date format {name}")),
        };
        Ok(Self { style, is_local })
    }

    fn custom(format: &str, is_local: bool) -> Self {
        Self {
            style: DateStyle::Custom(format.into()),
            is_local,
        }
    }

    /// Shows a time with the zone in which it was written, such as 200 for `+0200`.
    pub fn show(&self, time: i64, zone: i32) -> String {
        let mut zone = zone;
        if self.is_local {
            let parts = dates::parts(time, false);
            let minutes = (parts.tm_gmtoff / 60) as i32;
            zone = minutes / 60 * 100 + minutes % 60;
        }
        let shift = i64::from(zone / 100 * 60 + zone % 100) * 60;
        let at = dates::parts(time.saturating_add(shift), true);
        let year = i64::from(at.tm_year) + 1900;
        let (month, day) = (at.tm_mon + 1, at.tm_mday);
        let clock = format!("{:02}:{:02}:{:02}", at.tm_hour, at.tm_min, at.tm_sec);
        let day_name = DAYS[at.tm_wday.rem_euclid(7) as usize];
        let month_name = MONTHS[at.tm_mon.rem_euclid(12) as usize];
        match &self.style {
            DateStyle::Usual => {
                let zone = if self.is_local {
                    String::new()
                } else {
                    format!(" {zone:+05}")
                };
                format!("{day_name} {month_name} {day} {clock} {year}{zone}")
            }
            DateStyle::Iso => format!("{year:04}-{month:02}-{day:02} {clock} {zone:+05}"),
            DateStyle::StrictIso => {
                let shown = match zone {
                    0 => "Z".into(),
                    _ => {
                        let sign = if zone < 0 { '-' } else { '+' };
                        format!("{sign}{:02}:{:02}", zone.abs() / 100, zone.abs() % 100)
                    }
                };
                format!("{year:04}-{month:02}-{day:02}T{clock}{shown}")
            }
            DateStyle::Mail => {
                format!("{day_name}, {day} {month_name} {year} {clock} {zone:+05}")
            }
            DateStyle::Short => format!("{year:04}-{month:02}-{day:02}"),
            DateStyle::Raw => format!("{time} {zone:+05}"),
            DateStyle::Unix => time.to_string(),
            DateStyle::Relative => relative(dates::now(), time),
            DateStyle::Custom(format) => {
                let format = format.replace("%z", &format!("{zone:+05}"));
                let format = format.replace("%Z", "").replace("%s", &time.to_string());
                String::from_utf8_lossy(&dates::format(format.as_bytes(), time, &at)).into_owned()
            }
        }
    }
}

/// How long ago something was.
fn relative(now: i64, time: i64) -> String {
    let ago =
        |count: i64, unit: &str| format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" });
    if time > now {
        return "in the future".into();
    }
    let seconds = now - time;
    if seconds < 90 {
        return ago(seconds, "second");
    }
    let minutes = (seconds + 30) / 60;
    if minutes < 90 {
        return ago(minutes, "minute");
    }
    let hours = (minutes + 30) / 60;
    if hours < 36 {
        return ago(hours, "hour");
    }
    let days = (hours + 12) / 24;
    match days {
        ..14 => ago(days, "day"),
        14..70 => ago((days + 3) / 7, "week"),
        70..365 => ago((days + 15) / 30, "month"),
        365..1825 => {
            let months = (days * 24 + 365) / 730;
            let (years, months) = (months / 12, months % 12);
            let shown = ago(years, "year");
            match months {
                0 => shown,
                1 => shown.replace(" ago", ", 1 month ago"),
                _ => shown.replace(" ago", &format!(", {months} months ago")),
            }
        }
        _ => ago((days + 183) / 365, "year"),
    }
}

/// A person and a time, as commits have them.
#[derive(Clone, Debug)]
pub struct Person {
    pub name: BString,
    pub email: BString,
    pub time: i64,
    pub zone: i32,
}

impl Person {
    /// Reads `Name <email> time zone`.
    pub fn read(line: &BStr) -> Self {
        let start = line.find_byte(b'<').unwrap_or(line.len());
        let end = line.rfind_byte(b'>').unwrap_or(line.len());
        let mut rest = line[end.min(line.len())..]
            .trim_start_with(|c| c == '>')
            .fields();
        let mut number = || {
            rest.next()
                .and_then(|text| text.to_str().ok()?.parse().ok())
        };
        let time = number().unwrap_or(0);
        let zone = number().unwrap_or(0) as i32;
        Self {
            name: line[..start].trim().into(),
            email: line[(start + 1).min(end)..end].into(),
            time,
            zone,
        }
    }
}

/// A commit with all that is shown of it.
pub struct Commit {
    pub id: ObjectId,
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub author: Person,
    pub committer: Person,
    pub message: BString,
    /// The lines before the message, as they are.
    pub head: BString,
}

impl Git {
    pub fn read_commit(&self, id: ObjectId) -> Result<Commit> {
        let object = self.repo.find_commit(id)?;
        let data = object.data.as_bstr();
        let (head, message) = data.split_once_str("\n\n").unwrap_or((data, b""));
        let line = |name: &str| {
            let found = head
                .lines()
                .find_map(|line| line.strip_prefix(name.as_bytes()));
            found.unwrap_or_default().as_bstr()
        };
        let read = object.decode()?;
        Ok(Commit {
            id,
            tree: read.tree(),
            parents: read.parents().collect(),
            author: Person::read(line("author ")),
            committer: Person::read(line("committer ")),
            message: message.into(),
            head: head.into(),
        })
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Layout {
    Oneline,
    Short,
    Medium,
    Full,
    Fuller,
    Raw,
    Mail,
    Custom(String),
}

/// How commits are written.
pub struct Pretty<'a> {
    pub git: &'a Git,
    pub layout: Layout,
    /// Whether each commit ends with a new line, instead of having an empty one between them.
    pub is_terminated: bool,
    pub dates: Dates,
    pub shortens: bool,
    pub id_len: Option<usize>,
    pub color: bool,
    /// The names that lead to commits, if they are to be shown.
    pub decorations: Option<Decorations>,
    pub shows_names: bool,
    pub full_names: bool,
    pub shows_parents: bool,
    pub people: gix::mailmap::Snapshot,
    /// Notes that are shown with the commits.
    pub notes: Vec<crate::notes::Notes>,
}

/// What a place in a list of movements of `HEAD` adds to a commit.
#[derive(Default, Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub message: BString,
    pub person: Option<Person>,
}

pub const FORMATS: [&str; 8] = [
    "oneline",
    "short",
    "medium",
    "full",
    "fuller",
    "raw",
    "email",
    "reference",
];

impl<'a> Pretty<'a> {
    /// Commits as `git log` shows them without any option.
    pub fn plain(git: &'a Git) -> Self {
        Self {
            git,
            layout: Layout::Medium,
            is_terminated: false,
            dates: Dates::usual(),
            shortens: false,
            id_len: None,
            color: false,
            decorations: None,
            shows_names: false,
            full_names: false,
            shows_parents: false,
            people: Default::default(),
            notes: Vec::new(),
        }
    }
}

impl Pretty<'_> {
    /// Reads the value of `--pretty` or `--format`.
    pub fn choose(&mut self, text: &str) -> Result {
        self.is_terminated = true;
        if let Some(custom) = text.strip_prefix("format:") {
            (self.layout, self.is_terminated) = (Layout::Custom(custom.into()), false);
            return Ok(());
        }
        if let Some(custom) = text.strip_prefix("tformat:") {
            self.layout = Layout::Custom(custom.into());
            return Ok(());
        }
        if text.contains('%') || text.is_empty() {
            self.layout = Layout::Custom(text.into());
            return Ok(());
        }
        if let Some(custom) = self.git.setting(&format!("pretty.{text}")) {
            return self.choose(&custom);
        }
        let Some(name) = FORMATS.iter().find(|name| name.starts_with(text)) else {
            return fatal(format!("invalid --pretty format: {text}"));
        };
        self.layout = match *name {
            "oneline" => Layout::Oneline,
            "short" => Layout::Short,
            "medium" => Layout::Medium,
            "full" => Layout::Full,
            "fuller" => Layout::Fuller,
            "raw" => Layout::Raw,
            "email" => Layout::Mail,
            _ => {
                if self.dates == Dates::usual() {
                    self.dates.style = DateStyle::Short;
                }
                Layout::Custom("%C(auto)%h (%s, %ad)".into())
            }
        };
        self.is_terminated = matches!(self.layout, Layout::Oneline | Layout::Custom(_));
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        matches!(&self.layout, Layout::Custom(text) if text.is_empty())
    }

    pub fn id(&self, id: ObjectId) -> String {
        match self.shortens {
            true => self.short(id),
            false => id.to_string(),
        }
    }

    fn short(&self, id: ObjectId) -> String {
        match self.id_len {
            Some(len) => id.to_string()[..len.clamp(4, 40)].to_owned(),
            None => self.git.short(id),
        }
    }

    fn paint(&self, color: &str, text: &str) -> String {
        match self.color {
            true => format!("{color}{text}{RESET}"),
            false => text.to_owned(),
        }
    }

    /// The names that lead to a commit, as in ` (HEAD -> main)`.
    fn names(&self, id: ObjectId, color: bool) -> String {
        let Some(decorations) = &self.decorations else {
            return String::new();
        };
        let names = decorations.of(id, self.full_names);
        if names.is_empty() {
            return String::new();
        }
        let paint = |color_of: &str, text: &str| match color {
            true => format!("{color_of}{text}{RESET}"),
            false => text.to_owned(),
        };
        let mut line = paint(YELLOW, " (");
        for (at, (kind, name)) in names.iter().enumerate() {
            if let Some(name) = name.strip_prefix("-> ") {
                line += &paint(YELLOW, " -> ");
                line += &paint(kind, name);
                continue;
            }
            if at > 0 {
                line += &paint(YELLOW, ", ");
            }
            if let Some(name) = name.strip_prefix("tag: ") {
                line += &paint(kind, "tag: ");
                line += &paint(kind, name);
                continue;
            }
            line += &paint(kind, name);
        }
        line + &paint(YELLOW, ")")
    }

    /// Writes a commit, without what comes between two of them.
    pub fn write(
        &self,
        reached: &Reached,
        mark: &str,
        from: Option<ObjectId>,
        entry: Option<&Entry>,
        out: &mut Vec<u8>,
    ) -> Result {
        let commit = self.git.read_commit(reached.id)?;
        if let Layout::Custom(format) = &self.layout {
            let text = self.fill(format, &commit, mark, entry)?;
            out.extend_from_slice(&text);
            if self.is_terminated && !format.is_empty() {
                out.push(b'\n');
            }
            return Ok(());
        }
        let mut text = String::new();
        let mark = if mark.is_empty() {
            String::new()
        } else {
            format!("{mark} ")
        };
        let mut id = format!("{mark}{}", self.id(commit.id));
        if self.shows_parents {
            for parent in &reached.parents {
                id += &format!(" {}", self.id(*parent));
            }
        }
        if let Some(from) = from {
            id += &format!(" (from {})", self.id(from));
        }
        let names = match self.shows_names {
            true => self.names(commit.id, self.color),
            false => String::new(),
        };
        let (title, body) = title_and_body(commit.message.as_bstr());
        if self.layout == Layout::Oneline {
            text += &self.paint(YELLOW, &id);
            text += &names;
            text.push(' ');
            if let Some(entry) = entry {
                text += &format!("{}: ", entry.name);
                out.extend_from_slice(text.as_bytes());
                out.extend_from_slice(&entry.message);
                out.push(b'\n');
                return Ok(());
            }
            out.extend_from_slice(text.as_bytes());
            out.extend_from_slice(&title);
            for notes in &self.notes {
                notes.show(self.git, commit.id, false, out)?;
            }
            out.push(b'\n');
            return Ok(());
        }
        if self.layout == Layout::Mail {
            text += &mail_head(&MailHead {
                id: commit.id.to_string(),
                above: "",
                from: &commit.author,
                date: &commit.author,
                title: &title.to_str_lossy(),
                prefix: "[PATCH]",
                has_signs: !commit.message.is_ascii(),
                below: "",
            });
            text.push('\n');
            let body: Vec<&[u8]> = body.lines().map(|line| line.trim_end()).collect();
            if !body.is_empty() {
                text += body.join(&b'\n').to_str_lossy().trim_end();
                text.push('\n');
            }
            out.extend_from_slice(text.as_bytes());
            let mut shown = Vec::new();
            for notes in &self.notes {
                notes.show(self.git, commit.id, false, &mut shown)?;
            }
            if !shown.is_empty() {
                out.extend_from_slice(b"---\n");
                out.extend_from_slice(&shown);
            }
            return Ok(());
        }
        text += &self.paint(YELLOW, &format!("commit {id}"));
        text += &names;
        text.push('\n');
        if let Some(entry) = entry {
            let person = entry.person.as_ref();
            let person = person.map(|person| format!("{} <{}>", person.name, person.email));
            let _ = writeln!(
                text,
                "Reflog: {} ({})",
                entry.name,
                person.unwrap_or_default()
            );
            let _ = writeln!(text, "Reflog message: {}", entry.message);
        }
        if commit.parents.len() > 1 && self.layout != Layout::Raw {
            let parents: Vec<String> = commit.parents.iter().map(|id| self.short(*id)).collect();
            let _ = writeln!(text, "Merge: {}", parents.join(" "));
        }
        let person = |person: &Person| {
            let person = self.known(person);
            format!("{} <{}>", person.name, person.email)
        };
        let date = |person: &Person| self.dates.show(person.time, person.zone);
        let (author, committer) = (&commit.author, &commit.committer);
        match self.layout {
            Layout::Raw => {
                let _ = writeln!(text, "{}", commit.head);
            }
            Layout::Short => {
                let _ = writeln!(text, "Author: {}", person(author));
            }
            Layout::Full => {
                let _ = writeln!(text, "Author: {}", person(author));
                let _ = writeln!(text, "Commit: {}", person(committer));
            }
            Layout::Fuller => {
                let _ = writeln!(text, "Author:     {}", person(author));
                let _ = writeln!(text, "AuthorDate: {}", date(author));
                let _ = writeln!(text, "Commit:     {}", person(committer));
                let _ = writeln!(text, "CommitDate: {}", date(committer));
            }
            _ => {
                let _ = writeln!(text, "Author: {}", person(author));
                let _ = writeln!(text, "Date:   {}", date(author));
            }
        }
        out.extend_from_slice(text.as_bytes());
        out.push(b'\n');
        if title.is_empty() {
            return Ok(());
        }
        let start = commit.message.len() - commit.message.trim_start().len();
        // The indentation of the first line stays.
        let start = commit.message[..start]
            .rfind_byte(b'\n')
            .map_or(0, |at| at + 1);
        let mut lines: Vec<&[u8]> = commit.message[start..].lines().collect();
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        if self.layout == Layout::Short {
            lines.truncate(
                lines
                    .iter()
                    .position(|line| line.trim().is_empty())
                    .unwrap_or(lines.len()),
            );
        }
        for line in lines {
            out.extend_from_slice(b"    ");
            let mut column = 0;
            for byte in line.trim_end().iter().copied() {
                // Tabs would not fit any more.
                if byte == b'\t' {
                    let room = 8 - column % 8;
                    out.extend_from_slice(" ".repeat(room).as_bytes());
                    column += room;
                } else {
                    out.push(byte);
                    // The other bytes of a character take no room.
                    column += usize::from(byte & 0xc0 != 0x80);
                }
            }
            out.push(b'\n');
        }
        for notes in &self.notes {
            notes.show(self.git, commit.id, false, out)?;
        }
        Ok(())
    }

    /// A person under the name that `.mailmap` gives them.
    pub fn known(&self, person: &Person) -> Person {
        let signature = gix::actor::SignatureRef {
            name: person.name.as_bstr(),
            email: person.email.as_bstr(),
            time: "0 +0000",
        };
        let found = self.people.resolve(signature);
        Person {
            name: found.name,
            email: found.email,
            ..person.clone()
        }
    }

    /// Fills in the places of a format, such as `%h`.
    fn fill(
        &self,
        format: &str,
        commit: &Commit,
        mark: &str,
        entry: Option<&Entry>,
    ) -> Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        let (title, body) = title_and_body(commit.message.as_bstr());
        let mut rest = format;
        let mut is_painted = false;
        let mut room: Option<Room> = None;
        while let Some(at) = rest.find('%') {
            out.extend_from_slice(rest[..at].as_bytes());
            rest = &rest[at + 1..];
            // `%+b` and `%-b` change what is before a text, depending on whether it is empty.
            let sign = rest.chars().next().filter(|sign| "+- ".contains(*sign));
            let after_sign = &rest[sign.map_or(0, char::len_utf8)..];
            if let Some((wanted, len)) = Room::read(after_sign, &out) {
                room = Some(wanted);
                rest = &after_sign[len..];
                continue;
            }
            let found = self.place(
                after_sign,
                commit,
                (&title, &body),
                mark,
                entry,
                &mut is_painted,
            )?;
            let Some((mut text, len)) = found else {
                out.push(b'%');
                continue;
            };
            rest = &after_sign[len..];
            if let Some(room) = room.take_if(|_| !after_sign.starts_with('C')) {
                text = room.fit(&text, &out);
            }
            match sign {
                Some('+') if !text.is_empty() => out.push(b'\n'),
                Some(' ') if !text.is_empty() => out.push(b' '),
                Some('-') if text.is_empty() => {
                    while out.last() == Some(&b'\n') {
                        out.pop();
                    }
                }
                _ => {}
            }
            out.extend_from_slice(&text);
        }
        out.extend_from_slice(rest.as_bytes());
        Ok(out)
    }

    /// The text for a place, and how long its name is.
    fn place(
        &self,
        name: &str,
        commit: &Commit,
        (title, body): (&BString, &BString),
        mark: &str,
        entry: Option<&Entry>,
        is_painted: &mut bool,
    ) -> Result<Option<(Vec<u8>, usize)>> {
        let mut letters = name.chars();
        let (first, second) = (letters.next().unwrap_or(' '), letters.next().unwrap_or(' '));
        let ids = |ids: &[ObjectId], shortens: bool| {
            let shown: Vec<String> = ids
                .iter()
                .map(|id| {
                    if shortens {
                        self.short(*id)
                    } else {
                        id.to_string()
                    }
                })
                .collect();
            shown.join(" ")
        };
        let auto = |color: &str, text: String| match *is_painted && self.color {
            true => format!("{color}{text}{RESET}"),
            false => text,
        };
        let one = |text: String| Ok(Some((text.into_bytes(), 1)));
        match first {
            '%' => return one("%".into()),
            'n' => return one("\n".into()),
            'x' => {
                let code = name
                    .get(1..3)
                    .and_then(|code| u8::from_str_radix(code, 16).ok());
                return Ok(code.map(|code| (vec![code], 3)));
            }
            'H' => return one(auto(YELLOW, commit.id.to_string())),
            'h' => return one(auto(YELLOW, self.short(commit.id))),
            'T' => return one(commit.tree.to_string()),
            't' => return one(self.short(commit.tree)),
            'P' => return one(ids(&commit.parents, false)),
            'p' => return one(ids(&commit.parents, true)),
            's' => return Ok(Some((title.to_vec(), 1))),
            'f' => {
                let line = commit.message.trim_start().lines().next();
                return one(file_name_of(&line.unwrap_or_default().to_str_lossy()));
            }
            'b' => return Ok(Some((body.to_vec(), 1))),
            'B' => return Ok(Some((commit.message.to_vec(), 1))),
            'N' => {
                let mut text = Vec::new();
                for notes in &self.notes {
                    notes.show(self.git, commit.id, true, &mut text)?;
                }
                return Ok(Some((text, 1)));
            }
            'S' => return one(String::new()),
            'm' => {
                return one(if mark.is_empty() {
                    ">".into()
                } else {
                    mark.into()
                });
            }
            'e' => return one(String::new()),
            'd' => return one(self.names(commit.id, *is_painted && self.color)),
            'D' => {
                let names = self.names(commit.id, false);
                return one(names.trim_start_matches(" (").trim_end_matches(')').into());
            }
            'g' => {
                let empty = Entry::default();
                let entry = entry.unwrap_or(&empty);
                let person = entry.person.as_ref();
                let text = match second {
                    'D' => entry.name.clone().into_bytes(),
                    'd' => {
                        let starts = ["refs/heads/", "refs/tags/", "refs/remotes/", "refs/"];
                        let mut names = starts.iter().map(|start| entry.name.strip_prefix(start));
                        let short = names.find_map(|name| name);
                        short.unwrap_or(&entry.name).as_bytes().to_vec()
                    }
                    's' => entry.message.to_vec(),
                    'n' | 'N' => person.map_or(Vec::new(), |person| person.name.to_vec()),
                    'e' | 'E' => person.map_or(Vec::new(), |person| person.email.to_vec()),
                    _ => return Ok(None),
                };
                return Ok(Some((text, 2)));
            }
            'G' => {
                let is_signed = commit.head.contains_str("\ngpgsig ");
                let text = match second {
                    '?' if is_signed => "E",
                    '?' => "N",
                    'S' | 'K' | 'F' | 'P' | 'G' => "",
                    'T' => "undefined",
                    _ => return Ok(None),
                };
                return Ok(Some((text.into(), 2)));
            }
            'C' => {
                if let Some(inner) = name[1..].strip_prefix('(') {
                    let Some(end) = inner.find(')') else {
                        return Ok(None);
                    };
                    let (wanted, len) = (&inner[..end], end + 3);
                    if wanted == "auto" {
                        *is_painted = true;
                        return Ok(Some((Vec::new(), len)));
                    }
                    let (wanted, always) = match wanted.split_once(',') {
                        Some(("auto", wanted)) => (wanted, false),
                        Some(("always", wanted)) => (wanted, true),
                        _ => (wanted, false),
                    };
                    let Some(color) = color_code(wanted) else {
                        eprintln!("error: invalid color value: {wanted}");
                        return fatal("unable to parse --pretty format");
                    };
                    let color = if self.color || always {
                        color
                    } else {
                        String::new()
                    };
                    return Ok(Some((color.into_bytes(), len)));
                }
                for (word, color) in [
                    ("red", RED),
                    ("green", GREEN),
                    ("blue", BLUE),
                    ("reset", RESET),
                ] {
                    if name[1..].starts_with(word) {
                        let color = if self.color { color } else { "" };
                        return Ok(Some((color.into(), 1 + word.len())));
                    }
                }
                return Ok(None);
            }
            '(' => {
                let Some(end) = name.find(')') else {
                    return Ok(None);
                };
                let inner = &name[1..end];
                let text = match inner.split(':').next().unwrap_or_default() {
                    "decorate" => self.names(commit.id, false),
                    "trailers" => {
                        crate::trailers::show(&commit.message.as_bstr().to_str_lossy(), inner)
                    }
                    _ => return Ok(None),
                };
                return Ok(Some((text.into_bytes(), end + 1)));
            }
            _ => {}
        }
        let person = match first {
            'a' => &commit.author,
            'c' => &commit.committer,
            _ => return Ok(None),
        };
        let date = |style| {
            let dates = Dates {
                style,
                is_local: false,
            };
            dates.show(person.time, person.zone)
        };
        let local = |email: &BString| email.split_str("@").next().unwrap_or_default().to_vec();
        let text = match second {
            'n' => person.name.to_vec(),
            'N' => self.known(person).name.to_vec(),
            'e' => person.email.to_vec(),
            'E' => self.known(person).email.to_vec(),
            'l' => local(&person.email),
            'L' => local(&self.known(person).email),
            'd' => self.dates.show(person.time, person.zone).into_bytes(),
            'D' => date(DateStyle::Mail).into_bytes(),
            'r' => date(DateStyle::Relative).into_bytes(),
            't' => person.time.to_string().into_bytes(),
            'i' => date(DateStyle::Iso).into_bytes(),
            'I' => date(DateStyle::StrictIso).into_bytes(),
            's' => date(DateStyle::Short).into_bytes(),
            'h' => date(DateStyle::Usual).into_bytes(),
            _ => return Ok(None),
        };
        Ok(Some((text, 2)))
    }
}

/// What the first lines of a mail with a patch say.
pub struct MailHead<'a> {
    pub id: String,
    /// Lines that come before all others.
    pub above: &'a str,
    pub from: &'a Person,
    /// The person whose time it is.
    pub date: &'a Person,
    pub title: &'a str,
    pub prefix: &'a str,
    /// Whether the text has other signs than those of ASCII.
    pub has_signs: bool,
    /// Lines that come after the title.
    pub below: &'a str,
}

/// The lines before the text of a mail with a patch.
pub fn mail_head(mail: &MailHead) -> String {
    let date = Dates {
        style: DateStyle::Mail,
        is_local: false,
    };
    let name = mail.from.name.to_str_lossy();
    // What looks like encoded text is encoded, so that it is not read as such.
    let is_plain = |text: &str| text.is_ascii() && !text.contains("=?") && !text.contains('\n');
    let name = match is_plain(&name) {
        true if name.contains(|sign| "()<>[]:;@\\,.\"".contains(sign)) => {
            format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
        }
        true => name.into_owned(),
        false => encoded(&name, 6, true),
    };
    let (title, prefix) = (mail.title, mail.prefix);
    let start = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix} ")
    };
    let title = match is_plain(title) {
        true => folded(&format!("Subject: {start}{title}"), 78),
        false => format!("Subject: {start}{}", encoded(title, 9 + start.len(), false)),
    };
    let last_line = name.rsplit('\n').next().unwrap_or_default().len();
    let is_long = 6 + last_line + 3 + mail.from.email.len() > 78;
    let mut head = format!(
        "From {} Mon Sep 17 00:00:00 2001\n{}From: {name}{} <{}>\nDate: {}\n{title}\n",
        mail.id,
        mail.above,
        if is_long { "\n" } else { "" },
        mail.from.email,
        date.show(mail.date.time, mail.date.zone)
    );
    if mail.has_signs {
        head += "MIME-Version: 1.0\nContent-Type: text/plain; charset=UTF-8\n\
                 Content-Transfer-Encoding: 8bit\n";
    }
    head + mail.below
}

/// A title as a part of the name of a file.
pub fn file_name_of(title: &str) -> String {
    let mut text = String::new();
    for letter in title.chars() {
        match letter {
            '.' if text.ends_with('.') => {}
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' => text.push(letter),
            _ if text.ends_with('-') || text.is_empty() => {}
            _ => text.push('-'),
        }
    }
    text.truncate(text.trim_end_matches(['-', '.']).len());
    text
}

/// Breaks a line where it has spaces. The next ones begin with a space.
fn folded(text: &str, width: usize) -> String {
    let mut lines = String::new();
    let mut column = 0;
    for (at, word) in text.split(' ').enumerate() {
        if at > 0 {
            if column + 1 + word.len() > width && column > 1 {
                lines.push('\n');
                column = 0;
            }
            lines.push(' ');
            column += 1;
        }
        lines += word;
        column += word.len();
    }
    lines
}

/// Writes text with other letters for a line of a mail, as RFC 2047 says.
fn encoded(text: &str, start: usize, is_name: bool) -> String {
    const LONGEST: usize = 76;
    let mut line = String::from("=?UTF-8?q?");
    let mut column = start + line.len();
    for letter in text.chars() {
        let mut bytes = [0; 4];
        let bytes = letter.encode_utf8(&mut bytes).as_bytes();
        let is_plain = match is_name {
            true => letter.is_ascii_alphanumeric() || "!*+-/".contains(letter),
            false => letter.is_ascii_graphic() && !"=?_".contains(letter),
        };
        let shown: String = match is_plain {
            true => letter.into(),
            false => bytes.iter().map(|byte| format!("={byte:02X}")).collect(),
        };
        if column + shown.len() + 2 > LONGEST {
            line += "?=\n =?UTF-8?q?";
            column = 11;
        }
        column += shown.len();
        line += &shown;
    }
    line + "?="
}

/// The code of a color such as `bold red` or `#ff0000`.
pub fn color_code(text: &str) -> Option<String> {
    const NAMES: [&str; 8] = [
        "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    ];
    if text.trim() == "reset" {
        return Some(RESET.into());
    }
    let mut codes: Vec<String> = Vec::new();
    let mut start = 30;
    for word in text.split_whitespace() {
        let (is_off, plain) = match word.strip_prefix("no") {
            Some(rest) if rest != "rmal" => (true, rest.trim_start_matches('-')),
            _ => (false, word),
        };
        let style = match plain {
            "bold" => Some(1),
            "dim" => Some(2),
            "italic" => Some(3),
            "ul" => Some(4),
            "blink" => Some(5),
            "reverse" => Some(7),
            "strike" => Some(9),
            _ => None,
        };
        if let Some(style) = style {
            let off = if style == 1 { 22 } else { 20 + style };
            codes.push((if is_off { off } else { style }).to_string());
            continue;
        }
        let (is_bright, name) = match word.strip_prefix("bright") {
            Some(name) => (true, name),
            None => (false, word),
        };
        if word == "normal" || word == "-1" {
            // This stays as it is.
        } else if word == "default" {
            codes.push((start + 9).to_string());
        } else if let Some(at) = NAMES.iter().position(|known| *known == name) {
            codes.push((start + at + if is_bright { 60 } else { 0 }).to_string());
        } else if let Ok(number) = word.parse::<u8>() {
            codes.push(match number {
                0..8 => (start + usize::from(number)).to_string(),
                _ => format!("{};5;{number}", start + 8),
            });
        } else if let Some(hex) = word.strip_prefix('#')
            && hex.len() == 6
            && let Ok(number) = u32::from_str_radix(hex, 16)
        {
            let [_, red, green, blue] = number.to_be_bytes();
            codes.push(format!("{};2;{red};{green};{blue}", start + 8));
        } else {
            return None;
        }
        start = 40;
    }
    Some(match codes.is_empty() {
        true => String::new(),
        false => format!("\x1b[{}m", codes.join(";")),
    })
}

/// How much room the next text gets, as in `%<(20,trunc)`.
struct Room {
    width: usize,
    /// Where the text goes: to the left, to the right, or into the middle.
    side: char,
    cut: String,
    /// The room is counted from the start of the line.
    is_column: bool,
    may_take_more: bool,
}

impl Room {
    fn read(text: &str, _: &[u8]) -> Option<(Self, usize)> {
        let (side, more, len) = if text.starts_with("><") {
            ('^', false, 2)
        } else if text.starts_with(">>") {
            ('>', true, 2)
        } else if text.starts_with('>') {
            ('>', false, 1)
        } else if text.starts_with('<') {
            ('<', false, 1)
        } else {
            return None;
        };
        let rest = &text[len..];
        let (is_column, rest) = match rest.strip_prefix('|') {
            Some(rest) => (true, rest),
            None => (false, rest),
        };
        let inner = rest.strip_prefix('(')?;
        let end = inner.find(')')?;
        let (width, cut) = inner[..end].split_once(',').unwrap_or((&inner[..end], ""));
        let room = Self {
            width: width.trim().parse().ok()?,
            side,
            cut: cut.trim().into(),
            is_column,
            may_take_more: more,
        };
        Some((room, len + usize::from(is_column) + end + 2))
    }

    fn fit(&self, text: &[u8], before: &[u8]) -> Vec<u8> {
        let mut text = String::from_utf8_lossy(text).into_owned();
        let mut width = self.width;
        if self.is_column {
            let line = before.rsplit_str("\n").next().unwrap_or_default();
            width = width.saturating_sub(width_of(&String::from_utf8_lossy(line)));
        }
        let has = width_of(&text);
        if has > width && !self.may_take_more && !self.cut.is_empty() && width >= 2 {
            let letters: Vec<char> = text.chars().collect();
            let keep = width - 2;
            text = match self.cut.as_str() {
                "ltrunc" => {
                    let end: String = letters[letters.len() - keep..].iter().collect();
                    format!("..{end}")
                }
                "mtrunc" => {
                    let start: String = letters[..keep / 2].iter().collect();
                    let end: String = letters[letters.len() - (keep - keep / 2)..]
                        .iter()
                        .collect();
                    format!("{start}..{end}")
                }
                _ => format!("{}..", letters[..keep].iter().collect::<String>()),
            };
        }
        let spare = width.saturating_sub(width_of(&text));
        match self.side {
            '<' => format!("{text}{}", " ".repeat(spare)),
            '>' => format!("{}{text}", " ".repeat(spare)),
            _ => {
                let left = spare / 2;
                format!("{}{text}{}", " ".repeat(left), " ".repeat(spare - left))
            }
        }
        .into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_shown() {
        let show = |name: &str| Dates::read(name).unwrap().show(1_767_323_045, 200);
        assert_eq!(show("default"), "Fri Jan 2 05:04:05 2026 +0200");
        assert_eq!(show("iso"), "2026-01-02 05:04:05 +0200");
        assert_eq!(show("iso-strict"), "2026-01-02T05:04:05+02:00");
        assert_eq!(show("rfc"), "Fri, 2 Jan 2026 05:04:05 +0200");
        assert_eq!(show("short"), "2026-01-02");
        assert_eq!(show("raw"), "1767323045 +0200");
        assert_eq!(relative(1000, 990), "10 seconds ago");
        assert_eq!(relative(86400 * 500, 0), "1 year, 4 months ago");
    }

    #[test]
    fn colors() {
        assert_eq!(color_code("bold red").as_deref(), Some("\x1b[1;31m"));
        assert_eq!(color_code("yellow blue").as_deref(), Some("\x1b[33;44m"));
        assert_eq!(color_code("208").as_deref(), Some("\x1b[38;5;208m"));
        assert_eq!(color_code("nosuch"), None);
    }

    #[test]
    fn rooms() {
        let fit = |text: &str| {
            let (room, _) = Room::read(text, b"").unwrap();
            String::from_utf8(room.fit(b"abcdef", b"")).unwrap()
        };
        assert_eq!(fit("<(8)"), "abcdef  ");
        assert_eq!(fit(">(8)"), "  abcdef");
        assert_eq!(fit("<(4,trunc)"), "ab..");
        assert_eq!(fit("><(9)"), " abcdef  ");
    }
}
