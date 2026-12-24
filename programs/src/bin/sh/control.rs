//! Commands that decide what runs, and those about jobs and signals.

use std::rc::Rc;

use ristux_programs::path;

use crate::{
    builtins::{self, Item, KEYWORDS, TABLE},
    jobs::{self, SIGNALS, signal_name, signal_number},
    print,
    run::Found,
    state::{Call, Extra, Flow, Run, Setting, Shell, last_error, show, write_to},
    variables,
};

/// Reads the number behind `exit` or `return`.
fn status_argument(shell: &mut Shell, words: &[Vec<u8>]) -> i32 {
    match words.get(1) {
        None => shell.status,
        Some(text) => match show(text).trim().parse::<i64>() {
            Ok(status) => (status & 0xff) as i32,
            Err(_) => {
                shell.error(
                    &words[0],
                    &format!("{}: numeric argument required", show(text)),
                );
                2
            }
        },
    }
}

pub fn exit(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    if shell.is_interactive && shell.subshells == 0 {
        write_to(2, b"exit\n");
        let has_stopped = shell.jobs.numbered().any(|job| job.stopped_by().is_some());
        if has_stopped && !shell.warned_about_jobs {
            shell.warned_about_jobs = true;
            write_to(2, b"There are stopped jobs.\n");
            return Ok(1);
        }
    }
    Err(Flow::Exit(status_argument(shell, words)))
}

pub fn logout(shell: &mut Shell, words: &[Vec<u8>], items: &[Item<'_>]) -> Run {
    match shell.is_login {
        true => exit(shell, words, items),
        false => Ok(shell.error(b"logout", "not login shell: use `exit'")),
    }
}

pub fn return_(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    if shell.calls.is_empty() {
        shell.error(
            b"return",
            "can only `return' from a function or sourced script",
        );
        return Ok(2);
    }
    Err(Flow::Return(status_argument(shell, words)))
}

fn loop_count(shell: &mut Shell, words: &[Vec<u8>]) -> Run<Option<usize>> {
    let name = &words[0];
    if shell.loops == 0 {
        shell.error(name, "only meaningful in a `for', `while', or `until' loop");
        return Ok(None);
    }
    let count = match words.get(1) {
        None => 1,
        Some(text) => match show(text).parse::<usize>() {
            Ok(count) if count > 0 => count,
            _ => {
                return Err(shell.fail(&format!(
                    "{}: {}: loop count out of range",
                    show(name),
                    show(text)
                )));
            }
        },
    };
    Ok(Some(count.min(shell.loops)))
}

pub fn break_(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    match loop_count(shell, words)? {
        Some(count) => Err(Flow::Break(count)),
        None => Ok(0),
    }
}

pub fn continue_(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    match loop_count(shell, words)? {
        Some(count) => Err(Flow::Continue(count)),
        None => Ok(0),
    }
}

pub fn eval(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let start = if words.get(1).is_some_and(|word| word == b"--") {
        2
    } else {
        1
    };
    let text = words[start.min(words.len())..].join(&b' ');
    if text.trim_ascii().is_empty() {
        return Ok(0);
    }
    shell.run_text(&text, "eval")
}

pub fn source(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "")?;
    let Some(name) = words.get(options.len) else {
        shell.error(&words[0], "filename argument required");
        return Ok(2);
    };
    let mut file = name.clone();
    if !name.contains(&b'/') && shell.has(Extra::SourcePath) {
        let search = shell.variables.text("PATH").unwrap_or_default().to_vec();
        let candidates = search
            .split(|byte| *byte == b':')
            .map(|directory| [directory, b"/", name].concat());
        let is_file =
            |file: &Vec<u8>| std::fs::metadata(path(file)).is_ok_and(|meta| meta.is_file());
        if let Some(found) = { candidates }.find(is_file) {
            file = found;
        }
    }
    let text = match std::fs::read(path(&file)) {
        Ok(text) => text,
        Err(err) => {
            let message = ristux_programs::describe(&err);
            let status = shell.error(name, &message);
            return match shell.is(Setting::Posix) && !shell.is_interactive {
                true => Err(Flow::Exit(status)),
                false => Ok(status),
            };
        }
    };
    let arguments = &words[options.len + 1..];
    let old = (!arguments.is_empty())
        .then(|| std::mem::replace(&mut shell.arguments, arguments.to_vec()));
    let status = shell.read_file(&show(&file), &text);
    if let Some(old) = old {
        shell.arguments = old;
    }
    status
}

