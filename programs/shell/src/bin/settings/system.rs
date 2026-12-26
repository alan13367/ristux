//! What belongs to the whole computer and not to one user: what is set now, and the commands that
//! change it. The settings have no rights of their own. `sudo` runs each command after the user
//! typed their password, so all of this can be done in a terminal as well.

use ristux_language::tr;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr},
    process::{Command, Stdio},
    thread,
};

/// Who may use `sudo`.
const ADMINISTRATORS: &str = "sudo";
/// The numbers of people begin here, and end before that of `nobody`.
const PEOPLE: std::ops::Range<u32> = 1000..60000;
pub const INTERFACES: &str = "/etc/network/interfaces";

/// A command, and what it reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Step {
    pub words: Vec<String>,
    /// Passwords go here and not into the words, which everybody can see.
    pub input: String,
}

impl Step {
    pub fn new<const N: usize>(words: [&str; N]) -> Self {
        Self {
            words: words.map(String::from).into(),
            input: String::new(),
        }
    }

    pub fn with(mut self, input: String) -> Self {
        self.input = input;
        self
    }
}

/// Something to do, for which the user is asked first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    pub title: String,
    pub steps: Vec<Step>,
    /// The user may do this alone.
    pub is_own: bool,
    /// What the last command says at its end is worth reading.
    pub has_answer: bool,
}

impl Change {
    pub fn new(title: impl Into<String>, steps: impl Into<Vec<Step>>) -> Self {
        Self {
            title: title.into(),
            steps: steps.into(),
            is_own: false,
            has_answer: false,
        }
    }

    fn with_answer(mut self) -> Self {
        self.has_answer = true;
        self
    }

    /// The commands, as somebody would type them.
    pub fn commands(&self) -> String {
        let lines = self.steps.iter().map(|step| step.words.join(" "));
        lines.collect::<Vec<_>>().join("\n")
    }

    /// Does everything until something goes wrong. Tells every line that a command says.
    pub fn run(&self, password: Option<&str>, tell: &mut dyn FnMut(&str)) -> Result<(), String> {
        let password = password.map(|password| format!("{password}\n"));
        if let Some(password) = password.as_ref().filter(|_| !self.is_own) {
            // Before a wrong one takes the input of a command for the next try.
            let words = ["-S", "-p", "", "-v"].map(String::from);
            run("/bin/sudo", &words, password, &mut |_| {}).map_err(|problem| {
                match problem.contains("incorrect password") {
                    true => String::from(tr!("This is not your password.")),
                    false => problem,
                }
            })?;
        }
        for step in &self.steps {
            if self.is_own {
                run(&step.words[0], &step.words[1..], &step.input, tell)?;
                continue;
            }
            let mut words: Vec<String> = match password {
                Some(_) => ["-S", "-p", "", "--"].map(String::from).into(),
                None => ["-n", "--"].map(String::from).into(),
            };
            words.extend(step.words.iter().cloned());
            let input = format!("{}{}", password.as_deref().unwrap_or(""), step.input);
            run("/bin/sudo", &words, &input, tell)?;
        }
        Ok(())
    }
}

/// Whether `sudo` asks for a password. It does not ask root, or somebody who has none.
pub fn needs_password() -> bool {
    run(
        "/bin/sudo",
        &["-n", "true"].map(String::from),
        "",
        &mut |_| {},
    )
    .is_err()
}

fn run(
    program: &str,
    words: &[String],
    input: &str,
    tell: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("{program}: {error}");
    let mut child = Command::new(program)
        .args(words)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let mut errors = child.stderr.take().expect("it has a pipe");
    let errors = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = errors.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    if let Some(mut pipe) = child.stdin.take() {
        // It is not a mistake of ours when a program ends before it has read everything.
        let _ = pipe.write_all(input.as_bytes());
    }
    let mut said = String::new();
    let output = BufReader::new(child.stdout.take().expect("it has a pipe"));
    for line in output.split(b'\n').map_while(Result::ok) {
        said = String::from_utf8_lossy(&line).trim().to_owned();
        if !said.is_empty() {
            tell(&said);
        }
    }
    let status = child.wait().map_err(failed)?;
    if status.success() {
        return Ok(());
    }
    let errors = errors.join().unwrap_or_default();
    let lines: Vec<&str> = errors
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    Err(match lines.is_empty() {
        true if said.is_empty() => tr!("{} ended with {}", program, status),
        true => said,
        false => lines.join("\n"),
    })
}

