//! Decides who may begin to talk to this computer, with the commands of the `ufw` of Ubuntu.
//!
//! The rules are in `/etc/ufw/rules`. The kernel gets them as text and does the rest; see
//! `kernel/src/net/firewall.rs`. `init` runs `ufw init` before the network starts.

mod rules;

use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    path::Path,
    process::ExitCode,
};

use ristux_programs::{describe, port_of};
use rules::{Action, Block, Rule, Settings};

const FILE: &str = "/etc/ufw/rules";
const STATE: &str = "/proc/net/firewall";
/// See `docs/abi.md`.
const SYS_FIREWALL: u16 = 4106;

const HELP: &str = "
Usage: ufw COMMAND

Commands:
 enable                          enables the firewall
 disable                         disables the firewall
 default ARG                     set default policy
 allow ARGS                      add allow rule
 deny ARGS                       add deny rule
 reject ARGS                     add reject rule
 limit ARGS                      add limit rule
 delete RULE|NUM                 delete RULE
 insert NUM RULE                 insert RULE at NUM
 prepend RULE                    prepend RULE
 reload                          reload firewall
 reset                           reset firewall
 status                          show firewall status
 status numbered                 show firewall status as numbered list of RULES
 status verbose                  show verbose firewall status
 show added                      show the rules as commands
 version                         display version information

Rules look like these:
 ufw allow 22/tcp
 ufw allow ssh
 ufw allow 5000:5010/udp
 ufw allow from 192.168.0.0/24
 ufw deny in on eth0 from 10.0.0.1 to any port 80 proto tcp comment 'not this one'

They are only about connections that others begin. The first one that fits decides.
";

type Result<T> = std::result::Result<T, String>;

fn is_root() -> bool {
    // SAFETY: this only reads a number.
    unsafe { libc::geteuid() == 0 }
}

/// Such as `Nothing changed`, for what is not an error.
fn say(text: &str) {
    println!("{text}");
}

fn read_settings() -> Result<Settings> {
    let text = match fs::read_to_string(FILE) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::from(rules::USUAL),
        Err(err) => return Err(format!("Couldn't open '{FILE}': {}", describe(&err))),
    };
    Settings::parse(&text).map_err(|err| format!("{FILE}: {err}"))
}

fn save(settings: &Settings) -> Result<()> {
    let failed = |err: io::Error| format!("Couldn't write '{FILE}': {}", describe(&err));
    let new = format!("{FILE}.new");
    if let Some(directory) = Path::new(FILE).parent() {
        fs::create_dir_all(directory).map_err(failed)?;
    }
    let mut file = fs::File::create(&new).map_err(failed)?;
    file.write_all(settings.for_file().as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&new, FILE))
        .map_err(failed)
}

/// Hands the rules to the kernel, which takes all or none.
fn tell_kernel(text: &str) -> Result<()> {
    // SAFETY: the kernel only reads the text.
    let result = unsafe { libc::syscall(SYS_FIREWALL as _, text.as_ptr(), text.len()) };
    if result == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    Err(match err.raw_os_error() {
        Some(libc::EINVAL) => String::from("The kernel does not understand these rules"),
        _ => format!("Could not change the firewall: {}", describe(&err)),
    })
}

/// Keeps the new settings, if they work.
fn change(settings: &Settings, is_only_shown: bool) -> Result<()> {
    if is_only_shown {
        print!("{}", settings.for_file());
        return Ok(());
    }
    tell_kernel(&settings.for_kernel())?;
    save(settings)
}

