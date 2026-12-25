//! Reads the arguments of a program, in the way of `getopt_long`.

use std::{env, os::unix::ffi::OsStringExt};

/// The options of a program. Each has a letter, which long ones that have none make up.
pub struct Known {
    /// The letters, those with a value followed by `:`, or by `::` if it can be left out.
    pub short: &'static str,
    /// Names and letters. Names with a value end with `=`, or with `=?` if it can be left out.
    pub long: &'static [(&'static str, char)],
    /// Whether options end at the first argument that is none.
    pub stops_early: bool,
}

#[derive(Debug, Default)]
pub struct Found {
    pub options: Vec<(char, Option<Vec<u8>>)>,
    pub rest: Vec<Vec<u8>>,
}

impl Found {
    pub fn has(&self, letter: char) -> bool {
        self.options.iter().any(|(other, _)| *other == letter)
    }

    /// The value of the last option with this letter.
    pub fn value(&self, letter: char) -> Option<&[u8]> {
        let mut options = self.options.iter().rev();
        options.find(|(other, _)| *other == letter)?.1.as_deref()
    }
}

/// The arguments of this program, without its name.
pub fn all() -> Vec<Vec<u8>> {
    env::args_os().skip(1).map(OsStringExt::into_vec).collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Value {
    None,
    Needed,
    Possible,
}

impl Known {
    fn value_of(&self, letter: char) -> Option<Value> {
        let at = self.short.find(letter).filter(|_| letter != ':')?;
        let rest = &self.short[at + letter.len_utf8()..];
        Some(match (rest.starts_with("::"), rest.starts_with(':')) {
            (true, _) => Value::Possible,
            (_, true) => Value::Needed,
            _ => Value::None,
        })
    }

    fn find_long(&self, name: &str) -> Result<(char, Value, &'static str), String> {
        let split = |entry: &(&'static str, char)| {
            let (name, value) = match (entry.0.strip_suffix("=?"), entry.0.strip_suffix('=')) {
                (Some(name), _) => (name, Value::Possible),
                (_, Some(name)) => (name, Value::Needed),
                _ => (entry.0, Value::None),
            };
            (entry.1, value, name)
        };
        let all = || self.long.iter().map(split);
        if let Some(found) = all().find(|entry| entry.2 == name) {
            return Ok(found);
        }
        let mut similar = all().filter(|entry| entry.2.starts_with(name));
        let found = similar
            .next()
            .ok_or_else(|| format!("unrecognized option '--{name}'"))?;
        if similar.any(|entry| entry.0 != found.0) {
            return Err(format!("option '--{name}' is ambiguous"));
        }
        Ok(found)
    }

    pub fn parse(&self, args: impl IntoIterator<Item = Vec<u8>>) -> Result<Found, String> {
        self.read(args, false)
    }

    /// The same for programs where it matters which arguments follow an option. All of them are
    /// among the options, with a zero as the letter.
    pub fn parse_in_order(
        &self,
        args: impl IntoIterator<Item = Vec<u8>>,
    ) -> Result<Vec<(char, Option<Vec<u8>>)>, String> {
        let found = self.read(args, true)?;
        let rest = found.rest.into_iter().map(|arg| ('\0', Some(arg)));
        Ok(found.options.into_iter().chain(rest).collect())
    }

    fn read(
        &self,
        args: impl IntoIterator<Item = Vec<u8>>,
        keeps_order: bool,
    ) -> Result<Found, String> {
        let mut found = Found::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == b"--" {
                break;
            }
            if let Some(long) = arg.strip_prefix(b"--") {
                let long = String::from_utf8_lossy(long);
                let given = long.split_once('=').map_or(&*long, |(name, _)| name);
                let (letter, value, name) = self.find_long(given)?;
                let text = arg.get(given.len() + 3..).map(<[u8]>::to_vec);
                let text = match (value, text) {
                    (Value::None, Some(_)) => {
                        return Err(format!("option '--{name}' doesn't allow an argument"));
                    }
                    (Value::Needed, None) => Some(
                        args.next()
                            .ok_or_else(|| format!("option '--{name}' requires an argument"))?,
                    ),
                    (_, text) => text,
                };
                found.options.push((letter, text));
                continue;
            }
            if arg.len() < 2 || arg[0] != b'-' {
                match keeps_order {
                    true => found.options.push(('\0', Some(arg))),
                    false => found.rest.push(arg),
                }
                if self.stops_early {
                    break;
                }
                continue;
            }
            let mut at = 1;
            while let Some(byte) = arg.get(at) {
                let letter = char::from(*byte);
                at += 1;
                let text = match self.value_of(letter) {
                    None => return Err(format!("invalid option -- '{letter}'")),
                    Some(Value::None) => None,
                    Some(_) if at < arg.len() => Some(arg[at..].to_vec()),
                    Some(Value::Possible) => None,
                    Some(Value::Needed) => Some(
                        args.next()
                            .ok_or_else(|| format!("option requires an argument -- '{letter}'"))?,
                    ),
                };
                if text.is_some() {
                    at = arg.len();
                }
                found.options.push((letter, text));
            }
        }
        found.rest.extend(args);
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(stops_early: bool, args: &str) -> String {
        let known = Known {
            short: "ab:c::",
            long: &[
                ("all", 'a'),
                ("before=", 'b'),
                ("color=?", 'c'),
                ("colour=?", 'c'),
            ],
            stops_early,
        };
        let args = args.split(' ').map(|arg| arg.as_bytes().to_vec());
        match known.parse(args) {
            Err(err) => err,
            Ok(found) => {
                let mut text = String::new();
                for (letter, value) in found.options {
                    let value = value.map(|value| String::from_utf8_lossy(&value).into_owned());
                    text += &format!(
                        "{letter}{} ",
                        value.map_or(String::new(), |v| format!("={v}"))
                    );
                }
                let rest: Vec<_> = found
                    .rest
                    .iter()
                    .map(|arg| String::from_utf8_lossy(arg))
                    .collect();
                text + "| " + &rest.join(" ")
            }
        }
    }

    #[test]
    fn options_and_others() {
        for (args, wanted) in [
            ("-ab x y -a", "a b=x a | y"),
            ("-abx - -c -cz", "a b=x c c=z | -"),
            ("--before=x --all --before y", "b=x a b=y | "),
            ("--col --be x -- -a", "c b=x | -a"),
            ("--before", "option '--before' requires an argument"),
            ("--all=x", "option '--all' doesn't allow an argument"),
            ("--none", "unrecognized option '--none'"),
            ("-x", "invalid option -- 'x'"),
            ("-b", "option requires an argument -- 'b'"),
            ("--before=", "b= | "),
        ] {
            assert_eq!(parse(false, args), wanted, "{args}");
        }
        assert_eq!(parse(true, "-a x -a"), "a | x -a");
    }
}
