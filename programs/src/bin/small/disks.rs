//! What is known about disks: `lsblk` and `blkid`.

use std::{
    ffi::CString,
    fs::{self, File},
    mem,
    os::unix::fs::{FileTypeExt, MetadataExt},
};

use ristux_programs::{
    args::Known,
    disks::{self, Content, Device, Entry, Table},
};

use crate::{Outcome, options, shown};

const LSBLK_HELP: &str = "\
Usage: lsblk [OPTION]... [DEVICE]...
List disks and their partitions.

  -a, --all            also disks in memory
  -b, --bytes          print sizes in bytes
  -d, --nodeps         without partitions
  -e, --exclude=LIST   without the devices with these major numbers (1)
  -f, --fs             about file systems
  -I, --include=LIST   only the devices with these major numbers
  -i, --ascii          draw the tree with ASCII characters
  -J, --json           as JSON
  -l, --list           as a list
  -m, --perms          about permissions
  -n, --noheadings     without the names of the columns
  -O, --output-all     all columns
  -o, --output=LIST    these columns, or with a + in front, these as well
  -P, --pairs          as NAME=\"value\"
  -p, --paths          print whole paths
  -r, --raw            as words with one space between them
  -x, --sort=COLUMN    sort by a column
      --help     display this help and exit
      --version  output version information and exit
";

const LSBLK: Known = Known {
    short: "abde:fI:iJlmnOo:PprT::x:\u{1}\u{2}hV",
    long: &[
        ("all", 'a'),
        ("bytes", 'b'),
        ("nodeps", 'd'),
        ("exclude=", 'e'),
        ("fs", 'f'),
        ("include=", 'I'),
        ("ascii", 'i'),
        ("json", 'J'),
        ("list", 'l'),
        ("perms", 'm'),
        ("noheadings", 'n'),
        ("output-all", 'O'),
        ("output=", 'o'),
        ("pairs", 'P'),
        ("paths", 'p'),
        ("raw", 'r'),
        ("tree=?", 'T'),
        ("sort=", 'x'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Text,
    /// Aligned to the right.
    Number,
    /// A number only with `--bytes`.
    Size,
    Flag,
    List,
}

const COLUMNS: &[(&str, Kind)] = &[
    ("NAME", Kind::Text),
    ("KNAME", Kind::Text),
    ("PATH", Kind::Text),
    ("PKNAME", Kind::Text),
    ("MAJ:MIN", Kind::Text),
    ("FSAVAIL", Kind::Size),
    ("FSSIZE", Kind::Size),
    ("FSTYPE", Kind::Text),
    ("FSUSED", Kind::Size),
    ("FSUSE%", Kind::Size),
    ("FSVER", Kind::Text),
    ("MOUNTPOINT", Kind::Text),
    ("MOUNTPOINTS", Kind::List),
    ("LABEL", Kind::Text),
    ("UUID", Kind::Text),
    ("PTUUID", Kind::Text),
    ("PTTYPE", Kind::Text),
    ("PARTTYPE", Kind::Text),
    ("PARTTYPENAME", Kind::Text),
    ("PARTLABEL", Kind::Text),
    ("PARTUUID", Kind::Text),
    ("PARTN", Kind::Number),
    ("START", Kind::Number),
    ("RO", Kind::Flag),
    ("RM", Kind::Flag),
    ("HOTPLUG", Kind::Flag),
    ("MODEL", Kind::Text),
    ("SIZE", Kind::Size),
    ("OWNER", Kind::Text),
    ("GROUP", Kind::Text),
    ("MODE", Kind::Text),
    ("LOG-SEC", Kind::Number),
    ("PHY-SEC", Kind::Number),
    ("TYPE", Kind::Text),
    ("TRAN", Kind::Text),
];

/// A size with one letter, and one decimal if it is not a whole number.
pub fn human(bytes: u64) -> String {
    let power = (0..6)
        .rev()
        .find(|power| bytes >> (10 * power) != 0)
        .unwrap_or(0);
    let mut whole = bytes >> (10 * power);
    let mut tenths = 0;
    if power > 0 {
        let rest = bytes >> (10 * (power - 1)) & 1023;
        tenths = (rest * 1000 / 1024 + 50) / 100;
        if tenths == 10 {
            whole += 1;
            tenths = 0;
        }
    }
    let unit = char::from(b"BKMGTP"[power]);
    match tenths {
        0 => format!("{whole}{unit}"),
        tenths => format!("{whole}.{tenths}{unit}"),
    }
}

/// Where devices are mounted.
fn mounts() -> Vec<(String, String)> {
    let text = fs::read_to_string("/proc/mounts").unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let mut next = || Some(fields.next()?.replace("\\040", " "));
            Some((next()?, next()?))
        })
        .filter(|(source, _)| source.starts_with("/dev/"))
        .collect()
}

