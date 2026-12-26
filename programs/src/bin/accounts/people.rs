//! Commands for users.

use std::{
    fs,
    io::{self, BufRead, Read},
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
    path::Path,
    process::Command,
};

use ristux_programs::{
    args::{self, Found, Known},
    dates, describe, processes,
};

use crate::{
    Outcome,
    files::{Failure, Files, copy, day, give, id_of, today},
    is_clean, is_good_name, name, only_word, options, password, teams, text,
};

const BAD_VALUE: u8 = 3;
const NUMBER_TAKEN: u8 = 4;
const NO_SUCH: u8 = 6;
const IN_USE: u8 = 8;
const TAKEN: u8 = 9;
const NO_HOME: u8 = 12;
const BAD_NAME: u8 = 19;

const DEFAULTS: &str = "/etc/default/useradd";

/// What new users get if nothing else is said.
struct Defaults {
    group: String,
    home: String,
    inactive: String,
    expires: String,
    shell: String,
    skeleton: String,
}

impl Defaults {
    fn read() -> Self {
        let text = fs::read_to_string(DEFAULTS).unwrap_or_default();
        let find = |name: &str, usual: &str| {
            let mut lines = text.lines().filter_map(|it| it.trim().split_once('='));
            let value = lines.find(|it| it.0 == name).map_or(usual, |it| it.1);
            value.trim_matches('"').to_owned()
        };
        Self {
            group: find("GROUP", "100"),
            home: find("HOME", "/home"),
            inactive: find("INACTIVE", "-1"),
            expires: find("EXPIRE", ""),
            shell: find("SHELL", "/bin/bash"),
            skeleton: find("SKEL", "/etc/skel"),
        }
    }

    fn text(&self) -> String {
        let Self {
            group,
            home,
            inactive,
            expires,
            shell,
            skeleton,
        } = self;
        format!(
            "GROUP={group}\nHOME={home}\nINACTIVE={inactive}\nEXPIRE={expires}\nSHELL={shell}\nSKEL={skeleton}\n"
        )
    }
}

const USERADD_HELP: &str = "\
Usage: useradd [OPTION]... USER
       useradd -D [OPTION]...
Make a new user. Nobody can log in before 'passwd USER'.

  -m, --create-home       make the home directory, with the files of /etc/skel
  -M, --no-create-home
  -d, --home-dir DIR      the home directory (/home/USER)
  -b, --base-dir DIR      the directory with the home directories
  -k, --skel DIR          instead of /etc/skel
  -s, --shell PROGRAM     what starts after the login
  -c, --comment TEXT      the full name
  -u, --uid UID           the number of the user
  -o, --non-unique        which may be one of another user
  -g, --gid GROUP         the main group; otherwise a new one with the name of the user
  -N, --no-user-group     the usual group as the main one
  -G, --groups LIST       more groups, with commas between them
  -r, --system            a user for a service, with a number below 1000
  -p, --password HASH     the password as in /etc/shadow
  -e, --expiredate DAY    the last day, such as 2030-01-31
  -f, --inactive DAYS     how long a password works after it expired
  -D, --defaults          show what new users get, or change it
";

const USERADD: Known = Known {
    short: "mMd:b:k:s:c:u:og:UNG:rp:e:f:DK:Flh",
    long: &[
        ("create-home", 'm'),
        ("no-create-home", 'M'),
        ("home-dir=", 'd'),
        ("home=", 'd'),
        ("base-dir=", 'b'),
        ("skel=", 'k'),
        ("shell=", 's'),
        ("comment=", 'c'),
        ("uid=", 'u'),
        ("non-unique", 'o'),
        ("gid=", 'g'),
        ("user-group", 'U'),
        ("no-user-group", 'N'),
        ("groups=", 'G'),
        ("system", 'r'),
        ("password=", 'p'),
        ("expiredate=", 'e'),
        ("inactive=", 'f'),
        ("defaults", 'D'),
        ("key=", 'K'),
        ("badname", '\u{3}'),
        ("badnames", '\u{3}'),
        ("no-log-init", 'l'),
        ("help", '\u{1}'),
    ],
    stops_early: false,
};

/// Who is to be made.
#[derive(Default)]
struct New {
    name: String,
    id: Option<u32>,
    may_share_id: bool,
    /// The main group, or nothing for a new one.
    group: Option<String>,
    groups: Vec<String>,
    comment: String,
    home: String,
    skeleton: Option<String>,
    shell: String,
    is_system: bool,
    hash: Option<String>,
    expires: Option<i64>,
    inactive: Option<i64>,
}

fn field(what: &str, value: String) -> Result<String, Failure> {
    match is_clean(&value) {
        true => Ok(value),
        false => Err((BAD_VALUE, format!("invalid {what} '{value}'"))),
    }
}

