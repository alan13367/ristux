//! `git log` and its relatives.

use std::{collections::BTreeMap, io::Write};

use gix::{
    ObjectId,
    bstr::{BString, ByteSlice},
    objs::Kind,
};
use ristux_programs::regex::{self, Regex, Syntax};

use crate::{
    changes::{Copies, Filter, Renames, Source},
    graph::Graph,
    options::{wants_color, with_diff_options},
    patch::Shape,
    pretty::{Dates, Entry, Layout, Person, Pretty},
    repository::Git,
    revisions::{Decorations, Order, Reached, Tip, Walk},
    stop::{Result, fatal},
    words::{Known, Style, Words},
};

pub const OPTIONS: &str = with_diff_options!(
    "#/!max-count= n/!max-count= /!skip= /!since= /!after= /!until= /!before= /!author= \
     /!committer= /!grep= i/regexp-ignore-case E/extended-regexp F/fixed-strings P/perl-regexp \
     /basic-regexp /all-match /invert-grep /merges /no-merges /!min-parents= /!max-parents= \
     /first-parent /all /branches? /tags? /remotes? /!glob= /not /reverse /topo-order \
     /date-order /author-date-order /graph /oneline /pretty? /!format= /abbrev-commit /!date= \
     /decorate? /!decorate-refs= /!decorate-refs-exclude= /source /follow /full-history \
     /simplify-merges /simplify-by-decoration /left-right /left-only /right-only /cherry-pick \
     /cherry-mark /cherry /boundary /no-walk? /do-walk /show-signature /notes? /show-notes? /mailmap \
     /use-mailmap /parents /children /root m c /cc /diff-merges= /remerge-diff /log-size \
     g/walk-reflogs /reflog L= t /dense /sparse /ignore-missing /count /!encoding= \
     /expand-tabs? /relative-date /full-diff /timestamp /objects /header /clear-decorations"
);

/// The notes that the options ask for. Without any, they are there unless there is a format.
pub fn notes_for(git: &Git, words: &Words, by_default: bool) -> Result<Vec<crate::notes::Notes>> {
    let mut is_shown = by_default;
    let mut asked = Vec::new();
    let mut with_usual = None;
    for given in &words.options {
        if !matches!(given.name, "notes" | "show-notes") {
            continue;
        }
        is_shown = given.is_on;
        match given.value.as_deref() {
            _ if !given.is_on => {
                asked.clear();
                with_usual = None;
            }
            None => with_usual = Some(true),
            Some(name) => {
                asked.push(Some(name));
                with_usual = with_usual.or(Some(given.name != "notes"));
            }
        }
    }
    match is_shown {
        true => crate::notes::Notes::to_show(git, &asked, with_usual.unwrap_or(true)),
        false => Ok(Vec::new()),
    }
}

const LOG: Known = Known {
    usage: "git log [<options>] [<revision-range>] [[--] <path>...]
   or: git show [<options>] <object>...",
    options: OPTIONS,
    style: Style::Log,
};

const REV_LIST: Known = Known {
    usage: "git rev-list [<options>] <commit>... [--] [<path>...]",
    options: OPTIONS,
    style: Style::Usual,
};

/// What is shown of a merge.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Merges {
    Nothing,
    /// Only what is not taken from one parent as it is.
    Dense,
    Combined,
    /// A patch for each parent.
    Each,
    First,
}

/// Which commits are shown.
#[derive(Default)]
struct Wanted {
    authors: Vec<Regex>,
    committers: Vec<Regex>,
    texts: Vec<Regex>,
    needs_all: bool,
    is_inverted: bool,
    least_parents: usize,
    most_parents: Option<usize>,
    until: Option<i64>,
}

impl Wanted {
    fn read(words: &Words) -> Result<Self> {
        let syntax = match () {
            () if words.has("extended-regexp") || words.has("perl-regexp") => Syntax::Extended,
            () => Syntax::Basic,
        };
        let patterns = |name: &str| -> Result<Vec<Regex>> {
            let mut found = Vec::new();
            for text in words.values(name) {
                let text = match words.has("fixed-strings") {
                    true => String::from_utf8_lossy(&escape(text)).into_owned(),
                    false => text.to_owned(),
                };
                let options = regex::Options {
                    syntax,
                    ignore_case: words.has("regexp-ignore-case"),
                    ..Default::default()
                };
                match Regex::new(text.as_bytes(), options) {
                    Ok(pattern) => found.push(pattern),
                    Err(why) => return fatal(format!("command line, '{text}': {why}")),
                }
            }
            Ok(found)
        };
        let number = |name: &str| words.value(name).and_then(|value| value.parse().ok());
        let mut wanted = Self {
            authors: patterns("author")?,
            committers: patterns("committer")?,
            texts: patterns("grep")?,
            needs_all: words.has("all-match"),
            is_inverted: words.has("invert-grep"),
            least_parents: number("min-parents").unwrap_or(0),
            most_parents: number("max-parents"),
            until: time_of(words, ["until", "before"])?,
        };
        match words.state("no-merges") {
            Some(true) => wanted.most_parents = Some(1),
            _ if words.has("merges") => wanted.least_parents = 2,
            _ => {}
        }
        Ok(wanted)
    }

