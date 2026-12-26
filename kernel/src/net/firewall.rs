//! Which computers may begin to talk to this one.
//!
//! The rules are about what others begin. Answers to what programs here have asked always arrive,
//! and so does everything that stays within the computer. What programs may reach is not decided
//! here, but by sandboxes.
//!
//! `ufw` keeps the rules in a file and hands them over as text, a line for each. The first one that
//! fits decides:
//!
//! ```text
//! default deny
//! limit tcp 22
//! allow udp 53,5000-5010 from 192.168.0.0/24 to 192.168.0.7 on eth0
//! ```

use alloc::{
    collections::{BTreeMap, VecDeque},
    string::String,
    vec::Vec,
};
use core::fmt::{self, Write};

use super::{Ipv4Addr, SocketAddress};

/// Most rules, and longest text of all of them.
const MOST_RULES: usize = 1024;
pub const LONGEST_TEXT: usize = 128 * 1024;
/// Most parts of a list of ports.
const MOST_PORTS: usize = 16;
/// How long an answer to a message of UDP is expected, in milliseconds, and most questions to
/// remember.
const PATIENCE: u64 = 180_000;
const MOST_QUESTIONS: usize = 4096;
/// With `limit`, the sixth attempt of a computer within this time is refused.
const LIMIT_TIME: u64 = 30_000;
const LIMIT_ATTEMPTS: usize = 6;
const MOST_ATTEMPTS: usize = 1024;
/// How many of those that were turned away to show.
const MOST_SHOWN: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Allow,
    /// Say nothing.
    Deny,
    /// Say no.
    Reject,
    /// Allow, unless the same computer tries too often.
    Limit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Protocol {
    Tcp,
    Udp,
}

/// Addresses that begin with the same bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Block {
    address: u32,
    mask: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Rule {
    action: Action,
    protocol: Option<Protocol>,
    /// The first and the last one of each part, or all if there are none.
    ports: Vec<(u16, u16)>,
    from: Option<Block>,
    to: Option<Block>,
    card: Option<String>,
    /// How often it has decided.
    count: u64,
}

/// Somebody who wants to begin.
#[derive(Clone, Copy, Debug)]
pub struct Attempt<'a> {
    pub protocol: Protocol,
    pub from: SocketAddress,
    pub to: SocketAddress,
    pub card: &'a str,
}

struct Refused {
    protocol: Protocol,
    from: SocketAddress,
    to: SocketAddress,
    card: String,
    count: u64,
    last: u64,
}

pub struct Firewall {
    /// Without it, everybody may begin.
    default: Option<Action>,
    default_count: u64,
    rules: Vec<Rule>,
    /// The own port and the other end of messages of UDP, and when the last one was sent.
    questions: BTreeMap<(u16, u32, u16), u64>,
    /// Who has tried, with the number of the rule and the time.
    attempts: VecDeque<(u32, usize, u64)>,
    refused: VecDeque<Refused>,
}

fn number(address: Ipv4Addr) -> u32 {
    u32::from_be_bytes(address.0)
}

impl Action {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "allow" => Self::Allow,
            "deny" => Self::Deny,
            "reject" => Self::Reject,
            "limit" => Self::Limit,
            _ => return None,
        })
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Reject => "reject",
            Self::Limit => "limit",
        })
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        })
    }
}

impl Block {
    /// `192.168.0.0/24`, or one address.
    fn parse(text: &str) -> Option<Self> {
        let (address, bits) = match text.split_once('/') {
            Some((address, bits)) => (address, bits.parse().ok()?),
            None => (text, 32),
        };
        let mut parts = address.split('.').map(|part| part.parse::<u8>().ok());
        let bytes = [(); 4].map(|()| parts.next().flatten());
        let [Some(a), Some(b), Some(c), Some(d)] = bytes else {
            return None;
        };
        if bits > 32 || parts.next().is_some() {
            return None;
        }
        let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
        let address = u32::from_be_bytes([a, b, c, d]) & mask;
        Some(Self { address, mask })
    }

    fn has(self, address: Ipv4Addr) -> bool {
        number(address) & self.mask == self.address
    }
}

impl fmt::Display for Block {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let address = Ipv4Addr(self.address.to_be_bytes());
        write!(f, "{address}/{}", self.mask.count_ones())
    }
}

