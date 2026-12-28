//! `systemctl`, `journalctl`, `service`, and `logger`: services with the commands and the files of
//! systemd, as far as they are here.

mod calendar;
mod journal;
mod manager;
mod program;
mod service;
mod timer;
mod unit;

use std::{
    fs,
    io::{self, BufRead, BufReader, ErrorKind, IsTerminal, Read, Write},
    os::unix::{fs::symlink, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    thread,
    time::Duration,
};

use ristux_programs::{
    args::{self, Found, Known},
    dates, describe, signals, terminal,
};
use serde_json::{Value, json};

use crate::{
    journal::{Filter, Format, PRIORITIES, Reader},
    unit::{PLACES, Unit, file_state, find, wanted_place, whole_name},
};

const SOCKET: &str = "/run/services.sock";
const SETTINGS: &str = "/etc/ristux/system.conf";
/// The status after a wrong command line.
const WRONG: u8 = 1;

const USAGE: &str = "\
usage: systemctl [OPTION]... COMMAND [UNIT]...

  list-units, list-unit-files          show what runs, and what could
  list-timers                          show what starts when
  status, show, cat UNIT               show one
  start, stop, restart, reload UNIT    also try-restart, reload-or-restart, kill, reset-failed
  enable, disable UNIT                 whether it starts with the system; with --now, also at once
  mask, unmask UNIT                    whether it can be started at all
  is-active, is-enabled, is-failed UNIT
  get-default, set-default TARGET      graphical.target or multi-user.target
  poweroff, reboot, halt

Units are in /etc/systemd/system. 'journalctl -u UNIT' shows what they have said.";

type Failure = (u8, String);

fn failure(text: impl Into<String>) -> Failure {
    (WRONG, text.into())
}

/// Asks the manager, and waits for the answer.
fn ask(request: &Value) -> Result<Value, Failure> {
    let failed = |err: io::Error| match err.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
            failure("the service manager does not run")
        }
        _ => failure(format!("{SOCKET}: {}", describe(&err))),
    };
    let mut stream = UnixStream::connect(SOCKET).map_err(failed)?;
    stream
        .write_all(format!("{request}\n").as_bytes())
        .map_err(failed)?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(failed)?;
    let answer: Value =
        serde_json::from_str(&line).map_err(|_| failure("the service manager gave no answer"))?;
    match answer["error"].as_str() {
        Some(text) => Err((
            answer["status"].as_u64().unwrap_or(1) as u8,
            text.to_owned(),
        )),
        None => Ok(answer["result"].clone()),
    }
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

fn date(time: i64) -> String {
    let text = dates::format(b"%a %Y-%m-%d %H:%M:%S %Z", time, &dates::parts(time, false));
    String::from_utf8_lossy(&text).into_owned()
}

/// Such as `2h 5min ago`.
fn ago(time: i64) -> String {
    let seconds = (dates::now() - time).max(0);
    let (days, hours, minutes) = (seconds / 86400, seconds / 3600 % 24, seconds / 60 % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s ago"),
        (0, 0, _) => format!("{minutes}min {}s ago", seconds % 60),
        (0, ..) => format!("{hours}h {minutes}min ago"),
        (1, ..) => format!("1 day {hours}h ago"),
        _ => format!("{days} days ago"),
    }
}

/// Such as `2h 5min`, until a time.
fn left(time: i64) -> String {
    let now = dates::now();
    ago(now - (time - now).max(0))
        .trim_end_matches(" ago")
        .to_owned()
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes}B"),
        1024..1_048_576 => format!("{:.1}K", bytes as f64 / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1}M", bytes as f64 / 1_048_576.0),
        _ => format!("{:.1}G", bytes as f64 / 1_073_741_824.0),
    }
}

struct Options {
    found: Found,
    /// Colors, and lines that end at the edge of the screen.
    is_terminal: bool,
}

impl Options {
    fn has(&self, letter: char) -> bool {
        self.found.options.iter().any(|(own, _)| *own == letter)
    }

    fn get(&self, letter: char) -> Option<String> {
        let mut options = self.found.options.iter().rev();
        let (_, value) = options.find(|(own, _)| *own == letter)?;
        value
            .as_ref()
            .map(|value| String::from_utf8_lossy(value).into_owned())
    }

    fn all(&self, letter: char) -> Vec<String> {
        let options = self.found.options.iter().filter(|(own, _)| *own == letter);
        let values = options.filter_map(|(_, value)| value.as_ref());
        values
            .map(|value| String::from_utf8_lossy(value).into_owned())
            .collect()
    }

