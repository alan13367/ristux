//! Tells a system for Linux about the people who use this computer, so that its programs find their
//! names. They have no passwords there.

use std::{collections::HashSet, fs, io, path::Path};

/// The numbers that people have, and not services.
const PEOPLE: std::ops::Range<u32> = 1000..60_000;

/// The files with names, and what the last field of a person is there.
const FILES: [(&str, &str); 2] = [("/etc/passwd", ":/bin/sh"), ("/etc/group", ":")];

/// Whether nothing at this path leads out of the system. Packages can put links there, and what
/// `root` reads or writes for them must not be a file of this system.
pub fn is_inside(root: &Path, file: &str) -> bool {
    let is_link = |place: &Path| fs::symlink_metadata(place).is_ok_and(|data| data.is_symlink());
    let place = root.join(file.trim_start_matches('/'));
    let mut parts = place.ancestors().take_while(|part| *part != root);
    !parts.any(is_link)
}

/// The files that the other system needs instead of its own, with their paths there.
pub fn missing(root: &Path) -> io::Result<Vec<(&'static str, String)>> {
    let mut missing = Vec::new();
    for (file, end) in FILES {
        if !is_inside(root, file) {
            continue;
        }
        let own = fs::read_to_string(file)?;
        let theirs = fs::read_to_string(root.join(&file[1..])).unwrap_or_default();
        missing.extend(merged(&own, &theirs, end).map(|text| (file, text)));
    }
    Ok(missing)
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
    fn links_are_noticed() {
        let root = std::env::temp_dir().join(format!("people-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        let link = |to: &str, from: &str| std::os::unix::fs::symlink(to, root.join(from)).unwrap();
        link("/etc/passwd", "etc/passwd");
        link("/etc", "other");
        assert!(is_inside(&root, "/etc/group"));
        assert!(!is_inside(&root, "/etc/passwd"));
        assert!(!is_inside(&root, "other/group"));
        assert!(
            missing(&root)
                .unwrap()
                .iter()
                .all(|(file, _)| *file != "/etc/passwd")
        );
        fs::remove_dir_all(&root).unwrap();
    }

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
