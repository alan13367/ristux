//! The rules, as they are in the file and as people type them.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

/// What the kernel takes at most.
const MOST_PORTS: usize = 16;

/// What people see who have never changed anything. Nothing listens at the port of SSH until
/// somebody turns that on, and then it should work.
pub const USUAL: &str = "\
# Who may begin to talk to this computer. 'ufw' changes this file.
enabled yes
default deny
allow tcp 22 # SSH, once somebody turns it on
";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Allow,
    Deny,
    Reject,
    Limit,
}

impl FromStr for Action {
    type Err = ();

    fn from_str(word: &str) -> Result<Self, ()> {
        Ok(match word {
            "allow" => Self::Allow,
            "deny" => Self::Deny,
            "reject" => Self::Reject,
            "limit" => Self::Limit,
            _ => return Err(()),
        })
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Reject => "reject",
            Self::Limit => "limit",
        })
    }
}

/// Addresses that begin with the same bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Block {
    address: IpAddr,
    bits: u32,
}

impl Block {
    /// `None` within stands for all addresses, of both kinds.
    pub fn parse(text: &str) -> Option<Option<Self>> {
        if text == "any" {
            return Some(None);
        }
        let (address, bits) = match text.split_once('/') {
            Some((address, bits)) => (address, Some(bits)),
            None => (text, None),
        };
        let address: IpAddr = address.parse().ok()?;
        let most = if address.is_ipv4() { 32 } else { 128 };
        let bits = match bits.map(|bits| (bits, bits.parse::<Ipv4Addr>())) {
            None => most,
            // 255.255.255.0
            Some((_, Ok(mask))) if address.is_ipv4() => {
                let mask = mask.to_bits();
                Some(mask.count_ones()).filter(|bits| *bits == mask.leading_ones())?
            }
            Some((bits, _)) => bits.parse().ok().filter(|bits| *bits <= most)?,
        };
        let address = match address {
            IpAddr::V4(ip) => {
                let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
                Ipv4Addr::from_bits(ip.to_bits() & mask).into()
            }
            IpAddr::V6(ip) => {
                let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
                Ipv6Addr::from_bits(ip.to_bits() & mask).into()
            }
        };
        Some(Some(Self { address, bits }))
    }

    pub fn is_v6(&self) -> bool {
        self.address.is_ipv6()
    }
}

impl fmt::Display for Block {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.address, self.bits) {
            (IpAddr::V4(_), 32) | (IpAddr::V6(_), 128) => write!(f, "{}", self.address),
            (_, bits) => write!(f, "{}/{bits}", self.address),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rule {
    pub action: Action,
    /// `tcp`, `udp`, or both.
    pub protocol: Option<String>,
    pub ports: Vec<(u16, u16)>,
    pub from: Option<Block>,
    pub to: Option<Block>,
    pub card: Option<String>,
    pub remark: String,
}

/// `80`, `80,443`, or `5000-5010` with this sign between the ends.
pub fn ports(text: &str, sign: char) -> Option<Vec<(u16, u16)>> {
    let mut found = Vec::new();
    for part in text.split(',') {
        let (first, last) = part.split_once(sign).unwrap_or((part, part));
        let (first, last): (u16, u16) = (first.parse().ok()?, last.parse().ok()?);
        if first == 0 || first > last {
            return None;
        }
        found.push((first, last));
    }
    (found.len() <= MOST_PORTS).then_some(found)
}

fn port_text(ports: &[(u16, u16)], sign: char) -> String {
    let part = |(first, last): &(u16, u16)| match first == last {
        true => first.to_string(),
        false => format!("{first}{sign}{last}"),
    };
    ports.iter().map(part).collect::<Vec<_>>().join(",")
}

impl Rule {
    pub fn new(action: Action) -> Self {
        Self {
            action,
            protocol: None,
            ports: Vec::new(),
            from: None,
            to: None,
            card: None,
            remark: String::new(),
        }
    }

    /// Reads a line of the file, or of `/proc/net/firewall`.
    pub fn parse(line: &str) -> Option<Self> {
        let (line, remark) = line.split_once('#').unwrap_or((line, ""));
        let mut words = line.split_whitespace().peekable();
        let mut rule = Self::new(words.next()?.parse().ok()?);
        rule.remark = String::from(remark.trim());
        rule.protocol = match words.next()? {
            "any" => None,
            protocol @ ("tcp" | "udp") => Some(String::from(protocol)),
            _ => return None,
        };
        if let Some(word) = words.next_if(|word| word.starts_with(|c: char| c.is_ascii_digit())) {
            rule.ports = ports(word, '-')?;
        }
        while let Some(word) = words.next() {
            let value = words.next()?;
            match word {
                "from" => rule.from = Block::parse(value)?,
                "to" => rule.to = Block::parse(value)?,
                "on" => rule.card = Some(String::from(value)),
                _ => return None,
            }
        }
        Some(rule)
    }