    fn color(&self, state: &str, text: &str) -> String {
        let code = match state {
            "active" => "1;32",
            "failed" | "not-found" => "1;31",
            "activating" | "deactivating" => "1;33",
            _ => return text.to_owned(),
        };
        if self.is_terminal {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }
}

// How units are shown

fn show_status(unit: &Value, options: &Options) -> u8 {
    let active = text(unit, "active");
    let name = text(unit, "name");
    if text(unit, "loaded") == "not-found" {
        eprintln!("Unit {name} could not be found.");
        return 4;
    }
    let sign = match active {
        "active" | "activating" | "deactivating" => "●",
        "failed" => "×",
        _ => "○",
    };
    println!(
        "{} {name} - {}",
        options.color(active, sign),
        text(unit, "description")
    );
    let enabled = unit["enabled"].as_str().unwrap_or("static");
    println!(
        "     Loaded: {} ({}; {enabled})",
        text(unit, "loaded"),
        text(unit, "path")
    );
    if let Some(files) = unit["files"].as_array().filter(|files| files.len() > 1) {
        let files: Vec<_> = files[1..].iter().filter_map(Value::as_str).collect();
        println!("    Drop-In: {}", files.join("\n             "));
    }
    let state = match active {
        "failed" => format!("failed (Result: {})", text(unit, "result")),
        _ => format!("{active} ({})", text(unit, "sub")),
    };
    let since = unit["since"].as_i64().filter(|since| *since > 0);
    let since = since.map_or(String::new(), |since| {
        format!(" since {}; {}", date(since), ago(since))
    });
    println!("     Active: {}{since}", options.color(active, &state));
    if let Some(target) = unit["target"].as_str() {
        let next = unit["next"].as_i64();
        let next = next.map_or("n/a".to_owned(), |next| {
            format!("{}; {} left", date(next), left(next))
        });
        println!("    Trigger: {next}\n   Triggers: {target}");
    }
    if let Some(end) = unit["end"].as_str() {
        println!("    Process: ({end})");
    }
    let processes = unit["processes"].as_array().cloned().unwrap_or_default();
    if let Some(main) = unit["main"].as_u64() {
        let name = fs::read_to_string(format!("/proc/{main}/comm")).unwrap_or_default();
        println!("   Main PID: {main} ({})", name.trim());
    }
    if !processes.is_empty() {
        let number = |name: &str| unit[name].as_u64();
        let limit = number("most_tasks").map_or(String::new(), |most| format!(" (limit: {most})"));
        println!("      Tasks: {}{limit}", unit["tasks"]);
        let most =
            number("most_memory").map_or(String::new(), |most| format!("max: {}, ", size(most)));
        println!(
            "     Memory: {} ({most}peak: {})",
            size(number("memory").unwrap_or(0)),
            size(number("memory_peak").unwrap_or(0))
        );
        println!(
            "        CPU: {:.3}s",
            number("cpu_nanos").unwrap_or(0) as f64 / 1e9
        );
        for (at, process) in processes.iter().enumerate() {
            let line = if at + 1 == processes.len() {
                "└─"
            } else {
                "├─"
            };
            println!(
                "             {line}{} {}",
                process["pid"],
                text(process, "command")
            );
        }
    }
    for problem in unit["problems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        println!("    Warning: {problem}");
    }
    let count = options
        .get('n')
        .and_then(|count| count.parse().ok())
        .unwrap_or(10);
    let filter = Filter {
        units: vec![name.to_owned()],
        ..Filter::default()
    };
    let mut lines = std::collections::VecDeque::new();
    let read = Reader::open(|entry| {
        if filter.fits(&entry) {
            lines.push_back(journal::show(&entry, Format::Short));
            if lines.len() > count {
                lines.pop_front();
            }
        }
    });
    match read {
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            println!("\nWarning: only root and the group 'adm' can read the journal.");
        }
        _ if !lines.is_empty() => {
            println!();
            lines.iter().for_each(|line| println!("{line}"));
        }
        _ => {}
    }
    if active == "active" || active == "activating" {
        0
    } else {
        3
    }
}