/// A device and all that is found on it. What only root may read is missing for others.
struct Row {
    device: Device,
    content: Content,
    table: Table,
    entry: Entry,
    /// The kind and the identifier of the table that `entry` is in.
    table_kind: &'static str,
    table_uuid: String,
    places: Vec<String>,
    /// All bytes of its file system, those in use, and those that are left for users.
    space: Option<[u64; 3]>,
}

pub fn space(place: &str) -> Option<[u64; 3]> {
    let place = CString::new(place).ok()?;
    // SAFETY: zeros are valid for all its fields, and the call fills them.
    let info = unsafe {
        let mut info: libc::statvfs = mem::zeroed();
        (libc::statvfs(place.as_ptr(), &mut info) == 0).then_some(info)?
    };
    let bytes = |blocks: u64| blocks * info.f_frsize as u64;
    let [all, free, usable] = [info.f_blocks, info.f_bfree, info.f_bavail].map(|n| n as u64);
    Some([bytes(all), bytes(all - free), bytes(usable)])
}

fn rows() -> Result<Vec<Row>, (u8, String)> {
    let devices = disks::all().map_err(|err| {
        (
            1,
            format!("cannot list the disks: {}", ristux_programs::describe(&err)),
        )
    })?;
    let mounts = mounts();
    let mut last = Table::default();
    let rows: Vec<Row> = devices
        .into_iter()
        .map(|device| {
            let file = File::open(device.path()).ok();
            let places: Vec<String> = mounts
                .iter()
                .filter(|(source, _)| *source == device.path())
                .map(|(_, place)| place.clone())
                .collect();
            let table = match device.parent {
                None => {
                    last = file.as_ref().and_then(disks::table).unwrap_or_default();
                    last.clone()
                }
                Some(_) => Table::default(),
            };
            let number = device.partition();
            let entry = last
                .entries
                .iter()
                .find(|entry| Some(entry.number) == number)
                .cloned();
            Row {
                content: file.as_ref().and_then(disks::content).unwrap_or_default(),
                table,
                entry: entry.unwrap_or_default(),
                table_kind: last.kind,
                table_uuid: last.uuid.clone(),
                space: places.first().and_then(|place| space(place)),
                places,
                device,
            }
        })
        .collect();
    // What shows the contents of another device comes after it.
    let (views, mut rows): (Vec<Row>, Vec<Row>) =
        rows.into_iter().partition(|row| row.device.below.is_some());
    for view in views {
        let is_below = |row: &Row| Some(&row.device.name) == view.device.below.as_ref();
        let place = rows.iter().position(is_below);
        rows.insert(place.map_or(rows.len(), |place| place + 1), view);
    }
    Ok(rows)
}

fn is_above(above: &Row, row: &Row) -> bool {
    row.device.above() == Some(&above.device.name)
}

#[derive(Clone, Copy, PartialEq)]
enum Form {
    Tree,
    List,
    Raw,
    Pairs,
    Json,
}

struct Style {
    in_bytes: bool,
    has_paths: bool,
}

