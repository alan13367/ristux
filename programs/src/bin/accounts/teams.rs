//! Commands for groups.

use ristux_programs::args::Known;

use crate::{
    Outcome,
    files::{Failure, Files, id_of},
    is_good_name, only_word, options, text,
};

const GROUPADD_HELP: &str = "\
Usage: groupadd [OPTION]... GROUP
Make a new group.

  -g, --gid GID       its number
  -r, --system        a group of the system, with a number below 1000
  -o, --non-unique    the number may be one of another group
  -f, --force         it is fine if there is one already
  -U, --users LIST    the users in it
  -p, --password HASH accepted, but groups have no passwords
";

const NUMBER_TAKEN: u8 = 4;
const NO_SUCH: u8 = 6;
const IN_USE: u8 = 8;
const TAKEN: u8 = 9;

fn number(text: &str) -> Result<u32, Failure> {
    // The last one means nobody.
    let number = text.parse().ok().filter(|it| *it != u32::MAX);
    number.ok_or_else(|| (3, format!("invalid group ID '{text}'")))
}

impl Files {
    /// Makes a group, and says its number.
    pub fn add_group(
        &mut self,
        name: &str,
        id: Option<u32>,
        is_system: bool,
        members: &str,
    ) -> Result<u32, Failure> {
        let id = id.or_else(|| self.free_id(is_system, None, false));
        let id = id.ok_or((
            4,
            String::from("Can't get unique GID (no more available GIDs)"),
        ))?;
        let line = [name, "x", &id.to_string(), members];
        self.groups.lines.push(line.map(str::to_owned).into());
        Ok(id)
    }

    /// The names in a list, which have to be users.
    fn users_in(&self, list: &str, status: u8) -> Result<String, Failure> {
        let names: Vec<&str> = list.split(',').filter(|it| !it.is_empty()).collect();
        match names.iter().find(|it| self.users.find(it).is_none()) {
            Some(name) => Err((status, format!("user '{name}' does not exist"))),
            None => Ok(names.join(",")),
        }
    }
}