    fn includes(&self, git: &Git, reached: &Reached) -> Result<bool> {
        if self.until.is_some_and(|until| reached.time > until) {
            return Ok(false);
        }
        let has_patterns =
            !(self.authors.is_empty() && self.committers.is_empty() && self.texts.is_empty());
        if self.least_parents == 0 && self.most_parents.is_none() && !has_patterns {
            return Ok(true);
        }
        let commit = git.read_commit(reached.id)?;
        let count = commit.parents.len();
        if count < self.least_parents || self.most_parents.is_some_and(|most| count > most) {
            return Ok(false);
        }
        let is_by = |patterns: &[Regex], person: &Person| {
            let shown = format!("{} <{}>", person.name, person.email);
            patterns.is_empty() || patterns.iter().any(|one| one.is_match(shown.as_bytes()))
        };
        if !is_by(&self.authors, &commit.author) || !is_by(&self.committers, &commit.committer) {
            return Ok(false);
        }
        if self.texts.is_empty() {
            return Ok(true);
        }
        let matches = |pattern: &Regex| commit.message.lines().any(|line| pattern.is_match(line));
        let found = match self.needs_all {
            true => self.texts.iter().all(matches),
            false => self.texts.iter().any(matches),
        };
        Ok(found != self.is_inverted)
    }
}

/// Protects the signs that have a meaning in a pattern.
fn escape(text: &str) -> Vec<u8> {
    let mut escaped = Vec::new();
    for byte in text.bytes() {
        if b".*[]^$\\".contains(&byte) {
            escaped.push(b'\\');
        }
        escaped.push(byte);
    }
    escaped
}

/// Reads a time such as `2 weeks ago`. Like Git, it takes what it does not understand for now.
fn time_of(words: &Words, names: [&str; 2]) -> Result<Option<i64>> {
    let mut given = words.options.iter().rev();
    let Some(given) = given.find(|given| names.contains(&given.name)) else {
        return Ok(None);
    };
    let text = given.value.as_deref().unwrap_or_default();
    Ok(Some(crate::repository::time(text)))
}

/// All that is needed to show commits.
struct Log<'a> {
    git: &'a Git,
    pretty: Pretty<'a>,
    shape: Shape,
    merges: Merges,
    graph: Option<Graph>,
    /// Commits that change nothing of what is looked for are left out.
    hides_empty: bool,
    patterns: Vec<BString>,
    has_shown: bool,
}

impl<'a> Log<'a> {
    fn new(git: &'a Git, words: &Words, is_show: bool) -> Result<Self> {
        let mut shape = Shape::read(git, words)?;
        let asked = words.state("color").map(|is_on| match is_on {
            true => words.value("color"),
            false => Some("never"),
        });
        let mut pretty = Pretty {
            git,
            layout: Layout::Medium,
            is_terminated: false,
            dates: Dates::usual(),
            shortens: git.flag("log.abbrevCommit", false),
            id_len: shape.abbreviation,
            color: wants_color(git, asked, "color.diff")?,
            decorations: None,
            shows_names: false,
            full_names: false,
            shows_parents: words.has("parents"),
            people: git.repo.open_mailmap(),
            notes: Vec::new(),
        };
        if let Some(name) = git.setting("log.date") {
            pretty.dates = Dates::read(&name)?;
        }
        if let Some(name) = words.value("date") {
            pretty.dates = Dates::read(name)?;
        }
        if words.has("relative-date") {
            pretty.dates = Dates::read("relative")?;
        }
        if let Some(name) = git.setting("format.pretty") {
            pretty.choose(&name)?;
        }
        let mut names = match git.setting("log.decorate").as_deref() {
            Some("full") => Some("full"),
            Some("false" | "no") => None,
            Some("auto") | None => {
                use std::io::IsTerminal;
                std::io::stdout().is_terminal().then_some("short")
            }
            Some(_) => Some("short"),
        };
        for given in &words.options {
            match (given.name, given.value.as_deref()) {
                ("oneline", _) => {
                    pretty.choose("oneline")?;
                    pretty.shortens = true;
                }
                ("pretty" | "format", value) => pretty.choose(value.unwrap_or("medium"))?,
                ("abbrev-commit", _) => pretty.shortens = given.is_on,
                ("decorate", _) if !given.is_on => names = None,
                ("decorate", value) => {
                    names = match value.unwrap_or("short") {
                        "full" => Some("full"),
                        "short" => Some("short"),
                        "auto" => names,
                        "no" => None,
                        other => return fatal(format!("invalid --decorate option: {other}")),
                    };
                }
                _ => {}
            }
        }
        let has_format = ["pretty", "format", "oneline"]
            .iter()
            .any(|name| words.has(name));
        let shows_notes = match &pretty.layout {
            Layout::Custom(text) => text.contains("%N"),
            _ => !has_format,
        };
        pretty.notes = notes_for(git, words, shows_notes)?;
        let needs_names = matches!(&pretty.layout, Layout::Custom(text)
            if text.contains("%d") || text.contains("%D") || text.contains("%(decorate")
                || text.contains("%+d") || text.contains("%-d") || text.contains("% d"));
        (pretty.shows_names, pretty.full_names) = (names.is_some(), names == Some("full"));
        if names.is_some() || needs_names {
            pretty.decorations = Some(Decorations::read(git)?);
        }
        let mut merges = match (is_show, words.has("first-parent")) {
            (_, true) => Merges::First,
            (true, _) => Merges::Dense,
            _ => Merges::Nothing,
        };
        for given in &words.options {
            merges = match (given.name, given.value.as_deref()) {
                ("m", _) => Merges::Each,
                ("c", _) => Merges::Combined,
                ("cc", _) => Merges::Dense,
                ("diff-merges", _) if !given.is_on => Merges::Nothing,
                ("diff-merges", Some(value)) => match value {
                    "off" | "none" => Merges::Nothing,
                    "on" | "m" | "separate" => Merges::Each,
                    "first-parent" | "1" => Merges::First,
                    "combined" | "c" => Merges::Combined,
                    "dense-combined" | "cc" => Merges::Dense,
                    other => {
                        return fatal(format!("invalid value for '--diff-merges': '{other}'"));
                    }
                },
                _ => merges,
            };
        }
        if merges == Merges::Each && words.has("first-parent") {
            merges = Merges::First;
        }
        // Asking for one of these also asks for the patch.
        if !shape.is_chosen(words) && (words.has("c") || words.has("cc") || is_show) {
            shape.patch = true;
        }
        Ok(Self {
            git,
            pretty,
            hides_empty: shape.pickaxe.is_some() || !shape.letters.is_empty(),
            shape,
            merges,
            graph: words.has("graph").then(|| Graph::new(false)),
            patterns: Vec::new(),
            has_shown: false,
        })
    }

