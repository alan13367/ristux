//! Texts with names in them, such as `#{session_name}` or `#S`.

/// What a name stands for.
pub type Look<'a> = &'a dyn Fn(&str) -> Option<String>;

fn is_true(text: &str) -> bool {
    !text.is_empty() && text != "0"
}

/// Splits at commas that are not inside of braces.
fn split(text: &str) -> Vec<&str> {
    let (mut depth, mut start) = (0, 0);
    let mut parts = Vec::new();
    for (at, byte) in text.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Where the braces end that have just begun.
fn end_of(text: &str) -> Option<usize> {
    let mut depth = 1;
    text.bytes().position(|byte| {
        match byte {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        depth == 0
    })
}

fn inner(text: &str, look: Look) -> String {
    if let Some(rest) = text.strip_prefix('?') {
        let parts = split(rest);
        let condition = parts.first().copied().unwrap_or("");
        let condition = match condition.contains("#{") {
            true => expand(condition, look),
            false => inner(condition, look),
        };
        let index = if is_true(&condition) { 1 } else { 2 };
        return expand(parts.get(index).copied().unwrap_or(""), look);
    }
    if let Some((operation, rest)) = text.split_once(':') {
        let both = || {
            let parts = split(rest);
            let part = |index: usize| expand(parts.get(index).copied().unwrap_or(""), look);
            (part(0), part(1))
        };
        let answer = |is_so: bool| if is_so { "1" } else { "0" }.to_owned();
        match operation {
            "==" => {
                let (one, other) = both();
                return answer(one == other);
            }
            "!=" => {
                let (one, other) = both();
                return answer(one != other);
            }
            "&&" => {
                let (one, other) = both();
                return answer(is_true(&one) && is_true(&other));
            }
            "||" => {
                let (one, other) = both();
                return answer(is_true(&one) || is_true(&other));
            }
            "b" => {
                let path = inner(rest, look);
                return path.rsplit('/').next().unwrap_or_default().to_owned();
            }
            "t" => {
                let time = inner(rest, look).parse().unwrap_or(0);
                let parts = ristux_programs::dates::parts(time, false);
                let text = ristux_programs::dates::format(b"%a %b %e %H:%M:%S %Y", time, &parts);
                return String::from_utf8_lossy(&text).into_owned();
            }
            _ => {}
        }
        if let Some(len) = operation
            .strip_prefix('=')
            .and_then(|len| len.parse::<isize>().ok())
        {
            let value = inner(rest, look);
            let count = value.chars().count();
            let most = len.unsigned_abs();
            let skipped = if len < 0 {
                count.saturating_sub(most)
            } else {
                0
            };
            return value.chars().skip(skipped).take(most).collect();
        }
    }
    look(text).unwrap_or_default()
}

pub fn expand(text: &str, look: Look) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('#') {
        result += &rest[..at];
        rest = &rest[at + 1..];
        let Some(letter) = rest.chars().next() else {
            result.push('#');
            break;
        };
        let name = match letter {
            '{' => {
                let Some(end) = end_of(&rest[1..]) else {
                    // The rest makes no sense.
                    return result;
                };
                result += &inner(&rest[1..=end], look);
                rest = &rest[end + 2..];
                continue;
            }
            '#' => {
                result.push('#');
                rest = &rest[1..];
                continue;
            }
            'S' => "session_name",
            'W' => "window_name",
            'I' => "window_index",
            'F' => "window_flags",
            'P' => "pane_index",
            'D' => "pane_id",
            'T' => "pane_title",
            'H' => "host",
            'h' => "host_short",
            // `#[...]` is for those who draw it.
            _ => {
                result.push('#');
                continue;
            }
        };
        result += &look(name).unwrap_or_default();
        rest = &rest[1..];
    }
    result + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_replaced() {
        let look = |name: &str| match name {
            "session_name" => Some("work".to_owned()),
            "pane_active" => Some("1".to_owned()),
            "pane_dead" => Some("0".to_owned()),
            "path" => Some("/home/x/src".to_owned()),
            _ => None,
        };
        let shown = |text: &str| expand(text, &look);
        assert_eq!(
            shown("[#S] #{session_name}: ##1 #[fg=red]"),
            "[work] work: #1 #[fg=red]"
        );
        assert_eq!(
            shown("a#{?pane_active, (active),}#{?pane_dead,x,#{session_name}}"),
            "a (active)work"
        );
        assert_eq!(shown("#{==:#{session_name},work}#{!=:a,a}"), "10");
        assert_eq!(
            shown("#{b:path} #{=2:session_name} #{=-2:session_name}"),
            "src wo rk"
        );
        assert_eq!(shown("#{unknown}#{open"), "");
        assert_eq!(shown("ends with #"), "ends with #");
    }
}