impl Shell {
    /// Runs the commands of a file in this shell.
    pub fn read_file(&mut self, name: &str, text: &[u8]) -> Run {
        if !self.has_room() {
            return Err(self.fail(&format!("{name}: too many files read each other")));
        }
        let name: Rc<str> = name.into();
        let line = self.line;
        self.calls.push(Call {
            name: "source".into(),
            line,
            source: Rc::clone(&name),
            is_function: false,
        });
        let source = std::mem::replace(&mut self.source, name);
        self.status = 0;
        let mut result = self.run_text(text, "");
        if let Err(Flow::Return(status)) = result {
            result = Ok(status);
        }
        if let Err(Flow::Exit(_)) = result {
            return result;
        }
        self.source = source;
        self.calls.pop();
        self.line = line;
        result
    }
}

pub fn exec(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "cla:")?;
    let rest = &words[options.len..];
    let Some(name) = rest.first() else {
        return Ok(0);
    };
    let Some(file) = shell.find_file(name) else {
        shell.error(b"exec", &format!("{}: not found", show(name)));
        return end_of_exec(shell, 127);
    };
    let mut arguments = rest.to_vec();
    if let Some(name) = options.value('a') {
        arguments[0] = name.to_vec();
    }
    if options.has('l') {
        arguments[0].insert(0, b'-');
    }
    if options.has('c') {
        for name in shell.variables.names() {
            shell.variables.exact_mut(&name).is_exported = false;
        }
    }
    shell.prepare_replacement();
    let status = shell.replace_with(&file, &arguments);
    end_of_exec(shell, status)
}

fn end_of_exec(shell: &mut Shell, status: i32) -> Run {
    match shell.is_interactive || shell.has(Extra::ExecFail) {
        true => Ok(status),
        false => Err(Flow::Exit(status)),
    }
}

fn describe_command(
    shell: &mut Shell,
    name: &[u8],
    all: bool,
    no_functions: bool,
    form: char,
) -> bool {
    let text = show(name).into_owned();
    let mut lines: Vec<String> = Vec::new();
    let mut add = |kind: &str, short: String, long: String| {
        lines.push(match form {
            't' => kind.to_owned(),
            'v' => short,
            _ => long,
        });
    };
    if let Some(value) = shell
        .aliases
        .get(name)
        .filter(|_| shell.has(Extra::ExpandAliases) || shell.is_interactive)
    {
        let quoted = show(&variables::single_quote(value)).into_owned();
        add(
            "alias",
            format!("alias {text}={quoted}"),
            format!("{text} is aliased to `{}'", show(value)),
        );
    }
    if KEYWORDS.contains(&&*text) {
        add(
            "keyword",
            text.clone(),
            format!("{text} is a shell keyword"),
        );
    }
    if let Some((body, _)) = shell.functions.get(&*text).filter(|_| !no_functions) {
        let code = print::function(&text, body);
        add(
            "function",
            text.clone(),
            format!("{text} is a function\n{}", code.trim_end()),
        );
    }
    if builtins::find(name).is_some() {
        add(
            "builtin",
            text.clone(),
            format!("{text} is a shell builtin"),
        );
    }
    if all || lines.is_empty() {
        let files = match name.contains(&b'/') {
            true => {
                use std::os::unix::fs::PermissionsExt;
                let meta = std::fs::metadata(path(name));
                let can_run =
                    meta.is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
                if can_run {
                    vec![name.to_vec()]
                } else {
                    Vec::new()
                }
            }
            false => shell.files_named(name),
        };
        for file in files.iter().take(if all { usize::MAX } else { 1 }) {
            let file = show(file);
            let is_known = shell.found.contains_key(name) && !all;
            lines.push(match form {
                't' => String::from("file"),
                'v' => file.into_owned(),
                _ if is_known => format!("{text} is hashed ({file})"),
                _ => format!("{text} is {file}"),
            });
        }
    }
    let count = if all { lines.len() } else { 1 };
    let output: String = lines
        .iter()
        .take(count)
        .map(|line| format!("{line}\n"))
        .collect();
    shell.print(output.as_bytes());
    !lines.is_empty()
}

