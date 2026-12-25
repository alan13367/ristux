//! `findmnt`, like that of util-linux: what is mounted, as a tree, a list, or JSON.

use std::fs;

use ristux_programs::{
    args::{Found, Known},
    format::width_of,
};
use serde_json::{Map, Value, json};

use crate::{
    Outcome,
    disks::{human, space},
    options, shown,
};

const HELP: &str = "\
Usage:
 findmnt [options]
 findmnt [options] <device> | <mountpoint>
 findmnt [options] [--source <device>] [--target <path> | --mountpoint <directory>]

Show the mounted file systems.

 -b, --bytes            print sizes in bytes
 -D, --df               about the space, like df
 -J, --json             as JSON
 -l, --list             as a list
 -M, --mountpoint DIR   the one at this directory
 -n, --noheadings       without the names of the columns
 -o, --output LIST      these columns: TARGET, SOURCE, FSTYPE, OPTIONS, SIZE, USED, AVAIL, USE%
 -P, --pairs            as NAME=\"value\"
 -r, --raw              as words with one space between them
 -S, --source DEVICE    those from this device
 -T, --target PATH      the one that a file is on
 -t, --types LIST       only these types
 -f, --first-only       only the first one
     --help             display this help and exit
     --version          output version information and exit
";

const KNOWN: Known = Known {
    short: "bDJlM:no:PrS:T:t:fk\u{1}\u{2}",
    long: &[
        ("bytes", 'b'),
        ("df", 'D'),
        ("json", 'J'),
        ("list", 'l'),
        ("mountpoint=", 'M'),
        ("noheadings", 'n'),
        ("output=", 'o'),
        ("pairs", 'P'),
        ("raw", 'r'),
        ("source=", 'S'),
        ("target=", 'T'),
        ("types=", 't'),
        ("first-only", 'f'),
        ("kernel", 'k'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const COLUMNS: [&str; 8] = [
    "TARGET", "SOURCE", "FSTYPE", "OPTIONS", "SIZE", "USED", "AVAIL", "USE%",
];

struct Mount {
    source: String,
    target: String,
    kind: String,
    options: String,
}

/// Names in `/proc/mounts` have some letters as octal numbers.
fn unescape(text: &str) -> String {
    let codes = [
        ("\\040", " "),
        ("\\011", "\t"),
        ("\\012", "\n"),
        ("\\134", "\\"),
    ];
    codes.iter().fold(text.to_owned(), |text, (code, letter)| {
        text.replace(code, letter)
    })
}

fn parse(text: &str) -> Vec<Mount> {
    let mounts = text.lines().filter_map(|line| {
        let mut fields = line.split(' ').map(unescape);
        Some(Mount {
            source: fields.next()?,
            target: fields.next()?,
            kind: fields.next()?,
            options: fields.next()?,
        })
    });
    mounts.collect()
}

/// Whether a path is a directory or something in it.
fn is_below(path: &str, directory: &str) -> bool {
    let rest = path.strip_prefix(directory.trim_end_matches('/'));
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The one that a file is on: the last of those with the longest path.
fn place_of(mounts: &[Mount], path: &str) -> Option<usize> {
    let fitting = mounts
        .iter()
        .enumerate()
        .filter(|(_, mount)| is_below(path, &mount.target));
    let best = fitting.max_by_key(|(index, mount)| (mount.target.len(), *index));
    best.map(|(index, _)| index)
}

/// For each one, that which it is mounted on.
fn parents(mounts: &[Mount]) -> Vec<Option<usize>> {
    let parent = |(index, mount): (usize, &Mount)| {
        let up = mount
            .target
            .rsplit_once('/')
            .map(|(up, _)| if up.is_empty() { "/" } else { up })?;
        // Something else can be mounted at the same place before.
        place_of(
            &mounts[..index],
            if mount.target == "/" { return None } else { up },
        )
    };
    mounts.iter().enumerate().map(parent).collect()
}

impl Mount {
    fn value(&self, column: &str, in_bytes: bool) -> String {
        let space = || space(&self.target).filter(|space| space[0] != 0);
        let size = |index: usize| match (space(), in_bytes) {
            (None, _) => "0".to_owned(),
            (Some(space), true) => space[index].to_string(),
            (Some(space), false) => human(space[index]),
        };
        match column {
            "TARGET" => self.target.clone(),
            "SOURCE" => self.source.clone(),
            "FSTYPE" => self.kind.clone(),
            "OPTIONS" => self.options.clone(),
            "SIZE" => size(0),
            "USED" => size(1),
            "AVAIL" => size(2),
            _ => space().map_or_else(
                || "-".into(),
                |space| format!("{:.0}%", space[1] as f64 * 100.0 / space[0] as f64),
            ),
        }
    }

    fn to_json(&self, columns: &[&str], in_bytes: bool) -> Map<String, Value> {
        let field = |column: &&str| {
            let text = self.value(column, in_bytes);
            let is_number = in_bytes && ["SIZE", "USED", "AVAIL"].contains(column);
            let value = match text.parse::<u64>() {
                Ok(number) if is_number => json!(number),
                _ => json!(text),
            };
            (column.to_lowercase(), value)
        };
        columns.iter().map(field).collect()
    }
}

/// Those on one mount, or those at the top, with everything on them.
fn tree(
    mounts: &[Mount],
    parents: &[Option<usize>],
    on: Option<usize>,
    columns: &[&str],
    in_bytes: bool,
) -> Vec<Value> {
    let here = (0..mounts.len()).filter(|index| parents[*index] == on);
    here.map(|index| {
        let mut object = mounts[index].to_json(columns, in_bytes);
        let children = tree(mounts, parents, Some(index), columns, in_bytes);
        if !children.is_empty() {
            object.insert("children".into(), children.into());
        }
        Value::Object(object)
    })
    .collect()
}

/// The order of a tree, with the lines in front of each name.
fn branches(
    parents: &[Option<usize>],
    on: Option<usize>,
    lines: &str,
    result: &mut Vec<(usize, String)>,
) {
    let here: Vec<_> = (0..parents.len())
        .filter(|index| parents[*index] == on)
        .collect();
    for (at, index) in here.iter().enumerate() {
        let is_last = at + 1 == here.len();
        let (own, below) = match (on, is_last) {
            (None, _) => ("", ""),
            (_, true) => ("└─", "  "),
            (_, false) => ("├─", "│ "),
        };
        result.push((*index, format!("{lines}{own}")));
        branches(parents, Some(*index), &format!("{lines}{below}"), result);
    }
}

pub fn findmnt() -> Outcome {
    let Some(Found { options, rest }) = options(&KNOWN, "findmnt", HELP)? else {
        return Ok(0);
    };
    let mut chosen = "TARGET,SOURCE,FSTYPE,OPTIONS".to_owned();
    let mut form = 'T';
    let (mut in_bytes, mut has_titles, mut is_first_only) = (false, true, false);
    let (mut types, mut source, mut file, mut place) = (None, None, None, None);
    for (letter, value) in options {
        let value = shown(&value.unwrap_or_default());
        match letter {
            'b' => in_bytes = true,
            'D' => {
                chosen = "SOURCE,FSTYPE,SIZE,USED,AVAIL,USE%,TARGET".to_owned();
                if form == 'T' {
                    form = 'l';
                }
            }
            'J' | 'l' | 'P' | 'r' => form = letter,
            'n' => has_titles = false,
            'o' => match value.strip_prefix('+') {
                Some(more) => chosen = format!("{chosen},{more}"),
                None => chosen = value,
            },
            'f' => is_first_only = true,
            't' => types = Some(value),
            'S' => source = Some(value),
            'T' => file = Some(value),
            'M' => place = Some(value),
            _ => {}
        }
    }
    let mut columns = Vec::new();
    for name in chosen.split(',') {
        let known = COLUMNS
            .iter()
            .find(|known| known.eq_ignore_ascii_case(name));
        columns.push(*known.ok_or_else(|| (1, format!("unknown column: {name}")))?);
    }
    let text = fs::read_to_string("/proc/mounts").map_err(|err| (1, err.to_string()))?;
    let mut mounts = parse(&text);
    let real = |path: &str| match fs::canonicalize(path) {
        Ok(real) => real.to_string_lossy().into_owned(),
        Err(_) => path.to_owned(),
    };
    let is_choice = !rest.is_empty()
        || types.is_some()
        || source.is_some()
        || file.is_some()
        || place.is_some();
    if let Some(file) = &file {
        if fs::symlink_metadata(file).is_err() {
            return Ok(1);
        }
        let index = place_of(&mounts, &real(file));
        mounts = index
            .map(|index| mounts.swap_remove(index))
            .into_iter()
            .collect();
    }
    if let Some(types) = &types {
        let (types, is_wanted) = match types.strip_prefix("no") {
            Some(types)
                if types.contains(',')
                    || !mounts.iter().any(|it| it.kind == format!("no{types}")) =>
            {
                (types, false)
            }
            _ => (&**types, true),
        };
        mounts.retain(|mount| types.split(',').any(|kind| kind == mount.kind) == is_wanted);
    }
    if let Some(source) = &source {
        mounts.retain(|mount| mount.source == real(source) || mount.source == *source);
    }
    if let Some(place) = &place {
        mounts.retain(|mount| mount.target == real(place));
    }
    for word in &rest {
        let word = shown(word);
        let real = real(&word);
        mounts.retain(|mount| {
            [&mount.source, &mount.target]
                .iter()
                .any(|it| **it == real || **it == word)
        });
    }
    if is_first_only {
        mounts.truncate(1);
    }
    if mounts.is_empty() {
        return Ok(1);
    }
    // A choice has gaps, so there is no tree.
    let parents = match form {
        'T' | 'J' if !is_choice => parents(&mounts),
        _ => vec![None; mounts.len()],
    };
    match form {
        'J' => {
            let list = tree(&mounts, &parents, None, &columns, in_bytes);
            let text = serde_json::to_string_pretty(&json!({"filesystems": list}));
            println!("{}", text.unwrap_or_default());
        }
        'P' => {
            for mount in &mounts {
                let pairs = columns.iter().map(|column| {
                    let value = mount.value(column, in_bytes).replace('"', "\\x22");
                    format!("{column}=\"{value}\"")
                });
                println!("{}", pairs.collect::<Vec<_>>().join(" "));
            }
        }
        _ => {
            let mut order = Vec::new();
            branches(&parents, None, "", &mut order);
            let mut lines: Vec<Vec<String>> = Vec::new();
            if has_titles {
                lines.push(columns.iter().map(|column| (*column).to_owned()).collect());
            }
            for (index, start) in order {
                let cells = columns.iter().map(|column| {
                    let value = mounts[index].value(column, in_bytes);
                    match *column {
                        "TARGET" => format!("{start}{value}"),
                        _ => value,
                    }
                });
                lines.push(cells.collect());
            }
            print(&lines, &columns, form == 'r');
        }
    }
    Ok(0)
}

fn print(lines: &[Vec<String>], columns: &[&str], is_raw: bool) {
    for line in lines {
        if is_raw {
            println!("{}", line.join(" "));
            continue;
        }
        let mut text = String::new();
        for (at, cell) in line.iter().enumerate() {
            let width = lines
                .iter()
                .map(|line| width_of(&line[at]))
                .max()
                .unwrap_or(0);
            let room = " ".repeat(width - width_of(cell));
            let is_number = ["SIZE", "USED", "AVAIL", "USE%"].contains(&columns[at]);
            text += &if is_number {
                room + cell
            } else {
                format!("{cell}{room}")
            };
            text.push(' ');
        }
        println!("{}", text.trim_end());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTS: &str = "/dev/sda2 / ext2 rw 0 0\nproc /proc proc rw 0 0\ntmpfs /run tmpfs rw 0 0\n\
        /dev/sdb1 /mnt/my\\040disk ext2 rw 0 0\ntmpfs /run/user/1 tmpfs rw 0 0\n";

    #[test]
    fn mounts_make_a_tree() {
        let mounts = parse(MOUNTS);
        assert_eq!(mounts[3].target, "/mnt/my disk");
        let parents = parents(&mounts);
        assert_eq!(parents, [None, Some(0), Some(0), Some(0), Some(2)]);
        let mut order = Vec::new();
        branches(&parents, None, "", &mut order);
        let starts: Vec<_> = order
            .iter()
            .map(|(index, start)| (*index, &**start))
            .collect();
        assert_eq!(
            starts,
            [(0, ""), (1, "├─"), (2, "├─"), (4, "│ └─"), (3, "└─")]
        );
        let list = tree(&mounts, &parents, None, &["TARGET"], false);
        assert_eq!(
            list[0]["children"][1]["children"][0]["target"],
            "/run/user/1"
        );
    }

    #[test]
    fn files_are_on_the_nearest() {
        let mounts = parse(MOUNTS);
        let on = |path: &str| place_of(&mounts, path).map(|index| &*mounts[index].target);
        assert_eq!(on("/run/user/1/x"), Some("/run/user/1"));
        assert_eq!(on("/running"), Some("/"));
        assert_eq!(on("/run"), Some("/run"));
    }
}