/// What a command that everybody may use says, or nothing if it fails.
pub fn output(words: &[&str]) -> String {
    let result = Command::new(words[0])
        .args(&words[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let bytes = result.map(|output| output.stdout).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

// The network

/// How a card gets its address for IPv4.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Fixed {
    /// With the length of the network, such as `192.168.1.10/24`.
    pub address: String,
    pub router: String,
    pub names: String,
}

impl Fixed {
    /// What is wrong, before anything is written.
    fn problem(&self) -> Option<String> {
        let (address, len) = self
            .address
            .split_once('/')
            .unwrap_or((&self.address, "24"));
        if address.parse::<Ipv4Addr>().is_err() || len.parse().is_ok_and(|len: u8| len > 32) {
            return Some(tr!("The address looks like 192.168.1.10/24.").into());
        }
        if len.parse::<u8>().is_err() {
            return Some(tr!("After the / comes a number, such as 24.").into());
        }
        if !self.router.is_empty() && self.router.parse::<Ipv4Addr>().is_err() {
            return Some(tr!("The router needs an address such as 192.168.1.1.").into());
        }
        let mut names = self.names.split([' ', ',']).filter(|it| !it.is_empty());
        names
            .find(|name| name.parse::<IpAddr>().is_err())
            .map(|name| tr!("{} is not an address.", name))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Card {
    pub name: String,
    pub is_up: bool,
    pub addresses: Vec<String>,
    /// Nothing means that the network decides.
    pub fixed: Option<Fixed>,
}

/// The cards, without the one that only leads back to this computer.
pub fn cards() -> Vec<Card> {
    let text = fs::read_to_string(INTERFACES).unwrap_or_default();
    parse_cards(&output(&["/bin/ip", "-br", "address"]), &text)
}

/// Who a card sends everything to that is for other networks.
pub fn router(card: &str) -> String {
    let text = output(&["/bin/ip", "-4", "route", "show", "default", "dev", card]);
    let mut words = text.split_whitespace().skip_while(|word| *word != "via");
    words.nth(1).unwrap_or_default().into()
}

/// Lines such as `eth0 UP 10.0.2.15/24 fe80::1/64`.
fn parse_cards(brief: &str, interfaces: &str) -> Vec<Card> {
    let cards = brief.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        let (name, state) = (words.next()?, words.next()?);
        let is_address = |word: &&str| word.contains(['.', ':']) && word.contains('/');
        (name != "lo").then(|| Card {
            name: name.into(),
            is_up: state == "UP",
            addresses: words.filter(is_address).map(String::from).collect(),
            fixed: fixed_of(interfaces, name),
        })
    });
    cards.collect()
}

/// Whether a line begins a new part of the file.
fn begins_part(line: &str) -> bool {
    let word = line.split_whitespace().next().unwrap_or_default();
    ["iface", "auto", "source", "mapping"].contains(&word) || word.starts_with("allow-")
}

/// Whether this is the first line of what the file says about IPv4 on a card.
fn is_about(line: &str, card: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    matches!(*words, ["iface", name, "inet", ..] if name == card)
}

fn fixed_of(text: &str, card: &str) -> Option<Fixed> {
    let mut lines = text.lines().skip_while(|line| !is_about(line, card));
    let is_static = lines.next()?.split_whitespace().nth(3) == Some("static");
    let mut fixed = Fixed::default();
    let mut mask = None;
    for line in lines.take_while(|line| !begins_part(line)) {
        let (name, value) = line
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or_default();
        let value = value.trim();
        match name {
            "address" => fixed.address = value.into(),
            "netmask" => mask = Some(value),
            "gateway" => fixed.router = value.into(),
            "dns-nameservers" => fixed.names = value.into(),
            _ => {}
        }
    }
    if let Some(mask) = mask.filter(|_| !fixed.address.contains('/')) {
        let bits = mask
            .parse::<Ipv4Addr>()
            .map(|mask| mask.to_bits().count_ones());
        let len = bits.map_or(mask.into(), |bits| bits.to_string());
        fixed.address = format!("{}/{len}", fixed.address);
    }
    is_static.then_some(fixed)
}

/// The file with other settings of IPv4 for one card. Everything else in it stays.
fn with_card(text: &str, card: &str, fixed: Option<&Fixed>) -> String {
    let mut result = String::new();
    let mut is_left_out = false;
    let mut is_automatic = false;
    for line in text.lines() {
        if begins_part(line) {
            is_left_out = is_about(line, card);
            let mut words = line.split_whitespace();
            is_automatic |= words.next() == Some("auto") && words.any(|word| word == card);
        }
        // Remarks between the parts belong to what follows.
        if !is_left_out || line.starts_with('#') {
            result.push_str(line);
            result.push('\n');
        }
    }
    let kept = result.trim_end().len();
    result.truncate(kept);
    if kept > 0 {
        result.push_str("\n\n");
    }
    if !is_automatic {
        result.push_str(&format!("auto {card}\n\n"));
    }
    match fixed {
        None => result.push_str(&format!("iface {card} inet dhcp\n")),
        Some(fixed) => {
            let names = fixed.names.replace(',', " ");
            let names: Vec<&str> = names.split_whitespace().collect();
            result.push_str(&format!("iface {card} inet static\n"));
            for (name, value) in [
                ("address", &fixed.address),
                ("gateway", &fixed.router),
                ("dns-nameservers", &names.join(" ")),
            ] {
                if !value.is_empty() {
                    result.push_str(&format!("    {name} {value}\n"));
                }
            }
        }
    }
    result
}

pub fn set_card(card: &str, fixed: Option<&Fixed>) -> Result<Change, String> {
    if let Some(problem) = fixed.and_then(Fixed::problem) {
        return Err(problem);
    }
    let text = fs::read_to_string(INTERFACES).unwrap_or_default();
    Ok(Change::new(
        tr!("Change how {} is connected", card),
        [
            Step::new(["mkdir", "-p", "/etc/network"]),
            Step::new(["tee", INTERFACES]).with(with_card(&text, card, fixed)),
            Step::new(["ifdown", card]),
            Step::new(["ifup", card]),
        ],
    ))
}

// The firewall

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Firewall {
    pub is_on: bool,
    /// Without `ufw`, such as `allow 22/tcp`.
    pub rules: Vec<String>,
}

impl Firewall {
    pub fn read() -> Self {
        let rules = output(&["/bin/ufw", "show", "added"]);
        Self {
            is_on: output(&["/bin/ufw", "status"]).starts_with("Status: active"),
            rules: rules
                .lines()
                .filter_map(|line| line.strip_prefix("ufw ").map(String::from))
                .collect(),
        }
    }
}

/// `8080`, `8080/tcp`, or a service such as `http`.
pub fn allow(what: &str) -> Result<Change, String> {
    let what = what.trim();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || b"/:,-".contains(&byte);
    if what.is_empty() || what.starts_with('-') || !what.bytes().all(is_word) {
        return Err(tr!("This needs a port such as 8080/tcp, or a service such as http.").into());
    }
    Ok(Change::new(
        tr!("Let others reach {}", what),
        [Step::new(["ufw", "allow", what])],
    ))
}

pub fn remove_rule(rule: &str) -> Change {
    let mut words = split_words(rule);
    // A remark is not a part of what the rule does.
    if let Some(at) = words.iter().position(|word| word == "comment") {
        words.truncate(at);
    }
    let mut step = Step::new(["ufw", "delete"]);
    step.words.extend(words);
    Change::new(tr!("Remove a rule of the firewall"), [step])
}

/// The words of a line, where one can stand in quotes.
fn split_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    for (index, part) in line.split('\'').enumerate() {
        match index % 2 {
            0 => words.extend(part.split_whitespace().map(String::from)),
            _ => words.push(part.into()),
        }
    }
    words
}

// Users

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Person {
    pub name: String,
    pub is_administrator: bool,
    /// The one who uses the settings.
    pub is_me: bool,
}

pub fn people() -> Vec<Person> {
    let read = |path| fs::read_to_string(path).unwrap_or_default();
    // SAFETY: this only returns a number.
    let me = unsafe { libc::getuid() };
    parse_people(&read("/etc/passwd"), &read("/etc/group"), me)
}

fn parse_people(users: &str, groups: &str, me: u32) -> Vec<Person> {
    let mut lines = groups.lines().map(|line| line.split(':'));
    let members = lines
        .find_map(|mut fields| (fields.next()? == ADMINISTRATORS).then(|| fields.nth(2))?)
        .unwrap_or_default();
    let people = users.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let id = fields.nth(1)?.parse().ok()?;
        (PEOPLE.contains(&id) || id == me).then(|| Person {
            name: name.into(),
            is_administrator: id == 0 || members.split(',').any(|member| member == name),
            is_me: id == me,
        })
    });
    people.collect()
}