/// Shows rows with columns of the same width.
fn table(head: &[&str], rows: &[Vec<String>], has_head: bool) {
    let head: Vec<_> = head.iter().map(|text| (*text).to_owned()).collect();
    let all = || has_head.then_some(&head).into_iter().chain(rows);
    let widths: Vec<_> = (0..head.len())
        .map(|column| {
            all()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    for row in all() {
        let mut line = String::new();
        for (cell, width) in row.iter().zip(&widths) {
            line += &format!("{cell:<width$} ");
        }
        println!("{}", line.trim_end());
    }
}

fn list_units(options: &Options) -> Result<u8, Failure> {
    let units = ask(&json!({"verb": "status"}))?;
    let wanted: Vec<_> = options
        .all('S')
        .iter()
        .flat_map(|states| states.split(',').map(str::to_owned).collect::<Vec<_>>())
        .collect();
    let has_failed = options.has('F');
    let shown = |unit: &&Value| {
        let (active, sub) = (text(unit, "active"), text(unit, "sub"));
        if has_failed {
            return active == "failed";
        }
        match wanted.is_empty() {
            false => wanted.iter().any(|state| state == active || state == sub),
            true => options.has('a') || active != "inactive",
        }
    };
    let row = |unit: &Value| {
        ["name", "loaded", "active", "sub", "description"]
            .map(|name| text(unit, name).to_owned())
            .to_vec()
    };
    let units: Vec<_> = units
        .as_array()
        .into_iter()
        .flatten()
        .filter(shown)
        .collect();
    if options.get('o').as_deref() == Some("json") {
        let list: Vec<_> = units
            .iter()
            .map(|unit| json!({"unit": unit["name"], "load": unit["loaded"], "active": unit["active"], "sub": unit["sub"], "description": unit["description"]}))
            .collect();
        println!("{}", Value::from(list));
        return Ok(0);
    }
    let rows: Vec<_> = units.iter().map(|unit| row(unit)).collect();
    table(
        &["UNIT", "LOAD", "ACTIVE", "SUB", "DESCRIPTION"],
        &rows,
        !options.has('L'),
    );
    if !options.has('L') {
        println!(
            "\n{} loaded units listed.{}",
            rows.len(),
            if options.has('a') {
                ""
            } else {
                " Pass --all to see loaded but inactive units, too."
            }
        );
    }
    Ok(0)
}

fn list_timers(options: &Options) -> Result<u8, Failure> {
    let units = ask(&json!({"verb": "status"}))?;
    let units = units.as_array().into_iter().flatten();
    let mut timers: Vec<_> = units.filter(|unit| unit["target"].is_string()).collect();
    // Those without a time come last.
    timers.sort_by_key(|timer| timer["next"].as_i64().unwrap_or(i64::MAX));
    if options.get('o').as_deref() == Some("json") {
        let list = timers.iter().map(|timer| {
            json!({"next": timer["next"], "last": timer["last"], "unit": timer["name"], "activates": timer["target"]})
        });
        println!("{}", list.collect::<Value>());
        return Ok(0);
    }
    let shown = |time: &Value, about: &dyn Fn(i64) -> String| match time.as_i64() {
        Some(time) => [date(time), about(time)],
        None => ["-", "-"].map(str::to_owned),
    };
    let row = |timer: &&Value| {
        let [next, until] = shown(&timer["next"], &left);
        let [last, passed] = shown(&timer["last"], &ago);
        let (name, target) = (text(timer, "name"), text(timer, "target"));
        vec![
            next,
            until,
            last,
            passed,
            name.to_owned(),
            target.to_owned(),
        ]
    };
    let rows: Vec<_> = timers.iter().map(row).collect();
    let head = ["NEXT", "LEFT", "LAST", "PASSED", "UNIT", "ACTIVATES"];
    table(&head, &rows, !options.has('L'));
    if !options.has('L') {
        println!("\n{} timers listed.", rows.len());
    }
    Ok(0)
}

fn list_files(options: &Options) -> Result<u8, Failure> {
    let names = unit::all_names();
    let rows: Vec<_> = names
        .iter()
        .map(|name| vec![name.clone(), file_state(name).unwrap_or("bad").to_owned()])
        .collect();
    if options.get('o').as_deref() == Some("json") {
        let list: Vec<_> = rows
            .iter()
            .map(|row| json!({"unit_file": row[0], "state": row[1]}))
            .collect();
        println!("{}", Value::from(list));
        return Ok(0);
    }
    table(&["UNIT FILE", "STATE"], &rows, !options.has('L'));
    if !options.has('L') {
        println!("\n{} unit files listed.", rows.len());
    }
    Ok(0)
}

fn show_properties(units: &[Value], options: &Options) {
    let wanted: Vec<_> = options
        .all('p')
        .iter()
        .flat_map(|names| names.split(',').map(str::to_owned).collect::<Vec<_>>())
        .collect();
    for (at, unit) in units.iter().enumerate() {
        if at > 0 {
            println!();
        }
        let number = |name: &str| unit[name].as_u64().unwrap_or(0).to_string();
        let limit = |name: &str| {
            unit[name]
                .as_u64()
                .map_or("infinity".into(), |it| it.to_string())
        };
        let moment = |name: &str| unit[name].as_i64().map_or(String::new(), date);
        let own = |name: &str| text(unit, name).to_owned();
        let since = unit["since"]
            .as_i64()
            .filter(|since| *since > 0 && text(unit, "active") == "active");
        let all = [
            ("Id", own("name")),
            ("Description", own("description")),
            ("LoadState", own("loaded")),
            ("ActiveState", own("active")),
            ("SubState", own("sub")),
            ("UnitFileState", own("enabled")),
            ("FragmentPath", own("path")),
            ("Result", own("result")),
            ("MainPID", number("main")),
            ("ExecMainStatus", number("code")),
            ("NRestarts", number("restarts")),
            ("TasksCurrent", number("tasks")),
            ("MemoryCurrent", number("memory")),
            ("MemoryPeak", number("memory_peak")),
            ("MemoryMax", limit("most_memory")),
            ("TasksMax", limit("most_tasks")),
            ("CPUUsageNSec", number("cpu_nanos")),
            ("Triggers", own("target")),
            ("NextElapseUSecRealtime", moment("next")),
            ("LastTriggerUSec", moment("last")),
            ("ActiveEnterTimestamp", since.map_or(String::new(), date)),
        ];
        for (name, value) in all {
            if !wanted.is_empty() && !wanted.iter().any(|wanted| wanted == name) {
                continue;
            }
            match options.has('v') {
                true => println!("{value}"),
                false => println!("{name}={value}"),
            }
        }
    }
}

// Which units start with the system

fn problem(what: &str, path: &Path) -> impl FnOnce(io::Error) -> Failure {
    let text = format!("Failed to {what} {}", path.display());
    move |err| failure(format!("{text}: {}", describe(&err)))
}

fn say(options: &Options, line: &str) {
    if !options.has('q') {
        eprintln!("{line}");
    }
}

fn link(options: &Options, target: &Path, path: &Path) -> Result<(), Failure> {
    if fs::read_link(path).is_ok_and(|old| old == target) {
        return Ok(());
    }
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory).map_err(problem("create", directory))?;
    }
    if options.has('f') && path.is_symlink() {
        fs::remove_file(path).map_err(problem("remove", path))?;
    }
    symlink(target, path).map_err(problem("create", path))?;
    say(
        options,
        &format!(
            "Created symlink '{}' → '{}'.",
            path.display(),
            target.display()
        ),
    );
    Ok(())
}