fn number(text: &str) -> Result<u32, Failure> {
    let number = text.parse().ok().filter(|it| *it != u32::MAX);
    number.ok_or_else(|| (BAD_VALUE, format!("invalid user ID '{text}'")))
}

fn days(text: &str) -> Result<Option<i64>, Failure> {
    match text.parse::<i64>() {
        Ok(-1) => Ok(None),
        Ok(days) if days >= 0 => Ok(Some(days)),
        _ => Err((BAD_VALUE, format!("invalid numeric argument '{text}'"))),
    }
}

fn date(text: &str) -> Result<Option<i64>, Failure> {
    day(text).ok_or_else(|| (BAD_VALUE, format!("invalid date '{text}'")))
}

fn shown(number: Option<i64>) -> String {
    number.map_or(String::new(), |it| it.to_string())
}

/// The groups in a list, which have to exist.
fn groups_in(files: &Files, list: &str) -> Result<Vec<String>, Failure> {
    let names = list.split(',').filter(|it| !it.is_empty());
    let find = |name: &str| {
        files
            .group_name(name)
            .ok_or_else(|| (NO_SUCH, format!("group '{name}' does not exist")))
    };
    names.map(find).collect()
}

/// Writes a new user into the files. Gives the numbers of the user and of the group.
fn create(files: &mut Files, new: &New) -> Result<(u32, u32), Failure> {
    let name = &new.name;
    if files.users.find(name).is_some() {
        return Err((TAKEN, format!("user '{name}' already exists")));
    }
    if new.group.is_none() && files.groups.find(name).is_some() {
        let hint = "if you want to add this user to that group, use -g.";
        return Err((TAKEN, format!("group {name} exists - {hint}")));
    }
    if let Some(id) = new
        .id
        .filter(|it| files.users.with_id(*it).is_some() && !new.may_share_id)
    {
        return Err((NUMBER_TAKEN, format!("UID {id} is not unique")));
    }
    let id = new.id.or_else(|| files.free_id(new.is_system, None, true));
    let id = id.ok_or((
        NUMBER_TAKEN,
        String::from("Can't get unique UID (no more available UIDs)"),
    ))?;
    let group = match &new.group {
        Some(group) => {
            let found = files.group_id(group);
            found.ok_or_else(|| (NO_SUCH, format!("group '{group}' does not exist")))?
        }
        None => {
            let group = files.free_id(new.is_system, Some(id), false);
            files.add_group(name, group, new.is_system, "")?
        }
    };
    let line = [
        name,
        "x",
        &id.to_string(),
        &group.to_string(),
        &new.comment,
        &new.home,
        &new.shell,
    ];
    files.users.lines.push(line.map(str::to_owned).into());
    let hash = new.hash.clone().unwrap_or_else(|| "!".into());
    let limits = if new.is_system {
        ["", "", ""]
    } else {
        ["0", "99999", "7"]
    };
    let mut secret = vec![name.clone(), hash, today().to_string()];
    secret.extend(limits.map(str::to_owned));
    secret.extend([shown(new.inactive), shown(new.expires), String::new()]);
    // Something can be left of a user that somebody removed by hand.
    files.secrets.remove(name);
    files.secrets.lines.push(secret);
    files.change_groups(name, |group, _| new.groups.iter().any(|it| it == group));
    Ok((id, group))
}

/// Makes the home directory. Only its owner and the own group can look into it.
fn make_home(home: &str, skeleton: &str, ids: (u32, u32)) -> Result<(), Failure> {
    let path = Path::new(home);
    let failed = |err: io::Error| {
        (
            NO_HOME,
            format!("cannot create directory {home}: {}", describe(&err)),
        )
    };
    if path.exists() {
        eprintln!(
            "{0}: warning: the home directory {home} already exists.",
            name()
        );
        eprintln!(
            "{}: Not copying any file from skel directory into it.",
            name()
        );
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    fs::create_dir(path).map_err(failed)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(failed)?;
    if Path::new(skeleton).is_dir() {
        copy(Path::new(skeleton), path, ids).map_err(failed)?;
    }
    chown(path, Some(ids.0), Some(ids.1)).map_err(failed)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o750)).map_err(failed)
}

fn change_defaults(found: &Found, mut defaults: Defaults) -> Outcome {
    let old = defaults.text();
    for (letter, place) in [
        ('g', &mut defaults.group),
        ('b', &mut defaults.home),
        ('f', &mut defaults.inactive),
        ('e', &mut defaults.expires),
        ('s', &mut defaults.shell),
    ] {
        if let Some(value) = text(found, letter) {
            *place = field("value", value)?;
        }
    }
    let new = defaults.text();
    if new == old {
        print!("{new}");
        return Ok(0);
    }
    let written = fs::create_dir_all("/etc/default").and_then(|()| fs::write(DEFAULTS, new));
    written.map_err(|err| {
        (
            1,
            format!("cannot create new defaults file: {}", describe(&err)),
        )
    })?;
    Ok(0)
}