    /// Shows a commit with its changes. Says whether it was shown.
    fn show(
        &mut self,
        reached: &Reached,
        mark: &str,
        entry: Option<&Entry>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let info = self.git.info(reached.id)?;
        let mut parts: Vec<(Option<ObjectId>, Vec<u8>)> = Vec::new();
        let needs_changes = self.shape.patch || self.shape.has_list() || self.hides_empty;
        let indent = self.graph.as_ref().map_or(0, Graph::width);
        // The parents of the first commits in an incomplete repository are not here.
        let parents: Vec<ObjectId> = match self.git.repo.shallow_commits()? {
            Some(ids) if ids.contains(&reached.id) => Vec::new(),
            _ => info.parents.clone(),
        };
        if needs_changes {
            let mut filter = Filter::new(self.git, &self.patterns)?;
            let is_merge = parents.len() > 1;
            let is_joined = matches!(self.merges, Merges::Dense | Merges::Combined);
            if is_merge && is_joined {
                let mut text = Vec::new();
                let mut by_parent = Vec::new();
                for parent in &parents {
                    let tree = self.git.info(*parent)?.tree;
                    let (old, new) = (Source::Tree(Some(tree)), Source::Tree(Some(info.tree)));
                    by_parent.push(self.git.compare(old, new, &mut filter)?);
                }
                let first = by_parent[0].clone();
                let joined = self.git.joined(by_parent);
                let lists = Shape {
                    patch: false,
                    ..self.shape.clone()
                };
                if self.shape.name_only || self.shape.name_status {
                    for file in &joined {
                        match self.shape.name_only {
                            true => writeln!(text, "{}", file.path())?,
                            false => writeln!(text, "{}\t{}", file.letters, file.path())?,
                        }
                    }
                } else if self.shape.has_list() {
                    // The numbers are those against the first parent.
                    let first = self.renamed(first, Source::Tree(Some(info.tree)))?;
                    self.git.show(&first, &lists, indent, &mut text)?;
                }
                if self.shape.patch {
                    let mut patch = Vec::new();
                    for file in &joined {
                        let is_dense = self.merges == Merges::Dense;
                        self.git
                            .write_joined(file, is_dense, &self.shape, &mut patch)?;
                    }
                    if !joined.is_empty() && !text.is_empty() {
                        text.push(b'\n');
                    }
                    text.append(&mut patch);
                }
                // Also nothing is set apart from the message.
                parts.push((None, text));
            } else {
                let sides: Vec<Option<ObjectId>> = match (is_merge, self.merges) {
                    (true, Merges::Nothing) => Vec::new(),
                    (true, Merges::Each) => parents.iter().copied().map(Some).collect(),
                    _ => vec![parents.first().copied()],
                };
                for parent in sides {
                    let old = parent.map(|id| self.git.info(id)).transpose()?;
                    let old = Source::Tree(old.map(|info| info.tree));
                    let new = Source::Tree(Some(info.tree));
                    let pairs = self.git.compare(old, new, &mut filter)?;
                    let pairs = self.renamed(pairs, old)?;
                    let pairs = self.git.select(pairs, &self.shape)?;
                    if pairs.is_empty() {
                        continue;
                    }
                    let mut text = Vec::new();
                    self.git.show(&pairs, &self.shape, indent, &mut text)?;
                    let from = parent.filter(|_| is_merge && self.merges == Merges::Each);
                    parts.push((from, text));
                }
            }
            if self.hides_empty && parts.is_empty() {
                return Ok(false);
            }
        }
        let is_each = parts.iter().any(|(from, _)| from.is_some());
        if !is_each {
            let text = parts.pop().map(|(_, text)| text);
            self.show_part(reached, mark, None, entry, text, out)?;
            return Ok(true);
        }
        for (from, text) in parts {
            self.show_part(reached, mark, from, entry, Some(text), out)?;
        }
        Ok(true)
    }