fn unlink(options: &Options, path: &Path) -> Result<(), Failure> {
    if path.is_symlink() {
        fs::remove_file(path).map_err(problem("remove", path))?;
        say(options, &format!("Removed '{}'.", path.display()));
    }
    Ok(())
}

fn enable(options: &Options, name: &str, is_on: bool) -> Result<(), Failure> {
    let own = Path::new(PLACES[0]);
    let missing = || {
        failure(format!(
            "Failed to {} unit: Unit {name} does not exist",
            if is_on { "enable" } else { "disable" }
        ))
    };
    let (path, _) = find(name).ok_or_else(missing)?;
    let unit =
        Unit::load(name).map_err(|text| failure(format!("Failed to enable unit: {text}")))?;
    // There is one state of the system with services, whatever a unit calls it.
    // Timers have a place of their own, as with systemd.
    let wanted = own.join(wanted_place(name)).join(name);
    let aliases = unit
        .aliases
        .iter()
        .filter(|alias| unit::is_name(alias))
        .map(|alias| own.join(alias));
    if !is_on {
        unlink(options, &wanted)?;
        aliases
            .into_iter()
            .filter(|alias| alias.is_symlink())
            .try_for_each(|alias| unlink(options, &alias))?;
        // One that belongs to the system starts from there, too.
        let given = Path::new(PLACES[2]).join(wanted_place(name)).join(name);
        return if given.is_symlink() {
            unlink(options, &given)
        } else {
            Ok(())
        };
    }
    if unit.wanted_by.is_empty() && unit.aliases.is_empty() {
        say(
            options,
            "The unit file has no installation config (WantedBy=, Alias=, and so on in the [Install]\nsection), so it cannot be enabled. Other units can still start it.",
        );
        return Ok(());
    }
    if !unit.wanted_by.is_empty() {
        link(options, &path, &wanted)?;
    }
    aliases
        .into_iter()
        .try_for_each(|alias| link(options, &path, &alias))
}

fn mask(options: &Options, name: &str, is_on: bool) -> Result<(), Failure> {
    let path = Path::new(PLACES[0]).join(name);
    let is_masked = fs::read_link(&path).is_ok_and(|target| target == Path::new("/dev/null"));
    match (is_on, is_masked) {
        (true, false) if path.exists() => Err(failure(format!(
            "Failed to mask unit: File '{}' already exists",
            path.display()
        ))),
        (true, false) => link(options, Path::new("/dev/null"), &path),
        (false, true) => unlink(options, &path),
        _ => Ok(()),
    }
}

