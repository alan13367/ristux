//! The processes that use the most of the processors or of the memory, again and again.

use std::{
    collections::HashMap,
    fs,
    io::{self, IsTerminal, Write},
    time::Duration,
};

use ristux_programs::{
    args::Known,
    describe,
    processes::{self, Names, Process, TICKS},
    terminal,
};

use crate::{Outcome, options, processes::cut, shown};

const HELP: &str = "\
Usage: top [OPTION]...
Show the processes, those first that use the most of the processors.

  -b, --batch-mode       write everything one after the other, for files and programs
  -c, --cmdline-toggle   whole command lines
  -d, --delay=SECONDS    time between two rounds (3)
  -E, -e                 accepted
  -i, --idle-toggle      leave out those that do nothing
  -n, --iterations=COUNT stop after COUNT rounds
  -o, --sort-override=FIELD  sort by %CPU, %MEM, PID, RES, VIRT, TIME+, USER, or COMMAND
  -p, --pid=PIDS         only these processes
  -u, -U, --filter-any-user=USER  only processes of USER
  -w, --width=COLUMNS    how wide lines can be

Keys: q ends, P sorts by processor, M by memory, T by time, N by number, c shows command lines.
";

const KNOWN: Known = Known {
    short: "bcd:E:e:Hin:o:p:sSu:U:w::1hV",
    long: &[
        ("batch-mode", 'b'),
        ("cmdline-toggle", 'c'),
        ("delay=", 'd'),
        ("idle-toggle", 'i'),
        ("iterations=", 'n'),
        ("sort-override=", 'o'),
        ("pid=", 'p'),
        ("filter-any-user=", 'U'),
        ("filter-only-euser=", 'u'),
        ("width=", 'w'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// How much time the processors spent on what, from `/proc/stat`.
fn processor_times() -> Vec<u64> {
    let text = fs::read_to_string("/proc/stat").unwrap_or_default();
    let line = text.lines().next().unwrap_or_default();
    let mut times: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map(|word| word.parse().unwrap_or(0))
        .collect();
    times.resize(8, 0);
    times
}

fn processor_count() -> usize {
    let text = fs::read_to_string("/proc/stat").unwrap_or_default();
    let lines = text.lines().skip(1);
    lines
        .take_while(|line| line.starts_with("cpu"))
        .count()
        .max(1)
}

struct Row {
    process: Process,
    cpu: f64,
    memory: f64,
}

/// A size in KiB that fits into a column.
fn size(kib: u64, width: usize) -> String {
    let text = kib.to_string();
    if text.len() <= width {
        return text;
    }
    let mut value = kib as f64;
    for unit in ['m', 'g', 't'] {
        value /= 1024.0;
        let text = format!("{value:.1}{unit}");
        if text.len() <= width {
            return text;
        }
    }
    text
}

pub fn run() -> Outcome {
    let Some(found) = options(&KNOWN, "top", HELP)? else {
        return Ok(0);
    };
    let (mut is_batch, mut has_arguments, mut only_busy) = (false, false, false);
    let (mut delay, mut rounds, mut width) = (3.0, u64::MAX, None);
    let (mut pids, mut user, mut order) = (Vec::new(), None, String::from("%CPU"));
    let mut is_backwards = false;
    for (letter, value) in found.options {
        let text = shown(&value.unwrap_or_default());
        let bad = |what: &str| (1, format!("bad {what} '{text}'"));
        match letter {
            'b' => is_batch = true,
            'c' => has_arguments = true,
            'i' => only_busy = true,
            'd' => {
                let seconds = text.replace(',', ".").parse::<f64>().ok();
                let seconds = seconds.filter(|seconds| seconds.is_finite() && *seconds >= 0.0);
                delay = seconds.ok_or_else(|| bad("delay interval"))?.min(1e6);
            }
            'n' => {
                let count = text.parse().ok().filter(|count| *count > 0);
                rounds = count.ok_or_else(|| bad("iterations argument"))?;
            }
            'o' => {
                is_backwards = text.starts_with('-');
                order = text.trim_start_matches(['+', '-']).to_uppercase();
                const FIELDS: [&str; 9] = [
                    "%CPU", "%MEM", "PID", "RES", "VIRT", "TIME+", "TIME", "USER", "COMMAND",
                ];
                if !FIELDS.contains(&order.as_str()) {
                    return Err((1, format!("unrecognized field name '{text}'")));
                }
            }
            'p' => {
                for pid in text.split([',', ' ']) {
                    pids.push(pid.parse::<i64>().map_err(|_| bad("pid"))?);
                }
            }
            'u' | 'U' => {
                let id = Names::users().id(&text);
                user = Some(id.ok_or_else(|| (1, String::from("Invalid user")))?);
            }
            'w' => width = text.parse::<usize>().ok().or(Some(512)),
            _ => {}
        }
    }
    if !is_batch && !io::stdout().is_terminal() {
        return Err((1, String::from("failed tty get")));
    }
    let keys = match is_batch {
        true => None,
        false => Some(terminal::Keys::new().map_err(|_| (1, String::from("failed tty get")))?),
    };
    let processors = processor_count();
    let names = Names::users();
    let mut times = processor_times();
    let ticks_of = |list: Vec<Process>| -> HashMap<(i64, u64), u64> {
        let entry = |process: Process| ((process.pid, process.started), process.ticks());
        list.into_iter().map(entry).collect()
    };
    let mut ticks = ticks_of(processes::all());
    // The first round also needs a time to compare with.
    let mut wait = 0.3;
    let mut round = 0;
    loop {
        if let Some(key) = pause(keys.as_ref(), wait) {
            match key {
                b'q' | 3 => break,
                b'P' => order = String::from("%CPU"),
                b'M' => order = String::from("%MEM"),
                b'T' => order = String::from("TIME+"),
                b'N' => order = String::from("PID"),
                b'c' => has_arguments = !has_arguments,
                b'i' => only_busy = !only_busy,
                _ => {}
            }
        }
        wait = delay;
        let now = processor_times();
        let passed: Vec<u64> = now
            .iter()
            .zip(&times)
            .map(|(now, before)| now.saturating_sub(*before))
            .collect();
        let all = processes::all();
        let total: u64 = passed.iter().sum::<u64>().max(1);
        let elapsed = (total as f64 / processors as f64).max(1.0);
        let memory = processes::numbers_in("/proc/meminfo").unwrap_or_default();
        let kib = |name: &str| memory.get(name).copied().unwrap_or(0);
        let new_ticks = ticks_of(all.clone());
        let counts = |states: &[char]| {
            let found = all.iter();
            found
                .filter(|process| states.contains(&process.state))
                .count()
        };
        let mut lines = vec![
            format!("top - {}", processes::summary()),
            format!(
                "Tasks: {:3} total, {:3} running, {:3} sleeping, {:3} stopped, {:3} zombie",
                all.len(),
                counts(&['R']),
                counts(&['S', 'D', 'I']),
                counts(&['T', 't']),
                counts(&['Z'])
            ),
        ];
        let share = |index: usize| passed[index] as f64 * 100.0 / total as f64;
        lines.push(format!(
            "%Cpu(s):{:5.1} us,{:5.1} sy,{:5.1} ni,{:5.1} id,{:5.1} wa,{:5.1} hi,{:5.1} si,{:5.1} st ",
            share(0),
            share(2),
            share(1),
            share(3),
            share(4),
            share(5),
            share(6),
            share(7)
        ));
        let mib = |kib: u64| kib as f64 / 1024.0;
        let cache = kib("Buffers") + kib("Cached") + kib("SReclaimable");
        lines.push(format!(
            "MiB Mem :{:9.1} total,{:9.1} free,{:9.1} used,{:9.1} buff/cache     ",
            mib(kib("MemTotal")),
            mib(kib("MemFree")),
            mib(kib("MemTotal").saturating_sub(kib("MemAvailable"))),
            mib(cache)
        ));
        lines.push(format!(
            "MiB Swap:{:9.1} total,{:9.1} free,{:9.1} used.{:9.1} avail Mem ",
            mib(kib("SwapTotal")),
            mib(kib("SwapFree")),
            mib(kib("SwapTotal").saturating_sub(kib("SwapFree"))),
            mib(kib("MemAvailable"))
        ));
        lines.push(String::new());
        let title =
            "    PID USER      PR  NI    VIRT    RES    SHR S  %CPU  %MEM     TIME+ COMMAND";
        lines.push(title.to_owned());
        let mut rows: Vec<Row> = all
            .into_iter()
            .filter(|process| pids.is_empty() || pids.contains(&process.pid))
            .filter(|process| user.is_none_or(|user| process.users[1] == user))
            .map(|process| {
                let before = ticks.get(&(process.pid, process.started)).copied();
                let used = process.ticks().saturating_sub(before.unwrap_or(0));
                Row {
                    cpu: used as f64 * 100.0 / elapsed,
                    memory: process.resident as f64 * 100.0 / kib("MemTotal").max(1) as f64,
                    process,
                }
            })
            .filter(|row| !only_busy || row.cpu > 0.0)
            .collect();
        rows.sort_by(|a, b| {
            let (one, two) = (&a.process, &b.process);
            let found = match order.as_str() {
                "%MEM" | "RES" => two.resident.cmp(&one.resident),
                "VIRT" => two.size.cmp(&one.size),
                "PID" => two.pid.cmp(&one.pid),
                "TIME+" | "TIME" => two.ticks().cmp(&one.ticks()),
                "USER" => names.name(two.users[1]).cmp(&names.name(one.users[1])),
                "COMMAND" => two.name.cmp(&one.name),
                _ => b.cpu.total_cmp(&a.cpu),
            };
            let found = if is_backwards { found.reverse() } else { found };
            found.then(one.pid.cmp(&two.pid))
        });
        lines.extend(rows.iter().map(|row| line(row, &names, has_arguments)));
        let mut text = String::new();
        if is_batch {
            if round > 0 {
                text += "\n";
            }
            for line in &lines {
                text += cut(line, width.unwrap_or(512));
                text += "\n";
            }
        } else {
            let (height, columns) = terminal::size(1).unwrap_or((24, 80));
            text += "\x1b[H";
            for (index, line) in lines.iter().take(height).enumerate() {
                let line = cut(line, columns);
                text += if index > 0 { "\r\n" } else { "" };
                match *line == *cut(title, columns) {
                    true => text += &format!("\x1b[7m{line:<columns$}\x1b[27m"),
                    false => text += line,
                }
                text += "\x1b[K";
            }
            text += "\x1b[J";
        }
        let mut out = io::stdout().lock();
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|err| (1, describe(&err)))?;
        (times, ticks) = (now, new_ticks);
        round += 1;
        if round >= rounds {
            break;
        }
    }
    if !is_batch {
        println!();
    }
    Ok(0)
}

fn pause(keys: Option<&terminal::Keys>, seconds: f64) -> Option<u8> {
    match keys {
        Some(keys) => keys.next((seconds * 1000.0) as u64),
        None => {
            std::thread::sleep(Duration::from_secs_f64(seconds));
            None
        }
    }
}

fn line(row: &Row, names: &Names, has_arguments: bool) -> String {
    let process = &row.process;
    let shared = fs::read_to_string(format!("/proc/{}/statm", process.pid)).unwrap_or_default();
    let shared = shared.split_whitespace().nth(2);
    let shared: u64 = shared.and_then(|pages| pages.parse().ok()).unwrap_or(0) * 4;
    let hundredths = process.ticks() * 100 / TICKS;
    let time = format!(
        "{}:{:02}.{:02}",
        hundredths / 6000,
        hundredths / 100 % 60,
        hundredths % 100
    );
    let mut user = names.name(process.users[1]);
    if user.len() > 8 {
        user = user.chars().take(7).collect::<String>() + "+";
    }
    let priority = match process.priority {
        ..-99 => String::from("rt"),
        priority => priority.to_string(),
    };
    let command = match has_arguments {
        true => process.command_line(),
        false => process.name.clone(),
    };
    format!(
        "{:>7} {user:<8} {priority:>3} {:>3} {:>7} {:>6} {:>6} {} {:>5.1} {:>5.1} {time:>9} {command}",
        process.pid,
        process.nice,
        size(process.size / 1024, 7),
        size(process.resident, 6),
        size(shared, 6),
        process.state,
        row.cpu,
        row.memory
    )
}
