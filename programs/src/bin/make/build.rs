//! Decides what has to be made, and in which order.

use std::{collections::HashSet, rc::Rc};

use crate::{
    Error, Make, Origin, fail, files,
    jobs::Jobs,
    name as own_name,
    read::{Recipe, Rule},
    say,
    variables::{Scope, directory, file_name, is_pattern, stem, with_stem},
    words,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum State {
    #[default]
    New,
    /// Something it needs is not ready.
    Waiting,
    Running,
    /// An intermediate file that is not there, and that nobody needs.
    Skipped,
    Done,
    Failed,
}

/// What is known about a file that is made or needed.
#[derive(Clone, Debug, Default)]
pub struct Node {
    pub state: State,
    pub needs: Vec<String>,
    pub order_only: Vec<String>,
    pub recipe: Option<Rc<Recipe>>,
    pub stem: Option<String>,
    /// Other files that its recipe makes as well.
    pub others: Vec<String>,
    /// Whether it counts as old as soon as one of the others does.
    pub is_group: bool,
    /// Where it is, which `VPATH` can say.
    pub path: String,
    pub is_phony: bool,
    /// The parts of a target with `::`.
    pub has_parts: bool,
    pub is_part: bool,
    /// How new a file counts that was not really made.
    pub imagined: Option<u128>,
}

/// A rule for a pattern that fits.
struct Found {
    recipe: Option<Rc<Recipe>>,
    needs: Vec<String>,
    order_only: Vec<String>,
    stem: String,
    others: Vec<String>,
    /// Files between that no makefile names.
    between: Vec<String>,
}

/// What one run of `make` has done so far.
#[derive(Default)]
pub struct Work {
    pub nodes: std::collections::HashMap<String, Node>,
    visiting: Vec<String>,
    /// Files that no makefile names.
    intermediate: HashSet<String>,
    /// Files that are deleted at the end.
    pub temporary: Vec<String>,
    pub jobs: Jobs,
    /// How many commands were started.
    pub started: usize,
    /// Nothing new is started any more.
    pub is_stopping: bool,
    pub needs_work: bool,
}

/// Separates the name of a target with `::` from the number of its rule.
const PART: char = '\0';

pub fn real_name(name: &str) -> &str {
    name.split(PART).next().unwrap_or(name)
}

const WAIT: &str = ".WAIT";

impl Make {
    /// Makes the goals, and returns the exit status.
    pub fn build(&mut self, goals: &[String]) -> Result<u8, Error> {
        let mut work = Work {
            jobs: Jobs::new(&mut self.options)?,
            ..Work::default()
        };
        // Commands get the flags with the pipe that was just made.
        let flags = self.options.flags_for_children();
        self.set_plain("MAKEFLAGS", &flags);
        let result = self.build_goals(goals, &mut work, true);
        work.jobs.finish();
        self.remove_temporary(&work);
        result
    }

    fn build_goals(
        &mut self,
        goals: &[String],
        work: &mut Work,
        is_told: bool,
    ) -> Result<u8, Error> {
        let mut status = 0;
        let mut open: Vec<(String, usize)> = goals.iter().map(|it| (it.clone(), 0)).collect();
        while !open.is_empty() {
            let mut left = Vec::new();
            for (goal, count) in std::mem::take(&mut open) {
                let before = work.started;
                let state = match self.update(&goal, None, None, work) {
                    Ok(state) => state,
                    Err(error) => {
                        // Commands that run already can go on.
                        work.is_stopping = true;
                        self.wait_for_all(work);
                        return Err(error);
                    }
                };
                let count = count + work.started - before;
                match state {
                    State::Failed => status = 2,
                    State::Done | State::Skipped => {
                        let is_quiet = self.options.is_silent || self.options.only_asks;
                        if count == 0 && is_told && !is_quiet {
                            self.tell_nothing(&goal, work);
                        }
                    }
                    _ => left.push((goal, count)),
                }
                if self.options.only_asks && work.needs_work {
                    return Ok(1);
                }
                if status != 0 && !self.options.keeps_going {
                    work.is_stopping = true;
                }
                if work.is_stopping {
                    break;
                }
            }
            if work.is_stopping {
                self.wait_for_all(work);
                return Ok(2);
            }
            if !left.is_empty() {
                self.wait_for_one(work);
            }
            open = left;
        }
        Ok(status)
    }

    fn tell_nothing(&self, goal: &str, work: &Work) {
        let node = work.nodes.get(goal);
        let is_file = node.is_some_and(|it| !it.is_phony && (it.recipe.is_some() || it.has_parts));
        let name = own_name(self.options.level);
        if is_file {
            say(&format!("{name}: '{goal}' is up to date."));
        } else {
            say(&format!("{name}: Nothing to be done for '{goal}'."));
        }
    }

    fn remove_temporary(&mut self, work: &Work) {
        let is_unwanted = |name: &&String| {
            let is_kept = self.is_for_all(".SECONDARY") || self.is_listed(".SECONDARY", name);
            !is_kept && !self.is_precious(name) && files::time_of(name).is_some()
        };
        let files: Vec<&String> = work.temporary.iter().filter(is_unwanted).collect();
        if files.is_empty() {
            return;
        }
        if !self.options.is_silent {
            let names: Vec<&str> = files.iter().map(|it| &***it).collect();
            say(&format!("rm {}", names.join(" ")));
        }
        for file in files {
            let _ = std::fs::remove_file(file);
        }
    }

    pub fn is_precious(&self, name: &str) -> bool {
        let rules = self.targets.get(".PRECIOUS").map(|it| &it.rules);
        let mut rules = rules.into_iter().flatten();
        rules.any(|rule| rule.needs.iter().any(|it| stem(it, name).is_some()))
    }

    /// Makes the makefiles themselves. Returns whether they have to be read again.
    pub fn remake_makefiles(&mut self, made: &mut HashSet<String>) -> Result<bool, Error> {
        let missing = std::mem::take(&mut self.missing);
        let names = self.makefiles.clone();
        let old = self.options.clone();
        self.options.is_dry = false;
        self.options.only_asks = false;
        self.options.only_touches = false;
        self.options.makes_all = false;
        let mut work = Work {
            jobs: Jobs::new(&mut self.options)?,
            ..Work::default()
        };
        let mut has_new = false;
        let mut problem = None;
        for name in names {
            let gone = missing.iter().find(|it| it.0 == name);
            // Those without anything they need would be made again and again.
            let target = self.targets.get(&name);
            let is_endless = target.is_some_and(|it| {
                it.is_double && it.rules.iter().any(|rule| rule.needs.is_empty())
            });
            if name == "-" || is_endless || self.is_listed(".PHONY", &name) || made.contains(&name)
            {
                if let Some((name, place, reason, true)) = gone {
                    problem = Some(fail(format!("{place}: {name}: {reason}")));
                }
                continue;
            }
            let before = files::time_of(&name);
            let started = work.started;
            work.is_quiet_about_missing(gone.is_some_and(|it| !it.3));
            let result = self.build_goals(std::slice::from_ref(&name), &mut work, false);
            work.is_stopping = false;
            let has_failed = !matches!(result, Ok(0));
            if work.started != started && files::time_of(&name) != before {
                made.insert(name.clone());
                has_new = true;
            }
            let Some((_, place, reason, is_needed)) = gone else {
                if has_failed && result.is_ok() {
                    let text = format!("make: Failed to remake makefile '{name}'.");
                    problem.get_or_insert(fail(text));
                } else if let Err(error) = result
                    && files::time_of(&name).is_none()
                {
                    problem.get_or_insert(error);
                }
                continue;
            };
            if *is_needed && files::time_of(&name).is_none() {
                if place.line > 0 {
                    eprintln!("{place}: {name}: {reason}");
                }
                let error = match result {
                    Err(error) => error,
                    Ok(_) => fail(format!("make: Failed to remake makefile '{name}'.")),
                };
                problem.get_or_insert(error);
            }
        }
        work.jobs.finish();
        self.remove_temporary(&work);
        let pipe = self.options.job_pipe;
        self.options = old;
        self.options.job_pipe = pipe;
        self.times.forget_all();
        match problem {
            Some(error) if !has_new => Err(error),
            _ => Ok(has_new),
        }
    }

    pub fn time(&mut self, name: &str, work: &Work) -> Option<u128> {
        let Some(node) = work.nodes.get(name) else {
            return self.times.get(real_name(name));
        };
        if node.is_phony {
            return None;
        }
        node.imagined.or_else(|| self.times.get(&node.path))
    }

    /// Brings a file and everything it needs up to date, as far as that goes without waiting.
    /// `newer_than` is the time of the file that wants an intermediate one, which is then only
    /// made if it matters.
    fn update(
        &mut self,
        name: &str,
        parent: Option<&str>,
        newer_than: Option<u128>,
        work: &mut Work,
    ) -> Result<State, Error> {
        let state = work.nodes.get(name).map_or(State::New, |it| it.state);
        match state {
            State::Done | State::Failed | State::Running => return Ok(state),
            State::New => {
                if !work.nodes.contains_key(name) {
                    let node = self.resolve(name, parent, work)?;
                    if node.state == State::Failed {
                        work.nodes.insert(name.into(), node);
                        return Ok(State::Failed);
                    }
                    work.nodes.insert(name.into(), node);
                }
            }
            _ => {}
        }
        work.visiting.push(name.into());
        let depth = self.scopes.len();
        let result = self
            .enter_target(name)
            .and_then(|()| self.update_inner(name, newer_than, work));
        self.scopes.truncate(depth);
        work.visiting.pop();
        let state = result?;
        if let Some(node) = work.nodes.get_mut(name)
            && node.state != State::Running
            && state != State::Skipped
        {
            node.state = state;
        }
        Ok(state)
    }

    /// Variables that only count for this target and what it needs.
    fn enter_target(&mut self, name: &str) -> Result<(), Error> {
        let name = real_name(name);
        let mut patterns: Vec<_> = (self.pattern_variables.iter())
            .filter_map(|(pattern, it)| Some((stem(pattern, name)?.len(), it.clone())))
            .collect();
        // The one that fits best comes last.
        patterns.sort_by_key(|(length, _)| std::cmp::Reverse(*length));
        let own = self.targets.get(name).map(|it| it.variables.clone());
        let all: Vec<_> = (patterns.into_iter().map(|(_, it)| it))
            .chain(own.unwrap_or_default())
            .collect();
        if all.is_empty() {
            return Ok(());
        }
        self.scopes.push(Scope::default());
        for assignment in &all {
            self.assign(assignment, Origin::File, true)?;
            if assignment.is_private
                && let Some(scope) = self.scopes.last_mut()
            {
                scope.private.push(assignment.name.clone());
            }
        }
        Ok(())
    }

    fn update_inner(
        &mut self,
        name: &str,
        newer_than: Option<u128>,
        work: &mut Work,
    ) -> Result<State, Error> {
        let Some(node) = work.nodes.get(name).cloned() else {
            return Ok(State::Failed);
        };
        let own_time = self.time(name, work);
        let private = self.take_private();
        let (mut is_waiting, mut has_failed) = (false, false);
        let mut skipped = Vec::new();
        for need in node.needs.iter().chain(&node.order_only) {
            if need == WAIT {
                if is_waiting {
                    break;
                }
                continue;
            }
            if work.visiting.contains(need) {
                let (level, name) = (own_name(self.options.level), real_name(name));
                eprintln!("{level}: Circular {name} <- {need} dependency dropped.");
                if let Some(node) = work.nodes.get_mut(name) {
                    node.needs.retain(|it| it != need);
                    node.order_only.retain(|it| it != need);
                }
                continue;
            }
            let is_between = work.intermediate.contains(need)
                || self.is_listed(".INTERMEDIATE", need)
                || self.is_listed(".SECONDARY", need);
            let is_gone = is_between && self.times.get(need).is_none();
            let limit = own_time.filter(|_| is_gone && !self.options.makes_all);
            let limit = if newer_than.is_some() && is_gone {
                newer_than
            } else {
                limit
            };
            match self.update(need, Some(real_name(name)), limit, work)? {
                State::Failed => {
                    has_failed = true;
                    if !self.options.keeps_going {
                        work.is_stopping = true;
                    }
                }
                State::Skipped => skipped.push(need.clone()),
                State::Done => {}
                _ => {
                    is_waiting = true;
                    // The rules of one target run one after the other.
                    if node.has_parts {
                        break;
                    }
                }
            }
            if work.is_stopping {
                return Ok(if has_failed {
                    State::Failed
                } else {
                    State::Waiting
                });
            }
            if self.options.only_asks && work.needs_work {
                return Ok(State::Done);
            }
        }
        self.give_private(private);
        if is_waiting {
            return Ok(State::Waiting);
        }
        if has_failed {
            if work.visiting.len() == 1 && !self.options.is_dry {
                let level = own_name(self.options.level);
                let name = real_name(name);
                eprintln!("{level}: Target '{name}' not remade because of errors.");
            }
            return Ok(State::Failed);
        }
        if node.has_parts {
            return Ok(State::Done);
        }
        // The dropped ones are gone now.
        let node = work.nodes.get(name).cloned().unwrap_or(node);
        let needs: Vec<String> = node
            .needs
            .iter()
            .filter(|it| *it != WAIT)
            .cloned()
            .collect();
        let mut times = Vec::new();
        for need in &needs {
            times.push(self.time(need, work));
        }
        if let Some(limit) = newer_than
            && times.iter().all(|it| it.is_some_and(|it| it <= limit))
        {
            if let Some(node) = work.nodes.get_mut(name) {
                node.imagined = times.iter().flatten().max().copied().or(Some(1));
            }
            return Ok(State::Skipped);
        }
        let mut oldest = own_time.filter(|_| !node.is_phony);
        if let Some(node) = work.nodes.get_mut(name).filter(|_| newer_than.is_some()) {
            node.imagined = None;
            oldest = None;
        }
        if node.is_group {
            for other in &node.others {
                oldest = oldest.min(self.times.get(other));
            }
        }
        let is_old = |time: &Option<u128>| match (time, oldest) {
            (Some(time), Some(oldest)) => *time > oldest,
            _ => true,
        };
        let must = oldest.is_none()
            || (self.options.makes_all && node.recipe.is_some())
            || times.iter().any(is_old)
            || (node.is_part && needs.is_empty());
        if !must {
            return Ok(State::Done);
        }
        // Now those between are needed, too.
        for need in &skipped {
            match self.update(need, Some(real_name(name)), None, work)? {
                State::Done | State::Skipped => {}
                State::Failed => return Ok(State::Failed),
                _ => is_waiting = true,
            }
        }
        if is_waiting {
            return Ok(State::Waiting);
        }
        let Some(recipe) = node.recipe.clone() else {
            return Ok(State::Done);
        };
        let newer: Vec<String> = (needs.iter().zip(&times))
            .filter(|(need, time)| is_old(time) || skipped.contains(need))
            .map(|(need, _)| need.clone())
            .collect();
        // It is made here, wherever the old one is.
        if let Some(node) = work.nodes.get_mut(name) {
            node.path = real_name(name).into();
        }
        self.start(name, &node, &needs, &newer, &recipe, work)
    }

    fn take_private(&mut self) -> Vec<(String, crate::Variable)> {
        let Some(scope) = self.scopes.last_mut() else {
            return Vec::new();
        };
        let names = std::mem::take(&mut scope.private);
        let taken = names.into_iter().filter_map(|name| {
            let variable = scope.variables.remove(&name)?;
            Some((name, variable))
        });
        taken.collect()
    }

    fn give_private(&mut self, all: Vec<(String, crate::Variable)>) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.variables.extend(all);
        }
    }

    /// Finds out how a file is made.
    fn resolve(
        &mut self,
        name: &str,
        parent: Option<&str>,
        work: &mut Work,
    ) -> Result<Node, Error> {
        let mut node = Node {
            path: name.into(),
            is_phony: self.is_listed(".PHONY", name),
            ..Node::default()
        };
        let target = self.targets.get(name).cloned();
        let has_rule = target.as_ref().is_some_and(|it| !it.rules.is_empty());
        if let Some(target) = target.filter(|_| has_rule) {
            if target.is_double {
                for (index, rule) in target.rules.iter().enumerate() {
                    let mut part = Node {
                        is_part: true,
                        ..node.clone()
                    };
                    self.fill(name, rule, &mut part)?;
                    let part_name = format!("{name}{PART}{index}");
                    work.nodes.insert(part_name.clone(), part);
                    node.needs.push(part_name);
                }
                node.has_parts = true;
                return Ok(node);
            }
            self.fill(name, &target.rules[0], &mut node)?;
        }
        if node.recipe.is_none() && !node.is_phony {
            if let Some(found) = self.find_pattern(name, &mut Vec::new())? {
                let mut needs = found.needs;
                needs.append(&mut node.needs);
                node.needs = needs;
                node.order_only.extend(found.order_only);
                node.stem = Some(found.stem);
                node.others = found.others;
                node.recipe = found.recipe;
                work.intermediate.extend(found.between);
            } else if !has_rule {
                let usual = self.targets.get(".DEFAULT").and_then(|it| it.rules.first());
                node.recipe = usual.and_then(|it| it.recipe.clone());
                if self.times.get(name).is_some() {
                    node.recipe = None;
                }
            }
        }
        if self.times.get(name).is_none() {
            if let Some(path) = self.find_elsewhere(name) {
                node.path = path;
            } else if !has_rule && node.recipe.is_none() {
                return self.has_no_rule(name, parent, node, work);
            }
        }
        // Normal ones are stronger than those whose time does not count.
        let needs = node.needs.clone();
        node.order_only.retain(|it| !needs.contains(it));
        Ok(node)
    }

    fn has_no_rule(
        &self,
        name: &str,
        parent: Option<&str>,
        mut node: Node,
        work: &Work,
    ) -> Result<Node, Error> {
        let level = own_name(self.options.level);
        let wanted = parent.map_or(String::new(), |it| format!(", needed by '{it}'"));
        let text = format!("{level}: *** No rule to make target '{name}'{wanted}.");
        node.state = State::Failed;
        if work.jobs.is_quiet {
            return Ok(node);
        }
        if self.options.keeps_going {
            eprintln!("{text}");
            return Ok(node);
        }
        Err(fail(format!("{text}  Stop.")))
    }

    fn fill(&mut self, name: &str, rule: &Rule, node: &mut Node) -> Result<(), Error> {
        node.needs.clone_from(&rule.needs);
        node.order_only.clone_from(&rule.order_only);
        for later in &rule.later {
            let (needs, order_only) = self.expand_later(later, name, rule.stem.as_deref())?;
            node.needs.extend(needs);
            node.order_only.extend(order_only);
        }
        node.recipe.clone_from(&rule.recipe);
        node.stem.clone_from(&rule.stem);
        if let Some(group) = &rule.group {
            node.others = group.iter().filter(|it| *it != name).cloned().collect();
            node.is_group = true;
        }
        Ok(())
    }

    /// Whether a file is there, or will be.
    fn can_be_had(&mut self, name: &str) -> bool {
        self.mentioned.contains(name)
            || self.targets.contains_key(name)
            || self.times.get(name).is_some()
            || self.find_elsewhere(name).is_some()
    }

    /// Looks in the directories of `vpath` and `VPATH`, and for `-lname` where libraries are.
    fn find_elsewhere(&mut self, name: &str) -> Option<String> {
        if let Some(library) = name.strip_prefix("-l") {
            let names = [format!("lib{library}.so"), format!("lib{library}.a")];
            for file in names {
                if self.times.get(&file).is_some() {
                    return Some(file);
                }
                let found = self.find_elsewhere(&file);
                let usual = ["/lib", "/usr/lib", "/usr/local/lib"];
                let mut usual = usual.iter().map(|it| format!("{it}/{file}"));
                let found = found.or_else(|| usual.find(|it| self.times.get(it).is_some()));
                if found.is_some() {
                    return found;
                }
            }
            return None;
        }
        if name.starts_with('/') {
            return None;
        }
        let mut places: Vec<String> = (self.paths.iter())
            .filter(|(pattern, _)| stem(pattern, name).is_some())
            .flat_map(|(_, places)| places.clone())
            .collect();
        if self.variables.contains_key("VPATH") {
            let more = self.value("VPATH").unwrap_or_default();
            let more = more.split([':', ' ', '\t']).filter(|it| !it.is_empty());
            places.extend(more.map(String::from));
        }
        let mut paths = places
            .iter()
            .map(|it| format!("{}/{name}", it.trim_end_matches('/')));
        paths.find(|it| self.times.get(it).is_some())
    }

    /// Finds a rule for a pattern. `used` has the ones that are on the way already.
    fn find_pattern(&mut self, name: &str, used: &mut Vec<usize>) -> Result<Option<Found>, Error> {
        let is_nested = !used.is_empty();
        let mut fitting = Vec::new();
        let mut is_special = self.suffixes.iter().any(|it| {
            let start = file_name(name).strip_suffix(&**it);
            start.is_some_and(|it| !it.is_empty())
        });
        for (index, pattern) in self.patterns.iter().enumerate() {
            for target in &pattern.targets {
                // Without a slash in the pattern, the directory does not count.
                let (path, file) = if target.contains('/') || !name.contains('/') {
                    ("", name)
                } else {
                    (directory(name), file_name(name))
                };
                let Some(stem) = stem(target, file).filter(|it| !it.is_empty()) else {
                    continue;
                };
                is_special |= target != "%";
                fitting.push((stem.len(), index, target == "%", path, stem.to_string()));
                break;
            }
        }
        fitting.sort_by_key(|it| it.0);
        for may_chain in [false, true] {
            for (_, index, is_any, path, stem) in &fitting {
                let pattern = self.patterns[*index].clone();
                if used.contains(index)
                    || (*is_any && !pattern.is_terminal && (is_nested || is_special))
                {
                    continue;
                }
                let whole = format!("{path}{stem}");
                let fill = |it: &String| match is_pattern(it) {
                    true => format!("{path}{}", with_stem(it, stem)),
                    false => it.clone(),
                };
                let (needs, order_only) = if pattern.is_late {
                    let text = pattern.needs[0].replacen('%', &whole, 1);
                    let text = words(&text)
                        .map(|it| with_stem(it, &whole))
                        .collect::<Vec<_>>();
                    self.expand_later(&text.join(" "), name, Some(&whole))?
                } else {
                    let list = |all: &[String]| -> Vec<String> {
                        all.iter()
                            .map(fill)
                            .flat_map(|it| files::expand_word(&it))
                            .collect()
                    };
                    (list(&pattern.needs), list(&pattern.order_only))
                };
                let mut between = Vec::new();
                let mut is_possible = true;
                for need in needs.iter().chain(&order_only).filter(|it| *it != WAIT) {
                    if self.can_be_had(need) {
                        continue;
                    }
                    if !may_chain || pattern.is_terminal {
                        is_possible = false;
                        break;
                    }
                    used.push(*index);
                    let found = self.find_pattern(need, used);
                    used.pop();
                    match found? {
                        Some(found) => {
                            between.push(need.clone());
                            between.extend(found.between);
                        }
                        None => {
                            is_possible = false;
                            break;
                        }
                    }
                }
                if !is_possible {
                    continue;
                }
                let others = pattern.targets.iter().map(fill).filter(|it| it != name);
                return Ok(Some(Found {
                    others: others.collect(),
                    recipe: pattern.recipe,
                    needs,
                    order_only,
                    stem: whole,
                    between,
                }));
            }
        }
        Ok(None)
    }

    /// The variables that a recipe has for its target.
    pub fn automatic(
        &self,
        name: &str,
        node: &Node,
        needs: &[String],
        newer: &[String],
        work: &Work,
    ) -> Scope {
        let path = |it: &String| match work.nodes.get(it) {
            Some(node) => node.path.clone(),
            None => it.clone(),
        };
        let once = |all: &[String]| {
            let mut seen = HashSet::new();
            let all = all.iter().filter(|it| *it != WAIT && seen.insert(*it));
            all.map(path).collect::<Vec<_>>().join(" ")
        };
        let name = real_name(name);
        let mut scope = Scope::default();
        scope.set("@", name);
        scope.set("<", needs.first().map(path).unwrap_or_default());
        scope.set("^", once(needs));
        scope.set("+", needs.iter().map(path).collect::<Vec<_>>().join(" "));
        scope.set("?", once(newer));
        scope.set("|", once(&node.order_only));
        scope.set("%", "");
        let suffixes = self.suffixes.iter();
        let from_suffix = suffixes.filter_map(|it| name.strip_suffix(&**it)).next();
        let stem = node.stem.as_deref().or(from_suffix).unwrap_or_default();
        scope.set("*", stem);
        scope
    }

    /// Notes that the recipe of a file has ended.
    pub fn finished(&mut self, name: &str, is_good: bool, work: &mut Work) {
        let Some(node) = work.nodes.get_mut(name) else {
            return;
        };
        node.state = if is_good { State::Done } else { State::Failed };
        let state = node.state;
        let is_imagined = self.options.is_dry || self.options.only_asks;
        node.imagined = (is_imagined && !node.is_phony).then_some(u128::MAX);
        let imagined = node.imagined;
        let others = node.others.clone();
        let real = real_name(name).to_string();
        self.times.forget(&real);
        self.times.forget_missing();
        let is_between =
            work.intermediate.contains(&real) || self.is_listed(".INTERMEDIATE", &real);
        if is_between && !is_imagined {
            work.temporary.push(real);
        }
        for other in others {
            self.times.forget(&other);
            let node = work.nodes.entry(other.clone()).or_insert_with(|| Node {
                path: other.clone(),
                ..Node::default()
            });
            node.state = state;
            node.imagined = imagined;
        }
    }
}

impl Work {
    fn is_quiet_about_missing(&mut self, is_quiet: bool) {
        self.jobs.is_quiet = is_quiet;
    }
}