/// The desktop or the terminal comes first, as the installer also asks.
fn default_target(new: Option<&str>) -> Result<u8, Failure> {
    let settings = fs::read_to_string(SETTINGS).unwrap_or_default();
    let is_start = |line: &&str| {
        line.split('=')
            .next()
            .is_some_and(|name| name.trim() == "start")
    };
    let Some(new) = new else {
        let line = settings.lines().find(is_start).unwrap_or_default();
        let is_desktop = line
            .split('=')
            .nth(1)
            .is_some_and(|value| value.trim() == "desktop");
        println!(
            "{}.target",
            if is_desktop {
                "graphical"
            } else {
                "multi-user"
            }
        );
        return Ok(0);
    };
    let value = match new.trim_end_matches(".target") {
        "graphical" => "desktop",
        "multi-user" => "terminal",
        _ => {
            return Err(failure(format!(
                "Failed to set default target: Unit {new} does not exist"
            )));
        }
    };
    let mut lines: Vec<_> = settings.lines().filter(|line| !is_start(line)).collect();
    let line = format!("start = {value}");
    lines.push(&line);
    let path = Path::new(SETTINGS);
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory).map_err(problem("create", directory))?;
    }
    fs::write(path, lines.join("\n") + "\n").map_err(problem("write", path))?;
    Ok(0)
}

fn systemctl(options: &Options) -> Result<u8, Failure> {
    let words: Vec<_> = options
        .found
        .rest
        .iter()
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect();
    let (verb, units) = words
        .split_first()
        .map_or(("list-units", &[][..]), |(verb, units)| {
            (verb.as_str(), units)
        });
    if options.has('U') {
        return Err(failure(
            "services of single users are not supported; 'tmux new-session -d COMMAND' runs something in the background",
        ));
    }
    let names: Vec<_> = units.iter().map(|name| whole_name(name)).collect();
    let needs_units = || match names.is_empty() {
        true => Err(failure("Too few arguments.")),
        false => Ok(()),
    };
    let act = |verb: &str| {
        let signal = options.get('s').map(|name| {
            signals::number(&name)
                .ok_or_else(|| failure(format!("Failed to parse signal string {name}.")))
        });
        ask(&json!({"verb": verb, "units": names, "signal": signal.transpose()?})).map(|_| 0)
    };
    let states = || ask(&json!({"verb": "status", "units": names}));
    let each_state = |state: &dyn Fn(&Value) -> (String, bool), bad: u8| {
        needs_units()?;
        let units = states()?;
        let states: Vec<_> = units.as_array().into_iter().flatten().map(state).collect();
        if !options.has('q') {
            states.iter().for_each(|(state, _)| println!("{state}"));
        }
        Ok(if states.iter().any(|(_, is_so)| *is_so) {
            0
        } else {
            bad
        })
    };
    match verb {
        "list-units" => list_units(options),
        "list-timers" => list_timers(options),
        "list-unit-files" => list_files(options),
        "status" if names.is_empty() => {
            let failed = ask(&json!({"verb": "status"}))?;
            let failed = failed
                .as_array()
                .into_iter()
                .flatten()
                .filter(|unit| text(unit, "active") == "failed")
                .count();
            println!(
                "● {}",
                fs::read_to_string("/proc/sys/kernel/hostname")
                    .unwrap_or_default()
                    .trim()
            );
            println!(
                "    State: {}\n   Failed: {failed} units",
                if failed == 0 { "running" } else { "degraded" }
            );
            Ok(0)
        }
        "status" => {
            let units = states()?;
            let mut status = 0;
            for (at, unit) in units.as_array().into_iter().flatten().enumerate() {
                if at > 0 {
                    println!();
                }
                status = status.max(show_status(unit, options));
            }
            Ok(status)
        }
        "show" => {
            show_properties(states()?.as_array().map_or(&[], Vec::as_slice), options);
            Ok(0)
        }
        "cat" => {
            needs_units()?;
            for name in &names {
                let unit =
                    Unit::load(name).map_err(|_| failure(format!("No files found for {name}.")))?;
                for path in &unit.files {
                    println!(
                        "# {}\n{}",
                        path.display(),
                        fs::read_to_string(path).map_err(problem("read", path))?
                    );
                }
            }
            Ok(0)
        }
        "start" | "stop" | "restart" | "try-restart" | "reload" | "reload-or-restart" | "kill" => {
            needs_units()?;
            act(verb)
        }
        "reset-failed" if names.is_empty() => {
            let units = ask(&json!({"verb": "status"}))?;
            let failed: Vec<_> = units
                .as_array()
                .into_iter()
                .flatten()
                .filter(|unit| text(unit, "active") == "failed")
                .map(|unit| unit["name"].clone())
                .collect();
            ask(&json!({"verb": verb, "units": failed})).map(|_| 0)
        }
        "reset-failed" => act(verb),
        "enable" | "disable" | "reenable" => {
            needs_units()?;
            for name in &names {
                if verb == "reenable" {
                    enable(options, name, false)?;
                }
                enable(options, name, verb != "disable")?;
            }
            match options.has('N') {
                true => act(if verb == "disable" { "stop" } else { "start" }),
                false => Ok(0),
            }
        }
        "mask" | "unmask" => {
            needs_units()?;
            names
                .iter()
                .try_for_each(|name| mask(options, name, verb == "mask"))?;
            if options.has('N') && verb == "mask" {
                act("stop")
            } else {
                Ok(0)
            }
        }
        "is-active" => each_state(
            &|unit| {
                (
                    text(unit, "active").to_owned(),
                    text(unit, "active") == "active",
                )
            },
            3,
        ),
        "is-failed" => each_state(
            &|unit| {
                (
                    text(unit, "active").to_owned(),
                    text(unit, "active") == "failed",
                )
            },
            1,
        ),
        "is-enabled" => {
            needs_units()?;
            let states: Vec<_> = names
                .iter()
                .map(|name| file_state(name).unwrap_or("not-found"))
                .collect();
            if !options.has('q') {
                states.iter().for_each(|state| println!("{state}"));
            }
            let is_on = |state: &&str| matches!(*state, "enabled" | "static");
            Ok(if states.iter().any(is_on) {
                0
            } else if states.contains(&"not-found") {
                4
            } else {
                1
            })
        }
        "is-system-running" => {
            let units = ask(&json!({"verb": "status"}))?;
            let has_failed = units
                .as_array()
                .into_iter()
                .flatten()
                .any(|unit| text(unit, "active") == "failed");
            println!("{}", if has_failed { "degraded" } else { "running" });
            Ok(has_failed.into())
        }
        // Units are read when they start.
        "daemon-reload" | "daemon-reexec" => Ok(0),
        "get-default" => default_target(None),
        "set-default" => default_target(Some(
            units.first().ok_or_else(|| failure("Too few arguments."))?,
        )),
        "poweroff" | "reboot" | "halt" => {
            let err = Command::new(format!("/bin/{verb}")).exec();
            Err(failure(format!("/bin/{verb}: {}", describe(&err))))
        }
        "help" => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => Err(failure(format!("Unknown command verb '{verb}'."))),
    }
}