pub fn useradd() -> Outcome {
    let Some(found) = options(&USERADD, USERADD_HELP)? else {
        return Ok(0);
    };
    let defaults = Defaults::read();
    if found.has('D') {
        return change_defaults(&found, defaults);
    }
    let name = only_word(&found, USERADD_HELP)?;
    if !is_good_name(&name)
        && !(found.has('\u{3}') && is_clean(&name) && !name.contains(['/', ' ']))
    {
        let hint = "use --badname to ignore";
        return Err((BAD_NAME, format!("invalid user name '{name}': {hint}")));
    }
    let base = text(&found, 'b').unwrap_or_else(|| defaults.home.clone());
    let home = text(&found, 'd').unwrap_or_else(|| format!("{base}/{name}"));
    if !home.starts_with('/') {
        return Err((BAD_VALUE, format!("invalid home directory '{home}'")));
    }
    let shell = text(&found, 's').unwrap_or_else(|| defaults.shell.clone());
    if !(shell.is_empty() || shell.starts_with('/')) {
        return Err((BAD_VALUE, format!("invalid shell '{shell}'")));
    }
    let mut new = New {
        id: text(&found, 'u').map(|it| number(&it)).transpose()?,
        may_share_id: found.has('o'),
        comment: field("comment", text(&found, 'c').unwrap_or_default())?,
        home: field("home directory", home)?,
        shell: field("shell", shell)?,
        is_system: found.has('r'),
        hash: text(&found, 'p').map(|it| field("field", it)).transpose()?,
        expires: date(&text(&found, 'e').unwrap_or(defaults.expires))?,
        inactive: days(&text(&found, 'f').unwrap_or(defaults.inactive))?,
        name,
        ..New::default()
    };
    let mut files = Files::open("useradd")?;
    new.group = text(&found, 'g');
    if new.group.is_none() && found.has('N') {
        new.group = Some(defaults.group);
    }
    if let Some(group) = new.group.as_ref().filter(|it| files.group_id(it).is_none()) {
        return Err((NO_SUCH, format!("group '{group}' does not exist")));
    }
    new.groups = groups_in(&files, &text(&found, 'G').unwrap_or_default())?;
    if !new.shell.is_empty() && !Path::new(&new.shell).exists() {
        eprintln!(
            "useradd: Warning: missing or non-executable shell '{}'",
            new.shell
        );
    }
    let ids = create(&mut files, &new)?;
    files.save()?;
    if found.has('m') && !found.has('M') {
        let skeleton = text(&found, 'k').unwrap_or(defaults.skeleton);
        make_home(&new.home, &skeleton, ids)?;
    }
    Ok(0)
}

/// A program that runs as a user, who is needed as long as it does.
fn running(id: u32) -> Option<i64> {
    let mut all = processes::all().into_iter();
    all.find(|it| it.users.contains(&id)).map(|it| it.pid)
}

fn check_unused(user: &str, line: &[String]) -> Result<(), Failure> {
    match id_of(line).and_then(running) {
        Some(pid) => Err((
            IN_USE,
            format!("user {user} is currently used by process {pid}"),
        )),
        None => Ok(()),
    }
}

const USERDEL_HELP: &str = "\
Usage: userdel [OPTION]... USER
Remove a user.

  -r, --remove   also the home directory with everything in it
  -f, --force    also while programs of the user run
";

const USERDEL: Known = Known {
    short: "rfh",
    long: &[("remove", 'r'), ("force", 'f'), ("help", '\u{1}')],
    stops_early: false,
};

/// Takes a user out of all files. Gives the line in `/etc/passwd`.
fn forget(files: &mut Files, user: &str) -> Result<Vec<String>, Failure> {
    let line = files.users.find(user).cloned();
    let line = line.ok_or_else(|| (NO_SUCH, format!("user '{user}' does not exist")))?;
    if id_of(&line) == Some(0) && user == "root" {
        return Err((IN_USE, "root cannot be removed".into()));
    }
    files.users.remove(user);
    files.secrets.remove(user);
    files.change_groups(user, |_, _| false);
    // The group of only this user goes, too.
    if let Some(group) = files.groups.find(user) {
        let is_main = line.get(3) == group.get(2);
        let is_empty = Files::members(group).is_empty();
        let has_others = files.users.lines.iter().any(|it| it.get(3) == group.get(2));
        let kept = |why: &str| eprintln!("{}: group {user} not removed because it {why}.", name());
        match (is_main, is_empty && !has_others) {
            (true, true) => files.groups.remove(user),
            (true, false) => kept("has other members"),
            _ => kept(&format!("is not the primary group of user {user}")),
        }
    }
    Ok(line)
}

