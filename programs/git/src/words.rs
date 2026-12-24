//! Reads options as Git does: they can follow the operands, long ones can be shortened, and
//! most can be turned off with `--no-`.

use crate::stop::{Result, Stop};

/// What a command knows.
pub struct Known {
    /// The line after `usage: `.
    pub usage: &'static str,
    /// The options, separated by spaces: `a/all`, `/amend`, or `z`. A value that is needed is
    /// marked with `=`, and one that can be left out with `?`. A long name that starts with `!`
    /// cannot be turned off.
    pub options: &'static str,
    pub style: Style,
}

/// How a command complains about what it does not know.
#[derive(Clone, Copy, PartialEq)]
pub enum Style {
    Usual,
    /// Like `git log`, which reads its options in another way.
    Log,
    Diff,
    /// Like a script that only shows how it is used.
    Script,
}

/// An option as it was given. Its name is the long one, if it has one.
#[derive(Debug, Clone, PartialEq)]
pub struct Given {
    pub name: &'static str,
    pub is_on: bool,
    pub value: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct Words {
    pub options: Vec<Given>,
    pub operands: Vec<String>,
    /// How many operands came before `--`, if there was one.
    pub before_dashes: Option<usize>,
    /// How many options came before each operand.
    pub places: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum Value {
    None,
    Needed,
    Optional,
}

struct Choice {
    letter: Option<char>,
    long: Option<&'static str>,
    name: &'static str,
    value: Value,
    can_be_off: bool,
}

/// Attaches the next word to options that take one if there is any, as `--contains` does.
pub fn join_optional(words: &[String], names: &[&str]) -> Vec<String> {
    let mut joined: Vec<String> = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        joined.push(word.clone());
        if word == "--" {
            break;
        }
        if names.contains(&word.as_str())
            && let Some(value) = words.next()
            && let Some(last) = joined.last_mut()
        {
            *last += &format!("={value}");
        }
    }
    joined.extend(words.cloned());
    joined
}

/// The options about commits that lists of branches and tags have.
pub const ABOUT_COMMITS: [&str; 6] = [
    "--contains",
    "--no-contains",
    "--with",
    "--without",
    "--merged",
    "--no-merged",
];

impl Known {
    fn choices(&self) -> Vec<Choice> {
        let read = |word: &'static str| {
            let (word, value) = match word.as_bytes().last() {
                Some(b'=') => (&word[..word.len() - 1], Value::Needed),
                Some(b'?') => (&word[..word.len() - 1], Value::Optional),
                _ => (word, Value::None),
            };
            let (letter, long) = match word.split_once('/') {
                Some((letter, long)) => (letter.chars().next(), Some(long)),
                None => (word.chars().next(), None),
            };
            let can_be_off = long.is_some_and(|long| !long.starts_with('!'));
            let long = long.map(|long| long.trim_start_matches('!'));
            Choice {
                letter,
                long,
                name: long.unwrap_or(word),
                value,
                can_be_off,
            }
        };
        self.options.split_whitespace().map(read).collect()
    }

    /// Reports wrong usage, which ends with status 129.
    pub fn wrong(&self, message: &str) -> Stop {
        if !message.is_empty() {
            eprintln!("error: {message}");
        }
        eprintln!("usage: {}", self.usage);
        Stop::Status(if self.style == Style::Script { 1 } else { 129 })
    }

    /// The same for what the options do not explain.
    pub fn stopped(&self, message: &str) -> Stop {
        eprintln!("fatal: {message}\n");
        self.wrong("")
    }

    fn unknown(&self, what: &str, word: &str) -> Stop {
        match self.style {
            Style::Usual => self.wrong(&format!("unknown {what}")),
            Style::Diff => self.wrong(&format!("invalid option: {word}")),
            Style::Script => self.wrong(""),
            Style::Log => Stop::Fatal(format!("unrecognized argument: {word}")),
        }
    }

