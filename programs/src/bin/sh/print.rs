//! Writes commands as text, for `declare -f`, `jobs`, and `set -x`.

use std::borrow::Cow;

use crate::{
    state::show,
    syntax::{
        AndOr, Argument, AssignedValue, Assignment, CaseEnd, Command, Descriptor, HereText, Kind,
        List, Pipeline, Redirect, RedirectKind, Simple, Test, TestOperator, TimeFormat, Word,
    },
};

fn word(word: &Word) -> Cow<'_, str> {
    show(&word.source)
}

fn words(list: &[Word]) -> String {
    list.iter().map(word).collect::<Vec<_>>().join(" ")
}

fn indentation(depth: usize) -> String {
    "    ".repeat(depth)
}

pub fn assignment(assignment: &Assignment) -> String {
    let index = assignment
        .index
        .as_ref()
        .map(|index| format!("[{}]", word(index)));
    let sign = if assignment.appends { "+=" } else { "=" };
    let value = match &assignment.value {
        AssignedValue::Text(text) => word(text).into_owned(),
        AssignedValue::Array(values) => {
            let entry = |(key, value): &(Option<(Word, bool)>, Word)| match key {
                Some((key, adds)) => {
                    format!(
                        "[{}]{}{}",
                        word(key),
                        if *adds { "+=" } else { "=" },
                        word(value)
                    )
                }
                None => word(value).into_owned(),
            };
            format!(
                "({})",
                values.iter().map(entry).collect::<Vec<_>>().join(" ")
            )
        }
    };
    format!(
        "{}{}{sign}{value}",
        assignment.name,
        index.unwrap_or_default()
    )
}

pub fn simple(simple: &Simple) -> String {
    let mut parts: Vec<String> = simple.assignments.iter().map(assignment).collect();
    parts.extend(simple.arguments.iter().map(|argument| match argument {
        Argument::Word(text) => word(text).into_owned(),
        Argument::Assignment(value) => assignment(value),
    }));
    parts.join(" ")
}

pub fn test(test_: &Test) -> String {
    match test_ {
        Test::Word(text) => format!("-n {}", word(text)),
        Test::Unary(letter, text) => format!("-{} {}", char::from(*letter), word(text)),
        Test::Not(inside) => format!("! {}", test(inside)),
        Test::And(left, right) => format!("{} && {}", test(left), test(right)),
        Test::Or(left, right) => format!("{} || {}", test(left), test(right)),
        Test::Binary(operator, left, right) => {
            let sign = match operator {
                TestOperator::Matches => "==",
                TestOperator::MatchesNot => "!=",
                TestOperator::MatchesRegex => "=~",
                TestOperator::Before => "<",
                TestOperator::After => ">",
                TestOperator::Other(name) => name,
            };
            format!("{} {sign} {}", word(left), word(right))
        }
    }
}

fn redirect(redirect: &Redirect) -> String {
    let file = match &redirect.file {
        None => String::new(),
        Some(Descriptor::Number(number)) => number.to_string(),
        Some(Descriptor::Variable(name)) => format!("{{{name}}}"),
    };
    let (sign, target) = match &redirect.kind {
        RedirectKind::Read(target) => ("< ", target),
        RedirectKind::Write(target) => ("> ", target),
        RedirectKind::Replace(target) => (">| ", target),
        RedirectKind::Append(target) => (">> ", target),
        RedirectKind::ReadWrite(target) => ("<> ", target),
        RedirectKind::CopyInput(target) => ("<&", target),
        RedirectKind::CopyOutput(target) => (">&", target),
        RedirectKind::Both(target, false) => ("&> ", target),
        RedirectKind::Both(target, true) => ("&>> ", target),
        RedirectKind::Line(target) => ("<<< ", target),
        RedirectKind::Text(here) => {
            let sign = if here.strips_tabs { "<<-" } else { "<<" };
            let delimiter = show(&here.delimiter);
            return match here.is_quoted {
                true => format!("{file}{sign}'{delimiter}'"),
                false => format!("{file}{sign}{delimiter}"),
            };
        }
    };
    format!("{file}{sign}{}", word(target))
}

fn here_texts(command: &Command) -> impl Iterator<Item = &HereText> {
    command
        .redirects
        .iter()
        .filter_map(|redirect| match &redirect.kind {
            RedirectKind::Text(here) => Some(here),
            _ => None,
        })
}

/// The body of a compound command, on lines of its own.
fn body(list: &List, depth: usize) -> String {
    let inside = indentation(depth + 1);
    let mut text = String::new();
    for (index, item) in list.iter().enumerate() {
        text += &inside;
        text += &and_or_at(item, depth + 1);
        let is_end = index + 1 == list.len();
        // After the text of a `<<`, the line has ended already.
        if text.ends_with('\n') {
            continue;
        }
        text += if is_end || item.in_background {
            "\n"
        } else {
            ";\n"
        };
    }
    text
}

fn inline(list: &List, depth: usize) -> String {
    let mut text = String::new();
    for (index, item) in list.iter().enumerate() {
        if index > 0 {
            text += if text.ends_with('&') { " " } else { "; " };
        }
        text += &and_or_at(item, depth);
    }
    text
}

fn closed(list: &List, depth: usize) -> String {
    let text = body(list, depth);
    match text.strip_suffix('\n') {
        Some(rest) if !rest.ends_with('\n') && !rest.ends_with('&') => format!("{rest};\n"),
        _ => text,
    }
}

