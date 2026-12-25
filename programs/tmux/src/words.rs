//! Commands as text, as in a configuration or behind a key.

/// Splits a text into commands with their words. They end with a line or with `;`.
pub fn parse(text: &str) -> Result<Vec<Vec<String>>, String> {
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut letters = text.chars().peekable();
    while let Some(letter) = letters.next() {
        match letter {
            '\'' => {
                let word = word.get_or_insert_default();
                loop {
                    match letters.next().ok_or("a quote has no end")? {
                        '\'' => break,
                        letter => word.push(letter),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match letters.next().ok_or("a quote has no end")? {
                        '"' => break,
                        '\\' => match letters.next().ok_or("a quote has no end")? {
                            'n' => word.push('\n'),
                            't' => word.push('\t'),
                            'e' => word.push('\x1b'),
                            '\n' => {}
                            letter => word.push(letter),
                        },
                        letter => word.push(letter),
                    }
                }
            }
            '\\' => match letters.next() {
                Some('\n') | None => {}
                // As an argument, it separates the commands that a key runs.
                Some(letter) => word.get_or_insert_default().push(letter),
            },
            '#' if word.is_none() => {
                // In `#{...}` and `#S`, it is no comment.
                match letters.peek() {
                    Some('{' | '[' | 'A'..='Z') => word = Some("#".to_owned()),
                    _ => while letters.next_if(|letter| *letter != '\n').is_some() {},
                }
            }
            ' ' | '\t' | '\r' => words.extend(word.take()),
            '\n' | ';' => {
                words.extend(word.take());
                if !words.is_empty() {
                    commands.push(std::mem::take(&mut words));
                }
            }
            letter => word.get_or_insert_default().push(letter),
        }
    }
    words.extend(word);
    if !words.is_empty() {
        commands.push(words);
    }
    Ok(commands)
}

/// Splits arguments at each `;`, which can also be the last letter of one.
pub fn split(arguments: &[String]) -> Vec<Vec<String>> {
    let mut commands = vec![Vec::new()];
    for argument in arguments {
        let (word, is_end) = match argument.strip_suffix(';') {
            Some(word) => match word.strip_suffix('\\') {
                Some(word) => (format!("{word};"), false),
                None => (word.to_owned(), true),
            },
            None => (argument.clone(), false),
        };
        if let Some(command) = commands.last_mut()
            && !(is_end && word.is_empty())
        {
            command.push(word);
        }
        if is_end {
            commands.push(Vec::new());
        }
    }
    commands.retain(|command| !command.is_empty());
    commands
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configurations() {
        let text = "# comment\nset -g prefix C-a # more\nbind '\"' split-window; bind x \\\n kill-pane\n\
            set -g status-left \"#S\\t\"\nbind r source-file a \\; display 'it is' #{x}";
        let expected: [&[&str]; 5] = [
            &["set", "-g", "prefix", "C-a"],
            &["bind", "\"", "split-window"],
            &["bind", "x", "kill-pane"],
            &["set", "-g", "status-left", "#S\t"],
            &[
                "bind",
                "r",
                "source-file",
                "a",
                ";",
                "display",
                "it is",
                "#{x}",
            ],
        ];
        assert_eq!(parse(text).unwrap(), expected);
        assert!(parse("a 'b").is_err());
        assert_eq!(parse(" ;\n ").unwrap(), Vec::<Vec<String>>::new());
    }

    #[test]
    fn arguments() {
        let words = |list: &[&str]| {
            list.iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>()
        };
        let expected = [
            words(&["new", "-d"]),
            words(&["send", "ls;"]),
            words(&["ls"]),
        ];
        assert_eq!(
            split(&words(&["new", "-d", ";", "send", "ls\\;", ";", "ls"])),
            expected
        );
        assert_eq!(split(&words(&["new;", "ls"])).len(), 2);
    }
}
