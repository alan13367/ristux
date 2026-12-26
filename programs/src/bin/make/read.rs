//! Reads makefiles: conditions, assignments, and rules.

use std::{fs, rc::Rc};

use crate::{
    Error, Make, Origin, Place, fail, files, reason,
    variables::{Assignment, Operator, Scope, assignment, is_pattern, stem, with_stem},
    words,
};

/// The commands of a rule, and where they are.
#[derive(Debug, Default)]
pub struct Recipe {
    /// With the number of each line.
    pub lines: Vec<(usize, String)>,
    pub file: String,
}

/// What stands for one target in one or more rules.
#[derive(Clone, Debug, Default)]
pub struct Rule {
    pub needs: Vec<String>,
    /// They have to be there, but their time does not count.
    pub order_only: Vec<String>,
    /// Needs that are only expanded when the target is made.
    pub later: Vec<String>,
    pub recipe: Option<Rc<Recipe>>,
    /// Of a static pattern.
    pub stem: Option<String>,
    /// `&:`: one run of the recipe makes all of them.
    pub group: Option<Rc<Vec<String>>>,
}

/// All about one target.
#[derive(Clone, Debug, Default)]
pub struct Target {
    /// Several with `::`, and otherwise one.
    pub rules: Vec<Rule>,
    pub is_double: bool,
    pub variables: Vec<Assignment>,
}

/// A rule for all files with such a name.
#[derive(Clone, Debug)]
pub struct Pattern {
    pub targets: Vec<String>,
    pub needs: Vec<String>,
    pub order_only: Vec<String>,
    pub is_late: bool,
    pub recipe: Option<Rc<Recipe>>,
    /// `::`: only for files that are there.
    pub is_terminal: bool,
    pub is_builtin: bool,
}

/// The targets of the last rule, which get the lines that begin with a tab.
#[derive(Default)]
struct Open {
    targets: Vec<Destination>,
    recipe: Recipe,
    has_recipe: bool,
    place: Place,
}

enum Destination {
    /// A target, and the number of its rule.
    Target(String, usize),
    Pattern(usize),
}

/// One `ifeq`: whether its lines count, and whether a part of it did already.
struct Condition {
    is_on: bool,
    was_on: bool,
    has_else: bool,
}

const DIRECTIVES: [&str; 6] = ["ifeq", "ifneq", "ifdef", "ifndef", "else", "endif"];

/// Cuts off a comment, and takes the protection from `\#`.
fn without_comment(line: &str) -> String {
    let mut result = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut start = 0;
    for (at, byte) in bytes.iter().enumerate() {
        if *byte != b'#' {
            continue;
        }
        let marks = bytes[start..at].iter().rev();
        let marks = marks.take_while(|it| **it == b'\\').count();
        result.push_str(&line[start..at - marks]);
        result.push_str(&"\\".repeat(marks / 2));
        if marks % 2 == 0 {
            return result;
        }
        result.push('#');
        start = at + 1;
    }
    result.push_str(&line[start..]);
    result
}

/// Joins lines that end with a backslash, with one space for each end.
fn joined(line: &str) -> String {
    if !line.contains('\n') {
        return line.into();
    }
    let mut result = String::new();
    for (index, part) in line.split('\n').enumerate() {
        if index == 0 {
            result.push_str(part);
            continue;
        }
        let marks = result.bytes().rev().take_while(|it| *it == b'\\').count();
        result.truncate(result.len() - marks);
        result.push_str(&"\\".repeat(marks / 2));
        let end = result.trim_end_matches([' ', '\t']).len();
        result.truncate(end);
        result.push(' ');
        result.push_str(part.trim_start_matches([' ', '\t']));
    }
    result
}

fn is_continued(line: &str) -> bool {
    line.bytes().rev().take_while(|it| *it == b'\\').count() % 2 == 1
}