pub fn type_(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "afptP")?;
    let mut status = 0;
    for name in &words[options.len..] {
        if options.has('P') || options.has('p') {
            let is_file = options.has('P')
                || builtins::find(name).is_none() && !shell.functions.contains_key(&*show(name));
            let files = if is_file {
                shell.files_named(name)
            } else {
                Vec::new()
            };
            match files.first() {
                Some(file) => {
                    let line = [file, &b"\n"[..]].concat();
                    shell.print(&line);
                }
                None => status = 1,
            }
            continue;
        }
        let form = if options.has('t') { 't' } else { 'V' };
        if !describe_command(shell, name, options.has('a'), options.has('f'), form) {
            status = 1;
            if !options.has('t') {
                shell.error(b"type", &format!("{}: not found", show(name)));
            }
        }
    }
    Ok(status)
}

/// `command` with options. Without them, the shell only looks for the next word differently.
pub fn command(shell: &mut Shell, words: &[Vec<u8>], items: &[Item<'_>]) -> Run {
    let options = shell.options(words, "pvV")?;
    let rest = &words[options.len..];
    if options.has('v') || options.has('V') {
        let form = if options.has('v') { 'v' } else { 'V' };
        // One that is known is enough.
        let mut status = 1;
        for name in rest {
            if describe_command(shell, name, false, false, form) {
                status = 0;
            } else {
                if form == 'V' {
                    shell.error(b"command", &format!("{}: not found", show(name)));
                }
            }
        }
        return Ok(status);
    }
    let Some(name) = rest.first() else {
        return Ok(0);
    };
    // `-p`: the usual places, whatever `PATH` says.
    let old = shell.variables.exact("PATH").cloned();
    let _ = shell.assign(
        "PATH",
        None,
        b"/usr/sbin:/usr/bin:/sbin:/bin".to_vec(),
        false,
    );
    let found = shell.find_command(name, false);
    if let Some(old) = old {
        *shell.variables.exact_mut("PATH") = old;
    }
    match found {
        Found::Builtin(builtin) => builtin(shell, rest, &items[options.len..]),
        Found::File(file) => {
            let id = shell.start(Some(0), false, |shell| {
                Err(Flow::Exit(shell.replace_with(&file, rest)))
            })?;
            let text = show(&rest.join(&b' ')).into_owned();
            let place = shell.jobs.add(id, vec![id], text.into(), false);
            shell.wait_for_job(place)
        }
        _ => {
            shell.complain(&format!("{}: command not found", show(name)));
            Ok(127)
        }
    }
}

pub fn hash(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "rdltp:")?;
    if options.has('r') {
        shell.found.clear();
    }
    let names = &words[options.len..];
    if let (Some(file), [name, ..]) = (options.value('p'), names) {
        shell.found.insert(name.clone(), (file.to_vec(), 0));
        return Ok(0);
    }
    let mut status = 0;
    for name in names {
        if options.has('d') {
            shell.found.remove(name);
            continue;
        }
        shell.found.remove(name);
        match shell.find_file(name) {
            Some(file) if options.has('t') => {
                shell.print(&[&file, &b"\n"[..]].concat());
            }
            Some(_) => {
                if let Some((_, uses)) = shell.found.get_mut(name) {
                    *uses = 0;
                }
            }
            None => status = shell.error(b"hash", &format!("{}: not found", show(name))),
        }
    }
    if words.len() > 1 {
        return Ok(status);
    }
    if shell.found.is_empty() {
        return Ok(shell.print(b"hash: hash table empty\n"));
    }
    let mut text = String::from("hits\tcommand\n");
    for (file, uses) in shell.found.values() {
        text += &format!("{uses:4}\t{}\n", show(file));
    }
    Ok(shell.print(text.as_bytes()))
}

