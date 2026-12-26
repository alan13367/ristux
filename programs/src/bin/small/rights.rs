//! Commands that run another one in another way: `runuser`, `setpriv`, and `stdbuf`.

use std::{ffi::OsString, io, os::unix::process::CommandExt};

use ristux_programs::{
    accounts::{self, Account},
    args::Known,
    describe, signals,
};

use crate::{Outcome, command, options, shown, size};

fn last_error() -> String {
    describe(&io::Error::last_os_error())
}

const RUNUSER_HELP: &str = "\
Usage: runuser -u USER [--] COMMAND [ARGUMENT]...
       runuser [OPTION]... [-] [USER [ARGUMENT]...]
Run a command as another user. Only root can do that, and needs no password.

  -u, --user USER         run COMMAND itself, without a shell
  -g, --group GROUP       with another group
  -G, --supp-group GROUP  also with this one
  -, -l, --login          a shell as after a login
  -c, --command COMMAND   give COMMAND to the shell
  -s, --shell SHELL       use this shell
  -m, -p, --preserve-environment  keep the variables
";

/// Without `-u` it is the same as `su`, which asks root for no password.
fn become_su() -> (u8, String) {
    let args = std::env::args_os().skip(1);
    let err = std::process::Command::new("su").args(args).exec();
    (1, format!("failed to execute su: {}", describe(&err)))
}

pub fn runuser() -> Outcome {
    const RUNUSER: Known = Known {
        short: "u:g:G:lc:s:mpfw:PThV",
        long: &[
            ("user=", 'u'),
            ("group=", 'g'),
            ("supp-group=", 'G'),
            ("login", 'l'),
            ("command=", 'c'),
            ("session-command=", 'c'),
            ("shell=", 's'),
            ("preserve-environment", 'm'),
            ("fast", 'f'),
            ("whitelist-environment=", 'w'),
            ("pty", 'P'),
            ("no-pty", 'T'),
            ("help", '\u{1}'),
            ("version", '\u{2}'),
        ],
        stops_early: true,
    };

    let Some(found) = options(&RUNUSER, "runuser", RUNUSER_HELP)? else {
        return Ok(0);
    };
    // SAFETY: Always works.
    if unsafe { libc::geteuid() } != 0 {
        return Err((1, "may not be used by non-root users".into()));
    }
    let Some(name) = found.value('u').map(shown) else {
        return Err(become_su());
    };
    if found.options.iter().any(|it| "cfls".contains(it.0)) {
        let text = "options --{shell,fast,command,session-command,login} and --user are mutually exclusive";
        return Err((1, text.into()));
    }
    if found.rest.is_empty() {
        return Err((1, "no command was specified".into()));
    }
    let account = Account::by_name(&name).ok_or_else(|| {
        let text = "does not exist or the user entry does not contain all the required fields";
        (1, format!("user {name} {text}"))
    })?;
    let group_of = |name: &[u8]| {
        let name = shown(name);
        accounts::group(&name).ok_or((1, format!("group {name} does not exist")))
    };
    let mut groups = account.groups();
    let mut group = account.group;
    if let Some(name) = found.value('g') {
        group = group_of(name)?;
        groups = vec![group];
    }
    for (_, name) in found.options.iter().filter(|it| it.0 == 'G') {
        groups.push(group_of(name.as_deref().unwrap_or_default())?);
    }
    take(Some(&groups), [Some(group); 2], [Some(account.user); 2])?;
    // Any failure to start it is a 1 here, as on Linux.
    let (_, text) = run(&found.rest, |command| {
        if !found.has('m') && !found.has('p') {
            command
                .env("HOME", &account.home)
                .env("USER", &account.name);
            command.env("LOGNAME", &account.name);
        }
    });
    Err((1, text))
}

/// Takes groups and then users, first the real and then the effective one.
fn take(
    groups: Option<&[u32]>,
    group: [Option<u32>; 2],
    user: [Option<u32>; 2],
) -> Result<(), (u8, String)> {
    const KEEP: u32 = u32::MAX;

    let fail = |what: &str| Err((127, format!("{what} failed: {}", last_error())));
    // SAFETY: The calls only read the list, and get its size.
    unsafe {
        if let Some(groups) = groups
            && libc::setgroups(groups.len() as _, groups.as_ptr().cast()) != 0
        {
            return fail("setgroups");
        }
        let [real, effective] = group.map(|it| it.unwrap_or(KEEP));
        if group != [None; 2] && libc::setresgid(real, effective, effective) != 0 {
            return fail("setresgid");
        }
        let [real, effective] = user.map(|it| it.unwrap_or(KEEP));
        if user != [None; 2] && libc::setresuid(real, effective, effective) != 0 {
            return fail("setresuid");
        }
    }
    Ok(())
}