/// The same twice, as `passwd` asks for it.
fn twice(password: &str) -> String {
    format!("{password}\n{password}\n")
}

fn check_password(password: &str, again: &str) -> Result<(), String> {
    if password.is_empty() {
        return Err(tr!("The password is empty.").into());
    }
    if password != again {
        return Err(tr!("The two passwords are not the same.").into());
    }
    if password.contains(char::is_control) {
        return Err(tr!("This password cannot be typed at the login.").into());
    }
    Ok(())
}

pub fn add_person(
    name: &str,
    password: &str,
    again: &str,
    is_administrator: bool,
) -> Result<Change, String> {
    let is_good = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_';
    let starts_well = name.starts_with(|first: char| first.is_ascii_lowercase());
    if !starts_well || !name.bytes().all(|byte| is_good(byte) || byte == b'-') || name.len() > 32 {
        return Err(tr!("The name has small letters and digits, and begins with a letter.").into());
    }
    check_password(password, again)?;
    let mut steps = vec![
        Step::new(["useradd", "-m", name]),
        Step::new(["passwd", name]).with(twice(password)),
    ];
    if is_administrator {
        steps.push(Step::new(["usermod", "-aG", ADMINISTRATORS, name]));
    }
    Ok(Change::new(tr!("Add the user {}", name), steps))
}