pub fn groupadd() -> Outcome {
    let known = Known {
        short: "g:rofU:p:K:h",
        long: &[
            ("gid=", 'g'),
            ("system", 'r'),
            ("non-unique", 'o'),
            ("force", 'f'),
            ("users=", 'U'),
            ("password=", 'p'),
            ("key=", 'K'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    let Some(found) = options(&known, GROUPADD_HELP)? else {
        return Ok(0);
    };
    let name = only_word(&found, GROUPADD_HELP)?;
    if !is_good_name(&name) {
        return Err((3, format!("'{name}' is not a valid group name")));
    }
    let mut files = Files::open("groupadd")?;
    if files.groups.find(&name).is_some() {
        return match found.has('f') {
            true => Ok(0),
            false => Err((TAKEN, format!("group '{name}' already exists"))),
        };
    }
    let mut id = text(&found, 'g').map(|it| number(&it)).transpose()?;
    if let Some(taken) = id.filter(|it| files.groups.with_id(*it).is_some() && !found.has('o')) {
        match found.has('f') {
            true => id = None,
            false => return Err((NUMBER_TAKEN, format!("GID '{taken}' already exists"))),
        }
    }
    let members = files.users_in(&text(&found, 'U').unwrap_or_default(), NO_SUCH)?;
    files.add_group(&name, id, found.has('r'), &members)?;
    files.save()?;
    Ok(0)
}

const GROUPMOD_HELP: &str = "\
Usage: groupmod [OPTION]... GROUP
Change a group.

  -n, --new-name NAME   another name
  -g, --gid GID         another number
  -o, --non-unique      which may be one of another group
  -U, --users LIST      the users in it
  -a, --append          those of -U in addition to the ones there
";

pub fn groupmod() -> Outcome {
    let known = Known {
        short: "n:g:oU:ap:h",
        long: &[
            ("new-name=", 'n'),
            ("gid=", 'g'),
            ("non-unique", 'o'),
            ("users=", 'U'),
            ("append", 'a'),
            ("password=", 'p'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    let Some(found) = options(&known, GROUPMOD_HELP)? else {
        return Ok(0);
    };
    let name = only_word(&found, GROUPMOD_HELP)?;
    let mut files = Files::open("groupmod")?;
    let old = files.groups.find(&name).cloned();
    let old = old.ok_or_else(|| (NO_SUCH, format!("group '{name}' does not exist")))?;
    let old_id = id_of(&old);
    let mut new = old;
    if let Some(id) = text(&found, 'g').map(|it| number(&it)).transpose()? {
        if Some(id) != old_id && files.groups.with_id(id).is_some() && !found.has('o') {
            return Err((NUMBER_TAKEN, format!("GID '{id}' already exists")));
        }
        new[2] = id.to_string();
        // Users whose group it is keep it.
        for user in files.users.lines.iter_mut().filter(|it| it.len() > 3) {
            if user[3].parse().ok() == old_id {
                user[3] = id.to_string();
            }
        }
    }
    if let Some(name) = text(&found, 'n').filter(|it| *it != new[0]) {
        if !is_good_name(&name) {
            return Err((3, format!("invalid group name '{name}'")));
        }
        if files.groups.find(&name).is_some() {
            return Err((TAKEN, format!("group '{name}' already exists")));
        }
        new[0] = name;
    }
    if let Some(list) = text(&found, 'U') {
        let list = files.users_in(&list, NO_SUCH)?;
        let mut members = if found.has('a') {
            Files::members(&new)
        } else {
            Vec::new()
        };
        for name in list.split(',').filter(|it| !it.is_empty()) {
            if !members.iter().any(|it| it == name) {
                members.push(name.to_owned());
            }
        }
        new.resize(4, String::new());
        new[3] = members.join(",");
    }
    if let Some(line) = files.groups.find_mut(&name) {
        *line = new;
    }
    files.save()?;
    Ok(0)
}

const GROUPDEL_HELP: &str = "\
Usage: groupdel [-f] GROUP
Remove a group. Files that belong to it keep its number.

  -f, --force   also if it is the main group of a user
";

const GROUPDEL: Known = Known {
    short: "fh",
    long: &[("force", 'f'), ("help", '\u{1}')],
    stops_early: false,
};

pub fn groupdel() -> Outcome {
    let Some(found) = options(&GROUPDEL, GROUPDEL_HELP)? else {
        return Ok(0);
    };
    let name = only_word(&found, GROUPDEL_HELP)?;
    let mut files = Files::open("groupdel")?;
    let Some(line) = files.groups.find(&name) else {
        return Err((NO_SUCH, format!("group '{name}' does not exist")));
    };
    let id = id_of(line);
    let user = files
        .users
        .lines
        .iter()
        .find(|it| it.get(3).and_then(|it| it.parse().ok()) == id);
    if let Some(user) = user.filter(|_| !found.has('f')) {
        return Err((
            IN_USE,
            format!("cannot remove the primary group of user '{}'", user[0]),
        ));
    }
    files.groups.remove(&name);
    files.save()?;
    Ok(0)
}

const DELGROUP_HELP: &str = "\
Usage: delgroup [OPTION]... GROUP
       delgroup USER GROUP
Remove a group, or a user from a group.

  --quiet           say nothing
  --only-if-empty   not if there are users in it
";

pub fn remove_easily() -> Outcome {
    let known = Known {
        short: "qh",
        long: &[
            ("quiet", 'q'),
            ("only-if-empty", 'e'),
            ("system", 's'),
            ("group", 'g'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    let Some(found) = options(&known, DELGROUP_HELP)? else {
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
        return leave(user, group, &say);
    }
    let name = only_word(&found, DELGROUP_HELP)?;
    let mut files = Files::open("delgroup")?;
    let Some(line) = files.groups.find(&name) else {
        return Err((3, format!("The group `{name}' does not exist.")));
    };
    let id = id_of(line);
    if found.has('e') && !Files::members(line).is_empty() {
        return Err((5, format!("The group `{name}' is not empty!")));
    }
    let user = files
        .users
        .lines
        .iter()
        .find(|it| it.get(3).and_then(|it| it.parse().ok()) == id);
    if let Some(user) = user {
        return Err((
            7,
            format!("`{}' still has `{name}' as their primary group!", user[0]),
        ));
    }
    say(format!("Removing group `{name}' ..."));
    files.groups.remove(&name);
    files.save()?;
    Ok(0)
}

/// Takes a user out of a group, for `deluser` and `delgroup`.
pub fn leave(user: &str, group: &str, say: &dyn Fn(String)) -> Outcome {
    let mut files = Files::open("deluser")?;
    if files.users.find(user).is_none() {
        return Err((2, format!("The user `{user}' does not exist.")));
    }
    let Some(line) = files.groups.find(group) else {
        return Err((3, format!("The group `{group}' does not exist.")));
    };
    if !Files::members(line).iter().any(|it| it == user) {
        return Err((
            6,
            format!("The user `{user}' is not a member of group `{group}'."),
        ));
    }
    say(format!("Removing user `{user}' from group `{group}' ..."));
    files.change_groups(user, |name, is_member| is_member && name != group);
    files.save()?;
    Ok(0)
}

const GPASSWD_HELP: &str = "\
Usage: gpasswd -a USER GROUP
       gpasswd -d USER GROUP
       gpasswd -M USER,... GROUP
Put a user into a group, take one out, or say who is in it. Groups have no passwords here.
";

pub fn gpasswd() -> Outcome {
    let known = Known {
        short: "a:d:M:A:rRQ:h",
        long: &[
            ("add=", 'a'),
            ("delete=", 'd'),
            ("members=", 'M'),
            ("administrators=", 'A'),
            ("delete-password", 'r'),
            ("remove-password", 'r'),
            ("restrict", 'R'),
            ("help", '\u{1}'),
        ],
        stops_early: false,
    };
    let Some(found) = options(&known, GPASSWD_HELP)? else {
        return Ok(0);
    };
    let group = only_word(&found, GPASSWD_HELP)?;
    if found.has('r') || found.has('R') {
        return Ok(0);
    }
    if found.has('A') || !(found.has('a') || found.has('d') || found.has('M')) {
        return Err((
            1,
            "groups have no passwords and nobody who may change them but root".into(),
        ));
    }
    let mut files = Files::open("gpasswd")?;
    if files.groups.find(&group).is_none() {
        return Err((3, format!("group '{group}' does not exist in /etc/group")));
    }
    if let Some(user) = text(&found, 'a') {
        files.users_in(&user, 3)?;
        println!("Adding user {user} to group {group}");
        files.change_groups(&user, |name, is_member| is_member || name == group);
    }
    if let Some(user) = text(&found, 'd') {
        println!("Removing user {user} from group {group}");
        let line = files
            .groups
            .find(&group)
            .map(|it| Files::members(it))
            .unwrap_or_default();
        if !line.contains(&user) {
            return Err((3, format!("user '{user}' is not a member of '{group}'")));
        }
        files.change_groups(&user, |name, is_member| is_member && name != group);
    }
    if let Some(list) = text(&found, 'M') {
        let members = files.users_in(&list, 3)?;
        if let Some(line) = files.groups.find_mut(&group) {
            line.resize(4, String::new());
            line[3] = members;
        }
    }
    files.save()?;
    Ok(0)
}
