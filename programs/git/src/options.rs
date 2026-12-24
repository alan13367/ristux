//! The options about differences, which `git diff`, `git log`, `git show`, and others share.

use gix::{bstr::BString, diff::blob::Algorithm};

use crate::{
    changes::{Copies, Renames},
    inside,
    names::MOST_ALIKE,
    patch::{Pickaxe, Shape, Space, WordStyle},
    repository::Git,
    stop::{Result, Stop, fatal},
    words::Words,
};

/// Adds the options about differences to those of a command.
macro_rules! with_diff_options {
    ($own:literal) => {
        concat!(
            "p/!patch u/!patch s/!no-patch /raw /patch-with-raw /patch-with-stat /stat? ",
            "/numstat /shortstat /summary /compact-summary /name-only /name-status /check ",
            "U/unified= /inter-hunk-context= b/ignore-space-change w/ignore-all-space ",
            "/ignore-space-at-eol /ignore-cr-at-eol /ignore-blank-lines /minimal /patience ",
            "/histogram /diff-algorithm= M/find-renames? C/find-copies? /find-copies-harder ",
            "/no-renames l= W/function-context /full-index /abbrev? /binary a/text ",
            "/src-prefix= /dst-prefix= /no-prefix /default-prefix R z /color? /word-diff? ",
            "/word-diff-regex= /color-words? /color-moved? /stat-width= /stat-name-width= ",
            "/stat-graph-width= /stat-count= /diff-filter= S= G= /pickaxe-all /pickaxe-regex ",
            "/relative? /exit-code /quiet /ext-diff /textconv /ignore-submodules? /submodule? ",
            "/indent-heuristic B/break-rewrites? D/irreversible-delete ",
            $own
        )
    };
}
pub(crate) use with_diff_options;

fn number(name: &str, value: &str) -> Result<usize> {
    value
        .parse()
        .map_err(|_| Stop::Error(format!("option `{name}' expects a numerical value"), 129))
}

/// A score such as `90%`, `9` for 0.9, or `0.5`.
fn score(text: &str) -> Option<u32> {
    let most = f64::from(MOST_ALIKE);
    let part = match text.strip_suffix('%') {
        Some(percent) => percent.parse::<f64>().ok()? / 100.0,
        None if text.contains('.') => text.parse().ok()?,
        None => format!("0.{text}").parse().ok()?,
    };
    Some((part.clamp(0.0, 1.0) * most) as u32)
}

pub fn wants_color(git: &Git, asked: Option<Option<&str>>, setting: &str) -> Result<bool> {
    let from_setting = || git.setting(setting).or_else(|| git.setting("color.ui"));
    let when = match asked {
        Some(value) => value.unwrap_or("always").to_owned(),
        None => from_setting().unwrap_or_else(|| "auto".into()),
    };
    Ok(match when.as_str() {
        "always" => true,
        "never" | "false" => false,
        "auto" | "true" => {
            use std::io::IsTerminal;
            let is_dumb = std::env::var("TERM").is_ok_and(|term| term == "dumb");
            std::io::stdout().is_terminal() && !is_dumb
        }
        _ => {
            return Err(Stop::Error(
                "option `color' expects \"always\", \"auto\", or \"never\"".into(),
                129,
            ));
        }
    })
}

