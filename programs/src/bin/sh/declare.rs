//! `declare` and its relatives, and `unset`.

use std::rc::Rc;

use crate::{
    builtins::Item,
    parse::{is_name, name_len},
    print,
    state::{Flow, Run, Setting, Shell, show},
    syntax::AssignedValue,
    variables::{self, Map, Value},
};

/// What the options ask for: nothing, on, or off.
#[derive(Default)]
struct Wanted {
    list: Option<bool>,
    map: Option<bool>,
    integer: Option<bool>,
    lower: Option<bool>,
    upper: Option<bool>,
    reference: Option<bool>,
    readonly: Option<bool>,
    exported: Option<bool>,
}

pub fn declare(shell: &mut Shell, words: &[Vec<u8>], items: &[Item<'_>]) -> Run {
    let command = words[0].as_slice();
    let mut wanted = Wanted::default();
    let (mut prints, mut functions, mut only_names, mut is_global) = (false, false, false, false);
    let mut at = 1;
    while let Some(word) = words.get(at) {
        let on = match word.first() {
            Some(b'-') if word.len() > 1 => true,
            Some(b'+') if word.len() > 1 && !matches!(command, b"export" | b"readonly") => false,
            _ => break,
        };
        at += 1;
        if word == b"--" {
            break;
        }
        for letter in &word[1..] {
            let target = match (command, letter) {
                (b"export", b'n') => {
                    wanted.exported = Some(false);
                    continue;
                }
                (_, b'p') => {
                    prints = true;
                    continue;
                }
                (_, b'f') => {
                    functions = true;
                    continue;
                }
                (b"readonly", b'a') | (_, b'a') => &mut wanted.list,
                (_, b'A') => &mut wanted.map,
                (b"export" | b"readonly", _) => return Ok(invalid(shell, command, *letter)),
                (_, b'F') => {
                    functions = true;
                    only_names = true;
                    continue;
                }
                (_, b'g') => {
                    is_global = true;
                    continue;
                }
                (_, b'I' | b't') => continue,
                (_, b'i') => &mut wanted.integer,
                (_, b'l') => &mut wanted.lower,
                (_, b'u') => &mut wanted.upper,
                (_, b'n') => &mut wanted.reference,
                (_, b'r') => &mut wanted.readonly,
                (_, b'x') => &mut wanted.exported,
                _ => return Ok(invalid(shell, command, *letter)),
            };
            *target = Some(on);
        }
    }
    match command {
        b"export" => wanted.exported = wanted.exported.or(Some(true)),
        b"readonly" => wanted.readonly = Some(true),
        _ => {}
    }
    let is_local = match command {
        b"local" if !shell.variables.is_in_function() => {
            return Ok(shell.error(command, "can only be used in a function"));
        }
        b"export" | b"readonly" => false,
        _ => shell.variables.is_in_function() && !is_global,
    };
    let rest = &items[at.min(items.len())..];
    if functions {
        return show_functions(shell, command, rest, only_names, &wanted);
    }
    if rest.is_empty() {
        return show_variables(shell, command, &wanted, prints);
    }
    let mut status = 0;
    for item in rest {
        let result = match item {
            Item::Text(text) if prints && matches!(command, b"declare" | b"typeset") => {
                let name = show(text).into_owned();
                shell.variable(&name);
                match shell.variables.exact(&name) {
                    Some(variable) => {
                        let line = variables::declaration(&name, variable);
                        Ok(shell.print(&line))
                    }
                    None => Ok(shell.error(command, &format!("{name}: not found"))),
                }
            }
            Item::Text(text) => declare_text(shell, command, text, &wanted, is_local),
            Item::Assignment(assignment) => {
                // The value can use the variable that the new one hides.
                let value = match &assignment.value {
                    AssignedValue::Text(word) => Some(shell.text(word)?),
                    AssignedValue::Array(_) => None,
                };
                let index = match &assignment.index {
                    Some(index) => Some(shell.text(index)?),
                    None => None,
                };
                declare_one(
                    shell,
                    command,
                    &assignment.name,
                    &wanted,
                    is_local,
                    |shell| {
                        if let Some(value) = value {
                            let key = index
                                .map(|index| shell.key(&assignment.name, &index))
                                .transpose();
                            let assigned = key.and_then(|key| {
                                shell.assign(
                                    &assignment.name,
                                    key.as_ref(),
                                    value,
                                    assignment.appends,
                                )
                            });
                            return assigned.map_err(|message| shell.fail(&message));
                        }
                        let AssignedValue::Array(values) = &assignment.value else {
                            return Ok(());
                        };
                        let old = shell.variables.get(&assignment.name);
                        let is_map = wanted.map == Some(true)
                            || matches!(old.map(|old| &old.value), Some(Value::Map(_)));
                        shell.assign_array(&assignment.name, values, assignment.appends, is_map)
                    },
                )
            }
        };
        match result {
            Ok(code) => status = status.max(code),
            Err(Flow::Discard(code)) => status = status.max(code),
            Err(flow) => return Err(flow),
        }
    }
    Ok(status)
}

fn invalid(shell: &Shell, command: &[u8], letter: u8) -> i32 {
    shell.error(command, &format!("-{}: invalid option", char::from(letter)));
    2
}

/// Declares what is written as a text, such as `"$name=value"`.
fn declare_text(
    shell: &mut Shell,
    command: &[u8],
    text: &[u8],
    wanted: &Wanted,
    is_local: bool,
) -> Run {
    let len = name_len(text);
    let name = show(&text[..len]).into_owned();
    let end = text.iter().position(|byte| *byte == b'=');
    let target = &text[..end.unwrap_or(text.len())];
    let (target, appends) = match target.strip_suffix(b"+").filter(|_| end.is_some()) {
        Some(target) => (target, true),
        None => (target, false),
    };
    let index = match &target[len..] {
        _ if len == 0 => None,
        [] => Some(None),
        [b'[', index @ .., b']'] => Some(Some(index.to_vec())),
        _ => None,
    };
    let Some(index) = index else {
        return Ok(shell.error(
            command,
            &format!("`{}': not a valid identifier", show(text)),
        ));
    };
    let value = end.map(|end| text[end + 1..].to_vec());
    if index.is_some() && value.is_none() {
        return declare_one(shell, command, &name, wanted, is_local, |_| Ok(()));
    }
    declare_one(shell, command, &name, wanted, is_local, |shell| {
        let Some(value) = value else {
            return Ok(());
        };
        let key = index.map(|index| shell.key(&name, &index)).transpose();
        let assigned = key.and_then(|key| shell.assign(&name, key.as_ref(), value, appends));
        assigned.map_err(|message| shell.fail(&message))
    })
}

fn declare_one(
    shell: &mut Shell,
    command: &[u8],
    name: &str,
    wanted: &Wanted,
    is_local: bool,
    assign: impl FnOnce(&mut Shell) -> Run<()>,
) -> Run {
    if is_local {
        let is_readonly = shell
            .variables
            .exact(name)
            .is_some_and(|variable| variable.is_readonly);
        if is_readonly && !shell.variables.is_local(name) {
            return Ok(shell.error(command, &format!("{name}: readonly variable")));
        }
        shell.variables.make_local(name);
        if name == "OPTIND" {
            shell.option_place = (1, 0);
        }
    }
    // `declare -n` is about the variable itself, and not about the one that it names.
    if wanted.reference == Some(true) {
        shell.variables.exact_mut(name).is_reference = false;
        assign(shell)?;
        shell.variables.exact_mut(name).is_reference = true;
        return Ok(0);
    }
    if wanted.reference == Some(false) {
        shell.variables.exact_mut(name).is_reference = false;
    }
    let resolved = shell.variables.resolve(name);
    let variable = shell.variables.exact_mut(&resolved);
    if variable.is_readonly && wanted.readonly == Some(false) {
        return Ok(shell.error(command, &format!("{name}: readonly variable")));
    }
    if wanted.map == Some(true) {
        match &variable.value {
            Value::Map(_) => {}
            Value::Unset => {
                variable.value = Value::Map(Map::default());
                variable.is_bare = true;
            }
            Value::Text(_) | Value::List(_) if matches!(variable.value, Value::Text(_)) => {
                let mut map = Map::default();
                map.set(b"0", variable.text().unwrap_or_default().to_vec());
                variable.value = Value::Map(map);
            }
            _ => {
                return Ok(shell.error(
                    command,
                    &format!("{name}: cannot convert indexed to associative array"),
                ));
            }
        }
    }
    if wanted.list == Some(true) {
        match &mut variable.value {
            Value::Unset => {
                variable.value = Value::List(Default::default());
                variable.is_bare = true;
            }
            Value::Text(text) => variable.value = Value::List([(0, std::mem::take(text))].into()),
            Value::List(_) => {}
            Value::Map(_) => {
                return Ok(shell.error(
                    command,
                    &format!("{name}: cannot convert associative to indexed array"),
                ));
            }
        }
    }
    if let Some(on) = wanted.integer {
        variable.is_integer = on;
    }
    if let Some(on) = wanted.lower {
        variable.is_lower = on;
        variable.is_upper &= !on;
    }
    if let Some(on) = wanted.upper {
        variable.is_upper = on;
        variable.is_lower &= !on;
    }
    if let Some(on) = wanted.exported {
        variable.is_exported = on;
    }
    assign(shell)?;
    if wanted.readonly == Some(true) {
        shell.variables.exact_mut(&resolved).is_readonly = true;
    }
    Ok(0)
}

fn show_functions(
    shell: &mut Shell,
    command: &[u8],
    items: &[Item<'_>],
    only_names: bool,
    wanted: &Wanted,
) -> Run {
    let given: Vec<String> = items
        .iter()
        .map(|item| match item {
            Item::Text(text) => show(text).into_owned(),
            Item::Assignment(assignment) => assignment.name.to_string(),
        })
        .collect();
    let mut names: Vec<String> = shell
        .functions
        .keys()
        .map(|name| name.to_string())
        .collect();
    names.sort();
    let shows_all = given.is_empty();
    let names = if shows_all { names } else { given };
    let mut status = 0;
    let mut text = String::new();
    for name in names {
        match shell.functions.get(&*name) {
            Some(_) if command == b"readonly" => {}
            Some(_) if wanted.exported.is_some() && !shows_all => {
                let name: Rc<str> = name.as_str().into();
                match wanted.exported {
                    Some(true) => shell.exported_functions.insert(name),
                    _ => shell.exported_functions.remove(&name),
                };
            }
            Some(_) if only_names && shows_all => {
                let sign = if shell.exported_functions.contains(&*name) {
                    "x"
                } else {
                    ""
                };
                text += &format!("declare -f{sign} {name}\n");
            }
            Some(_) if only_names => text += &format!("{name}\n"),
            Some((body, _)) => text += &print::function(&name, body),
            None => status = 1,
        }
    }
    shell.print(text.as_bytes());
    Ok(status)
}

fn show_variables(shell: &mut Shell, command: &[u8], wanted: &Wanted, prints: bool) -> Run {
    let mut text = Vec::new();
    shell.refresh_all();
    for name in shell.variables.names() {
        let Some(variable) = shell.variables.exact(&name) else {
            continue;
        };
        let is = |wanted: Option<bool>, is_so: bool| wanted.is_none_or(|wanted| wanted == is_so);
        let is_wanted = is(wanted.list, matches!(variable.value, Value::List(_)))
            && is(wanted.map, matches!(variable.value, Value::Map(_)))
            && is(wanted.integer, variable.is_integer)
            && is(wanted.exported, variable.is_exported)
            && is(wanted.readonly, variable.is_readonly)
            && is(wanted.reference, variable.is_reference)
            && is(wanted.lower, variable.is_lower)
            && is(wanted.upper, variable.is_upper);
        if !is_wanted || command == b"local" && !shell.variables.is_local(&name) {
            continue;
        }
        let has_options = prints
            || command == b"local"
            || wanted.list.is_some()
            || wanted.map.is_some()
            || wanted.integer.is_some();
        let has_options = has_options || wanted.exported.is_some() || wanted.readonly.is_some();
        match has_options
            || wanted.reference.is_some()
            || wanted.lower.is_some()
            || wanted.upper.is_some()
        {
            true => text.extend(variables::declaration(&name, variable)),
            false if matches!(variable.value, Value::Unset) => {}
            false => {
                let line = [
                    name.as_bytes(),
                    b"=",
                    &variables::value_text(&variable.value),
                    b"\n",
                ]
                .concat();
                text.extend(line);
            }
        }
    }
    if shell.is(Setting::Posix) && command == b"export" {
        let old = show(&text).replace("declare -x ", "export ");
        text = old.into_bytes();
    }
    Ok(shell.print(&text))
}

pub fn unset(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "fvn")?;
    let mut status = 0;
    for word in &words[options.len..] {
        if options.has('f') {
            shell.functions.remove(&*show(word));
            continue;
        }
        let Some((name, index)) = shell.target(word)? else {
            if !options.has('v') && shell.functions.remove(&*show(word)).is_some() {
                continue;
            }
            if options.has('v') {
                status = shell.error(
                    b"unset",
                    &format!("`{}': not a valid identifier", show(word)),
                );
            }
            continue;
        };
        let resolved = if options.has('n') {
            name.clone()
        } else {
            shell.variables.resolve(&name)
        };
        let old = shell.variables.exact(&resolved);
        if old.is_some_and(|old| old.is_readonly) {
            status = shell.error(
                b"unset",
                &format!("{resolved}: cannot unset: readonly variable"),
            );
            continue;
        }
        if old.is_none() && !options.has('v') && index.is_none() {
            shell.functions.remove(&name);
            continue;
        }
        let Some(index) = index else {
            debug_assert!(is_name(resolved.as_bytes()));
            shell.variables.unset(&resolved);
            continue;
        };
        let is_map = matches!(old.map(|old| &old.value), Some(Value::Map(_)));
        if matches!(index.as_slice(), b"@" | b"*") && !is_map {
            shell.variables.unset(&resolved);
            continue;
        }
        let key = match shell.key(&resolved, &index) {
            Ok(key) => key,
            Err(message) => {
                status = shell.error(b"unset", &message);
                continue;
            }
        };
        match (&mut shell.variables.exact_mut(&resolved).value, key) {
            (Value::List(list), crate::state::Key::Number(number)) => {
                list.remove(&number);
            }
            (Value::Map(map), crate::state::Key::Text(key)) => map.remove(&key),
            _ => shell.variables.unset(&resolved),
        }
    }
    Ok(status)
}