pub fn caller(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let level = words
        .get(1)
        .and_then(|text| show(text).parse::<usize>().ok());
    let place = shell.calls.len().checked_sub(1 + level.unwrap_or(0));
    let Some(place) = place else {
        return Ok(1);
    };
    let call = &shell.calls[place];
    let outer = place.checked_sub(1).map(|outer| &shell.calls[outer]);
    let file = outer.map_or(&shell.source, |outer| &outer.source);
    let line = match level {
        None => format!("{} {file}\n", call.line),
        Some(_) => format!(
            "{} {} {file}\n",
            call.line,
            outer.map_or("main", |outer| &*outer.name)
        ),
    };
    Ok(shell.print(line.as_bytes()))
}

pub fn compgen(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "abcdefgjksuvA:W:P:S:X:F:C:G:o:")?;
    let start = words.get(options.len).cloned().unwrap_or_default();
    let mut names: Vec<Vec<u8>> = Vec::new();
    let action = options
        .value('A')
        .map(|action| show(action).into_owned())
        .unwrap_or_default();
    let mut add = |all: &mut dyn Iterator<Item = &[u8]>| names.extend(all.map(<[u8]>::to_vec));
    if options.has('b') || action == "builtin" {
        add(&mut TABLE.iter().map(|entry| entry.0.as_bytes()));
    }
    if options.has('k') || action == "keyword" {
        add(&mut KEYWORDS.iter().map(|name| name.as_bytes()));
    }
    if options.has('a') || action == "alias" {
        add(&mut shell.aliases.keys().map(Vec::as_slice));
    }
    if action == "function" {
        add(&mut shell.functions.keys().map(|name| name.as_bytes()));
    }
    if options.has('v') || action == "variable" {
        shell.refresh_all();
        add(&mut shell.variables.names().iter().map(|name| name.as_bytes()));
    }
    if options.has('c') || action == "command" {
        add(&mut builtins::names_with(shell, &start)
            .iter()
            .map(Vec::as_slice));
    }
    if let Some(list) = options.value('W') {
        let separators = shell.separators();
        add(&mut list
            .split(|byte| separators.contains(byte))
            .filter(|word| !word.is_empty()));
    }
    if options.value('W').is_none() {
        names.sort();
    }
    if options.has('f') || options.has('d') || action == "file" || action == "directory" {
        let files = shell.files(&[ristux_programs::glob::escape(&start), b"*".to_vec()].concat());
        let only_directories = options.has('d') || action == "directory";
        let is_wanted = |file: &Vec<u8>| !only_directories || path(file).is_dir();
        names.extend(files.into_iter().filter(is_wanted));
    }
    names.retain(|name| name.starts_with(&start));
    let text: Vec<u8> = names
        .iter()
        .flat_map(|name| [name.as_slice(), b"\n"].concat())
        .collect();
    shell.print(&text);
    Ok(i32::from(names.is_empty()))
}

pub fn times(shell: &mut Shell, _: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    // SAFETY: The structure is valid for the result.
    let (times, ticks) = unsafe {
        let mut times: libc::tms = std::mem::zeroed();
        libc::times(&mut times);
        (times, libc::sysconf(libc::_SC_CLK_TCK).max(1) as f64)
    };
    let time = |value: libc::clock_t| {
        let seconds = value as f64 / ticks;
        format!("{}m{:.3}s", (seconds / 60.0) as u64, seconds % 60.0)
    };
    let text = format!(
        "{} {}\n{} {}\n",
        time(times.tms_utime),
        time(times.tms_stime),
        time(times.tms_cutime),
        time(times.tms_cstime)
    );
    Ok(shell.print(text.as_bytes()))
}

