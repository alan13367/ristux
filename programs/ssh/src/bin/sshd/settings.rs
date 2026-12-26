//! What `/etc/ssh/sshd_config` and `-o` say. As with OpenSSH, the first value counts.

use std::{collections::HashSet, fs, net::IpAddr};

use ristux_ssh::config::{self, Line};

pub struct Settings {
    pub ports: Vec<u16>,
    pub addresses: Vec<(IpAddr, Option<u16>)>,
    pub host_keys: Vec<String>,
    pub key_files: Vec<String>,
    pub root_login: RootLogin,
    pub has_passwords: bool,
    pub has_keys: bool,
    pub is_strict: bool,
    pub allows_terminals: bool,
    pub allows_forwarding: bool,
    pub allows_agents: bool,
    /// Whether others can reach what a client listens for here.
    pub is_gateway: bool,
    pub grace: u64,
    pub most_tries: u64,
    pub most_sessions: u64,
    /// Connections of people who have not said who they are yet.
    pub most_starts: usize,
    pub alive_interval: u64,
    pub alive_count: u64,
    pub allowed_users: Vec<String>,
    pub denied_users: Vec<String>,
    pub allowed_groups: Vec<String>,
    pub denied_groups: Vec<String>,
    pub environment: Vec<String>,
    pub banner: Option<String>,
    pub forced_command: Option<String>,
    pub subsystems: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootLogin {
    Yes,
    OnlyKeys,
    No,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ports: Vec::new(),
            addresses: Vec::new(),
            host_keys: Vec::new(),
            key_files: vec![
                ".ssh/authorized_keys".into(),
                ".ssh/authorized_keys2".into(),
            ],
            root_login: RootLogin::OnlyKeys,
            has_passwords: true,
            has_keys: true,
            is_strict: true,
            allows_terminals: true,
            allows_forwarding: true,
            allows_agents: true,
            is_gateway: false,
            grace: 120,
            most_tries: 6,
            most_sessions: 10,
            most_starts: 100,
            alive_interval: 0,
            alive_count: 3,
            allowed_users: Vec::new(),
            denied_users: Vec::new(),
            allowed_groups: Vec::new(),
            denied_groups: Vec::new(),
            environment: Vec::new(),
            banner: None,
            forced_command: None,
            subsystems: Vec::new(),
        }
    }
}

/// Settings of OpenSSH that change nothing here, and that nobody has to know about.
const HARMLESS: [&str; 23] = [
    "protocol",
    "syslogfacility",
    "loglevel",
    "pidfile",
    "usedns",
    "usepam",
    "printmotd",
    "printlastlog",
    "tcpkeepalive",
    "compression",
    "x11forwarding",
    "x11displayoffset",
    "x11uselocalhost",
    "allowstreamlocalforwarding",
    "kbdinteractiveauthentication",
    "challengeresponseauthentication",
    "gssapiauthentication",
    "kerberosauthentication",
    "hostbasedauthentication",
    "ignorerhosts",
    "ignoreuserknownhosts",
    "rekeylimit",
    "versionaddendum",
];

fn address(text: &str) -> Option<(IpAddr, Option<u16>)> {
    if let Ok(address) = text.parse() {
        return Some((address, None));
    }
    let (address, port) = text.rsplit_once(':')?;
    let address = address.trim_start_matches('[').trim_end_matches(']');
    Some((address.parse().ok()?, Some(port.parse().ok()?)))
}

impl Settings {
    /// Reads the file and the options, which come first. The second value has warnings.
    pub fn load(path: Option<&str>, options: &[String]) -> Result<(Self, Vec<String>), String> {
        let mut lines = Vec::new();
        for option in options {
            lines.extend(
                config::parse_line(option, 0).map_err(|err| format!("-o {option}: {err}"))?,
            );
        }
        let name = path.unwrap_or("/etc/ssh/sshd_config");
        match fs::read_to_string(name) {
            Ok(text) => lines.extend(config::parse(&text).map_err(|err| format!("{name}: {err}"))?),
            Err(err) if path.is_some() => {
                return Err(format!("{name}: {}", ristux_programs::describe(&err)));
            }
            Err(_) => {}
        }
        Self::from_lines(&lines).map_err(|err| format!("{name}: {err}"))
    }

