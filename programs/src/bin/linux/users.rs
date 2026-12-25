//! Tells another system about the people who use this computer, so that its programs find
//! their names. They have no passwords there.

use std::{collections::HashSet, fs, path::Path};

use super::{Result, failed};

/// The numbers that people have, and not services.
const PEOPLE: std::ops::Range<u32> = 1000..60_000;

pub fn add_all(root: &Path) -> Result<()> {
    for (file, end) in [("etc/passwd", ":/bin/sh"), ("etc/group", ":")] {
        let own = Path::new("/").join(file);
        let place = root.join(file);
        let own = fs::read_to_string(&own).map_err(failed(&own))?;
        let theirs = fs::read_to_string(&place).unwrap_or_default();
        if let Some(text) = merged(&own, &theirs, end) {
            fs::write(&place, text).map_err(failed(&place))?;
        }
    }
    Ok(())
}

/// The accounts or groups of another system with those of ours that it does not have, if there
/// are any. `end` is what the last field becomes, which is a shell or the members.
fn merged(own: &str, theirs: &str, end: &str) -> Option<String> {
    let names: HashSet<_> = theirs
        .lines()
        .filter_map(|line| line.split(':').next())
        .collect();
    let numbers: HashSet<_> = theirs.lines().filter_map(number).collect();
    let is_new = |line: &&str| {
        let is_person = number(line)
            .is_some_and(|number| PEOPLE.contains(&number) && !numbers.contains(&number));
        is_person
            && line
                .split(':')
                .next()
                .is_some_and(|name| !names.contains(name))
    };
    let new: Vec<_> = own.lines().filter(is_new).collect();
    if new.is_empty() {
        return None;
    }
    let mut text = theirs.trim_end().to_owned();
    for line in new {
        if !text.is_empty() {
            text.push('\n');
        }
        let kept = line.rsplit_once(':').map_or(line, |(kept, _)| kept);
        text.push_str(kept);
        text.push_str(end);
    }
    text.push('\n');
    Some(text)
}

fn number(line: &str) -> Option<u32> {
    line.split(':').nth(2)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_are_added_once() {
        let own = "root:x:0:0:root:/root:/bin/bash\nann:x:1000:1000:Ann:/home/ann:/bin/bash\n\
                   sshd:x:22:22::/:/bin/false\nnobody:x:65534:65534::/:/bin/false\n";
        let theirs = "root:x:0:0:root:/root:/bin/ash\n";
        let text = merged(own, theirs, ":/bin/sh").unwrap();
        assert_eq!(
            text,
            format!("{theirs}ann:x:1000:1000:Ann:/home/ann:/bin/sh\n")
        );
        assert_eq!(merged(own, &text, ":/bin/sh"), None);
        // Somebody else has the number or the name.
        assert_eq!(
            merged(own, "bob:x:1000:1000::/:/bin/sh\n", ":/bin/sh"),
            None
        );
        assert_eq!(
            merged(own, "ann:x:1007:1000::/:/bin/sh\n", ":/bin/sh"),
            None
        );
        let group = merged("ann:x:1000:ann,bob\n", "", ":").unwrap();
        assert_eq!(group, "ann:x:1000:\n");
    }
}
