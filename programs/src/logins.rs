//! Who is logged in. There is no list of logins as in `/var/run/utmp`: the processes tell,
//! because each terminal belongs to a session.

use std::{collections::HashMap, fs, os::unix::fs::MetadataExt};

use crate::{
    dates,
    processes::{self, Names, Process, terminal_name},
};

/// Somebody at a terminal.
pub struct Login {
    pub user: String,
    /// Such as `tty1` or `pts/0`.
    pub terminal: String,
    /// The shell.
    pub pid: i64,
    /// When that began, in seconds since 1970.
    pub time: i64,
    /// The computer from which it was, if it was another one.
    pub host: String,
    /// Seconds since somebody typed something.
    pub idle: i64,
    /// What runs in front.
    pub command: String,
    /// The time on CPUs of all processes there, and of the one in front.
    pub ticks: (u64, u64),
}

/// Those that only wait for a user, or have let one in.
const NOT_YET: [&str; 7] = [
    "login", "getty", "agetty", "init", "sshd", "greeter", "request",
];

/// All of them, the first ones first.
pub fn all() -> Vec<Login> {
    let users = Names::users();
    let mut all = processes::all();
    all.sort_by_key(|it| (it.started, it.pid));
    let boot = processes::boot_time();
    let mut terminals: HashMap<u64, Vec<&Process>> = HashMap::new();
    for process in all.iter().filter(|it| it.terminal != 0) {
        terminals.entry(process.terminal).or_default().push(process);
    }
    let mut found = Vec::new();
    for (terminal, members) in terminals {
        let Some(name) = terminal_name(terminal) else {
            continue;
        };
        let is_shell = |it: &&&Process| !NOT_YET.contains(&it.name.as_str());
        let Some(shell) = members.iter().find(is_shell) else {
            continue;
        };
        // Terminals inside a window or `tmux` belong to a session that is somewhere else.
        let above = all.iter().find(|it| it.pid == shell.parent);
        let is_inside =
            name.starts_with("pts/") && above.is_none_or(|it| !it.name.starts_with("sshd"));
        if is_inside {
            continue;
        }
        let environment = fs::read(format!("/proc/{}/environ", shell.pid)).unwrap_or_default();
        let client = environment.split(|byte| *byte == 0);
        let mut client = client.filter_map(|it| it.strip_prefix(b"SSH_CONNECTION="));
        let host = client
            .next()
            .map(|it| String::from_utf8_lossy(it).into_owned())
            .unwrap_or_default();
        let front = members.iter().rev().find(|it| it.group == it.foreground);
        let front = front.unwrap_or(shell);
        let used = fs::metadata(format!("/dev/{name}")).map_or(0, |data| data.atime());
        let ticks = members
            .iter()
            .map(|it| it.user_ticks + it.system_ticks)
            .sum();
        let started = (shell.started / 100) as i64;
        found.push(Login {
            user: users.name(shell.users[0]),
            terminal: name,
            pid: shell.pid,
            time: boot + started,
            host: host.split(' ').next().unwrap_or_default().into(),
            idle: (dates::now() - used.max(boot + started)).max(0),
            command: front.command_line(),
            ticks: (ticks, front.user_ticks + front.system_ticks),
        });
    }
    found.sort_by(|a, b| (a.time, &a.terminal).cmp(&(b.time, &b.terminal)));
    found
}