/// Whether this runs for somebody who came with SSH.
fn is_remote() -> bool {
    let mut pid = std::process::id();
    while pid > 1 {
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((name, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        if name.contains("(sshd") {
            return true;
        }
        let parent = rest.split_whitespace().nth(1);
        pid = parent.and_then(|pid| pid.parse().ok()).unwrap_or(0);
    }
    false
}

/// Asks before something that somebody could regret.
fn agrees(question: &str) -> Result<bool> {
    print!("{question} (y|n)? ");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|err| describe(&err))?;
    if !io::stdin().is_terminal() {
        println!();
    }
    let is_yes = matches!(answer.trim().to_lowercase().as_str(), "y" | "yes");
    if !is_yes {
        say("Aborted");
    }
    Ok(is_yes)
}

struct Call {
    is_forced: bool,
    is_only_shown: bool,
}

fn bad_syntax() -> String {
    String::from("Invalid syntax\n") + HELP.trim_end()
}

/// The port of a service, and its protocol if it only has one.
fn service(name: &str) -> Result<(Vec<(u16, u16)>, Option<String>)> {
    if name == "OpenSSH" {
        return Ok((vec![(22, 22)], Some(String::from("tcp"))));
    }
    let single = |port: u16| vec![(port, port)];
    match (port_of(name, "tcp"), port_of(name, "udp")) {
        (Some(tcp), Some(udp)) if tcp == udp => Ok((single(tcp), None)),
        (Some(port), _) => Ok((single(port), Some(String::from("tcp")))),
        (None, Some(port)) => Ok((single(port), Some(String::from("udp")))),
        (None, None) => Err(format!("Could not find a profile matching '{name}'")),
    }
}

fn protocol(word: &str) -> Result<Option<String>> {
    match word {
        "any" => Ok(None),
        "tcp" | "udp" => Ok(Some(String::from(word))),
        _ => Err(format!("Unsupported protocol '{word}'")),
    }
}

/// Ports as people type them, which need a protocol if there are several.
fn ports(rule: &mut Rule, text: &str) -> Result<()> {
    if !text.starts_with(|c: char| c.is_ascii_digit()) {
        let (ports, protocol) = service(text)?;
        rule.ports = ports;
        if rule.protocol.is_none() {
            rule.protocol = protocol;
        }
        return Ok(());
    }
    rule.ports = rules::ports(text, ':').ok_or("Bad port")?;
    Ok(())
}

/// Reads what follows after `allow` and the like.
fn rule(action: Action, words: &[String]) -> Result<Rule> {
    let mut rule = Rule::new(action);
    let mut words = words.iter().map(String::as_str).peekable();
    if words.next_if_eq(&"in").is_none() && words.next_if_eq(&"out").is_some() {
        return Err(String::from(
            "Rules are only for what others begin. 'sandbox' limits what a program can reach",
        ));
    }
    let value = |words: &mut dyn Iterator<Item = &str>| {
        words.next().map(String::from).ok_or_else(bad_syntax)
    };
    if words.next_if_eq(&"on").is_some() {
        rule.card = Some(value(&mut words)?);
    }
    let _ = words.next_if(|word| matches!(*word, "log" | "log-all"));
    let is_long = |word: &str| matches!(word, "from" | "to" | "proto" | "comment");
    let mut is_about_something = false;
    if let Some(word) = words.next_if(|word| !is_long(word)) {
        let (port, kind) = word.split_once('/').unwrap_or((word, "any"));
        rule.protocol = protocol(kind)?;
        ports(&mut rule, port)?;
        is_about_something = true;
    }
    let is_short = is_about_something;
    let mut last = "";
    while let Some(word) = words.next() {
        match word {
            "comment" => rule.remark = value(&mut words)?.replace(['\n', '#'], " "),
            _ if is_short => return Err(bad_syntax()),
            "proto" => rule.protocol = protocol(&value(&mut words)?)?,
            "from" => {
                let text = value(&mut words)?;
                rule.from = Block::parse(&text).ok_or("Bad source address")?;
                is_about_something = true;
            }
            "to" => {
                let text = value(&mut words)?;
                rule.to = Block::parse(&text).ok_or("Bad destination address")?;
                is_about_something = true;
            }
            "port" if last == "to" => {
                let text = value(&mut words)?;
                ports(&mut rule, &text)?;
            }
            "port" if last == "from" => {
                return Err(String::from("The port of the other side cannot be chosen"));
            }
            _ => return Err(bad_syntax()),
        }
        last = word;
    }
    if let (Some(from), Some(to)) = (rule.from, rule.to)
        && from.is_v6() != to.is_v6()
    {
        return Err(String::from("Mixed IP versions for 'from' and 'to'"));
    }
    if !is_about_something && rule.card.is_none() {
        return Err(String::from("Need 'to' or 'from' clause"));
    }
    let is_many = rule.ports.len() > 1 || rule.ports.iter().any(|(first, last)| first != last);
    if is_many && rule.protocol.is_none() {
        return Err(String::from(
            "Must specify 'tcp' or 'udp' with multiple ports",
        ));
    }
    Ok(rule)
}

/// A line of the list of rules.
fn row(rule: &Rule, tells_direction: bool) -> String {
    let mut action = rule.action.to_string().to_uppercase();
    if tells_direction {
        action += " IN";
    }
    let mut row = format!("{:<26} {action:<12}{:<26}", rule.target(), rule.source());
    if !rule.remark.is_empty() {
        row += &format!(" # {}", rule.remark);
    }
    row
}

fn show_status(style: &str) -> Result<()> {
    // The kernel knows whether it is on, and what has happened, but not the remarks.
    let state = fs::read_to_string(STATE).map_err(|err| describe(&err))?;
    let mut settings = Settings::parse(&state).map_err(|err| format!("{STATE}: {err}"))?;
    if state.starts_with("# off") {
        say("Status: inactive");
        return Ok(());
    }
    say("Status: active");
    let saved = read_settings().map(|settings| settings.rules);
    for rule in &mut settings.rules {
        let same = |saved: &&Rule| saved.is_about_the_same(rule) && saved.action == rule.action;
        let remark = saved.iter().flatten().find(same);
        rule.remark = remark.map_or(String::new(), |saved| saved.remark.clone());
    }
    if style == "verbose" {
        println!(
            "Logging: on (the last ones)\nDefault: {} (incoming), allow (outgoing), disabled (routed)",
            settings.default
        );
    }
    let (margin, tells_direction) = match style {
        "numbered" => ("     ", true),
        "verbose" => ("", true),
        _ => ("", false),
    };
    if !settings.rules.is_empty() {
        println!("\n{margin}{:<26} {:<12}{:<26}", "To", "Action", "From");
        println!("{margin}{:<26} {:<12}{:<26}", "--", "------", "----");
        for (index, rule) in settings.rules.iter().enumerate() {
            let row = row(rule, tells_direction);
            match style {
                "numbered" => println!("[{:>2}] {row}", index + 1),
                _ => println!("{row}"),
            }
        }
        println!();
    }
    let refused: Vec<&str> = state
        .lines()
        .filter_map(|line| line.strip_prefix("# refused "))
        .collect();
    if style == "verbose" && !refused.is_empty() {
        println!("Refused:");
        refused.iter().for_each(|line| println!("  {line}"));
    }
    Ok(())
}

impl Call {
    /// Says what has changed, in the words of `ufw`.
    fn finish(&self, settings: &Settings, message: &str) -> Result<()> {
        change(settings, self.is_only_shown)?;
        say(if settings.is_on {
            message
        } else {
            "Rules updated"
        });
        Ok(())
    }

    fn enable(&self) -> Result<()> {
        let mut settings = read_settings()?;
        let question = "Command may disrupt existing ssh connections. Proceed with operation";
        if !self.is_forced && !self.is_only_shown && is_remote() && !agrees(question)? {
            return Ok(());
        }
        settings.is_on = true;
        change(&settings, self.is_only_shown)?;
        say("Firewall is active and enabled on system startup");
        Ok(())
    }

    fn disable(&self) -> Result<()> {
        let mut settings = read_settings()?;
        settings.is_on = false;
        change(&settings, self.is_only_shown)?;
        say("Firewall stopped and disabled on system startup");
        Ok(())
    }

    fn reset(&self) -> Result<()> {
        let question = "Resetting all rules to installed defaults. Proceed with operation";
        if !self.is_forced && !self.is_only_shown && !agrees(question)? {
            return Ok(());
        }
        change(&Settings::parse(rules::USUAL)?, self.is_only_shown)
    }

    fn set_default(&self, words: &[String]) -> Result<()> {
        let (action, direction) = match words {
            [action] => (action, "incoming"),
            [first, second] if first.parse::<Action>().is_ok() => (first, second.as_str()),
            [direction, action] => (action, direction.as_str()),
            _ => return Err(bad_syntax()),
        };
        let action = action.parse().ok();
        let action = action.filter(|action| *action != Action::Limit);
        let action = action.ok_or_else(bad_syntax)?;
        match (direction, action) {
            ("incoming", _) => {}
            ("outgoing", Action::Allow) | ("routed", Action::Deny | Action::Reject) => {
                say(&format!("Default {direction} policy changed to '{action}'"));
                return Ok(());
            }
            ("outgoing", _) => {
                return Err(String::from(
                    "What programs begin is always allowed. 'sandbox' limits what they can reach",
                ));
            }
            ("routed", _) => return Err(String::from("Ristux does not pass packets on")),
            _ => return Err(bad_syntax()),
        }
        let mut settings = read_settings()?;
        settings.default = action;
        change(&settings, self.is_only_shown)?;
        say(&format!(
            "Default incoming policy changed to '{action}'\n\
             (be sure to update your rules accordingly)"
        ));
        Ok(())
    }

    /// Adds a rule at a place, or at the end.
    fn add(&self, rule: Rule, place: Option<usize>) -> Result<()> {
        let mut settings = read_settings()?;
        let old = settings
            .rules
            .iter()
            .position(|old| old.is_about_the_same(&rule));
        let message = match (old, place) {
            (Some(index), None) if settings.rules[index].action == rule.action => {
                if rule.remark.is_empty() || settings.rules[index].remark == rule.remark {
                    say("Skipping adding existing rule");
                    return Ok(());
                }
                settings.rules[index] = rule;
                "Rule updated"
            }
            (Some(index), None) => {
                settings.rules[index] = rule;
                "Rule updated"
            }
            (Some(_), Some(_)) => {
                say("Skipping inserting existing rule");
                return Ok(());
            }
            (None, Some(place)) => {
                if place > settings.rules.len() {
                    return Err(format!("Invalid position '{}'", place + 1));
                }
                settings.rules.insert(place, rule);
                "Rule inserted"
            }
            (None, None) => {
                settings.rules.push(rule);
                "Rule added"
            }
        };
        self.finish(&settings, message)
    }

    fn delete(&self, words: &[String]) -> Result<()> {
        let mut settings = read_settings()?;
        let index = match words {
            [number] if number.parse::<usize>().is_ok() => {
                let number: usize = number.parse().map_err(|_| bad_syntax())?;
                let index = number.wrapping_sub(1);
                let rule = settings.rules.get(index);
                let rule = rule.ok_or(format!("Could not find rule '{number}'"))?;
                let question = format!("Deleting:\n {}\nProceed with operation", rule.command());
                if !self.is_forced && !self.is_only_shown && !agrees(&question)? {
                    return Ok(());
                }
                index
            }
            [action, words @ ..] => {
                let wanted = rule(action.parse().map_err(|()| bad_syntax())?, words)?;
                let is_it =
                    |old: &Rule| old.is_about_the_same(&wanted) && old.action == wanted.action;
                match settings.rules.iter().position(is_it) {
                    Some(index) => index,
                    None => {
                        say("Could not delete non-existent rule");
                        return Ok(());
                    }
                }
            }
            [] => return Err(bad_syntax()),
        };
        settings.rules.remove(index);
        self.finish(&settings, "Rule deleted")
    }

    /// What `init` runs. Mistakes in the file must not leave the computer open.
    fn start(&self) -> Result<()> {
        match read_settings() {
            Ok(settings) => tell_kernel(&settings.for_kernel()),
            Err(err) => {
                tell_kernel("default deny\n")?;
                Err(format!("{err}. Nobody can connect until this is corrected"))
            }
        }
    }

    fn run(&self, words: &[String]) -> Result<()> {
        let (command, rest) = words
            .split_first()
            .ok_or_else(|| String::from("not enough args"))?;
        let words: Vec<&str> = rest.iter().map(String::as_str).collect();
        match (command.as_str(), &*words) {
            ("status", []) => return show_status(""),
            ("status", [style @ ("verbose" | "numbered")]) => return show_status(style),
            ("version", []) => {
                println!("ufw of Ristux {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            ("help", _) => {
                println!("{HELP}");
                return Ok(());
            }
            ("show", ["added"]) => {
                println!("Added user rules (see 'ufw status' for running firewall):");
                let rules = read_settings()?.rules;
                if rules.is_empty() {
                    println!("(None)");
                }
                rules
                    .iter()
                    .for_each(|rule| println!("ufw {}", rule.command()));
                return Ok(());
            }
            _ => {}
        }
        if !is_root() && !self.is_only_shown {
            return Err(String::from("You need to be root to run this script"));
        }
        match (command.as_str(), &*words) {
            ("enable", []) => self.enable(),
            ("disable", []) => self.disable(),
            ("reset", []) => self.reset(),
            ("init", []) => self.start(),
            ("reload", []) => {
                let settings = read_settings()?;
                if !settings.is_on {
                    say("Firewall not enabled (skipping reload)");
                    return Ok(());
                }
                tell_kernel(&settings.for_kernel())?;
                say("Firewall reloaded");
                Ok(())
            }
            ("logging", [_]) => {
                say("'ufw status verbose' always shows whom the firewall has refused");
                Ok(())
            }
            ("default", _) => self.set_default(rest),
            ("delete", _) => self.delete(rest),
            ("insert", [place, action, ..]) => {
                let bad = || format!("Invalid position '{place}'");
                let index: usize = place.parse().map_err(|_| bad())?;
                let index = index.checked_sub(1).ok_or_else(bad)?;
                let action = action.parse().map_err(|()| bad_syntax())?;
                self.add(rule(action, &rest[2..])?, Some(index))
            }
            ("prepend", [action, ..]) => {
                let action = action.parse().map_err(|()| bad_syntax())?;
                self.add(rule(action, &rest[1..])?, Some(0))
            }
            (action, [_, ..]) => {
                let action = action.parse().map_err(|()| bad_syntax())?;
                self.add(rule(action, rest)?, None)
            }
            _ => Err(bad_syntax()),
        }
    }
}

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    let mut words: Vec<String> = env::args().skip(1).collect();
    let mut take = |name: &str| {
        let is_there = words.first().is_some_and(|word| word == name);
        if is_there {
            words.remove(0);
        }
        is_there
    };
    let (mut is_forced, mut is_only_shown) = (false, false);
    loop {
        match () {
            () if take("--force") => is_forced = true,
            () if take("--dry-run") => is_only_shown = true,
            () if take("--help") || take("-h") => {
                println!("{HELP}");
                return ExitCode::SUCCESS;
            }
            () if take("--version") => {
                println!("ufw of Ristux {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            () => break,
        }
    }
    let call = Call {
        is_forced,
        is_only_shown,
    };
    match call.run(&words) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("ERROR: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Result<Rule> {
        let words: Vec<String> = text.split(' ').map(String::from).collect();
        rule(words[0].parse().unwrap(), &words[1..])
    }

    #[test]
    fn commands_become_lines() {
        for (command, line) in [
            ("allow 22/tcp", "allow tcp 22"),
            ("allow 22", "allow any 22"),
            ("limit OpenSSH", "limit tcp 22"),
            ("allow in 80,443/tcp", "allow tcp 80,443"),
            ("allow 5000:5010/udp", "allow udp 5000-5010"),
            ("allow from 192.168.0.9/24", "allow any from 192.168.0.0/24"),
            (
                "allow from 192.168.0.9/255.255.255.0",
                "allow any from 192.168.0.0/24",
            ),
            (
                "deny from 10.0.0.1 to any port 80",
                "deny any 80 from 10.0.0.1",
            ),
            (
                "reject in on eth0 proto tcp from any to 10.0.0.2 port 25 comment spam",
                "reject tcp 25 to 10.0.0.2 on eth0 # spam",
            ),
            ("allow in on eth1", "allow any on eth1"),
            (
                "allow proto udp from 10.0.0.0/8",
                "allow udp from 10.0.0.0/8",
            ),
            (
                "allow from 2001:db8::7/32 to any port 22 proto tcp",
                "allow tcp 22 from 2001:db8::/32",
            ),
            ("deny from fe80::1", "deny any from fe80::1"),
            ("deny from 0.0.0.0/0", "deny any from 0.0.0.0/0"),
        ] {
            let rule = typed(command).unwrap();
            assert_eq!(rule.line(), line, "{command}");
            assert_eq!(Rule::parse(line).unwrap(), rule, "{command}");
            assert_eq!(
                typed(&rule.command().replace('\'', "")).unwrap(),
                rule,
                "{command}"
            );
        }
    }

    #[test]
    fn mistakes_are_noticed() {
        for (command, message) in [
            ("allow 0", "Bad port"),
            ("allow 70000/tcp", "Bad port"),
            ("allow 22/icmp", "Unsupported protocol 'icmp'"),
            (
                "allow 80,443",
                "Must specify 'tcp' or 'udp' with multiple ports",
            ),
            ("allow from 1.2.3", "Bad source address"),
            ("allow from 2001:db8::1/129", "Bad source address"),
            (
                "allow from 2001:db8::1 to 10.0.0.1",
                "Mixed IP versions for 'from' and 'to'",
            ),
            ("allow from any to 1.2.3.4/33", "Bad destination address"),
            ("allow proto tcp", "Need 'to' or 'from' clause"),
            (
                "allow from any port 53",
                "The port of the other side cannot be chosen",
            ),
        ] {
            assert_eq!(typed(command).unwrap_err(), message, "{command}");
        }
        for command in [
            "allow 22 80",
            "allow from",
            "allow in on",
            "allow 22 to any",
        ] {
            assert!(
                typed(command).unwrap_err().starts_with("Invalid syntax"),
                "{command}"
            );
        }
        assert!(typed("allow out 53").is_err());
    }

    #[test]
    fn files_are_read_and_written() {
        let settings = Settings::parse(rules::USUAL).unwrap();
        assert!(settings.is_on);
        assert_eq!(settings.for_file(), rules::USUAL);
        assert_eq!(
            Settings::parse("default allow # 7\n# refused tcp")
                .unwrap()
                .default,
            Action::Allow
        );
        assert_eq!(
            settings.for_kernel(),
            "default deny\nallow tcp 22 # SSH, once somebody turns it on\n"
        );
        for bad in [
            "enabled maybe",
            "default limit",
            "allow tcp x",
            "allow icmp",
            "open tcp 1",
        ] {
            assert_eq!(
                Settings::parse(&format!("# first\n{bad}")).unwrap_err(),
                format!("line 2 is wrong: {bad}")
            );
        }
    }

    #[test]
    fn lists_look_like_those_of_ubuntu() {
        let shown = |command| row(&typed(command).unwrap(), true);
        assert_eq!(
            shown("allow 22/tcp"),
            "22/tcp                     ALLOW IN    Anywhere                  "
        );
        assert_eq!(
            shown("deny in on eth0 from 10.0.0.0/8 to any port 80 comment no"),
            "80 on eth0                 DENY IN     10.0.0.0/8                 # no"
        );
    }
}