/// The first `:` that separates targets, or `;` before a recipe, outside of brackets.
fn find_sign(line: &str, sign: u8) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut depth = 0;
    for (at, byte) in bytes.iter().enumerate() {
        match byte {
            b'(' | b'{' if at > 0 && (bytes[at - 1] == b'$' || depth > 0) => depth += 1,
            b')' | b'}' if depth > 0 => depth -= 1,
            _ if depth == 0 && *byte == sign => {
                let marks = bytes[..at].iter().rev().take_while(|it| **it == b'\\');
                if marks.count() % 2 == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

impl Make {
    /// Reads a makefile. `is_needed` is not set for `-include`.
    pub fn read_file(&mut self, name: &str, is_needed: bool) -> Result<(), Error> {
        let mut path = name.to_string();
        let mut bytes = if name == "-" {
            let mut bytes = Vec::new();
            let result = std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes);
            result.map(|_| bytes)
        } else {
            fs::read(name)
        };
        if bytes.is_err() && !name.starts_with('/') {
            let own = self.options.include_directories.clone();
            let usual = ["/usr/include", "/usr/local/include"].map(String::from);
            for directory in own.into_iter().chain(usual) {
                let other = format!("{directory}/{name}");
                if let Ok(found) = fs::read(&other) {
                    (path, bytes) = (other, Ok(found));
                    break;
                }
            }
        }
        if bytes.is_ok() {
            let list = self.variables.entry("MAKEFILE_LIST".into()).or_default();
            list.is_simple = true;
            list.value = format!("{} {path}", list.value);
        }
        self.makefiles.push(path.clone());
        match bytes {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let old = std::mem::take(&mut self.place);
                let result = self.read_text(
                    &text,
                    Place {
                        file: path,
                        line: 1,
                    },
                );
                self.place = old;
                result
            }
            Err(error) => {
                // It may still be made by a rule.
                self.missing
                    .push((path, self.place.clone(), reason(&error), is_needed));
                Ok(())
            }
        }
    }

    pub fn read_text(&mut self, text: &str, place: Place) -> Result<(), Error> {
        let old = std::mem::replace(&mut self.place, place.clone());
        let mut lines = text
            .split('\n')
            .map(|it| it.strip_suffix('\r').unwrap_or(it));
        let mut open = Open::default();
        let mut conditions: Vec<Condition> = Vec::new();
        let is_file = place.line > 0 && text.contains('\n');
        let mut number = place.line;
        while let Some(first) = lines.next() {
            let start = number;
            number += 1;
            let mut line = first.to_string();
            while is_continued(&line) {
                let Some(next) = lines.next() else {
                    break;
                };
                number += 1;
                line.push('\n');
                line.push_str(next);
            }
            self.place.line = if is_file { start } else { place.line };
            let is_on = conditions.iter().all(|it| it.is_on);
            let prefix = self.recipe_prefix();
            if line.starts_with(prefix) && !open.targets.is_empty() {
                if is_on {
                    self.add_recipe_line(&mut open, &line[prefix.len_utf8()..]);
                }
                continue;
            }
            let plain = joined(&line);
            let trimmed = plain.trim_start();
            let end = trimmed.find(|it: char| it.is_whitespace() || it == '(' || it == '#');
            let word = &trimmed[..end.unwrap_or(trimmed.len())];
            if DIRECTIVES.contains(&word) {
                self.condition(trimmed, is_on, &mut conditions)?;
                continue;
            }
            if !is_on {
                // A definition can have words in it that look like conditions.
                continue;
            }
            if self.define(trimmed, &mut lines, &mut number)? {
                self.close(&mut open);
                continue;
            }
            let raw = &line;
            let line = without_comment(&plain);
            if line.trim().is_empty() {
                continue;
            }
            self.line(&line, raw, &mut open)?;
        }
        self.close(&mut open);
        if !conditions.is_empty() {
            self.place.line = number - 1;
            return Err(self.wrong("missing 'endif'"));
        }
        self.place = old;
        Ok(())
    }

    fn recipe_prefix(&self) -> char {
        let own = self.variables.get(".RECIPEPREFIX");
        own.and_then(|it| it.value.chars().next()).unwrap_or('\t')
    }

    fn add_recipe_line(&self, open: &mut Open, line: &str) {
        // The next lines of a command have the sign of recipes, too.
        let prefix = self.recipe_prefix();
        let line = line.replace(&format!("\n{prefix}"), "\n");
        open.recipe.lines.push((self.place.line, line));
        open.has_recipe = true;
    }

    /// Reads `define NAME` up to its `endef`.
    fn define<'a>(
        &mut self,
        line: &str,
        lines: &mut impl Iterator<Item = &'a str>,
        number: &mut usize,
    ) -> Result<bool, Error> {
        let mut rest = line;
        let (mut is_override, mut is_exported) = (false, None);
        loop {
            let (word, behind) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            match word {
                "override" => is_override = true,
                "export" => is_exported = Some(true),
                "define" => {
                    rest = behind;
                    break;
                }
                _ => return Ok(false),
            }
            rest = behind.trim_start();
        }
        let head = without_comment(rest);
        let (name, operator) = match assignment(&head) {
            Some((name, operator, _)) => (name, operator),
            None => (&*head, Operator::Recursive),
        };
        let name = self.expand(name.trim())?;
        let mut parts = Vec::new();
        let mut depth = 1;
        loop {
            let Some(line) = lines.next() else {
                return Err(self.wrong("missing 'endef', unterminated 'define'"));
            };
            *number += 1;
            let first = line.trim_start();
            let is_recipe = line.starts_with(self.recipe_prefix());
            let word = first.split([' ', '\t', '#']).next().unwrap_or_default();
            if !is_recipe && word == "endef" {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            } else if !is_recipe && word == "define" {
                depth += 1;
            }
            parts.push(line);
        }
        let assignment = Assignment {
            name,
            operator,
            value: parts.join("\n"),
            is_override,
            is_exported,
            is_private: false,
        };
        self.assign(&assignment, Origin::File, false)?;
        Ok(true)
    }

    fn condition(
        &mut self,
        line: &str,
        is_on: bool,
        conditions: &mut Vec<Condition>,
    ) -> Result<(), Error> {
        let line = without_comment(line);
        let end = line.find(|it: char| it.is_whitespace() || it == '(');
        let end = end.unwrap_or(line.len());
        let (word, rest) = (&line[..end], line[end..].trim());
        match word {
            "endif" => {
                if conditions.pop().is_none() {
                    return Err(self.wrong("extraneous 'endif'"));
                }
            }
            "else" => {
                let outer = conditions.len().saturating_sub(1);
                let outer_is_on = conditions[..outer].iter().all(|it| it.is_on);
                let Some(last) = conditions.last_mut() else {
                    return Err(self.wrong("extraneous 'else'"));
                };
                if last.has_else {
                    return Err(self.wrong("only one 'else' per conditional"));
                }
                if rest.is_empty() {
                    last.has_else = true;
                    last.is_on = !last.was_on;
                    last.was_on = true;
                    return Ok(());
                }
                // `else ifeq ...` goes on with the same one.
                let may = !last.was_on && outer_is_on;
                let is_on = may && self.is_so(rest)?;
                if let Some(last) = conditions.last_mut() {
                    last.is_on = is_on;
                    last.was_on |= is_on;
                }
            }
            _ => {
                // What is left out may be wrong.
                let is_so = is_on && self.is_so(&line)?;
                conditions.push(Condition {
                    is_on: is_so,
                    was_on: is_so || !is_on,
                    has_else: false,
                });
            }
        }
        Ok(())
    }

    fn is_so(&mut self, line: &str) -> Result<bool, Error> {
        let end = line.find(|it: char| it.is_whitespace() || it == '(');
        let end = end.unwrap_or(line.len());
        let (word, rest) = (&line[..end], line[end..].trim());
        if word == "ifdef" || word == "ifndef" {
            let name = self.expand(rest)?;
            let is_there = self
                .find(name.trim())
                .is_some_and(|it| !it.value.is_empty());
            return Ok(is_there == (word == "ifdef"));
        }
        let parts = if let Some(inner) = rest.strip_prefix('(') {
            let inner = inner.strip_suffix(')');
            let at = inner.and_then(|inner| find_comma(inner).map(|at| (inner, at)));
            at.map(|(inner, at)| (inner[..at].trim_end(), inner[at + 1..].trim_start()))
        } else {
            quoted(rest).and_then(|(left, rest)| {
                let (right, rest) = quoted(rest.trim_start())?;
                rest.trim().is_empty().then_some((left, right))
            })
        };
        let Some((left, right)) = parts.filter(|_| ["ifeq", "ifneq"].contains(&word)) else {
            return Err(self.wrong("invalid syntax in conditional"));
        };
        let is_same = self.expand(left)? == self.expand(right)?;
        Ok(is_same == (word == "ifeq"))
    }

    /// A line that is no condition and no recipe.
    fn line(&mut self, line: &str, original: &str, open: &mut Open) -> Result<(), Error> {
        let trimmed = line.trim_start();
        let (word, rest) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let rest = rest.trim();
        let is_assigned = assignment(rest).is_some_and(|(name, ..)| name.trim().is_empty());
        let is_rule = rest.starts_with(':') || is_assigned;
        match word {
            "include" | "-include" | "sinclude" if !is_rule => {
                self.close(open);
                let names = self.expand(rest)?;
                for name in words(&names).flat_map(files::expand_word) {
                    self.read_file(&name, word == "include")?;
                }
                return Ok(());
            }
            "vpath" if !is_rule => {
                self.close(open);
                let rest = self.expand(rest)?;
                let mut parts = rest.splitn(2, char::is_whitespace);
                let pattern = parts.next().unwrap_or_default().to_string();
                let places = parts.next().unwrap_or_default();
                let places = places.split([':', ' ', '\t']).filter(|it| !it.is_empty());
                let places: Vec<String> = places.map(String::from).collect();
                if pattern.is_empty() {
                    self.paths.clear();
                } else if places.is_empty() {
                    self.paths.retain(|(it, _)| *it != pattern);
                } else {
                    self.paths.push((pattern, places));
                }
                return Ok(());
            }
            "undefine" if !is_rule => {
                self.close(open);
                let name = self.expand(rest)?;
                self.variables.remove(name.trim());
                return Ok(());
            }
            "unexport" if !is_rule => {
                self.close(open);
                let names = self.expand(rest)?;
                if names.trim().is_empty() {
                    self.exports_all = false;
                }
                for name in words(&names) {
                    self.set_exported(name, Some(false));
                }
                return Ok(());
            }
            "export" if !is_rule && assignment(rest).is_none() => {
                self.close(open);
                let names = self.expand(rest)?;
                if names.trim().is_empty() {
                    self.exports_all = true;
                }
                for name in words(&names) {
                    self.set_exported(name, Some(true));
                }
                return Ok(());
            }
            _ => {}
        }
        if let Some(found) = self.find_assignment(trimmed)? {
            self.close(open);
            let is_goal = found.name == ".DEFAULT_GOAL";
            self.assign(&found, Origin::File, false)?;
            if is_goal {
                self.has_own_goal = true;
            }
            return Ok(());
        }
        self.close(open);
        self.rule(trimmed, original, open)
    }

    /// An assignment with the words that can be before it.
    fn find_assignment(&mut self, line: &str) -> Result<Option<Assignment>, Error> {
        let (mut is_override, mut is_exported, mut is_private) = (false, None, false);
        let mut rest = line.trim_start();
        loop {
            let (word, behind) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let behind = behind.trim_start();
            // They can also be names of variables themselves.
            let is_name = assignment(behind).is_none_or(|(name, ..)| name.trim().is_empty());
            match word {
                _ if is_name => break,
                "override" => is_override = true,
                "export" => is_exported = Some(true),
                "unexport" => is_exported = Some(false),
                "private" => is_private = true,
                _ => break,
            }
            rest = behind;
        }
        let Some((name, operator, value)) = assignment(rest) else {
            return Ok(None);
        };
        let name = name.trim();
        // `a b = c` is no assignment, and neither is `a: b = c`.
        let mut depth = 0;
        let has_space = name.bytes().any(|byte| {
            match byte {
                b'(' | b'{' => depth += 1,
                b')' | b'}' => depth -= 1,
                _ => {}
            }
            depth == 0 && byte.is_ascii_whitespace()
        });
        if name.is_empty() {
            return Err(self.wrong("empty variable name"));
        }
        if has_space {
            return Ok(None);
        }
        let name = self.expand(name)?;
        if name.trim().is_empty() {
            return Err(self.wrong("empty variable name"));
        }
        Ok(Some(Assignment {
            name: name.trim().into(),
            operator,
            value: value.trim_start().into(),
            is_override,
            is_exported,
            is_private,
        }))
    }

    fn rule(&mut self, line: &str, original: &str, open: &mut Open) -> Result<(), Error> {
        // A recipe can begin on the same line. In it, `#` is no comment.
        let (head, recipe) = match find_sign(line, b';') {
            Some(at) => {
                let from = find_sign(original, b';').unwrap_or(original.len() - 1);
                (&line[..at], Some(original[from + 1..].trim_start()))
            }
            None => (line, None),
        };
        // An assignment for a target keeps its variables.
        if let Some(colon) = find_sign(head, b':')
            && let behind = head[colon + 1..].trim_start_matches(':')
            && let Some(found) = self.find_assignment(
                &line[line.len() - {
                    let rest = &line[colon + 1..];
                    rest.trim_start_matches(':').len()
                }..],
            )?
            && !behind.is_empty()
        {
            let targets = self.expand(&head[..colon])?;
            for name in words(&targets).flat_map(files::expand_word) {
                if is_pattern(&name) {
                    self.pattern_variables.push((name, found.clone()));
                } else {
                    let target = self.targets.entry(name).or_default();
                    target.variables.push(found.clone());
                }
            }
            return Ok(());
        }
        let expanded = self.expand(head)?;
        let text = expanded.trim();
        let Some(colon) = find_sign(text, b':') else {
            if text.is_empty() && recipe.is_none() {
                return Ok(());
            }
            let is_spaces = original.starts_with("        ");
            let hint = if original.starts_with(self.recipe_prefix()) {
                "recipe commences before first target"
            } else if is_spaces {
                "missing separator (did you mean TAB instead of 8 spaces?)"
            } else {
                "missing separator"
            };
            return Err(self.wrong(hint));
        };
        let (names, mut needs) = (&text[..colon], &text[colon + 1..]);
        let is_double = needs.starts_with(':');
        if is_double {
            needs = &needs[1..];
        }
        let (names, is_group) = match names.trim_end().strip_suffix('&') {
            Some(names) => (names, true),
            None => (names, false),
        };
        let names: Vec<String> = words(names).flat_map(files::expand_word).collect();
        *open = Open {
            place: self.place.clone(),
            ..Open::default()
        };
        if let Some(recipe) = recipe {
            self.add_recipe_line(open, recipe);
        }
        if names.is_empty() {
            return Ok(());
        }
        // `targets: %.o: %.c`
        let mut pattern = None;
        if let Some(colon) = find_sign(needs, b':') {
            let targets = needs[..colon].trim();
            if !is_pattern(targets) {
                return Err(self.wrong("target pattern contains no '%'"));
            }
            pattern = Some(targets.to_string());
            needs = &needs[colon + 1..];
        }
        let (needs, order_only) = match needs.split_once('|') {
            Some((needs, order_only)) => (needs, order_only),
            None => (needs, ""),
        };
        let is_late = self.has_second_expansion && text.contains('$');
        let list =
            |text: &str| -> Vec<String> { words(text).flat_map(files::expand_word).collect() };
        if pattern.is_none() && names.iter().any(|it| is_pattern(it)) {
            if !names.iter().all(|it| is_pattern(it)) {
                return Err(self.wrong("mixed implicit and normal rules"));
            }
            let plain = |text: &str| words(text).map(String::from).collect();
            let new = Pattern {
                targets: names,
                needs: if is_late {
                    vec![needs.into()]
                } else {
                    plain(needs)
                },
                order_only: plain(order_only),
                is_late,
                recipe: None,
                is_terminal: is_double,
                is_builtin: false,
            };
            self.patterns.push(new);
            open.targets
                .push(Destination::Pattern(self.patterns.len() - 1));
            return Ok(());
        }
        let group = is_group.then(|| Rc::new(names.clone()));
        for name in names {
            let name = &*name;
            let found = match &pattern {
                Some(pattern) => match stem(pattern, name) {
                    Some(stem) => Some(stem.to_string()),
                    None => {
                        eprintln!(
                            "{}: target '{name}' doesn't match the target pattern",
                            self.place
                        );
                        continue;
                    }
                },
                None => None,
            };
            let mut rule = Rule {
                stem: found.clone(),
                group: group.clone(),
                ..Rule::default()
            };
            let with = |all: Vec<String>| match &found {
                Some(stem) => all.iter().map(|it| with_stem(it, stem)).collect(),
                None => all,
            };
            if is_late {
                rule.later = with(vec![format!("{needs}|{order_only}")]);
            } else {
                rule.needs = with(list(needs));
                rule.order_only = with(list(order_only));
            }
            self.special_target(name, &rule.needs);
            self.choose_goal(name);
            let number = self.add_rule(name, rule, is_double)?;
            open.targets.push(Destination::Target(name.into(), number));
        }
        Ok(())
    }

    /// The first target is what `make` makes without any words.
    fn choose_goal(&mut self, name: &str) {
        let is_special = name.starts_with('.') && !name.contains('/');
        if !self.has_own_goal && !is_special {
            self.has_own_goal = true;
            self.set_plain(".DEFAULT_GOAL", name);
        }
    }

    fn special_target(&mut self, name: &str, needs: &[String]) {
        match name {
            ".SECONDEXPANSION" => self.has_second_expansion = true,
            ".EXPORT_ALL_VARIABLES" => self.exports_all = true,
            ".SUFFIXES" if needs.is_empty() => {
                self.suffixes.clear();
                // Those that are built in are written with suffixes in other versions.
                self.patterns.retain(|it| !it.is_builtin);
            }
            ".SUFFIXES" => self.suffixes.extend(needs.iter().cloned()),
            ".NOTPARALLEL" if needs.is_empty() => self.options.jobs = 1,
            _ => {}
        }
    }

    fn add_rule(&mut self, name: &str, rule: Rule, is_double: bool) -> Result<usize, Error> {
        let target = self.targets.entry(name.into()).or_default();
        if !target.rules.is_empty() && target.is_double != is_double {
            let text = format!("target file '{name}' has both : and :: entries");
            return Err(fail(format!("{}: *** {text}.  Stop.", self.place)));
        }
        target.is_double = is_double;
        if is_double || target.rules.is_empty() {
            target.rules.push(rule);
            return Ok(target.rules.len() - 1);
        }
        let old = &mut target.rules[0];
        old.needs.extend(rule.needs);
        old.order_only.extend(rule.order_only);
        old.later.extend(rule.later);
        old.stem = rule.stem.or(old.stem.take());
        old.group = rule.group.or(old.group.take());
        Ok(0)
    }

    /// The last rule is complete, so its targets get the recipe.
    fn close(&mut self, open: &mut Open) {
        let open = std::mem::take(open);
        if open.targets.is_empty() {
            return;
        }
        let mut recipe = open.recipe;
        recipe.file.clone_from(&open.place.file);
        let recipe = Rc::new(recipe);
        for target in open.targets {
            match target {
                Destination::Pattern(index) => {
                    if open.has_recipe {
                        self.patterns[index].recipe = Some(Rc::clone(&recipe));
                    }
                }
                Destination::Target(name, number) if open.has_recipe => {
                    let Some(target) = self.targets.get_mut(&name) else {
                        continue;
                    };
                    let old = target.rules[number].recipe.replace(Rc::clone(&recipe));
                    let line = recipe
                        .lines
                        .first()
                        .map_or(open.place.line, |(line, _)| *line);
                    if let Some(old) = old.filter(|_| !name.starts_with('.')) {
                        let first = old.lines.first().map_or(0, |(line, _)| *line);
                        let file = &recipe.file;
                        eprintln!("{file}:{line}: warning: overriding recipe for target '{name}'");
                        let file = &old.file;
                        eprintln!(
                            "{file}:{first}: warning: ignoring old recipe for target '{name}'"
                        );
                    }
                }
                Destination::Target(..) => {}
            }
        }
    }

    /// Turns rules such as `.c.o:` into patterns, and takes away patterns that were replaced.
    pub fn finish_reading(&mut self) {
        let rules = self.targets.values().flat_map(|it| &it.rules);
        self.mentioned = rules
            .flat_map(|it| it.needs.iter().chain(&it.order_only))
            .cloned()
            .collect();
        let suffixes = self.suffixes.clone();
        for (name, target) in &self.targets {
            let Some(rule) = target.rules.first().filter(|it| it.recipe.is_some()) else {
                continue;
            };
            let known = |it: &str| suffixes.iter().any(|suffix| suffix == it);
            let pair = suffixes.iter().find_map(|from| {
                let to = name.strip_prefix(&**from)?;
                (to.is_empty() || known(to)).then_some((from, to))
            });
            if let Some((from, to)) = pair {
                self.patterns.push(Pattern {
                    targets: vec![format!("%{to}")],
                    needs: vec![format!("%{from}")],
                    order_only: Vec::new(),
                    is_late: false,
                    recipe: rule.recipe.clone(),
                    is_terminal: false,
                    is_builtin: false,
                });
            }
        }
        // The last one with the same names counts, and one without a recipe takes others away.
        let mut kept: Vec<Pattern> = Vec::new();
        for pattern in self.patterns.drain(..) {
            let is_same = |it: &Pattern| it.targets == pattern.targets && it.needs == pattern.needs;
            let at = kept.iter().position(is_same);
            match (at, pattern.recipe.is_some()) {
                (Some(at), true) => kept[at] = pattern,
                (Some(at), false) => drop(kept.remove(at)),
                (None, true) => kept.push(pattern),
                (None, false) => {}
            }
        }
        self.patterns = kept;
        // Our own come after those of the makefile.
        self.patterns.sort_by_key(|it| it.is_builtin);
    }

    /// The needs of a target that are only known now, with its automatic variables.
    pub fn expand_later(
        &mut self,
        text: &str,
        name: &str,
        stem: Option<&str>,
    ) -> Result<(Vec<String>, Vec<String>), Error> {
        let mut scope = Scope::default();
        scope.set("@", name);
        scope.set("*", stem.unwrap_or_default());
        self.scopes.push(scope);
        let text = self.expand(text);
        self.scopes.pop();
        let text = text?;
        let (needs, order_only) = text.split_once('|').unwrap_or((&text, ""));
        let list = |text: &str| words(text).flat_map(files::expand_word).collect();
        Ok((list(needs), list(&order_only.replace('|', " "))))
    }
}

fn find_comma(text: &str) -> Option<usize> {
    let mut depth = 0;
    text.bytes().position(|byte| {
        match byte {
            b'(' | b'{' => depth += 1,
            b')' | b'}' => depth -= 1,
            _ => {}
        }
        depth == 0 && byte == b','
    })
}

/// A text in quotes, and what is behind it.
fn quoted(text: &str) -> Option<(&str, &str)> {
    let quote = text.chars().next().filter(|it| ['"', '\''].contains(it))?;
    let end = text[1..].find(quote)? + 1;
    Some((&text[1..end], &text[end + 1..]))
}
