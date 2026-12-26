//! `ifup`, `ifdown`, and `ifquery`, with the settings in `/etc/network/interfaces` that Debian
//! has. `init` runs `ifup -a`. Cards that are not in the file get their address by DHCP.

use std::{
    collections::BTreeSet,
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
    process::Command,
};

use ristux_programs::describe;

use ristux_programs::cards::{Family, Kernel, NEARBY, PERMANENT, Route};

const FILE: &str = "/etc/network/interfaces";

const HELP: &str = "\
Usage: ifup [-nv] [-i FILE] -a | CARD...
       ifdown [-nv] [-i FILE] -a | CARD...
       ifquery [-i FILE] -l | CARD...
Turn network cards on or off, with the settings in /etc/network/interfaces.

  -a, --all              all cards that are marked with 'auto'
  -i, --interfaces=FILE  read this file instead
  -l, --list             list the cards that are marked with 'auto'
  -n, --no-act           only say what would be done
  -v, --verbose          say what is done
      --help             show this help

A fixed address looks like this in the file:

  auto eth0
  iface eth0 inet static
      address 192.168.1.10/24
      gateway 192.168.1.1
      dns-nameservers 192.168.1.1

With 'inet dhcp' instead, the network decides, as it does for cards that are not in the file.
'iface eth0 inet6 static' has an address of IPv6 in the same way. Those that a router announces
are there, too; 'inet6 auto' only says so.
";

#[derive(Debug, Eq, PartialEq)]
pub struct Stanza {
    name: String,
    family: Family,
    method: String,
    options: Vec<(String, String)>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Settings {
    automatic: Vec<String>,
    stanzas: Vec<Stanza>,
}

/// What a stanza means for a card with a fixed address.
#[derive(Debug, Eq, PartialEq)]
struct Fixed {
    ip: IpAddr,
    len: u8,
    gateway: Option<IpAddr>,
}

impl Stanza {
    fn all<'a>(&'a self, wanted: &'a [&str]) -> impl Iterator<Item = &'a str> {
        let options = self.options.iter();
        options
            .filter(move |(name, _)| wanted.contains(&&**name))
            .map(|(_, value)| &**value)
    }

    /// An address of the family that this is about.
    fn parse(&self, name: &str, text: &str) -> Result<IpAddr, String> {
        let ip = text.parse().ok();
        ip.filter(|ip| Family::of(*ip) == self.family)
            .ok_or_else(|| format!("{name} '{text}' is not an address"))
    }

    fn fixed(&self) -> Result<Fixed, String> {
        let one = |name: &str| self.all(&[name]).last().map(str::to_owned);
        let text = one("address").ok_or("an address is missing")?;
        let (address, len) = match text.split_once('/') {
            Some((address, len)) => (address.to_owned(), Some(len.to_owned())),
            None => (text, one("netmask")),
        };
        let usual = match self.family {
            Family::V4 => 24,
            Family::V6 => 64,
        };
        let parse_len = |len: String| {
            super::parse_len(&len, self.family)
                .ok_or_else(|| format!("netmask '{len}' is not an address"))
        };
        Ok(Fixed {
            ip: self.parse("address", &address)?,
            len: len.map_or(Ok(usual), parse_len)?,
            gateway: match one("gateway") {
                Some(text) => Some(self.parse("gateway", &text)?),
                None => None,
            },
        })
    }