impl Style {
    fn value(&self, row: &Row, column: &str) -> String {
        let device = &row.device;
        let size = |bytes: Option<u64>| match bytes {
            Some(bytes) if self.in_bytes => bytes.to_string(),
            Some(bytes) => human(bytes),
            None => String::new(),
        };
        let named = |name: &str| match self.has_paths {
            true => format!("/dev/{name}"),
            false => name.to_owned(),
        };
        let is_partition = device.parent.is_some();
        let is_view = device.bus == "mapped";
        let some = |value: u64| match value {
            0 => String::new(),
            value => value.to_string(),
        };
        let file = || fs::metadata(device.path()).ok();
        match column {
            "NAME" if is_view => named(&match self.has_paths {
                true => format!("mapper/{}", device.model),
                false => device.model.clone(),
            }),
            "PATH" if is_view => format!("/dev/mapper/{}", device.model),
            "NAME" | "KNAME" => named(&device.name),
            "PATH" => device.path(),
            "PKNAME" => device.above().map(|name| named(name)).unwrap_or_default(),
            "MAJ:MIN" => format!("{:>3}:{:<3}", device.number.0, device.number.1),
            "FSAVAIL" => size(row.space.map(|space| space[2])),
            "FSSIZE" => size(row.space.map(|space| space[0])),
            "FSUSED" => size(row.space.map(|space| space[1])),
            "FSUSE%" => row
                .space
                .filter(|space| space[0] != 0)
                .map(|space| format!("{:.0}%", space[1] as f64 * 100.0 / space[0] as f64))
                .unwrap_or_default(),
            "FSTYPE" => row.content.kind.clone(),
            "FSVER" => row.content.version.clone(),
            "LABEL" => row.content.label.clone(),
            "UUID" => row.content.uuid.clone(),
            "MOUNTPOINT" => row.places.last().cloned().unwrap_or_default(),
            "MOUNTPOINTS" => row.places.join("\n"),
            "PTUUID" if is_partition => row.table_uuid.clone(),
            "PTUUID" => row.table.uuid.clone(),
            "PTTYPE" if is_partition => row.table_kind.to_owned(),
            "PTTYPE" => row.table.kind.to_owned(),
            "PARTTYPE" => row.entry.kind.clone(),
            "PARTTYPENAME" => disks::kind_name(&row.entry.kind).to_owned(),
            "PARTLABEL" => row.entry.label.clone(),
            "PARTUUID" => row.entry.uuid.clone(),
            "PARTN" => some(device.partition().unwrap_or(0).into()),
            "START" => some(row.entry.start),
            "RO" => u8::from(device.is_read_only).to_string(),
            "RM" | "HOTPLUG" => u8::from(device.bus == "usb").to_string(),
            "MODEL" | "TRAN" if is_view => String::new(),
            "MODEL" => device.model.clone(),
            "SIZE" => size(Some(device.sectors * 512)),
            "OWNER" => file()
                .map(|file| owner("/etc/passwd", file.uid()))
                .unwrap_or_default(),
            "GROUP" => file()
                .map(|file| owner("/etc/group", file.gid()))
                .unwrap_or_default(),
            "MODE" => file()
                .map(|file| {
                    let letters = (0..9).rev().zip("rwxrwxrwx".chars());
                    let letters = letters.map(|(bit, letter)| match file.mode() >> bit & 1 {
                        0 => '-',
                        _ => letter,
                    });
                    format!("b{}", letters.collect::<String>())
                })
                .unwrap_or_default(),
            "LOG-SEC" | "PHY-SEC" => String::from("512"),
            "TYPE" if is_partition => String::from("part"),
            "TYPE" if is_view => String::from("crypt"),
            "TYPE" => String::from("disk"),
            "TRAN" if device.bus == "memory" => String::new(),
            "TRAN" => device.bus.clone(),
            _ => String::new(),
        }
    }
}

/// The name that belongs to a number in a list of users or groups.
fn owner(list: &str, id: u32) -> String {
    let text = fs::read_to_string(list).unwrap_or_default();
    let name = text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1)?.parse() == Ok(id)).then(|| name.to_owned())
    });
    name.unwrap_or_else(|| id.to_string())
}

fn columns(list: &str) -> Result<Vec<(&'static str, Kind)>, (u8, String)> {
    list.split(',')
        .map(|name| {
            COLUMNS
                .iter()
                .find(|(known, _)| known.eq_ignore_ascii_case(name))
                .copied()
                .ok_or_else(|| (1, format!("unknown column: {name}")))
        })
        .collect()
}

