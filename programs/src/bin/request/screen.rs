//! What the person sees, so that nothing in a request can hide or look like something else.

use ristux_programs::format::width_of;

/// A request in the words of the person who has to decide.
pub struct Question<'a> {
    pub who: String,
    pub reason: &'a str,
    pub directory: &'a str,
    pub command: &'a [String],
    pub input: Option<&'a [u8]>,
    /// Files that others than root can change, with what is in them.
    pub files: Vec<(String, Option<Vec<u8>>)>,
    /// If it undoes another one: what happens to each file, and the text that it gets back.
    pub undone: Option<Vec<(String, Option<Vec<u8>>)>>,
}

/// Whether a character shows as what it is.
fn is_plain(letter: char) -> bool {
    letter == ' ' || letter.is_ascii_graphic() || !letter.is_ascii() && letter.is_alphanumeric()
}

fn escaped(text: &str) -> String {
    let mut result = String::new();
    for letter in text.chars() {
        match letter {
            letter if is_plain(letter) => result.push(letter),
            '\n' => result += "\\n",
            '\t' => result += "\\t",
            letter => result += &format!("\\u{{{:x}}}", u32::from(letter)),
        }
    }
    result
}

/// A word of a command as one would type it, with everything that a shell would treat specially
/// in quotes.
fn quoted(word: &str) -> String {
    let is_simple = |byte: u8| byte.is_ascii_alphanumeric() || b"%+,-./:=@_".contains(&byte);
    if !word.is_empty() && word.bytes().all(is_simple) {
        return word.to_owned();
    }
    if word.chars().all(is_plain) && !word.contains('\'') {
        return format!("'{word}'");
    }
    let word = word.replace('\\', "\\\\").replace('\'', "\\'");
    // The backslashes of `escaped` come after those of the word.
    let word: String = word.split('\\').map(escaped).collect::<Vec<_>>().join("\\");
    format!("$'{word}'")
}

pub fn command_line(command: &[String]) -> String {
    let words: Vec<_> = command.iter().map(|word| quoted(word)).collect();
    words.join(" ")
}

/// Cuts a line where the screen ends. The next ones start further right.
fn wrap(first: &str, rest: &str, text: &str, width: usize, lines: &mut Vec<String>) {
    let mut line = first.to_owned();
    let mut used = width_of(first);
    let mut is_empty = true;
    for letter in text.chars() {
        let size = width_of(letter.encode_utf8(&mut [0; 4]));
        if used + size > width && !is_empty {
            lines.push(std::mem::replace(&mut line, rest.to_owned()));
            used = width_of(rest);
        }
        line.push(letter);
        used += size;
        is_empty = false;
    }
    lines.push(line);
}

/// The text of a file or an input. Nothing in it can look like it was outside.
fn add_text(text: &[u8], width: usize, lines: &mut Vec<String>) {
    match std::str::from_utf8(text) {
        Ok(text) => {
            for line in text.lines() {
                let line = line.replace('\t', "    ");
                wrap("  | ", "  : ", &escaped(&line), width, lines);
            }
            if !text.is_empty() && !text.ends_with('\n') {
                lines.push("  (without an end of the last line)".into());
            }
        }
        Err(_) => lines.push(format!("  ({} bytes that are not text)", text.len())),
    }
}

impl Question<'_> {
    /// All lines, for a screen of this width.
    pub fn lines(&self, width: usize) -> Vec<String> {
        const INDENT: &str = "            ";
        let mut lines = Vec::new();
        let mut field = |name: &str, text: &str| {
            wrap(
                &format!(" {name:<11}"),
                INDENT,
                &escaped(text),
                width,
                &mut lines,
            );
        };
        field("Who", &self.who);
        if !self.reason.is_empty() {
            field("Why", &format!("\"{}\"", self.reason));
        }
        field("Where", self.directory);
        lines.push(String::new());
        lines.push(" This would run as root:".into());
        lines.push(String::new());
        let command = command_line(self.command);
        wrap("  # ", "    ", &command, width, &mut lines);
        lines.push(String::new());
        let strange: Vec<_> = {
            let letters = self.command.iter().flat_map(|word| word.chars());
            let mut strange: Vec<_> = letters.filter(|letter| !letter.is_ascii()).collect();
            strange.sort_unstable();
            strange.dedup();
            strange
        };
        if !strange.is_empty() {
            let codes: Vec<_> = strange
                .iter()
                .take(8)
                .map(|it| format!("U+{:04X}", u32::from(*it)))
                .collect();
            let text = format!(
                "It has letters that can look like others: {}",
                codes.join(" ")
            );
            wrap(" ! ", "   ", &text, width, &mut lines);
            lines.push(String::new());
        }
        if let Some(input) = self.input {
            lines.push(" Its input:".into());
            add_text(input, width, &mut lines);
            lines.push(String::new());
        }
        for (what, text) in self.undone.iter().flatten() {
            wrap(" - ", "   ", &escaped(what), width, &mut lines);
            if let Some(text) = text {
                add_text(text, width, &mut lines);
            }
            lines.push(String::new());
        }
        for (name, text) in &self.files {
            let name = escaped(name);
            wrap(
                " ! ",
                "   ",
                &format!("Not only root can change {name}. Now it has:"),
                width,
                &mut lines,
            );
            match text {
                Some(text) => add_text(text, width, &mut lines),
                None => lines.push("  (too much to show)".into()),
            }
            lines.push(String::new());
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn commands_are_shown_as_they_are() {
        let shown = |command: &[&str]| command_line(&words(command));
        assert_eq!(shown(&["ip", "a", "1.2.3.4/8"]), "ip a 1.2.3.4/8");
        assert_eq!(shown(&["sh", "-c", "a; b", ""]), "sh -c 'a; b' ''");
        assert_eq!(shown(&["it's"]), "$'it\\'s'");
        assert_eq!(shown(&["a\nb\\"]), "$'a\\nb\\\\'");
        assert_eq!(shown(&["\u{1b}[2J"]), "$'\\u{1b}[2J'");
        assert_eq!(shown(&["a\u{202e}b\u{200b}"]), "$'a\\u{202e}b\\u{200b}'");
        assert_eq!(shown(&["año"]), "'año'");
    }

    #[test]
    fn nothing_hides() {
        let command = words(&["rm", &"x".repeat(100), "/еtc"]);
        let question = Question {
            who: "alice".into(),
            reason: "ok\n # ls",
            directory: "/",
            command: &command,
            input: Some(b"one\n\x1b[8mtwo\n # ls"),
            files: vec![("/tmp/a.sh".into(), Some(vec![0xff; 3]))],
            undone: Some(vec![("/etc/\u{1b}a has this again:".into(), Some(b"old".to_vec()))]),
        };
        let lines = question.lines(40);
        assert!(lines.iter().all(|line| width_of(line) <= 40), "{lines:#?}");
        let text = lines.join("\n");
        assert!(!text.contains('\u{1b}'));
        assert!(text.contains(" Why        \"ok\\n # ls\""));
        assert!(text.contains("U+0435"));
        assert!(text.contains("  | \\u{1b}[8mtwo\n  |  # ls\n  (without an end"));
        assert!(text.contains("(3 bytes that are not text)"));
        assert!(text.contains(" - /etc/\\u{1b}a has this again:\n  | old"));
        let shown = text.matches('x').count();
        assert!(shown >= 100);
    }
}