    fn renamed(
        &self,
        pairs: Vec<crate::changes::Pair>,
        old: Source,
    ) -> Result<Vec<crate::changes::Pair>> {
        match &self.shape.renames {
            Some(renames) => self.git.find_renames(pairs, old, renames),
            None => Ok(pairs),
        }
    }

    fn show_part(
        &mut self,
        reached: &Reached,
        mark: &str,
        from: Option<ObjectId>,
        entry: Option<&Entry>,
        text: Option<Vec<u8>>,
        out: &mut Vec<u8>,
    ) -> Result {
        if self.has_shown && !self.pretty.is_terminated {
            if let Some(graph) = &mut self.graph {
                out.extend_from_slice(graph.padding_line().as_bytes());
            }
            out.push(if self.shape.ends_with_null {
                b'\0'
            } else {
                b'\n'
            });
        }
        self.has_shown = true;
        let mut message = Vec::new();
        self.pretty
            .write(reached, mark, from, entry, &mut message)?;
        if self.shape.ends_with_null && self.pretty.is_terminated && message.ends_with(b"\n") {
            message.pop();
            message.push(b'\0');
        }
        match &mut self.graph {
            Some(graph) => graph.add_message(&message, out),
            None => out.extend_from_slice(&message),
        }
        let Some(mut text) = text else {
            return Ok(());
        };
        let is_joined = matches!(self.merges, Merges::Dense | Merges::Combined)
            && self.git.info(reached.id)?.parents.len() > 1;
        if (self.pretty.layout != Layout::Oneline || is_joined) && !self.pretty.is_empty() {
            let line: &[u8] = match self.shape.stat && self.shape.patch && !is_joined {
                true => b"---\n",
                false => b"\n",
            };
            text.splice(..0, line.iter().copied());
            if !message.ends_with(b"\n") && !message.is_empty() && !self.shape.ends_with_null {
                out.push(b'\n');
            }
        }
        match &mut self.graph {
            Some(graph) => graph.add_text(&text, out),
            None => out.extend_from_slice(&text),
        }
        Ok(())
    }
}

/// Reads the options and gives the commits to begin with.
pub fn start(git: &Git, words: &Words) -> Result<(Vec<Tip>, Vec<String>)> {
    let (mut tips, paths) = git.split_words(words)?;
    let names_some = ["all", "branches", "tags", "remotes", "glob"];
    if tips.is_empty() && !names_some.iter().any(|name| words.has(name)) {
        let head = git.head()?;
        let Some(id) = head.id() else {
            let crate::repository::Head::Branch(name, _) = head else {
                return fatal("bad default revision 'HEAD'");
            };
            return fatal(format!(
                "your current branch '{name}' does not have any commits yet"
            ));
        };
        tips.push(Tip {
            word: "HEAD".into(),
            id,
            is_hidden: false,
            is_right: false,
        });
    }
    Ok((tips, paths))
}

fn number(words: &Words, name: &str) -> Result<Option<usize>> {
    match words.value(name) {
        // A negative number is no limit.
        Some(text) => match text.parse::<i64>() {
            Ok(number) => Ok(usize::try_from(number).ok()),
            Err(_) => fatal(format!("'{text}': not an integer")),
        },
        None => Ok(None),
    }
}