/// Removes the home directory of somebody who was removed.
fn remove_home(files: &Files, user: &str, line: &[String]) -> Result<(), Failure> {
    let home = line.get(5).map_or("", String::as_str);
    let path = Path::new(home);
    let owner = fs::symlink_metadata(path).map(|it| it.uid());
    let Ok(owner) = owner else {
        eprintln!("{}: {user} home directory ({home}) not found", name());
        return Ok(());
    };
    let is_needed = files
        .users
        .lines
        .iter()
        .any(|it| it.get(5).is_some_and(|it| Path::new(it).starts_with(path)));
    if Some(owner) != id_of(line) || is_needed || path.components().count() < 3 {
        return Err((NO_HOME, format!("{home} not owned by {user}, not removing")));
    }
    let removed = fs::remove_dir_all(path);
    removed.map_err(|err| {
        (
            NO_HOME,
            format!("error removing directory {home}: {}", describe(&err)),
        )
    })
}

pub fn userdel() -> Outcome {
    let Some(found) = options(&USERDEL, USERDEL_HELP)? else {
        return Ok(0);
    };
    let user = only_word(&found, USERDEL_HELP)?;
    let mut files = Files::open("userdel")?;
    if let Some(line) = files.users.find(&user).filter(|_| !found.has('f')) {
        check_unused(&user, line)?;
    }
    let line = forget(&mut files, &user)?;
    files.save()?;
    if found.has('r') {
        remove_home(&files, &user, &line)?;
    }
    Ok(0)
}

const USERMOD_HELP: &str = "\
Usage: usermod [OPTION]... USER
Change a user.

  -G, --groups LIST     the groups besides the main one, instead of those before
  -a, --append          those of -G in addition to the others
  -r, --remove          not in those of -G any more
  -g, --gid GROUP       another main group
  -s, --shell PROGRAM   what starts after the login
  -c, --comment TEXT    the full name
  -d, --home DIR        another home directory
  -m, --move-home       move what is in the old one there
  -l, --login NAME      another name
  -u, --uid UID         another number; the files in the home directory get it, too
  -o, --non-unique      which may be one of another user
  -L, --lock            the password does not work
  -U, --unlock          it works again
  -p, --password HASH   the password as in /etc/shadow
  -e, --expiredate DAY  the last day, such as 2030-01-31; nothing for no end
  -f, --inactive DAYS   how long a password works after it expired
";

const USERMOD: Known = Known {
    short: "aG:rg:s:c:d:ml:u:oLUp:e:f:bh",
    long: &[
        ("append", 'a'),
        ("groups=", 'G'),
        ("remove", 'r'),
        ("gid=", 'g'),
        ("shell=", 's'),
        ("comment=", 'c'),
        ("home=", 'd'),
        ("move-home", 'm'),
        ("login=", 'l'),
        ("uid=", 'u'),
        ("non-unique", 'o'),
        ("lock", 'L'),
        ("unlock", 'U'),
        ("password=", 'p'),
        ("expiredate=", 'e'),
        ("inactive=", 'f'),
        ("badname", 'b'),
        ("help", '\u{1}'),
    ],
    stops_early: false,
};