/// The files of the user stay.
pub fn remove_person(name: &str) -> Change {
    Change::new(
        tr!("Remove the user {}, but not their files", name),
        [Step::new(["userdel", name])],
    )
}

/// Users change their own password with the old one, and administrators that of others.
pub fn set_password(person: &Person, old: &str, new: &str, again: &str) -> Result<Change, String> {
    check_password(new, again)?;
    let title = tr!("Change the password of {}", person.name);
    if !person.is_me {
        let step = Step::new(["passwd", &person.name]).with(twice(new));
        return Ok(Change::new(title, [step]));
    }
    // SAFETY: this only returns a number.
    let is_root = unsafe { libc::getuid() } == 0;
    let old = if is_root {
        String::new()
    } else {
        format!("{old}\n")
    };
    let step = Step::new(["/bin/passwd"]).with(old + &twice(new));
    Ok(Change {
        is_own: true,
        ..Change::new(title, [step])
    })
}

// Date and time

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Clock {
    pub zone: String,
    /// The time comes from the network.
    pub is_automatic: bool,
}

impl Clock {
    pub fn read() -> Self {
        let text = output(&["/bin/timedatectl", "show"]);
        let value = |name: &str| {
            let mut lines = text.lines();
            let value = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
            value.unwrap_or_default().to_owned()
        };
        Self {
            zone: value("Timezone"),
            is_automatic: value("NTP") == "yes",
        }
    }
}

