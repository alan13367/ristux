//! Users and groups, from `/etc/passwd` and `/etc/group`.

use std::{fs, io, os::unix::process::CommandExt, process::Command};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Account {
    pub name: String,
    pub user: u32,
    pub group: u32,
    pub home: String,
    pub shell: String,
}

impl Account {
    fn parse(line: &str) -> Option<Self> {
        let fields: Vec<_> = line.split(':').collect();
        let &[name, _, user, group, _, home, shell, ..] = &fields[..] else {
            return None;
        };
        let or = |text: &str, usual: &str| if text.is_empty() { usual } else { text }.to_owned();
        Some(Self {
            name: name.to_owned(),
            user: user.parse().ok()?,
            group: group.parse().ok()?,
            home: or(home, "/"),
            shell: or(shell, "/bin/sh"),
        })
    }

    fn find(fits: impl Fn(&Self) -> bool) -> Option<Self> {
        let text = fs::read_to_string("/etc/passwd").ok()?;
        text.lines().filter_map(Self::parse).find(fits)
    }

    pub fn by_name(name: &str) -> Option<Self> {
        Self::find(|account| account.name == name)
    }

    pub fn by_id(user: u32) -> Option<Self> {
        Self::find(|account| account.user == user)
    }

    /// Its own group, and those that have it as a member.
    pub fn groups(&self) -> Vec<u32> {
        let text = fs::read_to_string("/etc/group").unwrap_or_default();
        groups_in(&text, &self.name, self.group)
    }

    /// Makes a command run with the rights of this user, and nothing more.
    pub fn apply(&self, command: &mut Command) {
        let groups = self.groups();
        let (user, group) = (self.user, self.group);
        // SAFETY: These are system calls, which may be made between `fork` and `exec`, and the
        // list was made before.
        unsafe {
            command.pre_exec(move || {
                let is_done = libc::setgroups(groups.len() as _, groups.as_ptr()) == 0
                    && libc::setgid(group) == 0
                    && libc::setuid(user) == 0;
                if is_done {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
    }

    /// Makes this process run with the rights of this user, and no others of its groups. There is no way
    /// back.
    pub fn become_it(&self) -> io::Result<()> {
        // SAFETY: These calls take no pointers that are used. The order matters.
        let is_done = unsafe {
            libc::setgroups(0, std::ptr::null()) == 0
                && libc::setgid(self.group) == 0
                && libc::setuid(self.user) == 0
        };
        match is_done {
            true => Ok(()),
            false => Err(io::Error::last_os_error()),
        }
    }
}

fn groups_in(text: &str, name: &str, own: u32) -> Vec<u32> {
    let others = text.lines().filter_map(|line| {
        let fields: Vec<_> = line.split(':').collect();
        let is_member = fields.get(3)?.split(',').any(|member| member == name);
        let group = fields[2].parse().ok()?;
        (is_member && group != own).then_some(group)
    });
    [own].into_iter().chain(others).collect()
}

/// The number of a group.
pub fn group(name: &str) -> Option<u32> {
    let text = fs::read_to_string("/etc/group").ok()?;
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == name).then(|| fields.nth(1)?.parse().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_read() {
        let account = Account::parse("ana:x:1001:1002:Ana:/home/ana:").unwrap();
        assert_eq!((account.user, account.group), (1001, 1002));
        assert_eq!((&*account.home, &*account.shell), ("/home/ana", "/bin/sh"));
        assert_eq!(Account::parse("ana:x:1:"), None);
        let groups = "root:x:0:\nsudo:x:27:bob,ana\nana:x:1002:ana\naudio:x:29:anabel\n";
        assert_eq!(groups_in(groups, "ana", 1002), [1002, 27]);
    }
}