/// The first part of a `for` or `case`.
pub fn head(command: &Command) -> String {
    let text = self::command(command, 0);
    let len = match &command.kind {
        Kind::Case(..) => text.find('\n'),
        _ => text.find(";\n"),
    };
    text[..len.unwrap_or(text.len())].to_owned()
}

pub fn command(command: &Command, depth: usize) -> String {
    let outside = indentation(depth);
    let mut text = match &command.kind {
        Kind::Simple(inside) => simple(inside),
        Kind::Group(list) => format!("{{ \n{}{outside}}}", body(list, depth)),
        Kind::Subshell(list) => {
            let text = body(list, depth);
            format!("( {} )", text.trim_start().trim_end_matches('\n'))
        }
        Kind::If(branches, otherwise) => {
            let mut text = String::new();
            for (index, (condition, then)) in branches.iter().enumerate() {
                let depth = depth + index;
                let outside = indentation(depth);
                if index > 0 {
                    text += &format!("{}else\n{outside}", indentation(depth - 1));
                }
                text += &format!(
                    "if {}; then\n{}",
                    inline(condition, depth),
                    closed(then, depth)
                );
            }
            let last = depth + branches.len() - 1;
            if let Some(otherwise) = otherwise {
                text += &format!("{}else\n{}", indentation(last), closed(otherwise, last));
            }
            for level in (depth..=last).rev() {
                text += &format!(
                    "{}fi{}",
                    indentation(level),
                    if level > depth { ";\n" } else { "" }
                );
            }
            text
        }
        Kind::Loop(condition, is_until, list) => {
            let name = if *is_until { "until" } else { "while" };
            format!(
                "{name} {}; do\n{}{outside}done",
                inline(condition, depth),
                closed(list, depth)
            )
        }
        Kind::For(name, list, inside) | Kind::Select(name, list, inside) => {
            let kind = if matches!(command.kind, Kind::For(..)) {
                "for"
            } else {
                "select"
            };
            let list = list
                .as_ref()
                .map_or_else(|| String::from("\"$@\""), |list| words(list));
            format!(
                "{kind} {name} in {list};\n{outside}do\n{}{outside}done",
                closed(inside, depth)
            )
        }
        Kind::ForArithmetic(parts, list) => {
            let [start, condition, step] = &**parts;
            let head = [start, condition, step]
                .map(|part| word(part).trim().to_owned())
                .join("; ");
            format!(
                "for (({head}))\n{outside}do\n{}{outside}done",
                closed(list, depth)
            )
        }
        Kind::Case(value, items) => {
            let mut text = format!("case {} in \n", word(value));
            for item in items {
                let patterns: Vec<_> = item.patterns.iter().map(word).collect();
                let end = match item.end {
                    CaseEnd::Stop => ";;",
                    CaseEnd::FallThrough => ";&",
                    CaseEnd::Continue => ";;&",
                };
                let inside = indentation(depth + 1);
                text += &format!(
                    "{inside}{})\n{}{inside}{end}\n",
                    patterns.join(" | "),
                    body(&item.body, depth + 1)
                );
            }
            format!("{text}{outside}esac")
        }
        Kind::Arithmetic(expression) => format!("(({}))", word(expression)),
        Kind::Test(inside) => format!("[[ {} ]]", test(inside)),
        Kind::Function(name, body) => format!(
            "function {name} () \n{outside}{}",
            self::command(body, depth)
        ),
        Kind::Coprocess(name, body) => format!("coproc {name} {}", self::command(body, depth)),
    };
    for item in &command.redirects {
        if !text.is_empty() {
            text.push(' ');
        }
        text += &redirect(item);
    }
    text
}

pub fn pipeline(commands: &[Command]) -> String {
    pipeline_at(commands, 0)
}

fn pipeline_at(commands: &[Command], depth: usize) -> String {
    commands
        .iter()
        .map(|item| command(item, depth))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn whole_pipeline(pipeline: &Pipeline, depth: usize) -> String {
    let time = match pipeline.time {
        Some(TimeFormat::Usual) => "time ",
        Some(TimeFormat::Posix) => "time -p ",
        None => "",
    };
    let sign = if pipeline.is_negated { "! " } else { "" };
    format!("{time}{sign}{}", pipeline_at(&pipeline.commands, depth))
}

/// Without the `&` at the end.
pub fn and_or(item: &AndOr) -> String {
    let mut text = whole_pipeline(&item.first, 0);
    for (is_and, pipeline) in &item.rest {
        text += if *is_and { " && " } else { " || " };
        text += &whole_pipeline(pipeline, 0);
    }
    text
}

fn and_or_at(item: &AndOr, depth: usize) -> String {
    let mut text = whole_pipeline(&item.first, depth);
    for (is_and, pipeline) in &item.rest {
        text += if *is_and { " && " } else { " || " };
        text += &whole_pipeline(pipeline, depth);
    }
    if item.in_background {
        text += " &";
    }
    let commands = item
        .first
        .commands
        .iter()
        .chain(item.rest.iter().flat_map(|(_, next)| &next.commands));
    for here in commands.flat_map(here_texts) {
        let source = here
            .word
            .get()
            .map(|word| show(&word.source))
            .unwrap_or_default();
        text += &format!("\n{source}{}\n", show(&here.delimiter));
    }
    text
}

/// A whole function, as `declare -f` shows it.
pub fn function(name: &str, body: &Command) -> String {
    let text = match &body.kind {
        Kind::Group(_) => command(body, 0),
        _ => format!("{{ \n    {}\n}}", command(body, 1)),
    };
    format!("{name} () \n{text}\n")
}