    /// The line for the file and for the kernel.
    pub fn line(&self) -> String {
        let mut line = format!(
            "{} {}",
            self.action,
            self.protocol.as_deref().unwrap_or("any")
        );
        if !self.ports.is_empty() {
            line += &format!(" {}", port_text(&self.ports, '-'));
        }
        for (name, block) in [("from", self.from), ("to", self.to)] {
            if let Some(block) = block {
                line += &format!(" {name} {block}");
            }
        }
        if let Some(card) = &self.card {
            line += &format!(" on {card}");
        }
        if !self.remark.is_empty() {
            line += &format!(" # {}", self.remark);
        }
        line
    }

    /// Whether both are about the same, whatever they say about it.
    pub fn is_about_the_same(&self, other: &Self) -> bool {
        let about = |rule: &Self| Self {
            action: Action::Allow,
            remark: String::new(),
            ..rule.clone()
        };
        about(self) == about(other)
    }

    /// `22/tcp`, for the lists.
    pub fn target(&self) -> String {
        let ports = port_text(&self.ports, ':');
        let mut text = match (self.to, ports.as_str()) {
            (None, "") => String::from("Anywhere"),
            (None, ports) => String::from(ports),
            (Some(to), "") => to.to_string(),
            (Some(to), ports) => format!("{to} {ports}"),
        };
        if let Some(protocol) = &self.protocol {
            text += &format!("/{protocol}");
        }
        if let Some(card) = &self.card {
            text += &format!(" on {card}");
        }
        text
    }

    pub fn source(&self) -> String {
        match (self.from, &self.protocol) {
            (None, _) => String::from("Anywhere"),
            (Some(from), Some(protocol)) if self.ports.is_empty() => format!("{from}/{protocol}"),
            (Some(from), _) => from.to_string(),
        }
    }

    /// How to type it.
    pub fn command(&self) -> String {
        let mut text = self.action.to_string();
        if let Some(card) = &self.card {
            text += &format!(" in on {card}");
        }
        let ports = port_text(&self.ports, ':');
        let is_simple = (self.from, self.to, &self.card) == (None, None, &None);
        if is_simple && !ports.is_empty() {
            text += &format!(" {ports}");
            if let Some(protocol) = &self.protocol {
                text += &format!("/{protocol}");
            }
        } else {
            let place =
                |block: Option<Block>| block.map_or(String::from("any"), |block| block.to_string());
            text += &format!(" from {}", place(self.from));
            if self.to.is_some() || !ports.is_empty() {
                text += &format!(" to {}", place(self.to));
            }
            if !ports.is_empty() {
                text += &format!(" port {ports}");
            }
            if let Some(protocol) = &self.protocol {
                text += &format!(" proto {protocol}");
            }
        }
        if !self.remark.is_empty() {
            text += &format!(" comment '{}'", self.remark);
        }
        text
    }
}

/// Everything in the file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub is_on: bool,
    pub default: Action,
    pub rules: Vec<Rule>,
}

impl Settings {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut settings = Self {
            is_on: false,
            default: Action::Deny,
            rules: Vec::new(),
        };
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            let without_remark = line.split('#').next().unwrap_or("");
            let bad = || format!("line {} is wrong: {line}", index + 1);
            let words: Vec<&str> = without_remark.split_whitespace().collect();
            match *words {
                [] => {}
                ["enabled", word] => {
                    settings.is_on = match word {
                        "yes" => true,
                        "no" => false,
                        _ => return Err(bad()),
                    }
                }
                ["default", word] => {
                    settings.default = word
                        .parse()
                        .ok()
                        .filter(|action| *action != Action::Limit)
                        .ok_or_else(bad)?;
                }
                _ => settings.rules.push(Rule::parse(line).ok_or_else(bad)?),
            }
        }
        Ok(settings)
    }

    /// What the kernel needs, which is nothing if it is off.
    pub fn for_kernel(&self) -> String {
        if !self.is_on {
            return String::new();
        }
        let mut text = format!("default {}\n", self.default);
        for rule in &self.rules {
            text += &format!("{}\n", rule.line());
        }
        text
    }

    pub fn for_file(&self) -> String {
        let first = USUAL.lines().next().unwrap_or("");
        let is_on = if self.is_on { "yes" } else { "no" };
        let mut text = format!("{first}\nenabled {is_on}\ndefault {}\n", self.default);
        for rule in &self.rules {
            text += &format!("{}\n", rule.line());
        }
        text
    }
}
