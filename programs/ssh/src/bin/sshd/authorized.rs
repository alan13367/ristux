//! `~/.ssh/authorized_keys`: which keys open an account, and what they may do.

use std::{fs, io::Read, os::unix::fs::MetadataExt, path::Path};

use ristux_programs::accounts::Account;
use ristux_ssh::keys::PublicKey;

use crate::settings::Settings;

/// What somebody who came in with a key may do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rights {
    pub command: Option<String>,
    pub has_terminal: bool,
    pub can_forward: bool,
    pub can_use_agent: bool,
    pub environment: Vec<(String, String)>,
}

impl Default for Rights {
    fn default() -> Self {
        Self {
            command: None,
            has_terminal: true,
            can_forward: true,
            can_use_agent: true,
            environment: Vec::new(),
        }
    }
}

impl Rights {
    /// Reads the options before a key, and gives the rest of the line. A line with an option
    /// that is not known opens nothing, because the option may be there to protect something.
    fn parse(line: &str) -> Option<(Self, &str)> {
        let mut rights = Self::default();
        let mut rest = line;
        loop {
            let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '-')?;
            let (name, after) = rest.split_at(end);
            let mut value = String::new();
            rest = after;
            if let Some(quoted) = after.strip_prefix("=\"") {
                let mut letters = quoted.char_indices().peekable();
                loop {
                    match letters.next()? {
                        (_, '\\') if letters.peek().is_some_and(|(_, next)| *next == '"') => {
                            letters.next();
                            value.push('"');
                        }
                        (at, '"') => {
                            rest = &quoted[at + 1..];
                            break;
                        }
                        (_, letter) => value.push(letter),
                    }
                }
            }
            match name.to_lowercase().as_str() {
                "restrict" => {
                    (rights.has_terminal, rights.can_forward) = (false, false);
                    rights.can_use_agent = false;
                }
                "pty" => rights.has_terminal = true,
                "no-pty" => rights.has_terminal = false,
                "port-forwarding" => rights.can_forward = true,
                "agent-forwarding" => rights.can_use_agent = true,
                "no-agent-forwarding" => rights.can_use_agent = false,
                "no-port-forwarding" => rights.can_forward = false,
                "command" => rights.command = Some(value),
                // They are about things that do not exist here.
                "no-x11-forwarding" | "no-user-rc" | "x11-forwarding" | "user-rc" => {}
                _ => return None,
            }
            match rest.strip_prefix(',') {
                Some(after) => rest = after,
                None => {
                    return rest
                        .starts_with([' ', '\t'])
                        .then(|| (rights, rest.trim_start()));
                }
            }
        }
    }

    /// What a line allows if it is about this key.
    fn of_line(line: &str, key: &PublicKey) -> Option<Self> {
        let line = line.trim();
        let is_key = |text: &str| {
            let mut words = text.split_whitespace();
            let (kind, data) = (words.next()?, words.next()?);
            (PublicKey::from_text(kind, data)? == *key).then_some(())
        };
        if line.starts_with('#') {
            return None;
        }
        if is_key(line).is_some() {
            return Some(Self::default());
        }
        let (rights, rest) = Self::parse(line)?;
        is_key(rest).map(|()| rights)
    }
}

/// Whether nobody else could have changed a file: it and the directories above, up to the home.
fn is_safe(path: &Path, account: &Account) -> Result<(), String> {
    let home = fs::canonicalize(&account.home).unwrap_or_default();
    let path = fs::canonicalize(path).map_err(|err| ristux_programs::describe(&err))?;
    for part in path.ancestors() {
        let info = fs::metadata(part).map_err(|err| ristux_programs::describe(&err))?;
        if ![0, account.user].contains(&info.uid()) || info.mode() & 0o022 != 0 {
            return Err(format!("bad ownership or modes for {}", part.display()));
        }
        if part == home {
            break;
        }
    }
    Ok(())
}

/// Looks for a key. The caller has the rights of the user, so that links lead nowhere else.
pub fn find(settings: &Settings, account: &Account, key: &PublicKey) -> Option<Rights> {
    const LONGEST: u64 = 1 << 20;
    for name in &settings.key_files {
        let name = name
            .replace("%u", &account.name)
            .replace("%h", &account.home)
            .replace("%%", "%");
        let path = Path::new(&account.home).join(name);
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        if settings.is_strict
            && let Err(why) = is_safe(&path, account)
        {
            eprintln!("Authentication refused: {why}");
            continue;
        }
        let mut text = Vec::new();
        if !file.metadata().is_ok_and(|info| info.is_file())
            || file.take(LONGEST).read_to_end(&mut text).is_err()
        {
            continue;
        }
        let text = String::from_utf8_lossy(&text);
        if let Some(rights) = text.lines().find_map(|line| Rights::of_line(line, key)) {
            return Some(rights);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use ristux_ssh::keys::PrivateKey;

    use super::*;

    #[test]
    fn lines_with_options() {
        let key = PrivateKey::generate("").unwrap().public.clone();
        let other = PrivateKey::generate("").unwrap().public.clone();
        let rights =
            |options: &str| Rights::of_line(&format!("{options}{} me@here", key.text()), &key);
        assert_eq!(rights(""), Some(Rights::default()));
        assert_eq!(Rights::of_line(&other.text(), &key), None);
        assert_eq!(rights("# "), None);
        let found = rights("restrict,pty,command=\"echo \\\"a, b\\\"\" ").unwrap();
        assert_eq!(found.command.as_deref(), Some("echo \"a, b\""));
        assert!(found.has_terminal && !found.can_forward);
        assert!(!rights("no-pty ").unwrap().has_terminal);
        for options in [
            "from=\"10.0.0.1\" ",
            "cert-authority ",
            "command=\"x ",
            "no-pty,",
            "expiry-time=\"2020\" ",
        ] {
            assert_eq!(rights(options), None, "{options}");
        }
    }
}