/// Becomes a command. Returns only if that fails.
fn run(words: &[Vec<u8>], prepare: impl FnOnce(&mut std::process::Command)) -> (u8, String) {
    let mut program = command(words);
    prepare(&mut program);
    let err = program.exec();
    let status = if err.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    };
    let name = words.first().map(|word| shown(word)).unwrap_or_default();
    (
        status,
        format!("failed to execute {name}: {}", describe(&err)),
    )
}

const SETPRIV_HELP: &str = "\
Usage: setpriv [OPTION]... COMMAND [ARGUMENT]...
Run a command as another user or with fewer rights.

  -d, --dump             show the own rights
      --nnp, --no-new-privs  it can never get more rights
      --ruid USER        the real user
      --euid USER        the user whose rights count
      --reuid USER       both
      --rgid GROUP       the real group
      --egid GROUP       the group whose rights count
      --regid GROUP      both
      --clear-groups     no other groups
      --keep-groups      keep the other groups
      --init-groups      those of the new user
      --groups LIST      these ones
      --pdeathsig SIGNAL get SIGNAL when the parent ends, or clear that
      --reset-env        only HOME, SHELL, USER, LOGNAME, and PATH
";

const SETPRIV: Known = Known {
    short: "dhV",
    long: &[
        ("dump", 'd'),
        ("nnp", 'n'),
        ("no-new-privs", 'n'),
        ("ruid=", 'u'),
        ("euid=", 'U'),
        ("reuid=", 'e'),
        ("rgid=", 'g'),
        ("egid=", 'G'),
        ("regid=", 'E'),
        ("clear-groups", 'c'),
        ("keep-groups", 'k'),
        ("init-groups", 'i'),
        ("groups=", 's'),
        ("pdeathsig=", 'p'),
        ("reset-env", 'r'),
        ("bounding-set=", 'b'),
        ("inh-caps=", 'b'),
        ("ambient-caps=", 'b'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

fn dump() -> u8 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        let mut lines = text.lines();
        let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
        value
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let (users, groups, others) = (field("Uid"), field("Gid"), field("Groups"));
    let get = |list: &[String], index: usize| list.get(index).cloned().unwrap_or_default();
    println!("uid: {}\neuid: {}", get(&users, 0), get(&users, 1));
    println!("gid: {}\negid: {}", get(&groups, 0), get(&groups, 1));
    let others = if others.is_empty() {
        "[none]".into()
    } else {
        others.join(",")
    };
    println!("Supplementary groups: {others}");
    // SAFETY: These only ask, and the last one writes a number.
    let (has_nnp, signal) = unsafe {
        let mut signal = 0;
        libc::prctl(libc::PR_GET_PDEATHSIG, &raw mut signal);
        (libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0), signal)
    };
    println!("no_new_privs: {has_nnp}");
    println!("Inheritable capabilities: [none]\nAmbient capabilities: [none]");
    let signal: i32 = signal;
    match signal {
        0 => println!("Parent death signal: [none]"),
        _ => println!("Parent death signal: {signal}"),
    }
    0
}

pub fn setpriv() -> Outcome {
    let Some(found) = options(&SETPRIV, "setpriv", SETPRIV_HELP)? else {
        return Ok(0);
    };
    if found.has('d') {
        return Ok(dump());
    }
    if found.rest.is_empty() {
        return Err((1, "No program specified".into()));
    }
    let user = |letters: &str, what: &str| {
        let Some(text) = letters.chars().find_map(|it| found.value(it)).map(shown) else {
            return Ok(None);
        };
        let id = text
            .parse()
            .ok()
            .or_else(|| Account::by_name(&text).map(|it| it.user));
        id.map(Some)
            .ok_or((1, format!("failed to parse {what}: '{text}'")))
    };
    let group_id = |text: &str| text.parse().ok().or_else(|| accounts::group(text));
    let group = |letters: &str, what: &str| {
        let Some(text) = letters.chars().find_map(|it| found.value(it)).map(shown) else {
            return Ok(None);
        };
        group_id(&text)
            .map(Some)
            .ok_or((1, format!("failed to parse {what}: '{text}'")))
    };
    let users = [user("ue", "reuid")?, user("Ue", "reuid")?];
    let groups = [group("gE", "regid")?, group("GE", "regid")?];
    let choices = ['c', 'k', 'i', 's']
        .iter()
        .filter(|it| found.has(**it))
        .count();
    if groups != [None; 2] && choices == 0 {
        let text = "--[re]gid requires --keep-groups, --clear-groups, --init-groups, or --groups";
        return Err((1, text.into()));
    }
    if choices > 1 {
        let text = "options --clear-groups, --keep-groups, --init-groups and --groups are mutually exclusive";
        return Err((1, text.into()));
    }
    let others = if found.has('c') {
        Some(Vec::new())
    } else if found.has('i') {
        let user = users[0].or(users[1]).and_then(Account::by_id);
        let text = "--init-groups requires --ruid or --reuid, and a known user";
        Some(user.ok_or((1, text.into()))?.groups())
    } else if let Some(list) = found.value('s').map(shown) {
        let ids = list.split(',').map(|it| group_id(it).ok_or(it.to_owned()));
        let ids: Result<Vec<u32>, String> = ids.collect();
        Some(ids.map_err(|it| (1, format!("Invalid supplementary group id: '{it}'")))?)
    } else {
        None
    };
    let signal = match found.value('p').map(shown).as_deref() {
        None | Some("keep") => None,
        Some("clear") => Some(0),
        Some(name) => Some(signals::number(name).ok_or((1, format!("unknown signal: {name}")))?),
    };
    // SAFETY: Only passes numbers.
    if found.has('n') && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err((
            127,
            format!("disallow granting new privileges failed: {}", last_error()),
        ));
    }
    let mut environment = Vec::new();
    if found.has('r') {
        // SAFETY: Always works.
        let user = users[1].unwrap_or_else(|| unsafe { libc::geteuid() });
        if let Some(account) = Account::by_id(user) {
            let path = if user == 0 {
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin"
            } else {
                "/usr/local/bin:/usr/bin:/bin"
            };
            environment = vec![
                ("SHELL", account.shell),
                ("HOME", account.home),
                ("USER", account.name.clone()),
                ("LOGNAME", account.name),
                ("PATH", path.into()),
            ];
        }
    }
    take(others.as_deref(), groups, users)?;
    // It would be forgotten with another user.
    // SAFETY: Only passes numbers.
    if let Some(signal) = signal
        && unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal) } != 0
    {
        return Err((
            127,
            format!("set parent death signal failed: {}", last_error()),
        ));
    }
    Err(run(&found.rest, |command| {
        if found.has('r') {
            // Without the kind of terminal, nothing works in one.
            let kind = std::env::var_os("TERM");
            command
                .env_clear()
                .envs(environment)
                .envs(kind.map(|it| ("TERM", it)));
        }
    }))
}

