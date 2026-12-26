//! Which calls, signals, and results the user wants to see, and which calls fail on purpose.

use std::{collections::HashSet, path::PathBuf};

use ristux_programs::{
    regex::{self, Regex, Syntax},
    signals,
};

use crate::{
    calls::{CALLS, GROUPS},
    names,
};

/// Which calls. Those that this program does not know count as others.
#[derive(Clone)]
pub struct Set {
    known: Vec<bool>,
    others: bool,
}

impl Set {
    fn new(has_all: bool) -> Self {
        Self {
            known: vec![has_all; CALLS.len()],
            others: has_all,
        }
    }

    pub fn has(&self, call: Option<usize>) -> bool {
        call.map_or(self.others, |index| self.known[index])
    }

    /// Reads names, groups with `%`, and patterns with `/`, between commas.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (is_inverted, text) = match text.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let mut set = Self::new(false);
        for name in text.split(',') {
            let (may_be_missing, name) = match name.strip_prefix('?') {
                Some(rest) => (true, rest),
                None => (false, name),
            };
            if name == "all" {
                set = Self::new(true);
                continue;
            }
            if name == "none" {
                continue;
            }
            // Before groups had `%`, some had names without it.
            const OLD: [&str; 7] = [
                "file", "desc", "process", "network", "signal", "ipc", "memory",
            ];
            let group = name
                .strip_prefix('%')
                .or(OLD.contains(&name).then_some(name));
            let group = group.map(|name| GROUPS.iter().find(|(known, _)| *known == name));
            let pattern = match name.strip_prefix('/') {
                Some(pattern) => {
                    let options = regex::Options {
                        syntax: Syntax::Extended,
                        ..regex::Options::default()
                    };
                    let regex = Regex::new(pattern.as_bytes(), options);
                    Some(regex.map_err(|err| format!("regcomp: {pattern}: {err}"))?)
                }
                None => None,
            };
            let mut is_found = false;
            for (index, call) in CALLS.iter().enumerate() {
                let is_meant = match (&group, &pattern) {
                    (Some(group), _) => group.is_some_and(|(_, it)| call.groups.contains(*it)),
                    (_, Some(pattern)) => pattern.is_match(call.name.as_bytes()),
                    _ => call.name == name,
                };
                set.known[index] |= is_meant;
                is_found |= is_meant;
            }
            // A group can be empty here.
            is_found |= matches!(group, Some(Some(_)));
            if !is_found && !may_be_missing {
                return Err(format!("invalid system call '{name}'"));
            }
        }
        if is_inverted {
            set.known.iter_mut().for_each(|it| *it = !*it);
            set.others = !set.others;
        }
        Ok(set)
    }
}

/// Lets calls fail, or changes what they give.
pub struct Fault {
    calls: Set,
    pub result: Option<i64>,
    pub signal: Option<i32>,
    /// In microseconds
    pub delay_before: u64,
    pub delay_after: u64,
    first: u64,
    last: u64,
    step: u64,
}

impl Fault {
    /// `SET[:error=ERRNO|:retval=VALUE][:signal=SIG][:delay_enter=TIME][:delay_exit=TIME][:when=WHEN]`
    pub fn parse(text: &str, is_fault: bool) -> Result<Self, String> {
        let wrong = || format!("invalid inject argument '{text}'");
        let mut parts = text.split(':');
        let mut fault = Self {
            calls: Set::parse(parts.next().unwrap_or(""))?,
            result: is_fault.then_some(-38),
            signal: None,
            delay_before: 0,
            delay_after: 0,
            first: 1,
            last: u64::MAX,
            step: 1,
        };
        let mut does_something = is_fault;
        for part in parts {
            let (name, value) = part.split_once('=').ok_or_else(wrong)?;
            does_something |= name != "when";
            match name {
                "error" => {
                    fault.result = Some(-names::error_number(value).ok_or_else(wrong)?);
                }
                "retval" => fault.result = Some(number(value).ok_or_else(wrong)? as i64),
                "signal" => {
                    let number = signals::number(value).filter(|number| *number > 0);
                    fault.signal = Some(number.ok_or_else(wrong)?);
                }
                "delay_enter" => fault.delay_before = delay(value).ok_or_else(wrong)?,
                "delay_exit" => fault.delay_after = delay(value).ok_or_else(wrong)?,
                "when" => fault.set_when(value).ok_or_else(wrong)?,
                _ => return Err(wrong()),
            }
        }
        if does_something {
            Ok(fault)
        } else {
            Err(wrong())
        }
    }

    /// `FIRST[..LAST][+[STEP]]`
    fn set_when(&mut self, text: &str) -> Option<()> {
        let (range, step) = match text.split_once('+') {
            Some((range, "")) => (range, 1),
            Some((range, step)) => (range, step.parse().ok()?),
            // One number alone means only that time.
            None => (text, 0),
        };
        let (first, last) = match range.split_once("..") {
            Some((first, last)) => (first.parse().ok()?, last.parse().ok()?),
            None => (range.parse().ok()?, u64::MAX),
        };
        (self.first, self.last, self.step) = (first, last, step);
        if range.contains("..") && step == 0 {
            self.step = 1;
        }
        (first > 0 && last >= first).then_some(())
    }