/// Goes through the commits that are asked for, in their order.
pub fn each(
    git: &Git,
    words: &Words,
    tips: &[Tip],
    patterns: &[BString],
    mut graph: Option<Graph>,
    mut show: impl FnMut(&Reached, &str, Option<Graph>) -> Result<(bool, Option<Graph>)>,
) -> Result {
    let wanted = Wanted::read(words)?;
    let mut limit = number(words, "max-count")?.unwrap_or(usize::MAX);
    let mut skip = number(words, "skip")?.unwrap_or(0);
    let is_reversed = words.has("reverse");
    if is_reversed && graph.is_some() {
        return fatal("options '--reverse' and '--graph' cannot be used together");
    }
    let mut commits = [Vec::new(), Vec::new()];
    for tip in tips {
        let id = git.peel(tip.id)?;
        if git.kind(id)? == Kind::Commit {
            commits[usize::from(tip.is_hidden)].push(id);
        }
    }
    let [shown, hidden] = commits;
    let mut filter = Filter::new(git, patterns)?;
    let mut left = Vec::new();
    let right: Vec<ObjectId> = tips
        .iter()
        .filter(|tip| tip.is_right)
        .map(|tip| tip.id)
        .collect();
    if !right.is_empty()
        && (words.has("left-right") || words.has("left-only") || words.has("right-only"))
    {
        // What the second one does not reach is on the left.
        let mut all = Filter::new(git, &[])?;
        let mut walk = Walk::new(git, &mut all)?;
        walk.start(&shown, &right)?;
        while let Some(reached) = walk.next()? {
            left.push(reached.id);
        }
    }
    let mut walk = Walk::new(git, &mut filter)?;
    walk.order = if words.has("date-order") || words.has("author-date-order") {
        Order::Date
    } else if words.has("topo-order") || graph.is_some() {
        Order::Topology
    } else {
        Order::Found
    };
    walk.first_parent = words.has("first-parent");
    walk.is_full = words.has("full-history");
    walk.needs_parents = graph.is_some() || words.has("parents") || words.has("children");
    walk.since = time_of(words, ["since", "after"])?;
    let mut next: Box<dyn FnMut() -> Result<Option<Reached>>> = if words.has("no-walk") {
        let mut list = Vec::new();
        for id in shown {
            let info = git.info(id)?;
            list.push(Reached {
                id,
                parents: info.parents,
                time: info.time,
            });
        }
        if words.value("no-walk") != Some("unsorted") {
            list.sort_by_key(|reached| std::cmp::Reverse(reached.time));
        }
        let mut list = list.into_iter();
        Box::new(move || Ok(list.next()))
    } else {
        walk.start(&shown, &hidden)?;
        Box::new(move || walk.next())
    };
    let mark = |id: &ObjectId| match (
        right.is_empty() || left.is_empty() && !words.has("left-right"),
        left.contains(id),
    ) {
        (true, _) => "",
        (_, true) => "<",
        _ => ">",
    };
    let is_wanted = |reached: &Reached| -> Result<bool> {
        let is_left = left.contains(&reached.id);
        if words.has("left-only") && !is_left || words.has("right-only") && is_left {
            return Ok(false);
        }
        wanted.includes(git, reached)
    };
    let mut late = Vec::new();
    while limit > 0 {
        let Some(reached) = next()? else {
            break;
        };
        if !is_wanted(&reached)? {
            // The lines of a graph go on through a commit that is not shown.
            continue;
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if is_reversed {
            late.push(reached);
            limit -= 1;
            continue;
        }
        if let Some(graph) = &mut graph {
            graph.update(reached.id, reached.parents.clone());
        }
        let sign = if words.has("left-right") {
            mark(&reached.id)
        } else {
            ""
        };
        let (is_shown, back) = show(&reached, sign, graph.take())?;
        graph = back;
        limit -= usize::from(is_shown);
    }
    for reached in late.iter().rev() {
        let sign = if words.has("left-right") {
            mark(&reached.id)
        } else {
            ""
        };
        show(reached, sign, None)?;
    }
    Ok(())
}

pub fn log(words: &[String]) -> Result {
    let words = LOG.read(words)?;
    run_log(&words, "HEAD")
}

pub fn run_log(words: &Words, default: &str) -> Result {
    let git = Git::open()?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut log = Log::new(&git, words, false)?;
    if words.has("walk-reflogs") {
        let name = words.operands.first().map_or(default, String::as_str);
        return show_entries(&git, words, &mut log, name, &mut out);
    }
    let (tips, paths) = start(&git, words)?;
    let patterns = git.patterns(&paths)?;
    if !words.has("full-diff") {
        log.patterns.clone_from(&patterns);
    }
    let color = log.pretty.color;
    let graph = words.has("graph").then(|| Graph::new(color));
    log.graph = None;
    if words.has("L") {
        return trace(&git, words, &tips, &mut log, &mut out);
    }
    if words.has("follow") {
        if patterns.len() != 1 {
            return fatal("--follow requires exactly one pathspec");
        }
        return follow(
            &git,
            words,
            &tips,
            &mut log,
            &git.name(&paths[0])?,
            &mut out,
        );
    }
    each(
        &git,
        words,
        &tips,
        &patterns,
        graph,
        |reached, mark, graph| {
            log.graph = graph;
            let mut text = Vec::new();
            let is_shown = log.show(reached, mark, None, &mut text)?;
            out.write_all(&text)?;
            Ok((is_shown, log.graph.take()))
        },
    )?;
    // Separated commits end with a line, too.
    if let (Layout::Custom(_), false, true) =
        (&log.pretty.layout, log.pretty.is_terminated, log.has_shown)
    {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            out.write_all(b"\n")?;
        }
    }
    out.flush()?;
    Ok(())
}

/// Shows the history of some lines.
fn trace(
    git: &Git,
    words: &Words,
    tips: &[Tip],
    log: &mut Log<'_>,
    out: &mut impl Write,
) -> Result {
    let mut traced = std::collections::HashMap::new();
    let values: Vec<&str> = words.values("L").collect();
    if let Some(tip) = tips.iter().find(|tip| !tip.is_hidden) {
        let id = git.peel(tip.id)?;
        traced.insert(id, git.traced(&values, id)?);
    }
    let mut left = number(words, "max-count")?.unwrap_or(usize::MAX);
    let mut plain = words.clone();
    plain.options.retain(|given| given.name != "max-count");
    each(git, &plain, tips, &[], None, |reached, mark, _| {
        if left == 0 || traced.is_empty() {
            return Ok((false, None));
        }
        let Some(patch) = git.trace(&mut traced, reached.id, &log.shape)? else {
            return Ok((false, None));
        };
        let mut text = Vec::new();
        let mut patch = Some(patch).filter(|_| !words.has("no-patch"));
        if log.pretty.layout == Layout::Oneline
            && let Some(patch) = &mut patch
        {
            patch.insert(0, b'\n');
        }
        log.show_part(reached, mark, None, None, patch, &mut text)?;
        out.write_all(&text)?;
        left -= 1;
        Ok((true, None))
    })?;
    out.flush()?;
    Ok(())
}