pub fn usermod() -> Outcome {
    let Some(found) = options(&USERMOD, USERMOD_HELP)? else {
        return Ok(0);
    };
    let has = |letter| found.has(letter);
    let user = only_word(&found, USERMOD_HELP)?;
    if (has('a') || has('r')) && !has('G') || has('m') && !has('d') || has('L') && has('U') {
        eprint!("{USERMOD_HELP}");
        return Ok(2);
    }
    let mut files = Files::open("usermod")?;
    let old = files.users.find(&user).cloned();
    let old = old.ok_or_else(|| (NO_SUCH, format!("user '{user}' does not exist")))?;
    if old.len() < 7 {
        return Err((1, format!("the line of '{user}' in /etc/passwd is damaged")));
    }
    if found.options.is_empty() {
        eprint!("usermod: no options\n{USERMOD_HELP}");
        return Ok(2);
    }
    let mut new = old.clone();
    if let Some(name) = text(&found, 'l').filter(|it| *it != user) {
        if !is_good_name(&name) {
            return Err((BAD_VALUE, format!("invalid user name '{name}'")));
        }
        if files.users.find(&name).is_some() {
            return Err((TAKEN, format!("user '{name}' already exists")));
        }
        check_unused(&user, &old)?;
        new[0] = name;
    }
    if let Some(id) = text(&found, 'u').map(|it| number(&it)).transpose()?
        && Some(id) != id_of(&old)
    {
        if files.users.with_id(id).is_some() && !has('o') {
            return Err((NUMBER_TAKEN, format!("UID '{id}' already exists")));
        }
        check_unused(&user, &old)?;
        new[2] = id.to_string();
    }
    if let Some(group) = text(&found, 'g') {
        let id = files.group_id(&group);
        let id = id.ok_or_else(|| (NO_SUCH, format!("group '{group}' does not exist")))?;
        new[3] = id.to_string();
    }
    if let Some(comment) = text(&found, 'c') {
        new[4] = field("field", comment)?;
    }
    if let Some(home) = text(&found, 'd') {
        if !home.starts_with('/') {
            return Err((
                BAD_VALUE,
                format!("homedir must be an absolute path: '{home}'"),
            ));
        }
        new[5] = field("field", home)?;
    }
    if let Some(shell) = text(&found, 's') {
        let shell = field("field", shell)?;
        if !shell.is_empty() && !Path::new(&shell).exists() {
            eprintln!("usermod: Warning: missing or non-executable shell '{shell}'");
        }
        new[6] = shell;
    }
    if let Some(list) = text(&found, 'G') {
        let wanted = groups_in(&files, &list)?;
        files.change_groups(&user, |group, is_member| {
            let is_wanted = wanted.iter().any(|it| it == group);
            match (has('a'), has('r')) {
                (true, _) => is_member || is_wanted,
                (_, true) => is_member && !is_wanted,
                _ => is_wanted,
            }
        });
    }
    if new[0] != user {
        for line in files.groups.lines.iter_mut().filter(|it| it.len() > 3) {
            let names = Files::members(line).into_iter();
            let names: Vec<String> = names
                .map(|it| if it == user { new[0].clone() } else { it })
                .collect();
            line[3] = names.join(",");
        }
    }
    if let Some(secret) = files.secrets.find_mut(&user) {
        secret.resize(9, String::new());
        secret[0].clone_from(&new[0]);
        if let Some(hash) = text(&found, 'p') {
            secret[1] = field("field", hash)?;
            secret[2] = today().to_string();
        }
        if has('L') && !secret[1].starts_with('!') {
            secret[1].insert(0, '!');
        }
        if has('U') {
            match secret[1].strip_prefix('!') {
                Some("") => eprintln!(
                    "usermod: unlocking the user's password would result in a passwordless account.\nYou should set a password with usermod -p to unlock this user's password."
                ),
                Some(rest) => secret[1] = rest.to_owned(),
                None => {}
            }
        }
        if let Some(text) = text(&found, 'e') {
            secret[7] = shown(date(&text)?);
        }
        if let Some(text) = text(&found, 'f') {
            secret[6] = shown(days(&text)?);
        }
    }
    let (home, old_home) = (new[5].clone(), old[5].clone());
    let ids = |line: &[String]| (id_of(line).unwrap_or(0), line[3].parse().unwrap_or(0));
    let (old_ids, new_ids) = (ids(&old), ids(&new));
    if let Some(line) = files.users.find_mut(&user) {
        *line = new;
    }
    if has('m') && home != old_home && Path::new(&home).exists() {
        return Err((NO_HOME, format!("directory {home} exists")));
    }
    files.save()?;
    let failed = |err: io::Error| {
        (
            NO_HOME,
            format!("cannot change the directory {home}: {}", describe(&err)),
        )
    };
    if has('m') && home != old_home && Path::new(&old_home).is_dir() {
        if let Some(parent) = Path::new(&home).parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        let moved = match fs::rename(&old_home, &home) {
            // Another volume needs a copy.
            Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
                let copied = Command::new("/bin/cp")
                    .args(["-a", "--", &old_home, &home])
                    .status();
                match copied {
                    Ok(status) if status.success() => fs::remove_dir_all(&old_home),
                    Ok(_) => Err(io::Error::other("not everything could be copied")),
                    Err(err) => Err(err),
                }
            }
            other => other,
        };
        moved.map_err(|err| {
            let reason = describe(&err);
            (
                NO_HOME,
                format!("cannot rename directory {old_home} to {home}: {reason}"),
            )
        })?;
    }
    if old_ids != new_ids && old_ids.0 != 0 && Path::new(&home).is_dir() {
        give(Path::new(&home), old_ids, new_ids).map_err(failed)?;
    }
    Ok(0)
}

const CHPASSWD_HELP: &str = "\
Usage: chpasswd [-e]
Set the passwords of the users in the input, which has lines with NAME:PASSWORD.

  -e, --encrypted   the passwords are hashes as in /etc/shadow
";