    pub fn has(&self, call: Option<usize>) -> bool {
        self.calls.has(call)
    }

    /// Whether this is meant for a call that comes for the `count`th time.
    pub fn is_due(&self, count: u64) -> bool {
        match (count.checked_sub(self.first), self.step) {
            (None, _) => false,
            (Some(0), _) => true,
            (Some(_), 0) => false,
            (Some(after), step) => count <= self.last && after % step == 0,
        }
    }
}

fn number(text: &str) -> Option<u64> {
    match text.strip_prefix("0x") {
        Some(digits) => u64::from_str_radix(digits, 16).ok(),
        None => text.parse().ok(),
    }
}

/// A time in microseconds, or with a unit.
fn delay(text: &str) -> Option<u64> {
    let end = text
        .find(|it: char| !it.is_ascii_digit())
        .unwrap_or(text.len());
    let value: u64 = text[..end].parse().ok()?;
    match &text[end..] {
        "" | "us" => Some(value),
        "ns" => Some(value.div_ceil(1000)),
        "ms" => value.checked_mul(1000),
        "s" => value.checked_mul(1_000_000),
        _ => None,
    }
}

/// Which signals.
pub fn signal_set(text: &str) -> Result<HashSet<i32>, String> {
    let (is_inverted, text) = match text.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let mut set = HashSet::new();
    for name in text.split(',') {
        match name {
            "all" => set.extend(1..=64),
            "none" => {}
            name => {
                let number = signals::number(name).filter(|number| *number > 0);
                set.insert(number.ok_or_else(|| format!("invalid signal '{name}'"))?);
            }
        }
    }
    match is_inverted {
        true => Ok((1..=64).filter(|number| !set.contains(number)).collect()),
        false => Ok(set),
    }
}

/// Files that the calls have to do with, if the user has named some.
#[derive(Default)]
pub struct Paths {
    paths: Vec<Vec<u8>>,
}

impl Paths {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Adds a path, also as what it leads to. Returns that if it is another one.
    pub fn add(&mut self, path: &str) -> Option<PathBuf> {
        self.paths.push(path.into());
        let real = std::fs::canonicalize(path).ok()?;
        if real.as_os_str() == path {
            return None;
        }
        self.paths.push(real.as_os_str().as_encoded_bytes().into());
        Some(real)
    }

    pub fn has(&self, path: &[u8]) -> bool {
        self.paths.iter().any(|known| known == path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<&'static str> {
        let set = Set::parse(text).unwrap();
        let all = CALLS.iter().enumerate();
        let found = all.filter(|(index, _)| set.has(Some(*index)));
        found.map(|(_, call)| call.name).collect()
    }

    #[test]
    fn sets() {
        assert_eq!(names("read,write"), ["read", "write"]);
        assert_eq!(names("none"), [""; 0]);
        assert_eq!(
            names("/^epoll_c"),
            ["epoll_create", "epoll_ctl", "epoll_create1"]
        );
        assert!(names("%file").contains(&"openat") && names("file").contains(&"execve"));
        assert_eq!(names("!all").len(), 0);
        assert_eq!(names("!read").len(), CALLS.len() - 1);
        assert!(Set::parse("foo").is_err() && Set::parse("?foo").is_ok());
        assert!(Set::parse("%foo").is_err());
        assert!(Set::parse("all").unwrap().has(None) && !Set::parse("read").unwrap().has(None));
    }

    #[test]
    fn faults() {
        let due = |text: &str| {
            let fault = Fault::parse(&format!("read:error=EIO:when={text}"), false).unwrap();
            (1..=8)
                .filter(|count| fault.is_due(*count))
                .collect::<Vec<_>>()
        };
        assert_eq!(due("3"), [3]);
        assert_eq!(due("6+"), [6, 7, 8]);
        assert_eq!(due("2+3"), [2, 5, 8]);
        assert_eq!(due("2..4"), [2, 3, 4]);
        assert_eq!(due("1..6+2"), [1, 3, 5]);
        assert!(Fault::parse("read", false).is_err());
        assert_eq!(Fault::parse("read", true).unwrap().result, Some(-38));
        let fault = Fault::parse("read:retval=0x10:signal=TERM:delay_enter=2ms", false).unwrap();
        assert_eq!(
            (fault.result, fault.signal, fault.delay_before),
            (Some(16), Some(15), 2000)
        );
        assert!(Fault::parse("read:error=EWHAT", false).is_err());
    }

    #[test]
    fn signals() {
        assert_eq!(signal_set("none").unwrap().len(), 0);
        assert_eq!(signal_set("!SIGIO,int").unwrap().len(), 62);
        assert!(signal_set("WHAT").is_err());
    }
}