impl Rule {
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_ascii_whitespace().peekable();
        let action = Action::parse(words.next()?)?;
        let protocol = match words.next()? {
            "tcp" => Some(Protocol::Tcp),
            "udp" => Some(Protocol::Udp),
            "any" => None,
            _ => return None,
        };
        let mut rule = Self {
            action,
            protocol,
            ports: Vec::new(),
            from: None,
            to: None,
            card: None,
            count: 0,
        };
        if let Some(word) = words.next_if(|word| word.starts_with(|c: char| c.is_ascii_digit())) {
            for part in word.split(',') {
                let (first, last) = part.split_once('-').unwrap_or((part, part));
                let (first, last) = (first.parse().ok()?, last.parse().ok()?);
                if first == 0 || first > last || rule.ports.len() >= MOST_PORTS {
                    return None;
                }
                rule.ports.push((first, last));
            }
        }
        while let Some(word) = words.next() {
            let value = words.next()?;
            match word {
                "from" if rule.from.is_none() => rule.from = Some(Block::parse(value)?),
                "to" if rule.to.is_none() => rule.to = Some(Block::parse(value)?),
                "on" if rule.card.is_none() => rule.card = Some(String::from(value)),
                _ => return None,
            }
        }
        Some(rule)
    }

    fn fits(&self, attempt: &Attempt) -> bool {
        let is_there = |(first, last): &(u16, u16)| (*first..=*last).contains(&attempt.to.port);
        self.protocol
            .is_none_or(|protocol| protocol == attempt.protocol)
            && (self.ports.is_empty() || self.ports.iter().any(is_there))
            && self.from.is_none_or(|block| block.has(attempt.from.ip))
            && self.to.is_none_or(|block| block.has(attempt.to.ip))
            && self.card.as_ref().is_none_or(|card| card == attempt.card)
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.action)?;
        match self.protocol {
            Some(protocol) => write!(f, " {protocol}")?,
            None => f.write_str(" any")?,
        }
        for (index, (first, last)) in self.ports.iter().enumerate() {
            f.write_str(if index == 0 { " " } else { "," })?;
            match first == last {
                true => write!(f, "{first}")?,
                false => write!(f, "{first}-{last}")?,
            }
        }
        if let Some(block) = self.from {
            write!(f, " from {block}")?;
        }
        if let Some(block) = self.to {
            write!(f, " to {block}")?;
        }
        if let Some(card) = &self.card {
            write!(f, " on {card}")?;
        }
        Ok(())
    }
}

/// The part of a line before a remark.
fn without_remark(line: &str) -> &str {
    line.split('#').next().unwrap_or("").trim()
}

/// Rules that were understood, but do not count yet.
pub struct Plan {
    default: Option<Action>,
    rules: Vec<Rule>,
}

impl Plan {
    /// Reads all rules, or none of them. An empty text turns the firewall off.
    pub fn parse(text: &str) -> Option<Self> {
        let mut plan = Self {
            default: None,
            rules: Vec::new(),
        };
        let lines = text.lines().map(without_remark);
        for line in lines.filter(|line| !line.is_empty()) {
            if let Some(action) = line.strip_prefix("default ") {
                let action = Action::parse(action.trim())?;
                if plan.default.is_some() || action == Action::Limit {
                    return None;
                }
                plan.default = Some(action);
            } else if plan.rules.len() < MOST_RULES {
                plan.rules.push(Rule::parse(line)?);
            } else {
                return None;
            }
        }
        // Rules without a line for everything else are a mistake.
        (plan.default.is_some() || plan.rules.is_empty()).then_some(plan)
    }
}

impl Firewall {
    pub const fn new() -> Self {
        Self {
            default: None,
            default_count: 0,
            rules: Vec::new(),
            questions: BTreeMap::new(),
            attempts: VecDeque::new(),
            refused: VecDeque::new(),
        }
    }

    pub fn change(&mut self, plan: Plan) {
        let mut rules = plan.rules;
        // Those that stay go on counting.
        for rule in &mut rules {
            let same = |old: &&Rule| {
                Rule {
                    count: 0,
                    ..(*old).clone()
                } == *rule
            };
            rule.count = self.rules.iter().find(same).map_or(0, |old| old.count);
        }
        self.rules = rules;
        self.default = plan.default;
        self.attempts.clear();
    }

    /// A program sends a message of UDP to another computer, which may answer.
    pub fn note_question(&mut self, port: u16, to: SocketAddress, now: u64) {
        let question = (port, number(to.ip), to.port);
        if self.questions.len() >= MOST_QUESTIONS && !self.questions.contains_key(&question) {
            self.questions
                .retain(|_, last| now.saturating_sub(*last) < PATIENCE);
            if self.questions.len() >= MOST_QUESTIONS {
                let oldest = self.questions.iter().min_by_key(|(_, last)| **last);
                if let Some(oldest) = oldest.map(|(question, _)| *question) {
                    self.questions.remove(&oldest);
                }
            }
        }
        self.questions.insert(question, now);
    }