pub fn trap(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "lp")?;
    if options.has('l') {
        return list_signals(shell, &[]);
    }
    let rest = &words[options.len..];
    let name = |event: i32| match event {
        jobs::EXIT => String::from("EXIT"),
        jobs::DEBUG => String::from("DEBUG"),
        jobs::ERR => String::from("ERR"),
        jobs::RETURN => String::from("RETURN"),
        event => signal_name(event).map_or_else(|| event.to_string(), |name| format!("SIG{name}")),
    };
    if rest.is_empty() || options.has('p') {
        let wanted: Vec<i32> = rest
            .iter()
            .filter_map(|word| signal_number(&show(word)))
            .collect();
        let commands = match shell.traps.inherited.is_empty() {
            true => &shell.traps.commands,
            false => &shell.traps.inherited,
        };
        let mut commands = commands.clone();
        // Those that nobody can change any more.
        for signal in &shell.traps.ignored {
            commands.insert(*signal, Rc::from(&b""[..]));
        }
        let mut text = Vec::new();
        for (event, command) in commands
            .iter()
            .filter(|(event, _)| rest.is_empty() || wanted.contains(event))
        {
            text.extend(b"trap -- ");
            text.extend(variables::single_quote(command));
            text.extend(format!(" {}\n", name(*event)).bytes());
        }
        return Ok(shell.print(&text));
    }
    // One argument, or a number first, means that all are set back.
    let is_reset = rest.len() == 1 || rest[0] == b"-" || show(&rest[0]).parse::<u32>().is_ok();
    let command: Option<Rc<[u8]>> = (!is_reset).then(|| rest[0].as_slice().into());
    let skips_first = !is_reset || rest[0] == b"-" && rest.len() > 1;
    let mut status = 0;
    for word in &rest[usize::from(skips_first)..] {
        match signal_number(&show(word)) {
            Some(event) => shell.set_trap(event, command.clone()),
            None => {
                status = shell.error(
                    b"trap",
                    &format!("{}: invalid signal specification", show(word)),
                )
            }
        }
    }
    Ok(status)
}

/// Such as `RTMIN+3`, and only `RTMIN` for the first one.
fn real_time_name(start: &str, number: i32) -> String {
    match number {
        0 => start[..start.len() - 1].into(),
        number => format!("{start}{number}"),
    }
}

fn list_signals(shell: &mut Shell, words: &[Vec<u8>]) -> Run {
    let mut text = String::new();
    for word in words {
        let word = show(word);
        text += &match (word.parse::<i32>(), signal_number(&word)) {
            // A status such as 143 tells the signal, too.
            (Ok(number), _) => {
                match signal_name(if number > 128 { number - 128 } else { number }) {
                    Some(name) => format!("{name}\n"),
                    None => {
                        return Ok(
                            shell.error(b"kill", &format!("{word}: invalid signal specification"))
                        );
                    }
                }
            }
            (_, Some(number)) => format!("{number}\n"),
            _ => return Ok(shell.error(b"kill", &format!("{word}: invalid signal specification"))),
        };
    }
    if words.is_empty() {
        let mut all: Vec<_> = SIGNALS
            .iter()
            .map(|entry| (entry.0, entry.1.into()))
            .collect();
        all.extend((0..=15).map(|number| (34 + number, real_time_name("RTMIN+", number))));
        all.extend((0..=14).map(|number| (64 - number, real_time_name("RTMAX-", number))));
        all.sort_unstable();
        for (index, (number, name)) in all.iter().enumerate() {
            let is_end = index % 5 == 4 || index + 1 == all.len();
            let end = if is_end { "\n" } else { "\t" };
            text += &format!("{number:2}) SIG{name}{end}");
        }
    }
    Ok(shell.print(text.as_bytes()))
}

pub fn kill(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let mut signal = libc::SIGTERM;
    let mut rest = &words[1..];
    if let [first, after @ ..] = rest
        && first.len() > 1
        && first[0] == b'-'
    {
        let text = show(&first[1..]).into_owned();
        let name = match (text.as_str(), after) {
            ("l" | "L", _) => return list_signals(shell, after),
            ("s" | "n", [name, after @ ..]) => {
                rest = after;
                show(name).into_owned()
            }
            ("-", _) => {
                rest = after;
                String::from("TERM")
            }
            _ => {
                rest = after;
                text
            }
        };
        match signal_number(&name).filter(|number| *number < 1000) {
            Some(number) => signal = number,
            None => {
                return Ok(shell.error(b"kill", &format!("{name}: invalid signal specification")));
            }
        }
        if rest.first().is_some_and(|word| word == b"--") {
            rest = &rest[1..];
        }
    }
    if rest.is_empty() {
        shell.error(
            b"kill",
            "usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ...",
        );
        return Ok(2);
    }
    let mut status = 0;
    for word in rest {
        let text = show(word).into_owned();
        let mut wakes = None;
        let target = if text.starts_with('%') {
            let Some(place) = shell.jobs.find(&text) else {
                status = shell.error(b"kill", &format!("{text}: no such job"));
                continue;
            };
            let job = &shell.jobs.all[place];
            // Without job control, the processes have no group of their own.
            wakes = (job.stopped_by().is_some() && signal != libc::SIGCONT).then_some(-job.group);
            match shell.is(Setting::Monitor) {
                true => -job.group,
                false => job
                    .processes
                    .first()
                    .map_or(job.group, |process| process.id),
            }
        } else {
            match text.parse::<i32>() {
                Ok(id) => id,
                Err(_) => {
                    let message = format!("{text}: arguments must be process or job IDs");
                    status = shell.error(b"kill", &message);
                    continue;
                }
            }
        };
        // SAFETY: These calls have no conditions.
        unsafe {
            if libc::kill(target, signal) < 0 {
                status = shell.error(b"kill", &format!("({text}) - {}", last_error()));
            } else if let Some(target) = wakes {
                libc::kill(target, libc::SIGCONT);
            }
        }
    }
    shell.run_pending()?;
    Ok(status)
}