pub fn chpasswd() -> Outcome {
    let known = Known {
        short: "ec:s:mh",
        long: &[
            ("encrypted", 'e'),
            ("crypt-method=", 'c'),
            ("sha-rounds=", 's'),
            ("md5", 'm'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    let Some(found) = options(&known, CHPASSWD_HELP)? else {
        return Ok(0);
    };
    let mut files = Files::open("chpasswd")?;
    let mut status = 0;
    for (index, line) in io::stdin().lock().split(b'\n').enumerate() {
        let line = line.map_err(|err| (1, describe(&err)))?;
        let number = index + 1;
        let mut fail = |text: String| {
            eprintln!("chpasswd: {text}");
            status = 1;
        };
        let Some(at) = line.iter().position(|it| *it == b':') else {
            fail(format!("line {number}: missing new password"));
            continue;
        };
        let user = String::from_utf8_lossy(&line[..at]).into_owned();
        let password = &line[at + 1..];
        let Some(secret) = files.secrets.find_mut(&user).filter(|it| it.len() > 2) else {
            fail(format!("line {number}: user '{user}' does not exist"));
            continue;
        };
        let hash = if found.has('e') {
            String::from_utf8_lossy(password).into_owned()
        } else {
            let mut salt = [0; 16];
            let random = fs::File::open("/dev/urandom").and_then(|mut it| it.read_exact(&mut salt));
            random.map_err(|err| (1, format!("/dev/urandom: {}", describe(&err))))?;
            String::from_utf8_lossy(&password::hash(password, &salt)).into_owned()
        };
        if !is_clean(&hash) {
            fail(format!("line {number}: that is no hash of a password"));
            continue;
        }
        secret[1] = hash;
        secret[2] = today().to_string();
    }
    files.save()?;
    Ok(status)
}

const CHAGE_HELP: &str = "\
Usage: chage [OPTION]... USER
Show or change how long a password and an account can be used.

  -l, --list             show it
  -d, --lastday DAY      when the password was changed; 0 asks for a new one
  -M, --maxdays DAYS     how long a password can be used; -1 for no end
  -m, --mindays DAYS     how long it cannot be changed again
  -W, --warndays DAYS    how early to warn
  -I, --inactive DAYS    how long it works after it expired; -1 for no end
  -E, --expiredate DAY   the last day of the account, such as 2030-01-31; -1 for no end
";

pub fn chage() -> Outcome {
    let known = Known {
        short: "ld:M:m:W:I:E:ih",
        long: &[
            ("list", 'l'),
            ("lastday=", 'd'),
            ("maxdays=", 'M'),
            ("mindays=", 'm'),
            ("warndays=", 'W'),
            ("inactive=", 'I'),
            ("expiredate=", 'E'),
            ("iso8601", 'i'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    let Some(found) = options(&known, CHAGE_HELP)? else {
        return Ok(0);
    };
    let user = only_word(&found, CHAGE_HELP)?;
    let mut files = Files::open("chage")?;
    if files.users.find(&user).is_none() {
        return Err((1, format!("user '{user}' does not exist in /etc/passwd")));
    }
    let Some(secret) = files.secrets.find_mut(&user) else {
        return Err((1, format!("user '{user}' does not exist in /etc/shadow")));
    };
    secret.resize(9, String::new());
    if found.has('l') {
        show_limits(secret, found.has('i'));
        return Ok(0);
    }
    let mut has_change = false;
    for (letter, index) in [('d', 2), ('m', 3), ('M', 4), ('W', 5), ('I', 6), ('E', 7)] {
        let Some(text) = text(&found, letter) else {
            continue;
        };
        has_change = true;
        let value = if matches!(letter, 'd' | 'E') {
            date(&text)
        } else {
            days(&text)
        };
        secret[index] = shown(value.map_err(|err| (2, err.1))?);
    }
    if !has_change {
        eprint!("{CHAGE_HELP}");
        return Ok(2);
    }
    files.save()?;
    Ok(0)
}

fn show_limits(secret: &[String], is_short: bool) {
    let number = |index: usize| secret[index].parse::<i64>().ok();
    let shown = |day: Option<i64>| {
        let format: &[u8] = if is_short { b"%Y-%m-%d" } else { b"%b %d, %Y" };
        let text = |day: i64| {
            let time = day.saturating_mul(86_400);
            String::from_utf8_lossy(&dates::format(format, time, &dates::parts(time, true)))
                .into_owned()
        };
        day.map_or("never".into(), text)
    };
    let (changed, most, inactive) = (number(2), number(4), number(6));
    // So many days are no limit.
    let end = changed
        .zip(most.filter(|it| *it < 10_000))
        .map(|(changed, most)| changed + most);
    let last = end.zip(inactive).map(|(end, inactive)| end + inactive);
    let days = match changed {
        Some(0) => [(); 3].map(|()| "password must be changed".into()),
        _ => [shown(changed), shown(end), shown(last)],
    };
    let [changed, end, last] = days;
    println!("Last password change\t\t\t\t\t: {changed}");
    println!("Password expires\t\t\t\t\t: {end}");
    println!("Password inactive\t\t\t\t\t: {last}");
    println!("Account expires\t\t\t\t\t\t: {}", shown(number(7)));
    let days = |index| number(index).unwrap_or(-1);
    println!(
        "Minimum number of days between password change\t\t: {}",
        days(3)
    );
    println!(
        "Maximum number of days between password change\t\t: {}",
        days(4)
    );
    println!(
        "Number of days of warning before password expires\t: {}",
        days(5)
    );
}

const CHSH_HELP: &str = "\
Usage: chsh -s PROGRAM [USER]
Choose what starts after the login. This needs 'sudo'.

  -s, --shell PROGRAM   such as /bin/bash
";

pub fn chsh() -> Outcome {
    let known = Known {
        short: "s:h",
        long: &[("shell=", 's'), ("help", '\u{1}')],
        stops_early: false,
    };
    let Some(found) = options(&known, CHSH_HELP)? else {
        return Ok(0);
    };
    let user = match found.rest.first() {
        Some(name) => String::from_utf8_lossy(name).into_owned(),
        // 'sudo' says who has called it.
        None => std::env::var("SUDO_USER").unwrap_or_else(|_| "root".into()),
    };
    let Some(shell) = text(&found, 's') else {
        eprint!("{CHSH_HELP}");
        return Ok(1);
    };
    let mut files = Files::open("chsh")?;
    let line = files.users.find_mut(&user).filter(|it| it.len() > 6);
    let line = line.ok_or_else(|| (1, format!("user '{user}' does not exist")))?;
    let shell = field("shell", shell).map_err(|err| (1, err.1))?;
    if !shell.starts_with('/') {
        return Err((1, format!("Invalid entry: {shell}")));
    }
    if !Path::new(&shell).exists() {
        eprintln!("chsh: Warning: {shell} does not exist");
    }
    line[6] = shell;
    files.save()?;
    Ok(0)
}

const ADDUSER_HELP: &str = "\
Usage: adduser [OPTION]... USER
       adduser USER GROUP
       addgroup [--gid GID] [--system] GROUP
Make a user with a home directory, and ask for a password. Or put a user into a group, or make a
group.

  --disabled-password   do not ask for a password
  --disabled-login      the same
  --comment TEXT        the full name, also as --gecos
  --home DIR, --no-create-home
  --shell PROGRAM, --uid UID, --gid GID, --ingroup GROUP
  --system              a user for a service, without a password
  --group               with --system: a group with the same name, too
  --quiet
";

/// `adduser` and `addgroup` of Debian.
pub fn add_easily() -> Outcome {
    let known = Known {
        short: "qh",
        long: &[
            ("disabled-password", 'P'),
            ("disabled-login", 'P'),
            ("gecos=", 'c'),
            ("comment=", 'c'),
            ("home=", 'd'),
            ("no-create-home", 'M'),
            ("shell=", 's'),
            ("uid=", 'u'),
            ("gid=", 'g'),
            ("ingroup=", 'i'),
            ("system", 'r'),
            ("group", 'G'),
            ("quiet", 'q'),
            ("allow-bad-names", 'B'),
            ("allow-all-names", 'B'),
            ("force-badname", 'B'),
            ("add-extra-groups", 'x'),
            ("debug", 'D'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    let Some(found) = options(&known, ADDUSER_HELP)? else {
        return Ok(0);
    };
    let say = |text: String| {
        if !found.has('q') {
            println!("info: {text}")
        }
    };
    let words: Vec<String> = found
        .rest
        .iter()
        .map(|it| String::from_utf8_lossy(it).into_owned())
        .collect();
    if let [user, group] = words.as_slice() {
        let mut files = Files::open("adduser")?;
        if files.users.find(user).is_none() {
            return Err((2, format!("The user `{user}' does not exist.")));
        }
        let Some(line) = files.groups.find(group) else {
            return Err((3, format!("The group `{group}' does not exist.")));
        };
        if Files::members(line).iter().any(|it| it == user) {
            say(format!(
                "The user `{user}' is already a member of `{group}'."
            ));
            return Ok(0);
        }
        say(format!("Adding user `{user}' to group `{group}' ..."));
        files.change_groups(user, |name, is_member| is_member || name == group);
        files.save()?;
        return Ok(0);
    }
    let user = only_word(&found, ADDUSER_HELP)?;
    let is_system = found.has('r');
    if !is_good_name(&user) {
        return Err((
            1,
            "Please enter a username matching the rules: letters, digits, - and _".into(),
        ));
    }
    let mut files = Files::open("adduser")?;
    let group = text(&found, 'g').map(|it| number(&it)).transpose()?;
    if name() == "addgroup" || found.has('G') && !is_system {
        if files.groups.find(&user).is_some() {
            let text = format!("The group `{user}' already exists.");
            return if is_system {
                say(text);
                Ok(0)
            } else {
                Err((1, text))
            };
        }
        if let Some(id) = group.filter(|it| files.groups.with_id(*it).is_some()) {
            return Err((1, format!("The GID `{id}' is already in use.")));
        }
        let id = files.add_group(&user, group, is_system, "")?;
        say(format!("Adding group `{user}' (GID {id}) ..."));
        files.save()?;
        return Ok(0);
    }
    if files.users.find(&user).is_some() {
        let text = format!("The user `{user}' already exists.");
        return if is_system {
            say(text + " Exiting.");
            Ok(0)
        } else {
            Err((1, text))
        };
    }
    let defaults = Defaults::read();
    let nowhere = is_system && text(&found, 'd').is_none();
    let home = text(&found, 'd').unwrap_or_else(|| match nowhere {
        true => "/nonexistent".into(),
        false => format!("{}/{user}", defaults.home),
    });
    let main = match text(&found, 'i').or_else(|| group.map(|it| it.to_string())) {
        Some(group) => Some(group),
        // Services without a group of their own have the one of nobody.
        None if is_system && !found.has('G') => ["nogroup", "users"]
            .iter()
            .find(|it| files.groups.find(it).is_some())
            .map(|it| (*it).into()),
        None => None,
    };
    let usual = if is_system {
        "/usr/sbin/nologin"
    } else {
        "/bin/bash"
    };
    let new = New {
        name: user.clone(),
        id: text(&found, 'u').map(|it| number(&it)).transpose()?,
        group: main,
        comment: field("comment", text(&found, 'c').unwrap_or_default())?,
        home: field("home directory", home)?,
        shell: field("shell", text(&found, 's').unwrap_or_else(|| usual.into()))?,
        is_system,
        skeleton: Some(defaults.skeleton),
        ..New::default()
    };
    say(format!(
        "Adding {}user `{user}' ...",
        if is_system { "system " } else { "" }
    ));
    let ids = create(&mut files, &new)?;
    files.save()?;
    drop(files);
    say(format!(
        "Adding new user `{user}' (UID {}) with group {} ...",
        ids.0, ids.1
    ));
    if !found.has('M') && !nowhere {
        say(format!("Creating home directory `{}' ...", new.home));
        make_home(&new.home, new.skeleton.as_deref().unwrap_or_default(), ids)?;
    }
    if !is_system && !found.has('P') {
        let status = Command::new("/bin/passwd").arg(&user).status();
        let status = status.map_err(|err| (1, format!("passwd: {}", describe(&err))))?;
        if !status.success() {
            return Err((
                1,
                format!("`{user}' has no password yet; set one with 'passwd {user}'"),
            ));
        }
    }
    Ok(0)
}

const DELUSER_HELP: &str = "\
Usage: deluser [OPTION]... USER
       deluser USER GROUP
Remove a user, or take one out of a group.

  --remove-home   also the home directory with everything in it
  --quiet
";

/// `deluser` of Debian.
pub fn remove_easily() -> Outcome {
    let known = Known {
        short: "qh",
        long: &[
            ("remove-home", 'r'),
            ("quiet", 'q'),
            ("system", 's'),
            ("group", 'G'),
            ("force", 'f'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    if args::all().iter().any(|it| it == b"--group") {
        return teams::remove_easily();
    }
    let Some(found) = options(&known, DELUSER_HELP)? else {
        return Ok(0);
    };
    let say = |text: String| {
        if !found.has('q') {
            println!("info: {text}")
        }
    };
    let words: Vec<String> = found
        .rest
        .iter()
        .map(|it| String::from_utf8_lossy(it).into_owned())
        .collect();
    if let [user, group] = words.as_slice() {
        return teams::leave(user, group, &say);
    }
    let user = only_word(&found, DELUSER_HELP)?;
    let mut files = Files::open("deluser")?;
    let Some(line) = files.users.find(&user) else {
        let text = format!("The user `{user}' does not exist.");
        return if found.has('s') {
            say(text + " Exiting.");
            Ok(0)
        } else {
            Err((2, text))
        };
    };
    check_unused(&user, line)?;
    say(format!("Removing user `{user}' ..."));
    let line = forget(&mut files, &user)?;
    files.save()?;
    if found.has('r') {
        say("Removing files ...".into());
        remove_home(&files, &user, &line)?;
    }
    Ok(0)
}