    fn is_answer(&self, attempt: &Attempt, now: u64) -> bool {
        let question = (attempt.to.port, number(attempt.from.ip), attempt.from.port);
        attempt.protocol == Protocol::Udp
            && self
                .questions
                .get(&question)
                .is_some_and(|last| now.saturating_sub(*last) < PATIENCE)
    }

    /// Whether somebody has tried too often. Counts this time.
    fn is_impatient(&mut self, from: Ipv4Addr, rule: usize, now: u64) -> bool {
        self.attempts
            .retain(|(_, _, time)| now.saturating_sub(*time) < LIMIT_TIME);
        if self.attempts.len() >= MOST_ATTEMPTS {
            self.attempts.pop_front();
        }
        self.attempts.push_back((number(from), rule, now));
        let same =
            |(address, index, _): &&(u32, usize, u64)| (*address, *index) == (number(from), rule);
        self.attempts.iter().filter(same).count() >= LIMIT_ATTEMPTS
    }

    /// Decides about something that belongs to no connection. The answer is never `Limit`.
    pub fn decide(&mut self, attempt: Attempt, now: u64) -> Action {
        let Some(default) = self.default else {
            return Action::Allow;
        };
        if self.is_answer(&attempt, now) {
            return Action::Allow;
        }
        let action = match self.rules.iter().position(|rule| rule.fits(&attempt)) {
            Some(index) => {
                self.rules[index].count += 1;
                let action = self.rules[index].action;
                match action {
                    Action::Limit if self.is_impatient(attempt.from.ip, index, now) => {
                        Action::Reject
                    }
                    Action::Limit => Action::Allow,
                    _ => action,
                }
            }
            None => {
                self.default_count += 1;
                default
            }
        };
        if action != Action::Allow {
            self.remember(&attempt, now);
        }
        action
    }

    fn remember(&mut self, attempt: &Attempt, now: u64) {
        let same = |old: &Refused| {
            (old.protocol, old.from.ip, old.to, old.card.as_str())
                == (attempt.protocol, attempt.from.ip, attempt.to, attempt.card)
        };
        let old = self.refused.iter().position(same);
        let count = old
            .and_then(|index| self.refused.remove(index))
            .map_or(0, |old| old.count);
        if self.refused.len() >= MOST_SHOWN {
            self.refused.pop_front();
        }
        self.refused.push_back(Refused {
            protocol: attempt.protocol,
            from: attempt.from,
            to: attempt.to,
            card: String::from(attempt.card),
            count: count + 1,
            last: now,
        });
    }

    /// The text of `/proc/net/firewall`: the rules as they came, and remarks about what happened.
    pub fn describe(&self, now: u64) -> String {
        let mut text = String::new();
        let Some(default) = self.default else {
            return String::from("# off\n");
        };
        let _ = writeln!(text, "default {default} # {}", self.default_count);
        for rule in &self.rules {
            let _ = writeln!(text, "{rule} # {}", rule.count);
        }
        for refused in self.refused.iter().rev() {
            let _ = writeln!(
                text,
                "# refused {} {}:{} to {}:{} on {}, {} times, {} s ago",
                refused.protocol,
                refused.from.ip,
                refused.from.port,
                refused.to.ip,
                refused.to.port,
                refused.card,
                refused.count,
                now.saturating_sub(refused.last) / 1000
            );
        }
        text
    }
}

/// The start of a message that says that nobody listens at a port, as the answer to one of UDP.
/// It has the headers of the message.
pub fn no_such_port(from: SocketAddress, to: SocketAddress, len: usize) -> Vec<u8> {
    let total = (28 + len.min(1400)) as u16;
    let mut header = [0; 20];
    header[0] = 0x45;
    header[2..4].copy_from_slice(&total.to_be_bytes());
    header[8] = super::USUAL_HOPS;
    header[9] = 17;
    header[12..16].copy_from_slice(&from.ip.0);
    header[16..20].copy_from_slice(&to.ip.0);
    let sum = super::interface::checksum(&[&header]);
    header[10..12].copy_from_slice(&sum.to_be_bytes());
    let mut message = Vec::from([3, 3, 0, 0, 0, 0, 0, 0]);
    message.extend(header);
    for part in [from.port, to.port, total - 20, 0] {
        message.extend(part.to_be_bytes());
    }
    super::interface::set_icmp_checksum(&mut message);
    message
}