/// Shows the history of one file, also under the names that it had before.
fn follow(
    git: &Git,
    words: &Words,
    tips: &[Tip],
    log: &mut Log<'_>,
    name: &BString,
    out: &mut impl Write,
) -> Result {
    let mut name = name.clone();
    let mut left = number(words, "max-count")?.unwrap_or(usize::MAX);
    let mut plain = words.clone();
    plain.options.retain(|given| given.name != "max-count");
    each(git, &plain, tips, &[], None, |reached, mark, _| {
        let info = git.info(reached.id)?;
        if left == 0 || info.parents.len() > 1 {
            return Ok((false, None));
        }
        let old = info.parents.first().map(|id| git.info(*id)).transpose()?;
        let old = Source::Tree(old.map(|info| info.tree));
        let mut all = Filter::new(git, &[])?;
        let pairs = git.compare(old, Source::Tree(Some(info.tree)), &mut all)?;
        let Some(pair) = pairs.iter().find(|pair| pair.path() == name.as_bstr()) else {
            return Ok((false, None));
        };
        let mut shown = pair.clone();
        if pair.letter() == 'A' {
            let renames = Renames {
                copies: Copies::No,
                ..Renames::default()
            };
            let found = git.find_renames(pairs.clone(), old, &renames)?;
            if let Some(pair) = found.into_iter().find(|pair| pair.path() == name.as_bstr()) {
                shown = pair;
            }
        }
        let mut text = Vec::new();
        log.show_followed(reached, mark, &shown, &mut text)?;
        out.write_all(&text)?;
        if let Some(old) = &shown.old {
            name.clone_from(&old.path);
        }
        left -= 1;
        Ok((true, None))
    })?;
    out.flush()?;
    Ok(())
}

impl Log<'_> {
    fn show_followed(
        &mut self,
        reached: &Reached,
        mark: &str,
        pair: &crate::changes::Pair,
        out: &mut Vec<u8>,
    ) -> Result {
        let mut text = None;
        if self.shape.patch || self.shape.has_list() {
            let mut shown = Vec::new();
            self.git
                .show(std::slice::from_ref(pair), &self.shape, 0, &mut shown)?;
            text = Some(shown);
        }
        self.show_part(reached, mark, None, None, text, out)
    }
}

/// Shows where a reference was before, for `git log -g` and `git reflog`.
fn show_entries(
    git: &Git,
    words: &Words,
    log: &mut Log<'_>,
    name: &str,
    out: &mut impl Write,
) -> Result {
    let (name, _) = name.split_once("@{").unwrap_or((name, ""));
    let limit = number(words, "max-count")?.unwrap_or(usize::MAX);
    let skip = number(words, "skip")?.unwrap_or(0);
    let wanted = Wanted::read(words)?;
    let shows_date = words.value("date").is_some();
    // Branches here are called as they were asked for, others by their complete names.
    let is_there = |full: String| git.repo.common_dir().join("logs").join(full).exists();
    let full = ["refs/tags/", "refs/remotes/"].map(|start| format!("{start}{name}"));
    let full = match is_there(name.to_owned()) || is_there(format!("refs/heads/{name}")) {
        true => None,
        false => full.into_iter().find(|full| is_there(full.clone())),
    };
    let title = full.as_deref().unwrap_or(name);
    let mut shown = 0;
    for (at, (id, entry)) in git.entries_of(name)?.into_iter().enumerate().skip(skip) {
        if shown == limit {
            break;
        }
        let Ok(info) = git.info(id) else {
            continue;
        };
        let reached = Reached {
            id,
            parents: info.parents,
            time: info.time,
        };
        if !wanted.includes(git, &reached)? {
            continue;
        }
        let place = match (&entry.person, shows_date) {
            (Some(person), true) => log.pretty.dates.show(person.time, person.zone),
            _ => at.to_string(),
        };
        let entry = Entry {
            name: format!("{title}@{{{place}}}"),
            ..entry
        };
        let mut text = Vec::new();
        log.show(&reached, "", Some(&entry), &mut text)?;
        out.write_all(&text)?;
        shown += 1;
    }
    out.flush()?;
    Ok(())
}

impl Git {
    /// Where a reference was, the last place first.
    pub fn entries_of(&self, name: &str) -> Result<Vec<(ObjectId, Entry)>> {
        let places = ["", "refs/", "refs/heads/", "refs/tags/", "refs/remotes/"];
        let is_shared = |full: &str| full.starts_with("refs/");
        let text = places.iter().find_map(|start| {
            let full = format!("{start}{name}");
            let root = match is_shared(&full) {
                true => self.repo.common_dir(),
                false => self.repo.git_dir(),
            };
            std::fs::read(root.join("logs").join(&full)).ok()
        });
        let Some(text) = text else {
            return match self.find(name) {
                Some(_) => Ok(Vec::new()),
                None => fatal(crate::revisions::unknown(self, name)),
            };
        };
        let mut found = Vec::new();
        for line in text.lines().rev() {
            let (facts, message) = line.split_once_str("\t").unwrap_or((line, b""));
            let Some(id) = facts.get(41..81).and_then(|id| ObjectId::from_hex(id).ok()) else {
                continue;
            };
            let person = Person::read(facts[81..].trim_start().as_bstr());
            let entry = Entry {
                name: name.to_owned(),
                message: message.into(),
                person: Some(person),
            };
            found.push((id, entry));
        }
        Ok(found)
    }
}