    /// Who looks up names, which can be of either family.
    fn names(&self) -> Result<Vec<IpAddr>, String> {
        let words = self.all(&["dns-nameservers", "dns-nameserver"]);
        let words = words.flat_map(str::split_whitespace);
        let wrong = |text| format!("dns-nameservers '{text}' is not an address");
        words
            .map(|text| text.parse().map_err(|_| wrong(text)))
            .collect()
    }
}

impl Settings {
    fn read(path: &Path, depth: usize) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|err| format!("{}: {}", path.display(), describe(&err)))?;
        Self::parse(&text, &|pattern| {
            // Files may name others, but not in a circle.
            let paths = if depth < 8 {
                files(pattern)
            } else {
                Vec::new()
            };
            paths
                .iter()
                .map(|path| Self::read(path, depth + 1))
                .collect()
        })
        .map_err(|(line, message)| format!("{}:{line}: {message}", path.display()))
    }

    fn parse(
        text: &str,
        read: &dyn Fn(&str) -> Result<Vec<Self>, String>,
    ) -> Result<Self, (usize, String)> {
        let mut settings = Self::default();
        let mut is_inside = false;
        let mut lines = text.lines().enumerate();
        while let Some((at, line)) = lines.next() {
            let mut line = line.trim().to_owned();
            if line.starts_with('#') {
                continue;
            }
            while line.ends_with('\\')
                && let Some((_, next)) = lines.next()
            {
                line.pop();
                line += next.trim();
            }
            let Some(word) = line.split_whitespace().next() else {
                continue;
            };
            let rest = line[word.len()..].trim();
            match word {
                "auto" | "allow-auto" | "allow-hotplug" => {
                    let names = rest.split_whitespace().map(str::to_owned);
                    settings.automatic.extend(names);
                    is_inside = false;
                }
                "source" | "source-directory" => {
                    let pattern = match word {
                        "source" => rest.to_owned(),
                        _ => format!("{rest}/*"),
                    };
                    for other in read(&pattern).map_err(|message| (at + 1, message))? {
                        settings.automatic.extend(other.automatic);
                        settings.stanzas.extend(other.stanzas);
                    }
                    is_inside = false;
                }
                "iface" => {
                    let words: Vec<_> = rest.split_whitespace().collect();
                    let [name, family, method] = words[..] else {
                        return Err((at + 1, "a card, a family, and a method belong here".into()));
                    };
                    let family = match family {
                        "inet" => Family::V4,
                        "inet6" => Family::V6,
                        _ => return Err((at + 1, format!("unknown family '{family}'"))),
                    };
                    let is_known = match family {
                        Family::V4 => ["loopback", "static", "dhcp", "manual"].contains(&method),
                        Family::V6 => ["loopback", "static", "auto", "manual"].contains(&method),
                    };
                    if !is_known {
                        return Err((at + 1, format!("unknown method '{method}'")));
                    }
                    is_inside = true;
                    settings.stanzas.push(Stanza {
                        name: name.into(),
                        family,
                        method: method.into(),
                        options: Vec::new(),
                    });
                }
                "mapping" | "rename" | "template" | "no-auto-down" | "no-scripts" => {
                    return Err((at + 1, format!("'{word}' is not supported here")));
                }
                _ => match settings.stanzas.last_mut() {
                    Some(stanza) if is_inside => {
                        stanza.options.push((word.into(), rest.into()));
                    }
                    _ => return Err((at + 1, format!("'{word}' belongs after 'iface'"))),
                },
            }
        }
        Ok(settings)
    }

    fn of<'a>(&'a self, name: &'a str) -> Vec<&'a Stanza> {
        let stanzas = self.stanzas.iter();
        stanzas.filter(|stanza| stanza.name == name).collect()
    }
}

/// The files that a pattern means. Only the last part may have one `*`.
fn files(pattern: &str) -> Vec<PathBuf> {
    let pattern = Path::new("/etc/network").join(pattern);
    let (Some(directory), Some(name)) = (pattern.parent(), pattern.file_name()) else {
        return Vec::new();
    };
    let name = name.to_string_lossy();
    let Some((start, end)) = name.split_once('*') else {
        return vec![pattern];
    };
    let entries = fs::read_dir(directory).into_iter().flatten().flatten();
    let mut paths: Vec<_> = entries
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_long = name.len() >= start.len() + end.len();
            is_long && !name.starts_with('.') && name.starts_with(start) && name.ends_with(end)
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    paths
}

struct Change<'a> {
    kernel: &'a Kernel,
    is_dry: bool,
    is_verbose: bool,
}