/// `service NAME COMMAND`, as before systemd.
fn service(words: &[String]) -> Result<u8, Failure> {
    let options = |verb: &str, name: &str| Options {
        found: Found {
            options: Vec::new(),
            rest: vec![verb.into(), name.into()],
        },
        is_terminal: io::stdout().is_terminal(),
    };
    match words {
        [name] if name == "--status-all" => {
            let units = ask(&json!({"verb": "status"}))?;
            for unit in units.as_array().into_iter().flatten() {
                let sign = if text(unit, "active") == "active" {
                    '+'
                } else {
                    '-'
                };
                println!(
                    " [ {sign} ]  {}",
                    text(unit, "name").trim_end_matches(".service")
                );
            }
            Ok(0)
        }
        [name, verb] => systemctl(&options(
            if verb == "force-reload" {
                "reload-or-restart"
            } else {
                verb
            },
            name,
        )),
        _ => Err(failure(
            "usage: service NAME start|stop|restart|reload|status, or service --status-all",
        )),
    }
}

fn cannot_read(err: io::Error) -> Failure {
    match err.kind() {
        ErrorKind::PermissionDenied => {
            failure("only root and the group 'adm' can read the journal")
        }
        _ => failure(format!("{}: {}", journal::PLACE, describe(&err))),
    }
}

/// The starts of the system that the journal knows, with the times of their first and last lines.
fn boots() -> Result<Vec<(String, i64, i64)>, Failure> {
    let mut found: Vec<(String, i64, i64)> = Vec::new();
    let take = |entry: Value| {
        let time = (entry["time"].as_u64().unwrap_or(0) / 1_000_000) as i64;
        let boot = text(&entry, "boot");
        match found.last_mut().filter(|last| last.0 == boot) {
            Some(last) => last.2 = time,
            None => found.push((boot.to_owned(), time, time)),
        }
    };
    Reader::open(take).map_err(cannot_read)?;
    Ok(found)
}

fn list_boots() -> Result<u8, Failure> {
    let boots = boots()?;
    println!("IDX BOOT ID                          FIRST ENTRY                 LAST ENTRY");
    for (index, (boot, first, last)) in boots.iter().enumerate() {
        let index = index as i64 + 1 - boots.len() as i64;
        let boot = boot.replace('-', "");
        println!("{index:>3} {boot} {} {}", date(*first), date(*last));
    }
    Ok(0)
}