    pub fn read(&self, words: &[String]) -> Result<Words> {
        let choices = self.choices();
        let mut found = Words::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            if word == "--" {
                found.before_dashes = Some(found.operands.len());
                found.operands.extend(words.cloned());
                found
                    .places
                    .resize(found.operands.len(), found.options.len());
                break;
            }
            if let Some(long) = word.strip_prefix("--") {
                found.options.push(self.long(&choices, long, &mut words)?);
            } else if word.len() > 1 && word.starts_with('-') {
                self.letters(&choices, &word[1..], &mut words, &mut found.options)?;
            } else {
                found.operands.push(word.clone());
                found.places.push(found.options.len());
            }
        }
        Ok(found)
    }

    fn long<'a>(
        &self,
        choices: &[Choice],
        word: &str,
        words: &mut impl Iterator<Item = &'a String>,
    ) -> Result<Given> {
        let (name, attached) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (word, None),
        };
        if name == "help" {
            println!("usage: {}", self.usage);
            return Err(Stop::Status(129));
        }
        // Each option has two names; an exact one wins over the start of others.
        let mut matching: Vec<(&Choice, bool)> = Vec::new();
        for choice in choices {
            let Some(long) = choice.long else { continue };
            // `no-edit` is turned off with `edit`.
            let opposite = match long.strip_prefix("no-") {
                Some(rest) => rest.to_owned(),
                None => format!("no-{long}"),
            };
            if name == long {
                matching = vec![(choice, true)];
                break;
            }
            if choice.can_be_off && name == opposite {
                matching = vec![(choice, false)];
                break;
            }
            if long.starts_with(name) {
                matching.push((choice, true));
            } else if choice.can_be_off && name.len() > 3 && opposite.starts_with(name) {
                matching.push((choice, false));
            }
        }
        // The same option can be there for two letters.
        matching.dedup_by(|one, other| one.0.name == other.0.name && one.1 == other.1);
        let (choice, is_on) = match matching[..] {
            [found] => found,
            [] => return Err(self.unknown(&format!("option `{name}'"), &format!("--{word}"))),
            [(first, first_is_on), (second, second_is_on), ..] => {
                let show = |choice: &Choice, is_on: bool| match is_on {
                    true => format!("--{}", choice.name),
                    false => format!("--no-{}", choice.name),
                };
                let message = format!(
                    "ambiguous option: {name} (could be {} or {})",
                    show(first, first_is_on),
                    show(second, second_is_on)
                );
                return Err(self.wrong(&message));
            }
        };
        let value = match (choice.value, attached, is_on) {
            (Value::None, Some(_), _) | (_, Some(_), false) => {
                return Err(Stop::Error(format!("option `{name}' takes no value"), 129));
            }
            (Value::Needed, None, true) => match words.next() {
                Some(value) => Some(value.clone()),
                None if self.style == Style::Log => {
                    return Err(Stop::Fatal(format!("Option '--{name}' requires a value")));
                }
                None => {
                    return Err(Stop::Error(
                        format!("option `{name}' requires a value"),
                        129,
                    ));
                }
            },
            (_, attached, _) => attached,
        };
        Ok(Given {
            name: choice.name,
            is_on,
            value,
        })
    }

    fn letters<'a>(
        &self,
        choices: &[Choice],
        letters: &str,
        words: &mut impl Iterator<Item = &'a String>,
        found: &mut Vec<Given>,
    ) -> Result {
        // `-5` is a number for the commands that know it, which they call `#`.
        if letters.starts_with(|first: char| first.is_ascii_digit())
            && let Some(number) = choices.iter().find(|choice| choice.letter == Some('#'))
        {
            let digits = letters.trim_start_matches(|digit: char| digit.is_ascii_digit());
            let (value, rest) = letters.split_at(letters.len() - digits.len());
            found.push(Given {
                name: number.name,
                is_on: true,
                value: Some(value.to_owned()),
            });
            return match rest {
                "" => Ok(()),
                rest => self.letters(choices, rest, words, found),
            };
        }
        let mut rest = letters.chars();
        while let Some(letter) = rest.next() {
            let choice = choices.iter().find(|choice| choice.letter == Some(letter));
            let Some(choice) = choice else {
                if letter == 'h' {
                    println!("usage: {}", self.usage);
                    return Err(Stop::Status(129));
                }
                let shown = format!("-{letter}{}", rest.as_str());
                return Err(self.unknown(&format!("switch `{letter}'"), &shown));
            };
            let attached = Some(rest.as_str().to_owned()).filter(|rest| !rest.is_empty());
            let value = match choice.value {
                Value::None => None,
                Value::Optional => attached,
                Value::Needed => match attached.or_else(|| words.next().cloned()) {
                    Some(value) => Some(value),
                    None => {
                        return Err(Stop::Error(
                            format!("switch `{letter}' requires a value"),
                            129,
                        ));
                    }
                },
            };
            found.push(Given {
                name: choice.name,
                is_on: true,
                value,
            });
            if choice.value != Value::None {
                break;
            }
        }
        Ok(())
    }
}

impl Words {
    /// Whether an option is on. The last one counts.
    pub fn has(&self, name: &str) -> bool {
        self.state(name).unwrap_or(false)
    }

    /// Whether an option was turned on or off, if it was given at all.
    pub fn state(&self, name: &str) -> Option<bool> {
        let given = self.options.iter().rev().find(|given| given.name == name);
        given.map(|given| given.is_on)
    }

    /// The last value of an option.
    pub fn value(&self, name: &str) -> Option<&str> {
        let given = self.options.iter().rev().find(|given| given.name == name)?;
        given.value.as_deref()
    }

    pub fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        let wanted = self.options.iter().filter(move |given| given.name == name);
        wanted.filter_map(|given| given.value.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: Known = Known {
        usage: "git test",
        options: "a/all m/message= /amend /no-edit S/gpg-sign? n/!max-count= #/!max-count= v",
        style: Style::Usual,
    };

    fn read(line: &str) -> Result<Words> {
        let words: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
        KNOWN.read(&words)
    }

    #[test]
    fn options() {
        let words = read("x -am text --am y --no-all -Skey -5 -- -z").unwrap();
        assert_eq!(words.operands, ["x", "y", "-z"]);
        assert_eq!(words.before_dashes, Some(2));
        assert_eq!(words.value("message"), Some("text"));
        assert_eq!(words.value("gpg-sign"), Some("key"));
        assert_eq!(words.value("max-count"), Some("5"));
        assert!(words.has("amend") && !words.has("all"));
        assert_eq!(words.state("no-edit"), None);
        assert_eq!(read("--edit").unwrap().state("no-edit"), Some(false));
        assert_eq!(read("--no-edit").unwrap().state("no-edit"), Some(true));
        assert_eq!(read("--message=a=b").unwrap().value("message"), Some("a=b"));
        assert!(matches!(read("--nosuch"), Err(Stop::Status(129))));
        assert!(matches!(read("--a"), Err(Stop::Status(129))));
        assert!(matches!(read("-m"), Err(Stop::Error(_, 129))));
        assert!(matches!(read("--no-max-count"), Err(Stop::Status(129))));
    }
}