    pub fn from_lines(lines: &[Line]) -> Result<(Self, Vec<String>), String> {
        let mut settings = Self::default();
        let mut warnings = Vec::new();
        let mut seen = HashSet::new();
        // Each of these lines adds something.
        const LISTS: [&str; 9] = [
            "port",
            "listenaddress",
            "hostkey",
            "allowusers",
            "denyusers",
            "allowgroups",
            "denygroups",
            "acceptenv",
            "subsystem",
        ];
        for line in lines {
            let keyword = line.keyword.as_str();
            if !LISTS.contains(&keyword) && !seen.insert(keyword) {
                continue;
            }
            let wrong = || format!("line {}: bad value for {keyword}.", line.number);
            let file = |text: &str| (text != "none").then(|| text.to_owned());
            match keyword {
                "port" => settings
                    .ports
                    .push(line.value()?.parse().map_err(|_| wrong())?),
                "listenaddress" => settings
                    .addresses
                    .push(address(line.value()?).ok_or_else(wrong)?),
                "hostkey" => settings.host_keys.push(line.value()?.to_owned()),
                "authorizedkeysfile" => {
                    line.value()?;
                    settings.key_files =
                        line.values.iter().filter_map(|value| file(value)).collect();
                }
                "permitrootlogin" => {
                    settings.root_login = match line.value()? {
                        "yes" => RootLogin::Yes,
                        "no" => RootLogin::No,
                        "prohibit-password" | "without-password" => RootLogin::OnlyKeys,
                        _ => return Err(wrong()),
                    }
                }
                "passwordauthentication" => settings.has_passwords = line.is_yes()?,
                "pubkeyauthentication" => settings.has_keys = line.is_yes()?,
                "strictmodes" => settings.is_strict = line.is_yes()?,
                "permittty" => settings.allows_terminals = line.is_yes()?,
                "allowagentforwarding" => settings.allows_agents = line.is_yes()?,
                "allowtcpforwarding" => {
                    settings.allows_forwarding = match line.value()? {
                        "all" => true,
                        // Only one direction: it is safer to allow none.
                        "local" | "remote" => {
                            warnings.push(format!(
                                "line {}: only 'yes' and 'no' are supported",
                                line.number
                            ));
                            false
                        }
                        _ => line.is_yes()?,
                    }
                }
                "gatewayports" => settings.is_gateway = line.is_yes()?,
                "logingracetime" => settings.grace = line.time()?,
                "maxauthtries" => settings.most_tries = line.number()?.max(1),
                "maxsessions" => settings.most_sessions = line.number()?,
                "maxstartups" => {
                    let value = line.value()?.rsplit(':').next().unwrap_or_default();
                    settings.most_starts = value.parse().map_err(|_| wrong())?;
                }
                "clientaliveinterval" => settings.alive_interval = line.time()?,
                "clientalivecountmax" => settings.alive_count = line.number()?,
                "allowusers" => settings.allowed_users.extend(line.values.clone()),
                "denyusers" => settings.denied_users.extend(line.values.clone()),
                "allowgroups" => settings.allowed_groups.extend(line.values.clone()),
                "denygroups" => settings.denied_groups.extend(line.values.clone()),
                "acceptenv" => settings.environment.extend(line.values.clone()),
                "banner" => settings.banner = file(line.value()?),
                "forcecommand" => settings.forced_command = file(line.value()?),
                "subsystem" => {
                    let [name, command @ ..] = &line.values[..] else {
                        return Err(wrong());
                    };
                    settings.subsystems.push((name.clone(), command.join(" ")));
                }
                "permitemptypasswords" if !line.is_yes()? => {}
                // What follows only counts for some, so it must not count for all.
                "match" | "include" | "permitemptypasswords" => {
                    return Err(format!(
                        "line {}: {keyword} is not supported on Ristux",
                        line.number
                    ));
                }
                _ if HARMLESS.contains(&keyword) => {}
                _ => warnings.push(format!(
                    "line {}: {keyword} is not supported on Ristux",
                    line.number
                )),
            }
        }
        if settings.ports.is_empty() {
            settings.ports.push(22);
        }
        if settings.host_keys.is_empty() {
            settings
                .host_keys
                .push("/etc/ssh/ssh_host_ed25519_key".into());
        }
        Ok((settings, warnings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<(Settings, Vec<String>), String> {
        Settings::from_lines(&config::parse(text).unwrap())
    }

    #[test]
    fn the_first_value_counts() {
        let (settings, warnings) = load(
            "Port 2222\nPort 22\nPermitRootLogin no\nPermitRootLogin yes\nAllowUsers a b\nAllowUsers c\n\
             MaxStartups 10:30:60\nUsePAM yes\nTrustedUserCAKeys x\nListenAddress [::1]:5\nListenAddress 10.0.0.1\n",
        )
        .unwrap();
        assert_eq!(settings.ports, [2222, 22]);
        assert_eq!(
            (settings.root_login, settings.most_starts),
            (RootLogin::No, 60)
        );
        assert_eq!(settings.allowed_users, ["a", "b", "c"]);
        assert_eq!(warnings.len(), 1);
        assert_eq!(settings.addresses[0].1, Some(5));
        assert_eq!(settings.host_keys.len(), 1);
    }

    #[test]
    fn what_would_be_unsafe_is_refused() {
        for text in [
            "Match User a",
            "PermitEmptyPasswords yes",
            "Port x",
            "PermitRootLogin maybe",
        ] {
            assert!(load(text).is_err(), "{text}");
        }
        assert!(load("PermitEmptyPasswords no\n").is_ok());
        assert!(
            !load("AllowTcpForwarding local")
                .unwrap()
                .0
                .allows_forwarding
        );
    }
}