const STDBUF_HELP: &str = "\
Usage: stdbuf OPTION... COMMAND
Run COMMAND with other sizes for what it collects before it writes or after it reads.

  -i, --input=MODE   standard input
  -o, --output=MODE  standard output
  -e, --error=MODE   standard error

MODE is L for whole lines, 0 for nothing at all, or a number of bytes. Programs of Ristux write
each line at once in any case, so this is for those that were made for Linux.
";

const STDBUF: Known = Known {
    short: "i:o:e:hV",
    long: &[
        ("input=", 'i'),
        ("output=", 'o'),
        ("error=", 'e'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: true,
};

pub fn stdbuf() -> Outcome {
    let found = match options(&STDBUF, "stdbuf", STDBUF_HELP) {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(0),
        Err((_, text)) => return Err((125, text)),
    };
    let tried = "Try 'stdbuf --help' for more information.";
    if found.rest.is_empty() {
        return Err((125, format!("missing operand\n{tried}")));
    }
    if found.options.is_empty() {
        return Err((
            125,
            format!("you must specify a buffering mode option\n{tried}"),
        ));
    }
    let mut variables = Vec::new();
    for (letter, mode) in &found.options {
        let mode = shown(mode.as_deref().unwrap_or_default());
        let name = match letter {
            'i' => "_STDBUF_I",
            'o' => "_STDBUF_O",
            _ => "_STDBUF_E",
        };
        if mode == "L" {
            if *letter == 'i' {
                return Err((125, format!("line buffering stdin is meaningless\n{tried}")));
            }
            variables.push((name, OsString::from("L")));
            continue;
        }
        let bytes = size(&mode).ok_or((125, format!("invalid mode ‘{mode}’")))?;
        variables.push((name, bytes.to_string().into()));
    }
    let mut program = command(&found.rest);
    let err = program.envs(variables).exec();
    let status = if err.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    };
    let name = shown(&found.rest[0]);
    Err((
        status,
        format!("failed to run command ‘{name}’: {}", describe(&err)),
    ))
}