fn journalctl(options: &Options) -> Result<u8, Failure> {
    if let Some(word) = options.found.rest.first() {
        return Err(failure(format!(
            "'{}' is not known here: use -u UNIT, -t NAME, or -g TEXT",
            String::from_utf8_lossy(word)
        )));
    }
    if options.has('k') {
        return Err(failure(
            "the messages of the kernel are not in the journal, but on the serial port",
        ));
    }
    let format = match options.get('o').as_deref() {
        None | Some("short") => Format::Short,
        Some("short-iso" | "short-precise" | "short-iso-precise" | "short-full") => Format::Precise,
        Some("cat") => Format::Text,
        Some("json" | "json-pretty") => Format::Json,
        Some(other) => return Err(failure(format!("Unknown output format '{other}'."))),
    };
    let moment = |letter: char| {
        let time = options.get(letter).map(|text| {
            journal::time(&text, dates::now())
                .ok_or_else(|| failure(format!("Failed to parse timestamp: {text}")))
        });
        time.transpose()
    };
    let priority = options.get('p').map(|name| {
        let last = name.rsplit("..").next().unwrap_or_default();
        let known = PRIORITIES
            .iter()
            .position(|own| *own == last)
            .or_else(|| last.parse().ok());
        known
            .map(|number| number as u64)
            .ok_or_else(|| failure(format!("Unknown log level {name}")))
    });
    if options.has('B') {
        return list_boots();
    }
    let boot = match options.get('b') {
        None => options.has('b').then(journal::boot),
        Some(which) => Some(journal::boot_of(&which, &boots()?).ok_or_else(|| {
            failure(format!(
                "Data from the specified boot ({which}) is not available."
            ))
        })?),
    };
    let filter = Filter {
        units: options
            .all('u')
            .iter()
            .map(|name| whole_name(name))
            .collect(),
        name: options.get('t'),
        boot,
        since: moment('S')?,
        until: moment('U')?,
        priority: priority.transpose()?,
        text: options.get('g'),
    };
    let count = match options.get('n').as_deref() {
        Some("all") => usize::MAX,
        Some(count) => count
            .trim_start_matches('+')
            .parse()
            .map_err(|_| failure(format!("Failed to parse lines '{count}'")))?,
        None if options.has('n') || options.has('f') => 10,
        None if options.has('e') => 1000,
        None => usize::MAX,
    };
    let mut lines = std::collections::VecDeque::new();
    let opened = Reader::open(|entry| {
        if filter.fits(&entry) {
            lines.push_back(journal::show(&entry, format));
            if lines.len() > count {
                lines.pop_front();
            }
        }
    });
    let mut reader = opened.map_err(cannot_read)?;
    if options.has('r') {
        lines = lines.into_iter().rev().collect();
    }
    if lines.is_empty() && !options.has('f') && format != Format::Json {
        println!("-- No entries --");
        return Ok(0);
    }
    let has_pager = options.is_terminal && !options.has('P') && !options.has('f');
    if has_pager {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        return terminal::page(&text)
            .map(|()| 0)
            .map_err(|err| failure(describe(&err)));
    }
    let mut output = io::stdout().lock();
    for line in lines {
        let _ = writeln!(output, "{line}");
    }
    while options.has('f') {
        let _ = output.flush();
        thread::sleep(Duration::from_millis(250));
        let more = reader.more(|entry| {
            if filter.fits(&entry) {
                let _ = writeln!(output, "{}", journal::show(&entry, format));
            }
        });
        more.map_err(|err| failure(format!("{}: {}", journal::PLACE, describe(&err))))?;
    }
    Ok(0)
}

fn logger(options: &Options) -> Result<u8, Failure> {
    let priority = options.get('p').map(|name| {
        let level = name.rsplit('.').next().unwrap_or_default().to_owned();
        let level = match level.as_str() {
            "error" => "err",
            "warn" => "warning",
            "panic" => "emerg",
            level => level,
        };
        let known = PRIORITIES.iter().position(|own| *own == level);
        known.ok_or_else(|| failure(format!("unknown priority name: {name}")))
    });
    let priority = priority.transpose()?.unwrap_or(5);
    let words: Vec<_> = options
        .found
        .rest
        .iter()
        .map(|word| String::from_utf8_lossy(word))
        .collect();
    let mut message = words.join(" ");
    if let Some(path) = options.get('f') {
        message = fs::read_to_string(&path)
            .map_err(|err| failure(format!("{path}: {}", describe(&err))))?;
    } else if words.is_empty() {
        let mut bytes = Vec::new();
        io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|err| failure(describe(&err)))?;
        message = String::from_utf8_lossy(&bytes).into_owned();
    }
    // Long ones are split into parts that the manager takes.
    let lines: Vec<_> = message.lines().collect();
    for part in lines.chunks(100) {
        let text: Vec<_> = part
            .iter()
            .map(|line| line.chars().take(400).collect::<String>())
            .collect();
        if options.has('s') {
            text.iter().for_each(|line| eprintln!("{line}"));
        }
        ask(
            &json!({"verb": "log", "name": options.get('t'), "priority": priority, "text": text.join("\n")}),
        )?;
    }
    Ok(0)
}