pub fn jobs(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "lpnrsx")?;
    shell.jobs.collect_all();
    if options.has('x') {
        // Runs a command with the numbers of processes instead of those of jobs.
        let words = words[options.len..].iter().map(|word| {
            let place = word.starts_with(b"%").then(|| shell.jobs.find(&show(word)));
            match place.flatten() {
                Some(place) => shell.jobs.all[place].group.to_string().into_bytes(),
                None => word.clone(),
            }
        });
        let words: Vec<Vec<u8>> = words.map(|word| variables::quote(&word)).collect();
        return shell.run_text(&words.join(&b' '), "jobs");
    }
    if shell.jobs.all.is_empty() {
        shell.jobs.all = std::mem::take(&mut shell.jobs.inherited);
    }
    let wanted = &words[options.len..];
    let mut places: Vec<usize> = Vec::new();
    let mut status = 0;
    for word in wanted {
        match shell.jobs.find(&show(word)) {
            Some(place) => places.push(place),
            None => status = shell.error(b"jobs", &format!("{}: no such job", show(word))),
        }
    }
    if wanted.is_empty() {
        places = (0..shell.jobs.all.len())
            .filter(|place| shell.jobs.all[*place].number > 0)
            .collect();
    }
    let mut text = String::new();
    for place in places {
        let job = &shell.jobs.all[place];
        let is_wanted = match (options.has('r'), options.has('s')) {
            (true, _) => job.is_running(),
            (_, true) => job.stopped_by().is_some(),
            _ => true,
        };
        if !is_wanted {
            continue;
        }
        text += &match options.has('p') {
            true => format!(
                "{}\n",
                job.processes.first().map_or(0, |process| process.id)
            ),
            false => shell.jobs.describe(job, options.has('l')),
        };
    }
    shell.print(text.as_bytes());
    shell.forget_ended();
    Ok(status)
}

fn chosen_job(shell: &mut Shell, words: &[Vec<u8>]) -> Run<Option<usize>> {
    let name = show(&words[0]).into_owned();
    if !shell.is(Setting::Monitor) {
        shell.complain(&format!("{name}: no job control"));
        return Ok(None);
    }
    shell.jobs.collect_all();
    let text = words
        .get(1)
        .map_or_else(|| String::from("%+"), |word| show(word).into_owned());
    let text = if text.starts_with('%') {
        text
    } else {
        format!("%{text}")
    };
    let place = shell.jobs.find(&text);
    if place.is_none() {
        let shown = if words.len() > 1 {
            &text[1..]
        } else {
            "current"
        };
        shell.complain(&format!("{name}: {shown}: no such job"));
    }
    Ok(place)
}

pub fn fg(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    match chosen_job(shell, words)? {
        Some(place) => shell.continue_job(place, false),
        None => Ok(1),
    }
}

pub fn bg(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    match chosen_job(shell, words)? {
        Some(place) => shell.continue_job(place, true),
        None => Ok(1),
    }
}