pub fn zones() -> Vec<String> {
    let text = output(&["/bin/timedatectl", "list-timezones"]);
    text.lines().map(String::from).collect()
}

pub fn set_zone(zone: &str) -> Change {
    let step = Step::new(["timedatectl", "set-timezone", zone]);
    Change::new(tr!("Use the time of {}", zone), [step])
}

pub fn set_automatic(is_on: bool) -> Change {
    let title = match is_on {
        true => tr!("Take the time from the network"),
        false => tr!("Set the time by hand"),
    };
    let word = if is_on { "true" } else { "false" };
    Change::new(title, [Step::new(["timedatectl", "set-ntp", word])])
}

pub fn set_time(text: &str) -> Result<Change, String> {
    let is_time = |byte: u8| byte.is_ascii_digit() || b"-: ".contains(&byte);
    let text = text.trim();
    if text.len() < 5 || text.starts_with('-') || !text.bytes().all(is_time) {
        return Err("A time looks like 2027-01-31 18:30, or 18:30.".into());
    }
    let step = Step::new(["timedatectl", "set-time", text]);
    Ok(Change::new(tr!("Set the time"), [step]))
}

// Updates

/// The versions that are on the disk, with what `pkg` says about them.
pub fn versions() -> Vec<String> {
    let text = output(&["/bin/pkg", "versions"]);
    text.lines().rev().map(String::from).collect()
}

pub fn look_for_updates() -> Change {
    Change::new(tr!("Look for updates"), [Step::new(["pkg", "check"])]).with_answer()
}

pub fn update() -> Change {
    Change::new(
        tr!("Get the new version of the system"),
        [
            Step::new(["pkg", "update"]),
            Step::new(["pkg", "upgrade", "-y"]),
        ],
    )
    .with_answer()
}

pub fn go_back() -> Change {
    let step = Step::new(["pkg", "rollback", "-y"]);
    Change::new(
        tr!("Go back to the version before, with the next start"),
        [step],
    )
    .with_answer()
}

/// The layout that the consoles have, which `loadkeys` says before all that there are.
pub fn console_layout() -> String {
    let text = output(&["/bin/loadkeys"]);
    text.lines().next().unwrap_or("us").trim().to_owned()
}

/// For the login and the consoles, also after the next start.
pub fn set_console_layout(name: &str) -> Change {
    Change::new(
        tr!("Use this layout for everybody"),
        [Step::new(["loadkeys", name])],
    )
}