impl Change<'_> {
    fn step(
        &self,
        what: &str,
        act: impl FnOnce(&Kernel) -> std::io::Result<()>,
    ) -> Result<(), String> {
        if self.is_dry || self.is_verbose {
            eprintln!("{what}");
        }
        if self.is_dry {
            return Ok(());
        }
        act(self.kernel).map_err(|err| format!("{what}: {}", describe(&err)))
    }

    fn run(&self, stanza: &Stanza, names: &[&str]) -> Result<(), String> {
        for command in stanza.all(names) {
            self.step(command, |_| {
                let mut shell = Command::new("/bin/sh");
                shell.args(["-c", command]).env("IFACE", &stanza.name);
                let status = shell
                    .env("METHOD", &stanza.method)
                    .env("ADDRFAM", stanza.family.name())
                    .status()?;
                match status.success() {
                    true => Ok(()),
                    false => Err(std::io::Error::other(status.to_string())),
                }
            })?;
        }
        Ok(())
    }

    /// Removes the addresses that somebody has set by hand, or that DHCP has found.
    fn flush(&self, name: &str, family: Family) -> Result<(), String> {
        let option = if family == Family::V6 { "-6 " } else { "" };
        self.step(&format!("ip {option}addr flush dev {name}"), |kernel| {
            if family == Family::V4 {
                kernel.end_dhcp(name)?;
            }
            let cards = kernel.cards()?;
            for card in cards.iter().filter(|card| card.name == name) {
                let own = card.addresses.iter().filter(|own| {
                    Family::of(own.ip) == family
                        && own.flags & PERMANENT != 0
                        && (family == Family::V4 || own.scope != NEARBY)
                });
                for own in own {
                    kernel.remove_address(card.index, (own.ip, own.len))?;
                }
            }
            Ok(())
        })
    }

    fn up(&self, stanza: &Stanza) -> Result<(), String> {
        let (name, family) = (&*stanza.name, stanza.family);
        let option = if family == Family::V6 { "-6 " } else { "" };
        self.run(stanza, &["pre-up"])?;
        if !["loopback", "manual"].contains(&&*stanza.method) {
            self.step(&format!("ip link set {name} up"), |kernel| {
                kernel.turn(name, true)
            })?;
        }
        match &*stanza.method {
            "static" => {
                let Fixed { ip, len, gateway } = stanza.fixed()?;
                let card = |kernel: &Kernel| {
                    let mut cards = kernel.cards()?.into_iter();
                    let card = cards.find(|card| card.name == name);
                    card.map(|card| card.index)
                        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENODEV))
                };
                // Nothing of the settings from before may stay.
                self.flush(name, family)?;
                let what = format!("ip {option}addr add {ip}/{len} dev {name}");
                self.step(&what, |kernel| {
                    kernel.add_address(card(kernel)?, (ip, len), true)
                })?;
                if let Some(gateway) = gateway {
                    let what = format!("ip {option}route replace default via {gateway} dev {name}");
                    self.step(&what, |kernel| {
                        let route = Route {
                            gateway: Some(gateway),
                            card: Some(card(kernel)?),
                            ..Route::default()
                        };
                        kernel.add_route(family, &route, true)
                    })?;
                }
            }
            "dhcp" => {
                self.step(&format!("DHCP on {name}"), |kernel| kernel.start_dhcp(name))?;
            }
            "manual" => self.flush(name, family)?,
            _ => {}
        }
        let names = stanza.names()?;
        if family == Family::V4 && !names.is_empty() {
            // Those of IPv6 come later, and in addition.
            self.step(&format!("nobody looks up names on {name}"), |kernel| {
                kernel.forget_names(name)
            })?;
        }
        for ip in names {
            self.step(&format!("names are looked up by {ip}"), |kernel| {
                kernel.add_name(name, ip)
            })?;
        }
        self.run(stanza, &["up", "post-up"])
    }

    fn down(&self, stanza: &Stanza) -> Result<(), String> {
        let name = &*stanza.name;
        self.run(stanza, &["down", "pre-down"])?;
        if stanza.method != "loopback" {
            self.flush(name, stanza.family)?;
            self.step(&format!("ip link set {name} down"), |kernel| {
                kernel.turn(name, false)
            })?;
        }
        self.run(stanza, &["post-down"])
    }
}