pub fn show(words: &[String]) -> Result {
    let mut words = LOG.read(words)?;
    let git = Git::open()?;
    let mut log = Log::new(&git, &words, true)?;
    let (tips, paths) = start(&git, &words)?;
    log.patterns = git.patterns(&paths)?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if tips.iter().any(|tip| tip.is_hidden) {
        words.options.retain(|given| given.name != "no-walk");
        let patterns = log.patterns.clone();
        each(&git, &words, &tips, &patterns, None, |reached, mark, _| {
            let mut text = Vec::new();
            let is_shown = log.show(reached, mark, None, &mut text)?;
            out.write_all(&text)?;
            Ok((is_shown, None))
        })?;
        out.flush()?;
        return Ok(());
    }
    for tip in tips {
        let mut id = tip.id;
        let mut text = Vec::new();
        loop {
            let object = git.repo.find_object(id)?;
            match object.kind {
                Kind::Blob => {
                    text.extend_from_slice(&object.data);
                    break;
                }
                Kind::Tree => {
                    if log.has_shown {
                        text.push(b'\n');
                    }
                    log.has_shown = true;
                    let title = log.pretty_line(&format!("tree {}", tip.word));
                    writeln!(text, "{title}\n")?;
                    for entry in object.into_tree().decode()?.entries {
                        let end = if entry.mode.is_tree() { "/" } else { "" };
                        writeln!(text, "{}{end}", entry.filename)?;
                    }
                    break;
                }
                Kind::Commit => {
                    let info = git.info(id)?;
                    let reached = Reached {
                        id,
                        parents: info.parents,
                        time: info.time,
                    };
                    let mut shown = Vec::new();
                    log.show(&reached, "", None, &mut shown)?;
                    text.append(&mut shown);
                    break;
                }
                Kind::Tag => {
                    if log.has_shown {
                        text.push(b'\n');
                    }
                    log.has_shown = true;
                    let tag = object.data.as_bstr();
                    let (head, message) = tag.split_once_str("\n\n").unwrap_or((tag, b""));
                    let field = |name: &str| {
                        let mut lines = head.lines();
                        lines.find_map(|line| line.strip_prefix(name.as_bytes()))
                    };
                    let name = field("tag ").unwrap_or_default().as_bstr();
                    writeln!(text, "{}", log.pretty_line(&format!("tag {name}")))?;
                    if let Some(tagger) = field("tagger ") {
                        let person = Person::read(tagger.as_bstr());
                        writeln!(text, "Tagger: {} <{}>", person.name, person.email)?;
                        let date = log.pretty.dates.show(person.time, person.zone);
                        writeln!(text, "Date:   {date}")?;
                    }
                    text.push(b'\n');
                    text.extend_from_slice(message);
                    let target = field("object ").unwrap_or_default();
                    id = match ObjectId::from_hex(target) {
                        Ok(id) => id,
                        Err(_) => return fatal(format!("bad tag {name}")),
                    };
                }
            }
        }
        out.write_all(&text)?;
    }
    out.flush()?;
    Ok(())
}

impl Log<'_> {
    fn pretty_line(&self, text: &str) -> String {
        match self.pretty.color {
            true => format!("{}{text}\x1b[m", crate::patch::YELLOW),
            false => text.to_owned(),
        }
    }
}

pub fn rev_list(words: &[String]) -> Result {
    let words = REV_LIST.read(words)?;
    let git = Git::open()?;
    let (tips, paths) = git.split_words(&words)?;
    let names_some = ["all", "branches", "tags", "remotes", "glob"];
    if tips.is_empty() {
        return match names_some.iter().any(|name| words.has(name)) {
            true => Ok(()),
            false => Err(REV_LIST.wrong("")),
        };
    }
    let mut log = Log::new(&git, &words, false)?;
    let patterns = git.patterns(&paths)?;
    let has_format = ["pretty", "format", "oneline"]
        .iter()
        .any(|name| words.has(name));
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut counts = [0usize; 2];
    let counts_only = words.has("count");
    let mut commits = Vec::new();
    each(&git, &words, &tips, &patterns, None, |reached, mark, _| {
        counts[usize::from(mark == "<")] += 1;
        commits.push(reached.id);
        if counts_only {
            return Ok((true, None));
        }
        let mut line = format!("{mark}{}", log.pretty.id(reached.id));
        if words.has("timestamp") {
            line = format!("{} {line}", reached.time);
        }
        if words.has("parents") {
            for parent in &reached.parents {
                line += &format!(" {parent}");
            }
        }
        if !has_format {
            writeln!(out, "{line}")?;
            return Ok((true, None));
        }
        let mut text = Vec::new();
        if matches!(log.pretty.layout, Layout::Custom(_)) {
            writeln!(text, "commit {line}")?;
        }
        log.has_shown = false;
        log.show(reached, mark, None, &mut text)?;
        if !matches!(log.pretty.layout, Layout::Custom(_) | Layout::Oneline) {
            text.push(b'\n');
        }
        out.write_all(&text)?;
        Ok((true, None))
    })?;
    if counts_only {
        match words.has("left-right") {
            true => writeln!(out, "{}\t{}", counts[1], counts[0])?,
            false => writeln!(out, "{}", counts[0] + counts[1])?,
        }
    } else if words.has("objects") {
        let hidden: Vec<ObjectId> = tips
            .iter()
            .filter(|tip| tip.is_hidden)
            .map(|tip| git.peel(tip.id))
            .collect::<Result<_>>()?;
        for (id, name) in git.objects_of(&commits, &hidden)? {
            writeln!(out, "{id} {name}")?;
        }
    }
    out.flush()?;
    Ok(())
}

