//! Lines such as `Signed-off-by: ...` at the end of a message.

/// Lines that Git writes itself. With one of them, a paragraph may have other lines as well.
const KNOWN: [&str; 2] = ["Signed-off-by: ", "(cherry picked from commit "];

/// Where the name in a line ends, if it can be a trailer.
fn colon_of(line: &str) -> Option<usize> {
    let mut has_space = false;
    for (at, sign) in line.char_indices() {
        match sign {
            ':' => return (at > 0).then_some(at),
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' if !has_space => {}
            ' ' | '\t' if at > 0 => has_space = true,
            _ => return None,
        }
    }
    None
}

/// The last paragraph of a message, if it consists of such lines.
pub fn block(message: &str) -> Option<&str> {
    let lines: Vec<&str> = message.split_inclusive('\n').collect();
    let is_blank = |line: &&&str| line.trim().is_empty();
    // The title is never one.
    let start = lines.iter().take_while(is_blank).count();
    let title = lines[start..]
        .iter()
        .take_while(|line| !is_blank(line))
        .count();
    let end = lines.len() - lines.iter().rev().take_while(is_blank).count();
    let (mut trailers, mut others, mut rest) = (0, 0, 0);
    let mut is_known = false;
    let mut first = end;
    while first > start + title {
        let line = lines[first - 1];
        if line.trim().is_empty() {
            others += rest;
            let is_block = is_known && trailers * 3 >= others || trailers > 0 && others == 0;
            let from: usize = lines[..first].iter().map(|line| line.len()).sum();
            let to: usize = lines[..end].iter().map(|line| line.len()).sum();
            return is_block.then(|| &message[from..to]);
        }
        first -= 1;
        if KNOWN.iter().any(|known| line.starts_with(known)) {
            is_known = true;
            trailers += 1;
            rest = 0;
        } else if line.starts_with([' ', '\t']) {
            // It may go on from the line before.
            rest += 1;
        } else if colon_of(line).is_some() {
            trailers += 1;
            rest = 0;
        } else {
            others += rest + 1;
            rest = 0;
        }
    }
    None
}

/// A line of the last paragraph with those that belong to it.
pub struct Trailer {
    /// Nothing for other text.
    pub name: Option<String>,
    pub value: String,
}

pub fn read(block: &str) -> Vec<Trailer> {
    let mut found: Vec<Trailer> = Vec::new();
    for line in block.lines() {
        if line.starts_with([' ', '\t'])
            && let Some(last) = found.last_mut()
        {
            last.value.push('\n');
            last.value.push_str(line);
            continue;
        }
        found.push(match colon_of(line) {
            Some(at) => Trailer {
                name: Some(line[..at].trim_end().to_owned()),
                value: line[at + 1..].trim().to_owned(),
            },
            None => Trailer {
                name: None,
                value: line.to_owned(),
            },
        });
    }
    found
}

fn on_one_line(value: &str) -> String {
    let lines: Vec<&str> = value.lines().map(str::trim).collect();
    lines.join(" ")
}

/// What `%(trailers:...)` stands for.
pub fn show(message: &str, options: &str) -> String {
    let Some(block) = block(message) else {
        return String::new();
    };
    let options = options.split_once(':').map_or("", |parts| parts.1);
    let (mut only, mut unfolds, mut only_value, mut only_name) = (None, false, false, false);
    let mut names: Vec<String> = Vec::new();
    let (mut separator, mut middle) = (None, ": ".to_owned());
    let plain = |text: &str| {
        text.replace("%x2C", ",")
            .replace("%x2c", ",")
            .replace("%n", "\n")
    };
    for option in options.split(',').filter(|option| !option.is_empty()) {
        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (option, None),
        };
        let is_on = value.is_none_or(|value| matches!(value, "true" | "yes" | "on" | "1"));
        match name {
            "only" => only = Some(is_on),
            "unfold" => unfolds = is_on,
            "valueonly" => only_value = is_on,
            "keyonly" => only_name = is_on,
            "key" => names.push(value.unwrap_or_default().trim_end_matches(':').to_owned()),
            "separator" => separator = Some(plain(value.unwrap_or_default())),
            "key_value_separator" => middle = plain(value.unwrap_or_default()),
            _ => return format!("%({}:{options})", "trailers"),
        }
    }
    if options.is_empty() {
        return block.to_owned() + if block.ends_with('\n') { "" } else { "\n" };
    }
    let only = only.unwrap_or(!names.is_empty());
    let mut shown = Vec::new();
    for Trailer { name, value } in read(block) {
        let is_wanted = match &name {
            Some(name) => {
                names.is_empty() || names.iter().any(|one| one.eq_ignore_ascii_case(name))
            }
            None => !only,
        };
        if !is_wanted {
            continue;
        }
        let value = if unfolds { on_one_line(&value) } else { value };
        shown.push(match name {
            Some(name) if only_name && !only_value => name,
            Some(name) if !only_value => format!("{name}{middle}{value}"),
            _ => value,
        });
    }
    match separator {
        Some(separator) => shown.join(&separator),
        None => shown.iter().map(|line| format!("{line}\n")).collect(),
    }
}

/// Adds a line such as `Signed-off-by: ...` to the end of a message, unless it is there.
pub fn add(message: &mut String, line: &str) {
    if !message.is_empty() && !message.ends_with('\n') {
        message.push('\n');
    }
    if message.trim_end_matches('\n') == line {
        return;
    }
    match block(message) {
        Some(block) if block.lines().last() == Some(line) => return,
        Some(_) => message.truncate(message.trim_end().len() + 1),
        None if message.is_empty() => message.push_str("\n\n"),
        None if !message.ends_with("\n\n") => message.push('\n'),
        None => {}
    }
    message.push_str(line);
    message.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_are_found() {
        assert_eq!(
            block("Title\n\nBody\n\nA: b\nC-d: e\n f\n"),
            Some("A: b\nC-d: e\n f\n")
        );
        assert_eq!(block("A: title\n"), None);
        assert_eq!(block("Title\n\nA: b\nother text\n"), None);
        assert_eq!(
            block("Title\n\nother text\nSigned-off-by: A\n\n"),
            Some("other text\nSigned-off-by: A\n")
        );
    }

    #[test]
    fn trailers_are_added() {
        let mut message = String::from("Title\n");
        add(&mut message, "Signed-off-by: A <a@b>");
        assert_eq!(message, "Title\n\nSigned-off-by: A <a@b>\n");
        add(&mut message, "Signed-off-by: A <a@b>");
        add(&mut message, "Acked-by: B <b@b>");
        assert_eq!(
            message,
            "Title\n\nSigned-off-by: A <a@b>\nAcked-by: B <b@b>\n"
        );
    }

    #[test]
    fn options_choose_what_is_shown() {
        let text = "T\n\nA: b\nC: d\n e\nA: f\n";
        assert_eq!(show(text, "trailers"), "A: b\nC: d\n e\nA: f\n");
        assert_eq!(show(text, "trailers:key=a,valueonly,separator=%x2C"), "b,f");
        assert_eq!(show(text, "trailers:key=C,unfold"), "C: d e\n");
        assert_eq!(show(text, "trailers:keyonly"), "A\nC\nA\n");
    }
}