pub fn lsblk() -> Outcome {
    let Some(found) = options(&LSBLK, "lsblk", LSBLK_HELP)? else {
        return Ok(0);
    };
    let mut style = Style {
        in_bytes: false,
        has_paths: false,
    };
    let mut form = Form::Tree;
    let mut chosen = "NAME,MAJ:MIN,RM,SIZE,RO,TYPE,MOUNTPOINTS".to_owned();
    let (mut has_titles, mut has_partitions, mut is_ascii) = (true, true, false);
    // Disks in memory are only shown when somebody asks for them.
    let (mut excluded, mut included) = (vec![1], Vec::new());
    let mut order = None;
    let numbers = |value: &[u8]| -> Result<Vec<u32>, (u8, String)> {
        shown(value)
            .split(',')
            .map(|part| {
                part.parse()
                    .map_err(|_| (1, format!("failed to parse list '{}'", shown(value))))
            })
            .collect()
    };
    for (letter, value) in &found.options {
        let value = value.as_deref().unwrap_or_default();
        match letter {
            'a' => excluded.clear(),
            'b' => style.in_bytes = true,
            'd' => has_partitions = false,
            'e' => excluded = numbers(value)?,
            'f' => chosen = "NAME,FSTYPE,FSVER,LABEL,UUID,FSAVAIL,FSUSE%,MOUNTPOINTS".to_owned(),
            'I' => included = numbers(value)?,
            'i' => is_ascii = true,
            'J' => form = Form::Json,
            'l' => form = Form::List,
            'm' => chosen = "NAME,SIZE,OWNER,GROUP,MODE".to_owned(),
            'n' => has_titles = false,
            'O' => {
                let names: Vec<&str> = COLUMNS.iter().map(|(name, _)| *name).collect();
                chosen = names.join(",");
            }
            'o' => match shown(value).strip_prefix('+') {
                Some(more) => chosen = format!("{chosen},{more}"),
                None => chosen = shown(value),
            },
            'P' => form = Form::Pairs,
            'p' => style.has_paths = true,
            'r' => form = Form::Raw,
            'x' => {
                order = columns(&shown(value))?.pop();
                form = Form::List;
            }
            'h' => {
                print!("{LSBLK_HELP}");
                return Ok(0);
            }
            'V' => {
                println!("lsblk (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            _ => {}
        }
    }
    let columns = columns(&chosen)?;
    let mut rows = rows()?;
    let mut status = 0;
    if found.rest.is_empty() {
        rows.retain(|row| {
            let major = row.device.number.0;
            !excluded.contains(&major) && (included.is_empty() || included.contains(&major))
        });
    } else {
        let mut wanted = Vec::new();
        for path in &found.rest {
            let path = shown(path);
            let real = fs::canonicalize(&path).unwrap_or_default();
            match rows.iter().find(|row| *row.device.path() == *real) {
                Some(row) => wanted.push(row.device.name.clone()),
                None => {
                    eprintln!("lsblk: {path}: not a block device");
                    status = 32;
                }
            }
        }
        if wanted.is_empty() {
            return Ok(status);
        }
        if status != 0 {
            // Some were found, and some were not.
            status = 64;
        }
        if has_partitions {
            // Each comes after the one that it is a part of.
            for row in &rows {
                let above = row.device.above();
                if above.is_some_and(|name| wanted.contains(name)) {
                    wanted.push(row.device.name.clone());
                }
            }
        }
        rows.retain(|row| wanted.contains(&row.device.name));
    }
    if !has_partitions {
        rows.retain(|row| row.device.above().is_none() || !found.rest.is_empty());
    }
    if let Some((column, kind)) = order {
        let exact = Style {
            in_bytes: true,
            has_paths: false,
        };
        match kind {
            Kind::Number | Kind::Size | Kind::Flag => {
                rows.sort_by_key(|row| exact.value(row, column).parse::<u64>().unwrap_or(0));
            }
            _ => rows.sort_by_key(|row| exact.value(row, column)),
        }
    }
    match form {
        Form::Json => json(&rows, &columns, &style),
        Form::Pairs => {
            for row in &rows {
                let pairs = columns.iter().map(|(name, _)| {
                    let value = style.value(row, name);
                    let value = value.trim().replace('\n', "\\x0a").replace('"', "\\x22");
                    format!("{name}=\"{value}\"")
                });
                println!("{}", pairs.collect::<Vec<_>>().join(" "));
            }
        }
        Form::Raw => {
            let titles = columns.iter().map(|(name, _)| (*name).to_owned());
            let titles: Vec<String> = titles.collect();
            if has_titles {
                println!("{}", titles.join(" "));
            }
            for row in &rows {
                let values = columns.iter().map(|(name, _)| {
                    let value = style.value(row, name);
                    value.trim().replace('\n', "\\x0a").replace(' ', "\\x20")
                });
                println!("{}", values.collect::<Vec<_>>().join(" "));
            }
        }
        Form::Tree | Form::List => {
            let marks = match (form, is_ascii) {
                (Form::List, _) => ["", "", "", ""],
                (_, true) => ["|-", "`-", "| ", "  "],
                (_, false) => ["├─", "└─", "│ ", "  "],
            };
            print_table(&rows, &columns, &style, has_titles, marks);
        }
    }
    Ok(status)
}

/// `marks` are drawn before a partition, before the last one, and below both.
fn print_table(
    rows: &[Row],
    columns: &[(&'static str, Kind)],
    style: &Style,
    has_titles: bool,
    marks: [&str; 4],
) {
    let mut lines: Vec<Vec<String>> = Vec::new();
    if has_titles {
        lines.push(columns.iter().map(|(name, _)| (*name).to_owned()).collect());
    }
    for (index, row) in rows.iter().enumerate() {
        let (mut mark, mut below) = (String::new(), String::new());
        let mut at = index;
        while let Some(above) = rows.iter().position(|other| is_above(other, &rows[at])) {
            let is_last = !rows[at + 1..].iter().any(|row| is_above(&rows[above], row));
            let [own, rest] = match is_last {
                false => [marks[0], marks[2]],
                true => [marks[1], marks[3]],
            };
            mark.insert_str(0, if at == index { own } else { rest });
            below.insert_str(0, rest);
            at = above;
        }
        let values: Vec<String> = columns
            .iter()
            .map(|(name, _)| style.value(row, name))
            .collect();
        let height = values.iter().map(|value| value.lines().count()).max();
        for number in 0..height.unwrap_or(1).max(1) {
            let cells = values.iter().zip(columns).map(|(value, (name, _))| {
                let part = value.split('\n').nth(number).unwrap_or_default();
                match (*name, number) {
                    ("NAME", 0) => format!("{mark}{part}"),
                    ("NAME", _) => below.clone(),
                    _ => part.to_owned(),
                }
            });
            lines.push(cells.collect());
        }
    }
    let width = |column: usize| {
        let widths = lines.iter().map(|line| line[column].chars().count());
        let least = if columns[column].0 == "SIZE" { 5 } else { 0 };
        widths.max().unwrap_or(0).max(least)
    };
    let widths: Vec<usize> = (0..columns.len()).map(width).collect();
    for line in &lines {
        let mut text = String::new();
        for (index, (cell, (_, kind))) in line.iter().zip(columns).enumerate() {
            let width = widths[index];
            let is_end = index + 1 == columns.len();
            match kind {
                _ if is_end && cell.is_empty() => {}
                Kind::Number | Kind::Size | Kind::Flag => text += &format!("{cell:>width$}"),
                _ if is_end => text += cell,
                _ => text += &format!("{cell:<width$}"),
            }
            if !is_end {
                text.push(' ');
            }
        }
        println!("{text}");
    }
}

fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for letter in text.chars() {
        match letter {
            '"' | '\\' => out.extend(['\\', letter]),
            letter if letter.is_control() => out += &format!("\\u{:04x}", letter as u32),
            letter => out.push(letter),
        }
    }
    out + "\""
}

/// A device with everything that is on it. `object` writes one, given the text of the others.
fn branch(
    rows: &[Row],
    row: &Row,
    depth: usize,
    object: &dyn Fn(&Row, usize, Option<String>) -> String,
) -> String {
    let children: Vec<String> = rows
        .iter()
        .filter(|other| is_above(row, other))
        .map(|other| branch(rows, other, depth + 6, object))
        .collect();
    let children = (!children.is_empty()).then(|| children.join(","));
    object(row, depth, children)
}

fn json(rows: &[Row], columns: &[(&'static str, Kind)], style: &Style) {
    let object = |row: &Row, depth: usize, children: Option<String>| {
        let pad = " ".repeat(depth);
        let mut fields: Vec<String> = columns
            .iter()
            .map(|(name, kind)| {
                let value = style.value(row, name);
                let value = value.trim();
                let value = match kind {
                    Kind::Flag => (value == "1").to_string(),
                    Kind::List if value.is_empty() => String::from("[]"),
                    Kind::List => {
                        let parts = value
                            .lines()
                            .map(|part| format!("{pad}       {}", quoted(part)));
                        format!("[\n{}\n{pad}   ]", parts.collect::<Vec<_>>().join(",\n"))
                    }
                    _ if value.is_empty() => String::from("null"),
                    Kind::Number => value.to_owned(),
                    Kind::Size if style.in_bytes => value.to_owned(),
                    _ => quoted(value),
                };
                format!("{pad}   {}: {value}", quoted(&name.to_lowercase()))
            })
            .collect();
        if let Some(children) = children {
            fields.push(format!(
                "{pad}   \"children\": [\n{pad}      {children}\n{pad}   ]"
            ));
        }
        format!("{{\n{}\n{pad}}}", fields.join(",\n"))
    };
    let tree = |row: &Row, depth: usize| branch(rows, row, depth, &object);
    let disks: Vec<String> = rows
        .iter()
        .filter(|row| !rows.iter().any(|other| is_above(other, row)))
        .map(|disk| tree(disk, 6))
        .collect();
    println!(
        "{{\n   \"blockdevices\": [\n      {}\n   ]\n}}",
        disks.join(",")
    );
}

const BLKID_HELP: &str = "\
Usage: blkid [OPTION]... [DEVICE]...
Show what kind of file systems disks and partitions hold.

  -L LABEL         print the device with this label
  -l, --list-one   only the first device that fits
  -o FORMAT        full, value, export, udev, or device
  -p, --probe      as always, look at the device itself
  -s, --match-tag=TAG    only this information; can be repeated
  -t, --match-token=TAG=VALUE  only devices where this fits
  -U UUID          print the device with this UUID
      --help     display this help and exit
      --version  output version information and exit
";

const BLKID: Known = Known {
    short: "L:lo:ps:t:U:c:\u{1}\u{2}h",
    long: &[
        ("label=", 'L'),
        ("list-one", 'l'),
        ("output=", 'o'),
        ("probe", 'p'),
        ("match-tag=", 's'),
        ("match-token=", 't'),
        ("uuid=", 'U'),
        ("cache-file=", 'c'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// Everything that is known, by the names of `blkid`.
fn tags(row: &Row) -> Vec<(&'static str, String)> {
    let content = &row.content;
    let is_old_fat = matches!(content.version.as_str(), "FAT12" | "FAT16");
    let block_size = content.block_size.map(|size| size.to_string());
    let mut tags = vec![
        (
            "SEC_TYPE",
            String::from(if is_old_fat { "msdos" } else { "" }),
        ),
        ("LABEL", content.label.clone()),
        ("UUID", content.uuid.clone()),
        ("BLOCK_SIZE", block_size.unwrap_or_default()),
        ("TYPE", content.kind.clone()),
        ("PTUUID", row.table.uuid.clone()),
        ("PTTYPE", row.table.kind.to_owned()),
        ("PARTLABEL", row.entry.label.clone()),
        ("PARTUUID", row.entry.uuid.clone()),
    ];
    tags.retain(|(_, value)| !value.is_empty());
    tags
}

pub fn blkid() -> Outcome {
    let Some(found) = options(&BLKID, "blkid", BLKID_HELP)? else {
        return Ok(0);
    };
    let mut format = String::from("full");
    let (mut names, mut token) = (Vec::new(), None);
    let mut is_single = false;
    for (letter, value) in &found.options {
        let value = shown(value.as_deref().unwrap_or_default());
        match letter {
            'L' | 'U' => {
                token = Some((
                    String::from(if *letter == 'L' { "LABEL" } else { "UUID" }),
                    value,
                ));
                format = String::from("device");
                is_single = true;
            }
            'l' => is_single = true,
            'o' => match value.as_str() {
                "full" | "value" | "export" | "udev" | "device" => format = value,
                _ => {
                    let message = format!("unsupported output format {value}");
                    return Err((4, message));
                }
            },
            's' => names.push(value),
            't' => match value.split_once('=') {
                Some((name, value)) => {
                    let value = value.trim_matches('"');
                    token = Some((name.to_owned(), value.to_owned()));
                }
                None => {
                    let message = "-t needs NAME=value pair".to_owned();
                    return Err((4, message));
                }
            },
            'h' => {
                print!("{BLKID_HELP}");
                return Ok(0);
            }
            _ => {}
        }
    }
    let mut rows = rows()?;
    if !found.rest.is_empty() {
        let mut wanted = Vec::new();
        for path in &found.rest {
            let path = shown(path);
            let real = fs::canonicalize(&path).unwrap_or_default();
            if let Some(at) = rows.iter().position(|row| *row.device.path() == *real) {
                wanted.push(rows.remove(at));
            } else if let Ok(file) = File::open(&path) {
                // The image of a disk in a file.
                let is_file = file
                    .metadata()
                    .is_ok_and(|info| info.is_file() || info.file_type().is_block_device());
                if is_file {
                    let device = Device {
                        name: path.strip_prefix("/dev/").unwrap_or(&path).to_owned(),
                        ..Device::default()
                    };
                    wanted.push(Row {
                        content: disks::content(&file).unwrap_or_default(),
                        table: disks::table(&file).unwrap_or_default(),
                        entry: Entry::default(),
                        table_kind: "",
                        table_uuid: String::new(),
                        places: Vec::new(),
                        space: None,
                        device,
                    });
                }
            }
        }
        rows = wanted;
    }
    let mut status = 2;
    let mut is_first = true;
    for row in &rows {
        let mut tags = tags(row);
        if let Some((name, value)) = &token
            && !tags
                .iter()
                .any(|(tag, found)| tag == name && found == value)
        {
            continue;
        }
        if !names.is_empty() {
            tags.retain(|(tag, _)| names.iter().any(|name| name == tag));
        }
        // A disk that only has a table is no news, unless somebody asks for it.
        let is_table = tags.iter().all(|(name, _)| name.starts_with("PT"));
        if tags.is_empty() || is_table && found.rest.is_empty() {
            continue;
        }
        status = 0;
        // An image in a file keeps its own path.
        let path = match row.device.sectors {
            0 => row.device.name.clone(),
            _ => row.device.path(),
        };
        match format.as_str() {
            "device" => println!("{path}"),
            "value" => tags.iter().for_each(|(_, value)| println!("{value}")),
            "export" | "udev" => {
                if !is_first {
                    println!();
                }
                let is_udev = format == "udev";
                if !is_udev {
                    println!("DEVNAME={path}");
                }
                for (name, value) in &tags {
                    match (is_udev, *name) {
                        (false, name) => println!("{name}={}", value.replace(' ', "\\ ")),
                        (true, "PARTUUID") => println!("ID_FS_PARTUUID={value}"),
                        (true, name) => println!("ID_FS_{name}={value}"),
                    }
                }
            }
            _ => {
                let tags = tags.iter().map(|(name, value)| {
                    let value = value.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("{name}=\"{value}\"")
                });
                println!("{path}: {}", tags.collect::<Vec<_>>().join(" "));
            }
        }
        is_first = false;
        if is_single {
            break;
        }
    }
    Ok(status)
}
