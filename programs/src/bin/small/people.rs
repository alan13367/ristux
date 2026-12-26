//! Who uses the computer: `who`, `users`, and `w`.

use std::fmt::Write;
use std::os::unix::fs::MetadataExt;

use ristux_programs::{
    args::Known,
    dates, logins,
    processes::{self, summary},
};

use crate::{Outcome, options, shown};

fn date(time: i64, format: &str) -> String {
    shown(&dates::format(
        format.as_bytes(),
        time,
        &dates::parts(time, false),
    ))
}

const WHO_HELP: &str = "\
Usage: who [OPTION]... [am i]
Show who is logged in.

  -a, --all      the same as -b -T -u
  -b, --boot     when the system was started
  -H, --heading  a line with the names of the columns
  -m             only the own terminal
  -q, --count    only the names, and how many
  -s, --short    name, terminal, and time (default)
  -T, -w, --mesg whether others may write to the terminal
  -u, --users    how long nothing was typed, and the number of the shell
";

const WHO: Known = Known {
    short: "abdHlmpqrstTwuhV",
    long: &[
        ("all", 'a'),
        ("boot", 'b'),
        ("dead", 'd'),
        ("heading", 'H'),
        ("login", 'l'),
        ("lookup", 'l'),
        ("process", 'p'),
        ("count", 'q'),
        ("runlevel", 'r'),
        ("short", 's'),
        ("time", 't'),
        ("mesg", 'T'),
        ("message", 'T'),
        ("writable", 'T'),
        ("users", 'u'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

pub fn who() -> Outcome {
    let Some(found) = options(&WHO, "who", WHO_HELP)? else {
        return Ok(0);
    };
    let has = |letter| found.has(letter) || found.has('a');
    let logins = logins::all();
    if found.has('q') {
        let names: Vec<&str> = logins.iter().map(|it| it.user.as_str()).collect();
        println!("{}\n# users={}", names.join(" "), names.len());
        return Ok(0);
    }
    let is_own = found.has('m') || found.rest.len() == 2;
    let own = std::fs::read_link("/proc/self/fd/0").unwrap_or_default();
    let has_state = has('T') || has('w');
    let state = |text: &str| {
        if has_state {
            format!(" {text}")
        } else {
            String::new()
        }
    };
    if found.has('H') {
        let mark = if has_state {
            "NAME       LINE"
        } else {
            "NAME     LINE"
        };
        let rest = if has('u') {
            "IDLE          PID COMMENT"
        } else {
            "COMMENT"
        };
        println!("{mark}         TIME             {rest}");
    }
    if has('b') {
        let time = date(processes::boot_time(), "%Y-%m-%d %H:%M");
        println!("{:8}{} {:12} {time}", "", state(" "), "system boot");
    }
    // Asking only for the start of the system shows nobody.
    let only_boot = found.has('b') && !found.options.iter().any(|it| "asuTwm".contains(it.0));
    let others = found.options.iter().any(|it| "dlprt".contains(it.0));
    if only_boot || (others && !has('u') && !found.has('s')) {
        return Ok(0);
    }
    for login in &logins {
        let place = format!("/dev/{}", login.terminal);
        if is_own && own.as_os_str() != place.as_str() {
            continue;
        }
        let may_write = std::fs::metadata(&place).is_ok_and(|data| data.mode() & 0o020 != 0);
        let mark = state(if may_write { "+" } else { "-" });
        let time = date(login.time, "%Y-%m-%d %H:%M");
        let mut line = format!("{:8}{mark} {:12} {time}", login.user, login.terminal);
        if has('u') {
            let idle = match login.idle {
                0..60 => "  .  ".into(),
                60..86400 => format!("{:02}:{:02}", login.idle / 3600, login.idle / 60 % 60),
                _ => " old ".to_owned(),
            };
            let _ = write!(line, " {idle} {:11}", login.pid);
        }
        if !login.host.is_empty() {
            let _ = write!(line, " ({})", login.host);
        }
        println!("{line}");
    }
    Ok(0)
}

const USERS_HELP: &str = "\
Usage: users
Show the names of those who are logged in, once for each terminal.
";

const USERS: Known = Known {
    short: "",
    long: &[("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

pub fn users() -> Outcome {
    if options(&USERS, "users", USERS_HELP)?.is_none() {
        return Ok(0);
    }
    let mut names: Vec<String> = logins::all().into_iter().map(|it| it.user).collect();
    names.sort();
    if !names.is_empty() {
        println!("{}", names.join(" "));
    }
    Ok(0)
}

const W_HELP: &str = "\
Usage: w [OPTION]... [USER]
Show who is logged in, and what they do.

  -h, --no-header  only the list
  -s, --short      without the time of the login and those on CPUs
  -f, --from       without the computer from which they came
  -i, --ip-addr    show its address (always)
  -p, --pids       also the numbers of the shell and of what runs
";

const W: Known = Known {
    short: "husfoiptV",
    long: &[
        ("no-header", 'h'),
        ("no-current", 'u'),
        ("short", 's'),
        ("from", 'f'),
        ("old-style", 'o'),
        ("ip-addr", 'i'),
        ("pids", 'p'),
        ("terminal", 't'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// Seconds as `12.00s`, `3:20`, `5:00m`, or `2days`.
fn idle_text(seconds: i64) -> String {
    match seconds {
        ..60 => format!("{seconds}.00s"),
        60..3600 => format!("{}:{:02} ", seconds / 60, seconds % 60),
        3600..172_800 => format!("{}:{:02}m", seconds / 3600, seconds / 60 % 60),
        _ => format!("{}days", seconds / 86400),
    }
}

fn cpu_text(ticks: u64) -> String {
    match ticks / 100 {
        seconds if seconds < 60 => format!("{seconds}.{:02}s", ticks % 100),
        _ => idle_text((ticks / 100) as i64),
    }
}

pub fn w() -> Outcome {
    let Some(found) = options(&W, "w", W_HELP)? else {
        return Ok(0);
    };
    let is_short = found.has('s');
    let has_from = !found.has('f');
    if !found.has('h') {
        println!(" {}", summary());
        let from = if has_from { "FROM             " } else { "" };
        let times = match (is_short, has_from) {
            (true, _) => "  IDLE WHAT",
            (false, true) => "LOGIN@   IDLE   JCPU   PCPU  WHAT",
            (false, false) => " LOGIN@   IDLE   JCPU   PCPU  WHAT",
        };
        println!("USER     TTY      {from}{times}");
    }
    let only = found.rest.first().map(|it| shown(it));
    for login in logins::all() {
        if only.as_ref().is_some_and(|name| *name != login.user) {
            continue;
        }
        let mut line = format!("{:8.8} {:8.8} ", login.user, login.terminal);
        if has_from {
            let host = if login.host.is_empty() {
                "-"
            } else {
                &login.host
            };
            let _ = write!(line, "{host:16.16} ");
        }
        if !is_short {
            let time = match dates::now() - login.time {
                ..43200 => date(login.time, "%H:%M"),
                43200..604_800 => date(login.time, "%a%H"),
                _ => date(login.time, "%d%b%y"),
            };
            let _ = write!(line, "{time:7} ");
        }
        let _ = write!(line, "{:>6} ", idle_text(login.idle));
        if !is_short {
            let _ = write!(
                line,
                "{:>6} {:>6} ",
                cpu_text(login.ticks.0),
                cpu_text(login.ticks.1)
            );
        }
        if found.has('p') {
            let _ = write!(line, "{} ", login.pid);
        }
        println!("{line} {}", login.command);
    }
    Ok(0)
}