impl Shape {
    /// Reads the options about differences and the settings that belong to them.
    pub fn read(git: &Git, words: &Words) -> Result<Self> {
        let asked = words.state("color").map(|is_on| match is_on {
            true => words.value("color"),
            false => Some("never"),
        });
        let mut shape = Self {
            color: wants_color(git, asked, "color.diff")?,
            context: git
                .setting("diff.context")
                .and_then(|text| text.parse().ok())
                .unwrap_or(3),
            ..Self::default()
        };
        if git.flag("diff.noprefix", false) {
            (shape.old_prefix, shape.new_prefix) = (String::new(), String::new());
        }
        let algorithm_of = |name: &str| match name {
            "myers" | "default" => Some(Algorithm::Myers),
            "minimal" => Some(Algorithm::MyersMinimal),
            "patience" | "histogram" => Some(Algorithm::Histogram),
            _ => None,
        };
        if let Some(name) = git.setting("diff.algorithm")
            && let Some(algorithm) = algorithm_of(&name)
        {
            shape.algorithm = algorithm;
        }
        match git.setting("diff.renames").as_deref() {
            Some("false" | "no" | "off" | "0") => shape.renames = None,
            Some("copies" | "copy") => {
                shape.renames = Some(Renames {
                    copies: Copies::OfChanged,
                    ..Renames::default()
                });
            }
            _ => {}
        }
        if let Some(word) = git.setting("diff.submodule") {
            shape.modules = inside::Form::read(Some(&word)).unwrap_or_default();
        }
        let mut is_pattern = false;
        for given in &words.options {
            let value = given.value.as_deref();
            let is_on = given.is_on;
            match given.name {
                "patch" => shape.patch = true,
                "submodule" => match inside::Form::read(value) {
                    Some(form) => shape.modules = form,
                    None => {
                        return Err(Stop::Error(
                            format!(
                                "failed to parse --submodule option parameter: '{}'",
                                value.unwrap_or_default()
                            ),
                            129,
                        ));
                    }
                },
                "ignore-submodules" => git.ignores.set(Some(inside::Ignored::read(value)?)),
                "no-patch" => {
                    let empty = Self::default();
                    (shape.patch, shape.raw, shape.stat) = (false, false, false);
                    (shape.numstat, shape.shortstat) = (false, false);
                    (shape.name_only, shape.name_status) = (empty.name_only, empty.name_status);
                    shape.summary = false;
                }
                "raw" => shape.raw = is_on,
                "patch-with-raw" => (shape.patch, shape.raw) = (true, true),
                "patch-with-stat" => (shape.patch, shape.stat) = (true, true),
                "stat" => {
                    shape.stat = is_on;
                    let mut sizes = value.unwrap_or_default().split(',');
                    let mut size = || sizes.next().and_then(|size| size.parse().ok());
                    let (width, name, count) = (size(), size(), size());
                    shape.stat_width = width.or(shape.stat_width);
                    shape.stat_name_width = name.or(shape.stat_name_width);
                    shape.stat_count = count.or(shape.stat_count);
                }
                "stat-width" => shape.stat_width = Some(number(given.name, value.unwrap_or(""))?),
                "stat-name-width" => {
                    shape.stat_name_width = Some(number(given.name, value.unwrap_or(""))?);
                }
                "stat-count" => shape.stat_count = Some(number(given.name, value.unwrap_or(""))?),
                "numstat" => shape.numstat = is_on,
                "shortstat" => shape.shortstat = is_on,
                "summary" => shape.summary = is_on,
                "compact-summary" => (shape.stat, shape.summary) = (is_on, is_on),
                "name-only" => shape.name_only = is_on,
                "name-status" => shape.name_status = is_on,
                "check" => shape.check = is_on,
                "unified" => {
                    shape.context = number(given.name, value.unwrap_or(""))?;
                    shape.patch = true;
                }
                "inter-hunk-context" => shape.between = number(given.name, value.unwrap_or(""))?,
                "ignore-space-change" if is_on => shape.space = Space::Amount,
                "ignore-all-space" if is_on => shape.space = Space::All,
                "ignore-space-at-eol" if is_on => shape.space = Space::AtEnd,
                "ignore-space-change" | "ignore-all-space" | "ignore-space-at-eol" => {
                    shape.space = Space::Counts;
                }
                "ignore-cr-at-eol" => shape.ignores_return = is_on,
                "ignore-blank-lines" => shape.ignores_blank_lines = is_on,
                "minimal" => shape.algorithm = Algorithm::MyersMinimal,
                "patience" | "histogram" => shape.algorithm = Algorithm::Histogram,
                "diff-algorithm" => match algorithm_of(value.unwrap_or("")) {
                    Some(algorithm) => shape.algorithm = algorithm,
                    None => {
                        let message = "option diff-algorithm accepts \"myers\", \"minimal\", \
                                       \"patience\" and \"histogram\"";
                        return Err(Stop::Error(message.into(), 129));
                    }
                },
                name @ ("find-renames" | "find-copies" | "find-copies-harder") if is_on => {
                    let mut renames = shape.renames.unwrap_or_default();
                    if let Some(value) = value {
                        renames.least = match score(value) {
                            Some(score) => score,
                            None => {
                                let message = format!("invalid argument to {name}");
                                return Err(Stop::Error(message, 129));
                            }
                        };
                    }
                    renames.copies = match name {
                        "find-renames" => Copies::No,
                        // Asked twice, it looks at all files.
                        "find-copies" if renames.copies == Copies::No => Copies::OfChanged,
                        _ => Copies::OfAll,
                    };
                    shape.renames = Some(renames);
                }
                "find-renames" | "find-copies" => shape.renames = None,
                "no-renames" => shape.renames = (!is_on).then(Renames::default),
                "l" => {
                    if let Some(renames) = &mut shape.renames {
                        renames.limit = match number("l", value.unwrap_or(""))? {
                            0 => usize::MAX.isqrt(),
                            limit => limit,
                        };
                    }
                }
                "function-context" => shape.whole_function = is_on,
                "full-index" => shape.full_index = is_on,
                "abbrev" => match (is_on, value) {
                    (false, _) => shape.abbreviation = Some(40),
                    (_, Some(value)) => {
                        shape.abbreviation = Some(number(given.name, value)?.max(4));
                    }
                    _ => shape.abbreviation = None,
                },
                "binary" => (shape.binary, shape.patch) = (true, true),
                "text" => shape.as_text = is_on,
                "src-prefix" => shape.old_prefix = value.unwrap_or_default().into(),
                "dst-prefix" => shape.new_prefix = value.unwrap_or_default().into(),
                "no-prefix" => (shape.old_prefix, shape.new_prefix) = Default::default(),
                "default-prefix" => {
                    (shape.old_prefix, shape.new_prefix) = ("a/".into(), "b/".into());
                }
                "R" => shape.is_reversed = true,
                "z" => shape.ends_with_null = true,
                "word-diff" => {
                    shape.words = match value.unwrap_or("plain") {
                        _ if !is_on => None,
                        "plain" => Some(WordStyle::Plain),
                        "porcelain" => Some(WordStyle::Porcelain),
                        "color" => {
                            shape.color = true;
                            Some(WordStyle::Color)
                        }
                        "none" => None,
                        other => {
                            let message = format!("bad --word-diff argument: {other}");
                            return Err(Stop::Error(message, 129));
                        }
                    };
                }
                "color-words" => {
                    (shape.words, shape.color) = (Some(WordStyle::Color), true);
                    shape.word_pattern = value.map(str::to_owned).or(shape.word_pattern);
                }
                "word-diff-regex" => {
                    shape.words = shape.words.or(Some(WordStyle::Plain));
                    shape.word_pattern = value.map(str::to_owned);
                }
                "diff-filter" => {
                    let value = value.unwrap_or_default();
                    let is_known =
                        |letter: char| "ACDMRTUXB*".contains(letter.to_ascii_uppercase());
                    if let Some(letter) = value.chars().find(|letter| !is_known(*letter)) {
                        let message =
                            format!("unknown change class '{letter}' in --diff-filter={value}");
                        return Err(Stop::Error(message, 129));
                    }
                    shape.letters += value;
                }
                "S" => shape.pickaxe = Some(Pickaxe::Count(value.unwrap_or("").into())),
                "G" => {
                    let pattern = crate::repository::extended_pattern(value.unwrap_or(""), false)?;
                    shape.pickaxe = Some(Pickaxe::Line(std::rc::Rc::new(pattern)));
                }
                "pickaxe-all" => shape.shows_all_found = is_on,
                "pickaxe-regex" => is_pattern = is_on,
                "relative" => {
                    let top = match value {
                        Some(value) => BString::from(format!("{}/", value.trim_end_matches('/'))),
                        None => git.prefix.clone(),
                    };
                    shape.relative = is_on.then_some(top).filter(|top| !top.is_empty());
                }
                "quiet" => shape.is_quiet = is_on,
                _ => {}
            }
        }
        if is_pattern && let Some(Pickaxe::Count(text)) = &shape.pickaxe {
            let pattern =
                crate::repository::extended_pattern(&String::from_utf8_lossy(text), false)?;
            shape.pickaxe = Some(Pickaxe::Line(std::rc::Rc::new(pattern)));
        }
        if shape.name_only && shape.name_status {
            return fatal(
                "options '--name-only', '--name-status', '--check', and '-s' cannot be used together",
            );
        }
        Ok(shape)
    }

    /// Whether any format was asked for, or that there should be none.
    pub fn is_chosen(&self, words: &Words) -> bool {
        self.patch || self.has_list() || words.has("no-patch")
    }
}
