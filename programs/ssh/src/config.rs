//! The files with settings, for `ssh` and `sshd`. They have the same format.

/// A line: a word in small letters, and what follows.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Line {
    pub number: usize,
    pub keyword: String,
    pub values: Vec<String>,
}

impl Line {
    /// The first value, for settings that have only one.
    pub fn value(&self) -> Result<&str, String> {
        let value = self.values.first().map(String::as_str);
        value.ok_or_else(|| format!("line {}: missing argument.", self.number))
    }

    pub fn is_yes(&self) -> Result<bool, String> {
        match self.value()?.to_lowercase().as_str() {
            "yes" | "true" | "on" => Ok(true),
            "no" | "false" | "off" => Ok(false),
            other => Err(format!(
                "line {}: unsupported option \"{other}\".",
                self.number
            )),
        }
    }

    pub fn number(&self) -> Result<u64, String> {
        let number = self.value()?.parse();
        number.map_err(|_| {
            format!(
                "line {}: invalid number \"{}\".",
                self.number, self.values[0]
            )
        })
    }

    /// Seconds, which can be written like `2m30s`.
    pub fn time(&self) -> Result<u64, String> {
        let wrong = || format!("line {}: invalid time value.", self.number);
        let (mut all, mut number) = (0u64, None);
        for letter in self.value()?.chars() {
            let unit = match letter {
                '0'..='9' => {
                    let digit = u64::from(letter as u32 - '0' as u32);
                    number = Some(
                        number
                            .unwrap_or(0u64)
                            .saturating_mul(10)
                            .saturating_add(digit),
                    );
                    continue;
                }
                's' | 'S' => 1,
                'm' | 'M' => 60,
                'h' | 'H' => 3600,
                'd' | 'D' => 86_400,
                'w' | 'W' => 604_800,
                _ => return Err(wrong()),
            };
            all = all.saturating_add(number.take().ok_or_else(wrong)?.saturating_mul(unit));
        }
        Ok(all.saturating_add(number.unwrap_or(0)))
    }
}

/// Reads one line, or a setting that was given as `-o`.
pub fn parse_line(text: &str, number: usize) -> Result<Option<Line>, String> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('#') {
        return Ok(None);
    }
    let end = text
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(text.len());
    let (keyword, rest) = text.split_at(end);
    let rest = rest.trim_start();
    let mut rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    let keyword = keyword.to_lowercase();
    // These get everything, as they go to a shell.
    if [
        "proxycommand",
        "localcommand",
        "remotecommand",
        "forcecommand",
    ]
    .contains(&&*keyword)
    {
        let values = if rest.is_empty() {
            Vec::new()
        } else {
            vec![rest.to_owned()]
        };
        return Ok(Some(Line {
            number,
            keyword,
            values,
        }));
    }
    let mut values = Vec::new();
    while !rest.is_empty() && !rest.starts_with('#') {
        let (value, after) = if let Some(quoted) = rest.strip_prefix('"') {
            quoted
                .split_once('"')
                .ok_or_else(|| format!("line {number}: no matching \""))?
        } else {
            rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len()))
        };
        values.push(value.to_owned());
        rest = after.trim_start();
    }
    Ok(Some(Line {
        number,
        keyword,
        values,
    }))
}

pub fn parse(text: &str) -> Result<Vec<Line>, String> {
    let lines = text.lines().enumerate();
    lines
        .filter_map(|(at, line)| parse_line(line, at + 1).transpose())
        .collect()
}

/// Whether a text fits a pattern with `*` and `?`.
pub fn fits(pattern: &str, text: &str) -> bool {
    let (pattern, text): (Vec<_>, Vec<_>) = (pattern.chars().collect(), text.chars().collect());
    // Where to go on when something does not fit: the last star takes one more letter.
    let (mut at, mut place, mut star) = (0, 0, None);
    while place < text.len() {
        match pattern.get(at) {
            Some('*') => {
                star = Some((at, place));
                at += 1;
            }
            Some(letter) if *letter == '?' || *letter == text[place] => {
                at += 1;
                place += 1;
            }
            _ => match &mut star {
                Some((from, taken)) => {
                    *taken += 1;
                    (at, place) = (*from + 1, *taken);
                }
                None => return false,
            },
        }
    }
    pattern[at..].iter().all(|letter| *letter == '*')
}

/// Whether one of the patterns fits, and none of those with `!`.
pub fn fits_one<'a>(patterns: impl IntoIterator<Item = &'a str>, text: &str) -> bool {
    let mut found = false;
    for pattern in patterns {
        match pattern.strip_prefix('!') {
            Some(pattern) if fits(pattern, text) => return false,
            Some(_) => {}
            None => found |= fits(pattern, text),
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        let line = |text: &str| parse_line(text, 3).unwrap().unwrap();
        assert_eq!(line(" Port 22 # x").values, ["22"]);
        assert_eq!(line("AcceptEnv LANG  LC_*").values, ["LANG", "LC_*"]);
        assert_eq!(line("IdentityFile=\"a b\"").values, ["a b"]);
        assert_eq!(line("ProxyCommand = nc \"%h\" 22").values, ["nc \"%h\" 22"]);
        assert_eq!(line("LoginGraceTime 2m30").time(), Ok(150));
        assert!(line("LoginGraceTime 2x").time().is_err() && line("Port").value().is_err());
        assert!(parse_line("a \"b", 1).is_err());
        assert_eq!(parse("# x\n\nA yes\n").unwrap()[0].number, 3);
        assert_eq!(line("A yes").is_yes(), Ok(true));
    }

    #[test]
    fn patterns() {
        for (pattern, text, is_right) in [
            ("*", "", true),
            ("*.example.com", "a.example.com", true),
            ("*.example.com", "example.com", false),
            ("192.168.0.?", "192.168.0.7", true),
            ("a*b*c", "aXbXbYc", true),
            ("a*b", "abX", false),
        ] {
            assert_eq!(fits(pattern, text), is_right, "{pattern} {text}");
        }
        assert!(!fits_one(["*", "!bad"], "bad") && fits_one(["*", "!bad"], "good"));
        assert!(!fits_one(["!bad"], "good"));
    }
}