/// For the login, and for users who have not chosen one.
pub fn set_language(locale: &str) -> Change {
    let locale = format!("LANG={locale}");
    Change::new(
        tr!("Use this language for everybody"),
        [Step::new(["localectl", "set-locale", &locale])],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "\
# My network
source /etc/network/interfaces.d/*

auto lo eth0
iface lo inet loopback

iface eth0 inet static
    address 192.168.1.10
    netmask 255.255.255.0
    gateway 192.168.1.1

# The other one
iface eth0 inet6 auto
iface eth1 inet dhcp
";

    #[test]
    fn cards_are_understood() {
        let brief = "lo               UNKNOWN        127.0.0.1/8 ::1/128\n\
                     eth0             UP             192.168.1.10/24 fe80::1/64\n\
                     eth1             DOWN\n";
        let cards = parse_cards(brief, FILE);
        assert_eq!(cards.len(), 2);
        assert!(cards[0].is_up && !cards[1].is_up);
        assert_eq!(cards[0].addresses, ["192.168.1.10/24", "fe80::1/64"]);
        let fixed = cards[0].fixed.as_ref().unwrap();
        assert_eq!(fixed.address, "192.168.1.10/24");
        assert_eq!(fixed.router, "192.168.1.1");
        assert_eq!(cards[1].fixed, None);
    }

    #[test]
    fn only_one_card_changes() {
        let text = with_card(FILE, "eth0", None);
        assert_eq!(fixed_of(&text, "eth0"), None);
        assert!(text.ends_with("\n\niface eth0 inet dhcp\n"), "{text}");
        for kept in [
            "# The other one\niface eth0 inet6 auto\n",
            "# My network\nsource",
            "eth1",
        ] {
            assert!(text.contains(kept), "{text}");
        }
        assert!(!text.contains("192.168"), "{text}");
        let fixed = Fixed {
            address: "10.0.0.2/8".into(),
            router: String::new(),
            names: "1.1.1.1, 9.9.9.9".into(),
        };
        let text = with_card(&text, "eth1", Some(&fixed));
        assert!(text.contains("auto eth1\n\niface eth1 inet static\n    address 10.0.0.2/8\n"));
        let again = fixed_of(&text, "eth1").unwrap();
        assert_eq!(again.names, "1.1.1.1 9.9.9.9");
        assert_eq!(with_card(&text, "eth1", Some(&again)), text);
        assert_eq!(
            with_card("", "eth0", None),
            "auto eth0\n\niface eth0 inet dhcp\n"
        );
    }

    #[test]
    fn wrong_addresses_are_refused() {
        let fixed = |address: &str, router: &str, names: &str| Fixed {
            address: address.into(),
            router: router.into(),
            names: names.into(),
        };
        assert_eq!(fixed("10.0.0.1", "", "").problem(), None);
        assert_eq!(
            fixed("10.0.0.1/8", "10.0.0.2", "::1 9.9.9.9").problem(),
            None
        );
        for bad in [
            fixed("", "", ""),
            fixed("10.0.0.1/33", "", ""),
            fixed("10.0.0.1/x", "", ""),
            fixed("10.0.0.1", "router", ""),
            fixed("10.0.0.1", "", "9.9.9"),
        ] {
            assert!(bad.problem().is_some(), "{bad:?}");
        }
    }

    #[test]
    fn people_are_found() {
        let users = "root:x:0:0::/root:/bin/bash\nsshd:x:22:22::/:/bin/false\n\
                     alice:x:1000:1000::/home/alice:/bin/bash\nbob:x:1001:1001::/home/bob:/bin/bash\n\
                     nobody:x:65534:65534::/:/bin/false\n";
        let groups = "root:x:0:\nsudo:x:27:alice\naudio:x:29:alice,bob\n";
        let people = parse_people(users, groups, 1001);
        let found: Vec<_> = people
            .iter()
            .map(|it| (&*it.name, it.is_administrator, it.is_me))
            .collect();
        assert_eq!(found, [("alice", true, false), ("bob", false, true)]);
    }

    #[test]
    fn nothing_becomes_an_option() {
        for bad in ["", "-f", "Bob", "a b", "a;b", "a:b", "ä"] {
            assert!(add_person(bad, "x", "x", false).is_err(), "{bad}");
        }
        assert!(add_person("bob", "x", "y", false).is_err());
        let change = add_person("bob", "secret", "secret", true).unwrap();
        // Everybody can see the words of a command.
        assert!(!change.commands().contains("secret"));
        assert_eq!(change.steps[1].input, "secret\nsecret\n");
        for bad in ["", "--force", "80 from any", "80;x"] {
            assert!(allow(bad).is_err(), "{bad}");
        }
        assert!(allow("80,443/tcp").is_ok() && allow("http").is_ok());
        assert!(set_time("--adjust").is_err() && set_time("18:30").is_ok());
        let rule = remove_rule("allow 22/tcp comment 'my server'");
        assert_eq!(rule.steps[0].words, ["ufw", "delete", "allow", "22/tcp"]);
    }
}