impl Git {
    /// The trees and files that only some commits need, with the name of each.
    pub fn objects_of(
        &self,
        commits: &[ObjectId],
        hidden: &[ObjectId],
    ) -> Result<Vec<(ObjectId, BString)>> {
        let mut seen = std::collections::HashSet::new();
        let mut found = Vec::new();
        for id in hidden {
            self.collect(
                self.info(*id)?.tree,
                &BString::default(),
                &mut seen,
                &mut Vec::new(),
            )?;
        }
        for id in commits {
            // What a parent has already is not needed.
            self.collect(
                self.info(*id)?.tree,
                &BString::default(),
                &mut seen,
                &mut found,
            )?;
        }
        Ok(found)
    }

    fn collect(
        &self,
        tree: ObjectId,
        name: &BString,
        seen: &mut std::collections::HashSet<ObjectId>,
        found: &mut Vec<(ObjectId, BString)>,
    ) -> Result {
        if !seen.insert(tree) {
            return Ok(());
        }
        found.push((tree, name.clone()));
        let object = self.repo.find_tree(tree)?;
        for entry in object.decode()?.entries {
            let mut path = name.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(entry.filename);
            let id = entry.oid.to_owned();
            if entry.mode.is_tree() {
                self.collect(id, &path, seen, found)?;
            } else if !entry.mode.is_commit() && seen.insert(id) {
                found.push((id, path));
            }
        }
        Ok(())
    }
}

const SHORTLOG: Known = Known {
    usage: "git shortlog [<options>] [<revision-range>] [[--] <path>...]
   or: git log --pretty=short | git shortlog [<options>]",
    options: "n/numbered s/summary e/email c/committer /!group= /!format= w? /no-merges /merges \
              /!since= /!after= /!until= /!before= /!author= /!grep= /all /branches? /tags? \
              /remotes? #/!max-count= /!max-count= /first-parent",
    style: Style::Usual,
};

/// A title without the `[PATCH 1/2]` before it.
pub fn listed_title(title: &gix::bstr::BStr) -> &gix::bstr::BStr {
    let end = title
        .find_byte(b']')
        .filter(|_| title.starts_with(b"[PATCH"));
    title[end.map_or(0, |end| end + 1)..].trim_start().as_bstr()
}

pub fn shortlog(words: &[String]) -> Result {
    use std::io::{IsTerminal, Read};
    let words = SHORTLOG.read(words)?;
    let mut by_person: BTreeMap<Vec<u8>, Vec<BString>> = BTreeMap::new();
    let git = Git::open();
    let names_some = ["all", "branches", "tags", "remotes"];
    let reads_input = words.operands.is_empty()
        && !names_some.iter().any(|name| words.has(name))
        && !std::io::stdin().is_terminal();
    let field = if words.has("committer") {
        "Commit: "
    } else {
        "Author: "
    };
    if reads_input {
        let mut text = Vec::new();
        std::io::stdin().read_to_end(&mut text)?;
        let mut person = None;
        let mut has_title = false;
        for line in text.lines() {
            if let Some(name) = line.strip_prefix(field.as_bytes()) {
                (person, has_title) = (Some(name.to_vec()), false);
            } else if let Some(title) = line.strip_prefix(b"    ")
                && !has_title
                && let Some(person) = &person
            {
                has_title = true;
                let shown = Person::read(person.as_bstr());
                let name = match words.has("email") {
                    true => format!("{} <{}>", shown.name, shown.email).into_bytes(),
                    false => shown.name.to_vec(),
                };
                by_person
                    .entry(name)
                    .or_default()
                    .push(listed_title(title.trim().as_bstr()).to_owned());
            }
        }
    } else {
        let git = git?;
        let (tips, paths) = start(&git, &words)?;
        let patterns = git.patterns(&paths)?;
        let log = Log::new(&git, &words, false)?;
        each(&git, &words, &tips, &patterns, None, |reached, _, _| {
            let commit = git.read_commit(reached.id)?;
            let person = match words.has("committer") {
                true => &commit.committer,
                false => &commit.author,
            };
            let person = log.pretty.known(person);
            let name = match words.has("email") {
                true => format!("{} <{}>", person.name, person.email).into_bytes(),
                false => person.name.to_vec(),
            };
            let (title, _) = crate::revisions::title_and_body(commit.message.as_bstr());
            by_person
                .entry(name)
                .or_default()
                .push(listed_title(title.as_bstr()).to_owned());
            Ok((true, None))
        })?;
    }
    let mut people: Vec<_> = by_person.into_iter().collect();
    if words.has("numbered") {
        people.sort_by_key(|(_, titles)| std::cmp::Reverse(titles.len()));
    }
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for (name, titles) in people {
        if words.has("summary") {
            writeln!(out, "{:6}\t{}", titles.len(), name.as_bstr())?;
            continue;
        }
        writeln!(out, "{} ({}):", name.as_bstr(), titles.len())?;
        for title in titles.iter().rev() {
            writeln!(out, "      {title}")?;
        }
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}