pub fn disown(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "ahr")?;
    if options.has('h') {
        return Ok(0);
    }
    if options.has('a') {
        shell.jobs.all.clear();
        return Ok(0);
    }
    let names: Vec<String> = match &words[options.len..] {
        [] => vec![String::from("%+")],
        words => words.iter().map(|word| show(word).into_owned()).collect(),
    };
    let mut status = 0;
    for name in names {
        match shell.jobs.find(&name) {
            Some(place) => {
                shell.jobs.all.remove(place);
            }
            None => status = shell.error(b"disown", &format!("{name}: no such job")),
        }
    }
    Ok(status)
}

pub fn wait(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "nfp:")?;
    let names: Vec<String> = words[options.len..]
        .iter()
        .map(|word| show(word).into_owned())
        .collect();
    let mut status = 0;
    if options.has('n') {
        return wait_for_one(shell, &names, options.value('p'));
    }
    if names.is_empty() {
        while shell.jobs.all.iter().any(jobs::Job::is_running) {
            if let Some(code) = wait_once(shell)? {
                return Ok(code);
            }
        }
        shell.forget_ended();
        return Ok(0);
    }
    for name in names {
        status = loop {
            let Some(place) = shell.jobs.find(&name) else {
                let id = name.parse::<i32>().ok();
                if let Some(code) = id.and_then(|id| shell.jobs.take_ended(id)) {
                    break code;
                }
                let message = match id {
                    Some(id) => format!("pid {id} is not a child of this shell"),
                    None if name.starts_with('%') => format!("{name}: no such job"),
                    None => format!("`{name}': not a pid or valid job spec"),
                };
                shell.error(b"wait", &message);
                break 127;
            };
            let job = &shell.jobs.all[place];
            let id = name.parse::<i32>().ok();
            let index = job
                .processes
                .iter()
                .position(|process| Some(process.id) == id);
            let is_running = match index {
                Some(index) => job.processes[index].state == jobs::State::Running,
                None => job.is_running(),
            };
            if !is_running {
                let codes = job.codes();
                let code = index.map_or(codes.last().copied(), |index| codes.get(index).copied());
                let signal = job.killed_by();
                let quiet = [libc::SIGINT, libc::SIGPIPE, libc::SIGTERM];
                if signal.is_some_and(|signal| !quiet.contains(&signal)) && !shell.is_interactive {
                    shell.complain(&job.end_line());
                }
                if job.is_ended() {
                    shell.forget_job(place);
                }
                break code.unwrap_or(0);
            }
            if let Some(code) = wait_once(shell)? {
                return Ok(code);
            }
        };
        if let Some(variable) = options.value('p') {
            shell.set_text(&show(variable), name.as_bytes())?;
        }
    }
    Ok(status)
}

fn wait_for_one(shell: &mut Shell, names: &[String], variable: Option<&[u8]>) -> Run {
    loop {
        let places: Vec<usize> = match names {
            [] => (0..shell.jobs.all.len()).collect(),
            names => names
                .iter()
                .filter_map(|name| shell.jobs.find(name))
                .collect(),
        };
        if places.is_empty() {
            return Ok(127);
        }
        if let Some(place) = places
            .into_iter()
            .find(|place| shell.jobs.all[*place].is_ended())
        {
            let job = shell.jobs.all.remove(place);
            if let (Some(variable), Some(process)) = (variable, job.processes.last()) {
                shell.set_text(&show(variable), process.id.to_string().as_bytes())?;
            }
            return Ok(job.codes().last().copied().unwrap_or(0));
        }
        if let Some(code) = wait_once(shell)? {
            return Ok(code);
        }
    }
}

/// Waits for a change. A signal ends the wait, and gives a status.
fn wait_once(shell: &mut Shell) -> Run<Option<i32>> {
    match shell.wait_for_change() {
        Ok(()) => Ok(None),
        Err(Some(signal)) => {
            shell.run_pending()?;
            Ok(Some(128 + signal))
        }
        Err(None) => Ok(Some(0)),
    }
}

pub fn suspend(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    if shell.is_login && !words.iter().any(|word| word == b"-f") {
        return Ok(shell.error(b"suspend", "cannot suspend a login shell"));
    }
    if !shell.is(Setting::Monitor) {
        return Ok(shell.error(b"suspend", "cannot suspend: no job control"));
    }
    // SAFETY: This call has no conditions.
    unsafe { libc::kill(libc::getpid(), libc::SIGSTOP) };
    Ok(0)
}