/// Tests of the rules, which run at each start.
pub fn self_test() -> bool {
    let end = |address: [u8; 4], port| SocketAddress {
        ip: Ipv4Addr(address),
        port,
    };
    let own = [192, 168, 0, 7];
    let attempt = |protocol, from: [u8; 4], port| Attempt {
        protocol,
        from: end(from, 40_000),
        to: end(own, port),
        card: "eth0",
    };
    let (tcp, udp) = (Protocol::Tcp, Protocol::Udp);
    let bad = [
        "allow tcp 22",
        "default limit",
        "default deny\ndefault deny",
        "default deny\nallow tcp 0",
        "default deny\nallow tcp 9-5",
        "default deny\nallow tcp 9,",
        "default deny\nallow tcp 65536",
        "default deny\nallow icmp",
        "default deny\nallow tcp from 1.2.3",
        "default deny\nallow tcp from 1.2.3.4/33",
        "default deny\nallow tcp from 1.2.3.4 from 1.2.3.4",
        "default deny\nallow tcp 22 from",
        "default deny\npermit tcp 22",
    ];
    if bad.iter().any(|text| Plan::parse(text).is_some()) {
        return false;
    }
    let text = "default deny # all others\n\n\
                deny any from 10.0.0.9/32\n\
                allow tcp 80\n\
                allow udp 99,5000-5010 from 192.168.0.0/24 to 192.168.0.7/32 on eth0\n\
                reject tcp 25\n\
                limit tcp 22\n\
                allow tcp 90 on eth1\n";
    let mut firewall = Firewall::new();
    let before = firewall.decide(attempt(tcp, [10, 0, 0, 1], 1), 0);
    let Some(plan) = Plan::parse(text) else {
        return false;
    };
    firewall.change(plan);
    let expected = [
        (attempt(tcp, [10, 0, 0, 1], 80), Action::Allow),
        (attempt(udp, [10, 0, 0, 1], 80), Action::Deny),
        (attempt(tcp, [10, 0, 0, 9], 80), Action::Deny),
        (attempt(udp, [192, 168, 0, 9], 99), Action::Allow),
        (attempt(udp, [192, 168, 0, 9], 5000), Action::Allow),
        (attempt(udp, [192, 168, 0, 9], 5010), Action::Allow),
        (attempt(udp, [192, 168, 0, 9], 5011), Action::Deny),
        (attempt(udp, [192, 168, 1, 9], 5000), Action::Deny),
        (attempt(tcp, [1, 1, 1, 1], 25), Action::Reject),
        (attempt(tcp, [1, 1, 1, 1], 90), Action::Deny),
        (attempt(tcp, [1, 1, 1, 1], 443), Action::Deny),
    ];
    let decides = expected
        .iter()
        .all(|(attempt, action)| firewall.decide(*attempt, 0) == *action);
    let mut limited =
        |time| [(); 7].map(|()| firewall.decide(attempt(tcp, [1, 1, 1, 1], 22), time));
    let (allow, reject) = (Action::Allow, Action::Reject);
    let is_limited = limited(0) == [allow, allow, allow, allow, allow, reject, reject]
        && limited(LIMIT_TIME)[0] == allow;
    let answer = attempt(udp, [8, 8, 8, 8], 1234);
    let unasked = firewall.decide(answer, 0);
    firewall.note_question(1234, answer.from, 0);
    let answered = firewall.decide(answer, PATIENCE - 1);
    let too_late = firewall.decide(answer, PATIENCE);
    (0..2 * MOST_QUESTIONS as u32).for_each(|address| {
        let to = SocketAddress {
            ip: Ipv4Addr(address.to_be_bytes()),
            port: 1,
        };
        firewall.note_question(1, to, 0);
    });
    let is_bounded = firewall.questions.len() == MOST_QUESTIONS;
    let shown = firewall.describe(PATIENCE);
    let same = Plan::parse(&shown).is_some_and(|plan| plan.rules.len() == firewall.rules.len());
    let tells = shown.contains("allow tcp 80 # 1\n");
    before == Action::Allow
        && decides
        && is_limited
        && (unasked, answered, too_late) == (Action::Deny, Action::Allow, Action::Deny)
        && is_bounded
        && same
        && tells
        && shown
            .contains("# refused tcp 1.1.1.1:40000 to 192.168.0.7:443 on eth0, 1 times, 180 s ago")
}
