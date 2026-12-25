//! `ifup`, `ifdown`, and `ifquery`, with the settings in `/etc/network/interfaces` that Debian
//! has. `init` runs `ifup -a`. Cards that are not in the file get their address by DHCP.

use std::{
    collections::BTreeSet,
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Command,
};

use ristux_programs::describe;

use crate::cards::Kernel;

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
";

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Stanza {
    name: String,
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
    ip: Ipv4Addr,
    len: u8,
    gateway: Option<Ipv4Addr>,
    names: Option<Ipv4Addr>,
}

impl Stanza {
    fn all<'a>(&'a self, wanted: &'a [&str]) -> impl Iterator<Item = &'a str> {
        let options = self.options.iter();
        options
            .filter(move |(name, _)| wanted.contains(&&**name))
            .map(|(_, value)| &**value)
    }

    fn fixed(&self) -> Result<Fixed, String> {
        let wrong = |name: &str, value: &str| format!("{name} '{value}' is not an address");
        let one = |name: &str| self.all(&[name]).last().map(str::to_owned);
        let ip = |name: &str| {
            let text = one(name);
            let first = text
                .as_deref()
                .and_then(|text| text.split_whitespace().next());
            first
                .map(|text| text.parse().map_err(|_| wrong(name, text)))
                .transpose()
        };
        let text = one("address").ok_or("an address is missing")?;
        let (address, len) = match text.split_once('/') {
            Some((address, len)) => (address.to_owned(), Some(len.to_owned())),
            None => (text, one("netmask")),
        };
        Ok(Fixed {
            ip: address.parse().map_err(|_| wrong("address", &address))?,
            len: match len {
                Some(len) => super::parse_len(&len).ok_or_else(|| wrong("netmask", &len))?,
                None => 24,
            },
            gateway: ip("gateway")?,
            names: ip("dns-nameservers")?,
        })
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
                    let is_known = ["loopback", "static", "dhcp", "manual"].contains(&method);
                    if family == "inet" && !is_known {
                        return Err((at + 1, format!("unknown method '{method}'")));
                    }
                    is_inside = true;
                    settings.stanzas.push(Stanza {
                        name: name.into(),
                        // There is no IPv6 yet.
                        method: if family == "inet" { method } else { "skip" }.into(),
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
        stanzas
            .filter(|stanza| stanza.name == name && stanza.method != "skip")
            .collect()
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
                let status = shell.env("METHOD", &stanza.method).status()?;
                match status.success() {
                    true => Ok(()),
                    false => Err(std::io::Error::other(status.to_string())),
                }
            })?;
        }
        Ok(())
    }

    fn up(&self, stanza: &Stanza) -> Result<(), String> {
        let name = &*stanza.name;
        self.run(stanza, &["pre-up"])?;
        match &*stanza.method {
            "static" => {
                let Fixed {
                    ip,
                    len,
                    gateway,
                    names,
                } = stanza.fixed()?;
                self.step(&format!("ip link set {name} up"), |kernel| {
                    kernel.turn(name, true)
                })?;
                // Nothing of the settings from before may stay.
                self.step(&format!("ip addr flush dev {name}"), |kernel| {
                    kernel.remove_address(name)
                })?;
                self.step(&format!("ip addr add {ip}/{len} dev {name}"), |kernel| {
                    kernel.set_address(name, ip, len)
                })?;
                if let Some(gateway) = gateway {
                    let what = format!("ip route add default via {gateway} dev {name}");
                    self.step(&what, |kernel| {
                        kernel.set_route(true, Some(gateway), Some(name))
                    })?;
                }
                if let Some(names) = names {
                    self.step(&format!("names are looked up by {names}"), |kernel| {
                        kernel.set_names(name, names)
                    })?;
                }
            }
            "dhcp" => {
                self.step(&format!("ip link set {name} up"), |kernel| {
                    kernel.turn(name, true)
                })?;
                self.step(&format!("DHCP on {name}"), |kernel| {
                    kernel.set_automatic(name)
                })?;
            }
            "manual" => {
                self.step(&format!("ip addr flush dev {name}"), |kernel| {
                    kernel.remove_address(name)
                })?;
            }
            _ => {}
        }
        self.run(stanza, &["up", "post-up"])
    }

    fn down(&self, stanza: &Stanza) -> Result<(), String> {
        let name = &*stanza.name;
        self.run(stanza, &["down", "pre-down"])?;
        if stanza.method != "loopback" {
            self.step(&format!("ip addr flush dev {name}"), |kernel| {
                kernel.remove_address(name)
            })?;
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
            iface eth0 inet6 auto\n  up nothing\niface eth1 inet dhcp\n";
        let settings = parse(text).unwrap();
        assert_eq!(settings.automatic, ["lo", "eth0", "eth1"]);
        let [eth0] = settings.of("eth0")[..] else {
            panic!("one stanza");
        };
        let fixed = Fixed {
            ip: Ipv4Addr::new(192, 168, 1, 10),
            len: 24,
            gateway: Some(Ipv4Addr::new(192, 168, 1, 1)),
            names: Some(Ipv4Addr::new(9, 9, 9, 9)),
        };
        assert_eq!(eth0.fixed(), Ok(fixed));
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
        assert!(fixed("address 10.0.0.1/33").is_err());
        assert!(fixed("address 10.0.0.1\nnetmask 255.0.255.0").is_err());
        assert_eq!(parse("address 10.0.0.1").unwrap_err().0, 1);
        assert_eq!(parse("\niface eth0 inet").unwrap_err().0, 2);
        assert_eq!(parse("iface eth0 inet magic").unwrap_err().0, 1);
    }
}
