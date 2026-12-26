//! Which files take part: the rules of `--exclude`, `--include`, and `--filter`.

use std::{collections::HashMap, fs, os::unix::ffi::OsStrExt, path::Path, rc::Rc};

/// Which side a rule is for. The sender hides files, and the receiver protects them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Sender,
    Receiver,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Kind {
    Pattern,
    /// The name of a file with rules, in each directory. Whether those below have them, too, and
    /// whether it has only names to exclude.
    Merge {
        inherits: bool,
        only_excludes: bool,
        by_words: bool,
        excludes_itself: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rule {
    kind: Kind,
    includes: bool,
    pattern: Vec<u8>,
    is_negated: bool,
    only_dirs: bool,
    is_anchored: bool,
    for_sender: bool,
    for_receiver: bool,
    /// Not a reason to keep a directory that goes away.
    is_perishable: bool,
}

const CVS: &str = "RCS SCCS CVS CVS.adm RCSLOG cvslog.* tags TAGS .make.state .nse_depinfo *~ #* .#* ,* \
_$* *$ *.old *.bak *.BAK *.orig *.rej .del-* *.a *.olb *.o *.obj *.so *.exe *.Z *.elc *.ln core \
.svn/ .git/ .hg/ .bzr/";

/// Whether a name fits a pattern: `*` stays in one directory, `**` does not.
pub fn fits(pattern: &[u8], text: &[u8]) -> bool {
    let (mut pattern, mut text) = (pattern, text);
    loop {
        match pattern {
            [] => return text.is_empty(),
            [b'*', rest @ ..] => {
                let crosses = rest.first() == Some(&b'*');
                let mut rest = rest;
                while let [b'*', others @ ..] = rest {
                    rest = others;
                }
                // The end is the usual place, and has a quick answer.
                if rest.is_empty() {
                    return crosses || !text.contains(&b'/');
                }
                for at in 0..=text.len() {
                    if fits(rest, &text[at..]) {
                        return true;
                    }
                    if !crosses && text.get(at) == Some(&b'/') {
                        return false;
                    }
                }
                return false;
            }
            [b'?', rest @ ..] => match text {
                [first, others @ ..] if *first != b'/' => (pattern, text) = (rest, others),
                _ => return false,
            },
            [b'[', rest @ ..] => {
                let [first, others @ ..] = text else {
                    return false;
                };
                match class(rest, *first) {
                    Some((true, len)) if *first != b'/' => (pattern, text) = (&rest[len..], others),
                    _ => return false,
                }
            }
            [first, rest @ ..] => {
                let (letter, rest) = match rest {
                    [escaped, rest @ ..] if *first == b'\\' => (escaped, rest),
                    _ => (first, rest),
                };
                match text {
                    [own, others @ ..] if own == letter => (pattern, text) = (rest, others),
                    _ => return false,
                }
            }
        }
    }
}

/// Whether a byte is in the class that begins here, and how long that one is.
fn class(pattern: &[u8], byte: u8) -> Option<(bool, usize)> {
    let is_negated = matches!(pattern.first(), Some(b'!' | b'^'));
    let start = usize::from(is_negated);
    let (mut at, mut is_in) = (start, false);
    loop {
        let first = *pattern.get(at)?;
        if first == b']' && at > start {
            return Some((is_in != is_negated, at + 1));
        }
        if let Some(name) = pattern[at..].strip_prefix(b"[:")
            && let Some(end) = name.windows(2).position(|pair| pair == b":]")
        {
            is_in |= match &name[..end] {
                b"alnum" => byte.is_ascii_alphanumeric(),
                b"alpha" => byte.is_ascii_alphabetic(),
                b"digit" => byte.is_ascii_digit(),
                b"lower" => byte.is_ascii_lowercase(),
                b"upper" => byte.is_ascii_uppercase(),
                b"punct" => byte.is_ascii_punctuation(),
                b"space" => byte.is_ascii_whitespace(),
                b"xdigit" => byte.is_ascii_hexdigit(),
                _ => return None,
            };
            at += end + 4;
            continue;
        }
        let letter = |at: usize| match pattern.get(at)? {
            b'\\' => Some((*pattern.get(at + 1)?, at + 2)),
            other => Some((*other, at + 1)),
        };
        let (low, next) = letter(at)?;
        at = next;
        let mut high = low;
        if pattern.get(at) == Some(&b'-') && pattern.get(at + 1).is_some_and(|next| *next != b']') {
            (high, at) = letter(at + 1)?;
        }
        is_in |= (low..=high).contains(&byte);
    }
}

impl Rule {
    fn pattern(text: &[u8], includes: bool) -> Self {
        let mut rule = Self {
            kind: Kind::Pattern,
            includes,
            pattern: text.to_vec(),
            is_negated: false,
            only_dirs: false,
            is_anchored: false,
            for_sender: true,
            for_receiver: true,
            is_perishable: false,
        };
        rule.prepare();
        rule
    }

    fn prepare(&mut self) {
        if self.pattern.len() > 1 && self.pattern.ends_with(b"/") {
            self.pattern.pop();
            self.only_dirs = true;
        }
        if self.pattern.first() == Some(&b'/') {
            self.pattern.remove(0);
            self.is_anchored = true;
        }
    }

    /// Whether the pattern is about this file, whose name begins at the place of the rules.
    fn is_about(&self, name: &[u8], is_dir: bool) -> bool {
        (!self.only_dirs || is_dir) && self.has(name, is_dir) != self.is_negated
    }

    fn has(&self, name: &[u8], is_dir: bool) -> bool {
        // `dir/***` is the directory and everything in it.
        if let Some(own) = self.pattern.strip_suffix(b"/***") {
            let whole = Self {
                pattern: own.to_vec(),
                ..self.clone()
            };
            let inside = [own, b"/**"].concat();
            let inside = Self {
                pattern: inside,
                ..self.clone()
            };
            return is_dir && whole.has(name, true) || inside.has(name, is_dir);
        }
        let is_wild = self.pattern.iter().any(|byte| b"*?[".contains(byte));
        let same = |text: &[u8]| match is_wild {
            true => fits(&self.pattern, text),
            false => self.pattern == text,
        };
        if self.is_anchored {
            return same(name);
        }
        let base = name.rsplit(|byte| *byte == b'/').next().unwrap_or(name);
        let crosses = self.pattern.windows(2).any(|pair| pair == b"**");
        if !self.pattern.contains(&b'/') && !crosses {
            return same(base);
        }
        let starts = name.iter().enumerate().filter(|(_, byte)| **byte == b'/');
        same(name) || starts.into_iter().any(|(at, _)| same(&name[at + 1..]))
    }

    pub fn is_for(&self, side: Side) -> bool {
        match side {
            Side::Sender => self.for_sender,
            Side::Receiver => self.for_receiver,
        }
    }

    /// The rule as the other side reads it.
    pub fn sent(&self) -> Vec<u8> {
        let mut text = Vec::new();
        match &self.kind {
            Kind::Merge {
                inherits,
                only_excludes,
                by_words,
                excludes_itself,
            } => {
                text.push(b':');
                let marks = [
                    (*only_excludes, b'-'),
                    (!inherits, b'n'),
                    (*by_words, b'w'),
                    (*excludes_itself, b'e'),
                ];
                text.extend(
                    marks
                        .iter()
                        .filter(|(is_on, _)| *is_on)
                        .map(|(_, mark)| mark),
                );
                if *only_excludes && self.includes {
                    text[1] = b'+';
                }
            }
            Kind::Pattern => text.push(if self.includes { b'+' } else { b'-' }),
        }
        if self.is_negated {
            text.push(b'!');
        }
        if self.for_sender != self.for_receiver {
            text.push(if self.for_sender { b's' } else { b'r' });
        }
        if self.is_perishable {
            text.push(b'p');
        }
        text.push(b' ');
        if self.is_anchored {
            text.push(b'/');
        }
        text.extend(&self.pattern);
        if self.only_dirs {
            text.push(b'/');
        }
        text
    }
}

fn lines(data: &[u8], by_zeros: bool) -> Vec<Vec<u8>> {
    let end = if by_zeros { 0 } else { b'\n' };
    let lines = data.split(|byte| *byte == end);
    let lines = lines.map(|line| {
        line.strip_suffix(b"\r")
            .filter(|_| !by_zeros)
            .unwrap_or(line)
    });
    // In lists that people write, these are remarks.
    let is_rule = |line: &&[u8]| !line.is_empty() && (by_zeros || !b"#;".contains(&line[0]));
    lines.filter(is_rule).map(<[u8]>::to_vec).collect()
}

/// A list of names, such as that of `--exclude-from`.
pub fn read_list(path: &[u8], by_zeros: bool) -> Result<Vec<Vec<u8>>, String> {
    let data = match path {
        b"-" => {
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut data).map(|_| data)
        }
        path => fs::read(Path::new(std::ffi::OsStr::from_bytes(path))),
    };
    let data = data.map_err(|err| {
        let path = String::from_utf8_lossy(path);
        format!(
            "failed to open list file {path}: {}",
            crate::report::described(&err)
        )
    })?;
    Ok(lines(&data, by_zeros))
}

/// The rules, in the order in which they count.
#[derive(Clone, Debug, Default)]
pub struct Rules {
    pub list: Vec<Rule>,
}

impl Rules {
    /// `--exclude` and `--include`. The text can begin with `+ `, `- `, or be `!`.
    pub fn add(&mut self, text: &[u8], includes: bool) {
        let (text, includes) = match text {
            b"!" => {
                self.list.clear();
                return;
            }
            [b'+', b' ', rest @ ..] => (rest, true),
            [b'-', b' ', rest @ ..] => (rest, false),
            _ => (text, includes),
        };
        if !text.is_empty() {
            self.list.push(Rule::pattern(text, includes));
        }
    }

    pub fn add_cvs(&mut self) {
        for word in CVS.split_whitespace() {
            self.add(word.as_bytes(), false);
        }
        let own = std::env::var_os("HOME").map(|home| Path::new(&home).join(".cvsignore"));
        let own = own.and_then(|path| fs::read(path).ok()).unwrap_or_default();
        let more = std::env::var("CVSIGNORE").unwrap_or_default();
        for word in own
            .split(u8::is_ascii_whitespace)
            .chain(more.as_bytes().split(u8::is_ascii_whitespace))
        {
            self.add(word, false);
        }
    }

    /// `--filter`, and lines that another side sends.
    pub fn add_filter(&mut self, text: &[u8]) -> Result<(), String> {
        let bad = || format!("Unknown filter rule: `{}'", String::from_utf8_lossy(text));
        if text == b"!" || text == b"clear" {
            self.list.clear();
            return Ok(());
        }
        let end = text
            .iter()
            .position(|byte| b" _".contains(byte))
            .ok_or_else(bad)?;
        let (head, value) = (&text[..end], &text[end + 1..]);
        // Long names can have marks after a comma, short ones directly.
        const NAMES: [(&[u8], u8); 9] = [
            (b"exclude", b'-'),
            (b"include", b'+'),
            (b"merge", b'.'),
            (b"dir-merge", b':'),
            (b"hide", b'H'),
            (b"show", b'S'),
            (b"protect", b'P'),
            (b"risk", b'R'),
            (b"clear", b'!'),
        ];
        let (word, marks) = match head.iter().position(|byte| *byte == b',') {
            Some(at) => (&head[..at], &head[at + 1..]),
            None => (head, &b""[..]),
        };
        let (kind, marks) = match NAMES.iter().find(|(name, _)| *name == word) {
            Some((_, kind)) => (*kind, marks),
            None => (*head.first().ok_or_else(bad)?, {
                let marks = &head[1..];
                marks.strip_prefix(b",").unwrap_or(marks)
            }),
        };
        let mut rule = Rule::pattern(value, b"+SR".contains(&kind));
        match kind {
            b'+' | b'-' => {}
            b'H' | b'S' => rule.for_receiver = false,
            b'P' | b'R' => rule.for_sender = false,
            b'.' | b':' => {}
            _ => return Err(bad()),
        }
        let (mut inherits, mut only_excludes, mut by_words, mut excludes_itself) =
            (true, false, false, false);
        for mark in marks {
            match mark {
                b'!' => rule.is_negated = true,
                b'/' => rule.is_anchored = true,
                b's' => rule.for_receiver = false,
                b'r' => rule.for_sender = false,
                b'p' => rule.is_perishable = true,
                b'-' if b".:".contains(&kind) => only_excludes = true,
                b'+' if b".:".contains(&kind) => (only_excludes, rule.includes) = (true, true),
                b'C' if kind == b':' => (only_excludes, by_words) = (true, true),
                b'C' => {
                    self.add_cvs();
                    return Ok(());
                }
                b'n' => inherits = false,
                b'w' => by_words = true,
                b'e' => excludes_itself = true,
                b'x' => {}
                _ => return Err(bad()),
            }
        }
        match kind {
            b'.' => {
                for line in read_list(value, false)? {
                    match only_excludes {
                        true => self.add(&line, rule.includes),
                        false => self.add_filter(&line)?,
                    }
                }
                return Ok(());
            }
            b':' => {
                rule.kind = Kind::Merge {
                    inherits,
                    only_excludes,
                    by_words,
                    excludes_itself,
                };
            }
            _ if value.is_empty() => return Err(bad()),
            _ => {}
        }
        self.list.push(rule);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Rules that the other side only needs for one purpose, with `--delete-excluded`.
    pub fn for_sender_only(&mut self) {
        self.list.iter_mut().for_each(|rule| {
            if rule.for_sender && rule.for_receiver {
                rule.for_receiver = false;
            }
        });
    }
}

/// The files with rules in one directory and those above, for each rule that names one.
#[derive(Default)]
struct Local {
    /// Where they are, and what is in them, from the innermost one.
    found: Vec<(Vec<u8>, Rc<Rules>)>,
}

/// Applies rules to a tree of files.
pub struct Filter {
    rules: Rc<Rules>,
    side: Side,
    /// In a directory that goes away, some rules do not count.
    pub skips_perishable: bool,
    /// For each directory, and each rule that names a file.
    locals: HashMap<Vec<u8>, Rc<Vec<Local>>>,
}

impl Filter {
    pub fn new(rules: Rc<Rules>, side: Side) -> Self {
        Self {
            rules,
            side,
            skips_perishable: false,
            locals: HashMap::new(),
        }
    }

    /// Reads the files with rules in a directory. `path` says where the tree is.
    fn local(&mut self, path: &dyn Fn(&[u8]) -> Vec<u8>, dir: &[u8]) -> Rc<Vec<Local>> {
        if let Some(known) = self.locals.get(dir) {
            return known.clone();
        }
        let above = (!dir.is_empty()).then(|| {
            let end = dir.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
            self.local(path, &dir[..end])
        });
        let mut all = Vec::new();
        let rules = self.rules.clone();
        let merges = rules
            .list
            .iter()
            .filter(|rule| matches!(rule.kind, Kind::Merge { .. }));
        for (index, rule) in merges.enumerate() {
            let Kind::Merge {
                inherits,
                only_excludes,
                by_words,
                ..
            } = rule.kind
            else {
                continue;
            };
            let mut found = Local::default();
            let file = if dir.is_empty() {
                rule.pattern.clone()
            } else {
                [dir, b"/", &rule.pattern].concat()
            };
            let file = path(&file);
            let data = fs::read(Path::new(std::ffi::OsStr::from_bytes(&file)));
            let mut own = Rules::default();
            let mut is_new = false;
            for line in data.map(|data| lines(&data, false)).unwrap_or_default() {
                let words: Vec<Vec<u8>> = match by_words {
                    true => line
                        .split(u8::is_ascii_whitespace)
                        .filter(|word| !word.is_empty())
                        .map(<[u8]>::to_vec)
                        .collect(),
                    false => vec![line],
                };
                for word in words {
                    is_new |= word == b"!";
                    if only_excludes {
                        own.add(&word, rule.includes);
                    } else if let Err(why) = own.add_filter(&word) {
                        crate::report::warning(&format!("{why} in {}", crate::report::name(&file)));
                    }
                }
            }
            if !own.is_empty() {
                found.found.push((dir.to_vec(), Rc::new(own)));
            }
            if inherits
                && !is_new
                && let Some(above) = &above
            {
                found.found.extend(above[index].found.iter().cloned());
            }
            all.push(found);
        }
        let all = Rc::new(all);
        self.locals.insert(dir.to_vec(), all.clone());
        all
    }

    /// Whether a file does not take part. `None` means that no rule is about it. The names are
    /// relative to the tree, and `path` says where that is.
    fn find(&mut self, path: &dyn Fn(&[u8]) -> Vec<u8>, name: &[u8], is_dir: bool) -> Option<bool> {
        let rules = self.rules.clone();
        let has_merges = rules
            .list
            .iter()
            .any(|rule| matches!(rule.kind, Kind::Merge { .. }));
        let locals = has_merges.then(|| {
            let end = name.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
            self.local(path, &name[..end])
        });
        let is_mine =
            |rule: &Rule| rule.is_for(self.side) && !(self.skips_perishable && rule.is_perishable);
        let mut index = 0;
        for rule in &rules.list {
            let Kind::Merge {
                excludes_itself, ..
            } = rule.kind
            else {
                if is_mine(rule) && rule.is_about(name, is_dir) {
                    return Some(!rule.includes);
                }
                continue;
            };
            let base = name.rsplit(|byte| *byte == b'/').next().unwrap_or(name);
            if excludes_itself && base == rule.pattern {
                return Some(true);
            }
            let local = locals.as_ref().map(|locals| &locals[index]);
            index += 1;
            for (dir, own) in local.into_iter().flat_map(|local| &local.found) {
                let inside = if dir.is_empty() {
                    name
                } else {
                    &name[dir.len() + 1..]
                };
                let hit = own
                    .list
                    .iter()
                    .find(|own| is_mine(own) && is_mine(rule) && own.is_about(inside, is_dir));
                if let Some(hit) = hit {
                    return Some(!hit.includes);
                }
            }
        }
        None
    }

    pub fn excludes(&mut self, path: &dyn Fn(&[u8]) -> Vec<u8>, name: &[u8], is_dir: bool) -> bool {
        !self.rules.is_empty() && self.find(path, name, is_dir).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for (pattern, text, wanted) in [
            ("*.o", "a.o", true),
            ("*.o", "a/b.o", false),
            ("**.o", "a/b.o", true),
            ("a/**/c", "a/b/d/c", true),
            ("a?c", "abc", true),
            ("a?c", "a/c", false),
            ("[a-c]x", "bx", true),
            ("[!a-c]x", "bx", false),
            ("[]x]", "]", true),
            ("[[:digit:]_]", "7", true),
            ("[ab", "a", false),
            ("\\*", "*", true),
            ("\\*", "a", false),
            ("", "", true),
            ("*", "", true),
        ] {
            assert_eq!(
                fits(pattern.as_bytes(), text.as_bytes()),
                wanted,
                "{pattern} {text}"
            );
        }
    }

    fn excluded(rules: &[&str], name: &str, side: Side) -> bool {
        let mut all = Rules::default();
        rules
            .iter()
            .for_each(|rule| all.add_filter(rule.as_bytes()).unwrap());
        let is_dir = name.ends_with('/');
        let name = name.trim_end_matches('/').as_bytes();
        Filter::new(Rc::new(all), side).excludes(&|name| name.to_vec(), name, is_dir)
    }

    #[test]
    fn rules() {
        for (rules, name, wanted) in [
            (&["- *.o"][..], "a/b/c.o", true),
            (&["- /b"], "a/b", false),
            (&["- /a/b"], "a/b", true),
            (&["- a/b"], "x/a/b", true),
            (&["- a/b"], "xa/b", false),
            (&["- dir/"], "dir", false),
            (&["- dir/"], "x/dir/", true),
            (&["+ keep.o", "- *.o"], "keep.o", false),
            (&["+ */", "+ *.c", "- *"], "a/x.h", true),
            (&["+ */", "+ *.c", "- *"], "a/", false),
            (&["- foo/***"], "foo/", true),
            (&["- foo/***"], "a/foo/b/c", true),
            (&["- foo/***"], "foo", false),
            (&["-! *.c"], "a.h", true),
            (&["-! *.c"], "a.c", false),
            (&["exclude x", "include,s y"], "x", true),
            (&["P a"], "a", false),
            (&["H a"], "a", true),
            (&["- a", "!", "- b"], "a", false),
            (&["-_a b"], "a b", true),
            (&["- a**b"], "x/a/y/b", true),
        ] {
            assert_eq!(
                excluded(rules, name, Side::Sender),
                wanted,
                "{rules:?} {name}"
            );
        }
        assert!(excluded(&["P a"], "a", Side::Receiver));
        assert!(!excluded(&["H a"], "a", Side::Receiver));
        assert!(Rules::default().add_filter(b"what is this").is_err());
        for text in [
            "- /a/b/",
            "+ *.c",
            "-s x",
            "-!p y",
            ":- .gitignore",
            ":n .rules",
            "+r z",
        ] {
            let mut all = Rules::default();
            all.add_filter(text.as_bytes()).unwrap();
            assert_eq!(String::from_utf8_lossy(&all.list[0].sent()), text);
        }
    }
}