const OF_SYSTEMCTL: Known = Known {
    short: "at:lqn:p:s:fo:rhT:H:NULFPS:v",
    long: &[
        ("all", 'a'),
        ("failed", 'F'),
        ("force", 'f'),
        ("full", 'l'),
        ("help", 'h'),
        ("lines=", 'n'),
        ("no-ask-password", 'P'),
        ("no-block", 'P'),
        ("no-legend", 'L'),
        ("no-pager", 'P'),
        ("now", 'N'),
        ("output=", 'o'),
        ("plain", 'P'),
        ("property=", 'p'),
        ("quiet", 'q'),
        ("signal=", 's'),
        ("state=", 'S'),
        ("system", 'P'),
        ("type=", 't'),
        ("user", 'U'),
        ("value", 'v'),
        ("version", 'V'),
    ],
    stops_early: false,
};

const OF_JOURNALCTL: Known = Known {
    short: "u:t:n::fkreb::o:p:S:U:g:xaqPhl",
    long: &[
        ("all", 'a'),
        ("boot=?", 'b'),
        ("catalog", 'x'),
        ("dmesg", 'k'),
        ("list-boots", 'B'),
        ("follow", 'f'),
        ("full", 'l'),
        ("grep=", 'g'),
        ("help", 'h'),
        ("identifier=", 't'),
        ("lines=?", 'n'),
        ("no-hostname", 'P'),
        ("no-pager", 'P'),
        ("output=", 'o'),
        ("pager-end", 'e'),
        ("priority=", 'p'),
        ("quiet", 'q'),
        ("reverse", 'r'),
        ("since=", 'S'),
        ("system", 'P'),
        ("unit=", 'u'),
        ("until=", 'U'),
    ],
    stops_early: false,
};

const OF_LOGGER: Known = Known {
    short: "t:p:f:sih",
    long: &[
        ("file=", 'f'),
        ("help", 'h'),
        ("id", 'i'),
        ("priority=", 'p'),
        ("stderr", 's'),
        ("tag=", 't'),
    ],
    stops_early: true,
};

/// `-n 20` and `-b -1`, whose values getopt would only see without the space.
fn join_count(arguments: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut result: Vec<Vec<u8>> = Vec::new();
    for argument in arguments {
        let is_number = |text: &[u8]| !text.is_empty() && text.iter().all(u8::is_ascii_digit);
        let belongs_to = |last: &Vec<u8>| {
            let is_short = last.starts_with(b"-") && !last.starts_with(b"--");
            let number = argument.strip_prefix(b"-").unwrap_or(&argument);
            is_short
                && match last.last() {
                    Some(b'n') => argument == b"all" || is_number(&argument),
                    Some(b'b') => is_number(number),
                    _ => false,
                }
        };
        match result.last_mut() {
            Some(last) if belongs_to(last) => last.extend(argument),
            _ => result.push(argument),
        }
    }
    result
}

fn main() -> ExitCode {
    let name = std::env::args_os()
        .next()
        .map(PathBuf::from)
        .unwrap_or_default();
    let name = name
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let arguments = args::all();
    if arguments == [b"--manager"] {
        return match manager::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("systemctl: {message}");
                ExitCode::FAILURE
            }
        };
    }
    ristux_programs::end_with_reader();
    let (known, arguments) = match name.as_str() {
        "journalctl" => (OF_JOURNALCTL, join_count(arguments)),
        "logger" => (OF_LOGGER, arguments),
        _ => (OF_SYSTEMCTL, arguments),
    };
    let words = || {
        arguments
            .iter()
            .map(|word| String::from_utf8_lossy(word).into_owned())
            .collect::<Vec<_>>()
    };
    let result = if name == "service" {
        service(&words())
    } else {
        known.parse(arguments).map_err(failure).and_then(|found| {
            let options = Options {
                found,
                is_terminal: io::stdout().is_terminal(),
            };
            if options.has('V') {
                println!("systemd 257 (the services of Ristux)");
                return Ok(0);
            }
            match name.as_str() {
                "journalctl" if options.has('h') => {
                    println!("usage: journalctl [-u UNIT] [-t NAME] [-n LINES] [-f] [-r] [-b [-1]] [-p PRIORITY] [-g TEXT]\n                  [-S SINCE] [-U UNTIL] [-o short|short-iso|cat|json] [--no-pager]\n       journalctl --list-boots");
                    Ok(0)
                }
                "logger" if options.has('h') => {
                    println!("usage: logger [-s] [-t NAME] [-p PRIORITY] [-f FILE | MESSAGE]");
                    Ok(0)
                }
                "journalctl" => journalctl(&options),
                "logger" => logger(&options),
                _ if options.has('h') => {
                    println!("{USAGE}");
                    Ok(0)
                }
                _ => systemctl(&options),
            }
        })
    };
    match result {
        Ok(status) => ExitCode::from(status),
        Err((status, message)) => {
            eprintln!(
                "{}{message}",
                if name == "systemctl" {
                    String::new()
                } else {
                    format!("{name}: ")
                }
            );
            ExitCode::from(status)
        }
    }
}