pub fn run(program: &str, args: &[String]) -> Result<u8, String> {
    let (mut is_all, mut is_list, mut is_dry, mut is_verbose) = (false, false, false, false);
    let mut file = PathBuf::from(FILE);
    let mut cards = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match &**arg {
            "-a" | "--all" => is_all = true,
            "-l" | "--list" => is_list = true,
            "-n" | "--no-act" => is_dry = true,
            "-v" | "--verbose" => is_verbose = true,
            "--force" => {}
            "-i" => file = args.next().ok_or("-i needs a file")?.into(),
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(0);
            }
            _ => match arg.strip_prefix("--interfaces=") {
                Some(path) => file = path.into(),
                None if arg.starts_with('-') => return Err(format!("unknown option '{arg}'")),
                None => cards.push(arg.clone()),
            },
        }
    }
    let settings = match Settings::read(&file, 0) {
        // Without the file, everything is as usual.
        Err(_) if is_all && !file.exists() => Settings::default(),
        settings => settings?,
    };
    if is_list {
        let names: BTreeSet<_> = settings.automatic.iter().collect();
        names.iter().for_each(|name| println!("{name}"));
        return Ok(0);
    }
    if is_all {
        cards.extend(settings.automatic.iter().cloned());
    }
    if cards.is_empty() && !is_all {
        return Err("no card was given; try --help".into());
    }
    let kernel = Kernel::new().map_err(|err| describe(&err))?;
    let change = Change {
        kernel: &kernel,
        is_dry,
        is_verbose,
    };
    let mut status = 0;
    for name in cards {
        let stanzas = settings.of(&name);
        if stanzas.is_empty() {
            eprintln!("{program}: unknown interface {name}");
            status = 1;
        }
        for stanza in stanzas {
            let result = match program {
                "ifup" => change.up(stanza),
                "ifdown" => change.down(stanza),
                _ => {
                    for (name, value) in &stanza.options {
                        println!("{name}: {value}");
                    }
                    Ok(())
                }
            };
            if let Err(message) = result {
                eprintln!("{program}: {name}: {message}");
                status = 1;
            }
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Settings, (usize, String)> {
        Settings::parse(text, &|_| Ok(Vec::new()))
    }

    #[test]
    fn a_file_of_debian() {
        let text = "# comment\nsource /etc/network/interfaces.d/*\n\nauto lo eth0\n\
            iface lo inet loopback\n\nallow-hotplug eth1\niface eth0 inet static\n\
            \taddress 192.168.1.10/24\n  gateway 192.168.1.1\n  dns-nameservers 9.9.9.9 \\\n 1.1.1.1\n\
            iface eth0 inet6 static\n  address 2001:db8::5\n  gateway fe80::1\n\
            iface eth1 inet dhcp\niface eth1 inet6 auto\n";
        let settings = parse(text).unwrap();
        assert_eq!(settings.automatic, ["lo", "eth0", "eth1"]);
        let [eth0, v6] = settings.of("eth0")[..] else {
            panic!("two stanzas");
        };
        let fixed = Fixed {
            ip: "192.168.1.10".parse().unwrap(),
            len: 24,
            gateway: Some("192.168.1.1".parse().unwrap()),
        };
        assert_eq!(eth0.fixed(), Ok(fixed));
        let names: [IpAddr; 2] = [[9, 9, 9, 9].into(), [1, 1, 1, 1].into()];
        assert_eq!(eth0.names().unwrap(), names);
        let fixed = Fixed {
            ip: "2001:db8::5".parse().unwrap(),
            len: 64,
            gateway: Some("fe80::1".parse().unwrap()),
        };
        assert_eq!(v6.fixed(), Ok(fixed));
        assert_eq!(settings.of("eth1").len(), 2);
        assert_eq!(settings.of("eth1")[0].method, "dhcp");
    }

    #[test]
    fn masks_and_mistakes() {
        let fixed = |rest: &str| {
            let settings = parse(&format!("iface a inet static\n{rest}")).unwrap();
            settings.stanzas[0].fixed()
        };
        assert_eq!(
            fixed("address 10.0.0.1\nnetmask 255.255.0.0").unwrap().len,
            16
        );
        assert_eq!(fixed("address 10.0.0.1\nnetmask 8").unwrap().len, 8);
        assert_eq!(fixed("address 10.0.0.1").unwrap().len, 24);
        assert!(fixed("").is_err());
        assert!(fixed("address 10.0.0").is_err());
        assert!(fixed("address ::1").is_err());
        assert!(fixed("address 10.0.0.1/33").is_err());
        assert!(fixed("address 10.0.0.1\nnetmask 255.0.255.0").is_err());
        assert_eq!(parse("address 10.0.0.1").unwrap_err().0, 1);
        assert_eq!(parse("\niface eth0 inet").unwrap_err().0, 2);
        assert_eq!(parse("iface eth0 inet magic").unwrap_err().0, 1);
        assert_eq!(parse("iface eth0 inet6 dhcp").unwrap_err().0, 1);
        assert_eq!(parse("iface eth0 ipx static").unwrap_err().0, 1);
    }
}
