//! `mount` and `umount`, with the options and messages that they have on Linux.

use std::{fs, io};

use ristux_programs::{
    args::Known,
    describe,
    disks::{self, Content},
    volumes::{self, Mount},
};

use crate::{Outcome, options, shown, sticks};

const MOUNT_HELP: &str = "\
Usage:
 mount [-l] [-t TYPE]
 mount [-r] [-t TYPE] [-o OPTIONS] SOURCE DIRECTORY

Attach a volume to a directory, or list what is attached.

 -t, --types TYPE      ext2, ext3, vfat, exfat, tmpfs, or auto, which finds out itself
 -o, --options LIST    ro, nosuid, noexec, and for vfat and exfat uid=, gid=, umask=,
                       fmask=, dmask=, and time_offset=
 -r, --read-only       the same as -o ro
 -w, --rw              for reading and writing (default)
 -L, --label LABEL     the volume with this label
 -U, --uuid UUID       the volume with this number
 -m, --mkdir           make the directory if it is missing
 -v, --verbose         say what was done
     --help            display this help and exit
     --version         output version information and exit
";

const MOUNT: Known = Known {
    short: "t:o:rwL:U:mvlhV",
    long: &[
        ("types=", 't'),
        ("options=", 'o'),
        ("read-only", 'r'),
        ("rw", 'w'),
        ("read-write", 'w'),
        ("label=", 'L'),
        ("uuid=", 'U'),
        ("mkdir", 'm'),
        ("verbose", 'v'),
        ("show-labels", 'l'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const UMOUNT_HELP: &str = "\
Usage: umount [OPTION]... DEVICE|DIRECTORY...
Save everything on volumes and detach them.

 -l, --lazy       take away the directory now, and close the volume when nobody uses it any more
 -q, --quiet      say nothing about what is not mounted
 -v, --verbose    say what was done
     --help       display this help and exit
     --version    output version information and exit
";

const UMOUNT: Known = Known {
    short: "lqvfnhV",
    long: &[
        ("lazy", 'l'),
        ("quiet", 'q'),
        ("verbose", 'v'),
        ("force", 'f'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// The status for everything that the kernel refuses.
const FAILED: u8 = 32;

fn list(kinds: Option<&str>) -> Outcome {
    let mounts = volumes::mounts().map_err(|err| (1, describe(&err)))?;
    let is_wanted = |mount: &&Mount| {
        kinds.is_none_or(|kinds| match kinds.strip_prefix("no") {
            Some(kinds) => !kinds.split(',').any(|kind| kind == mount.kind),
            None => kinds.split(',').any(|kind| kind == mount.kind),
        })
    };
    for mount in mounts.iter().filter(is_wanted) {
        let Mount {
            source,
            target,
            kind,
            options,
        } = mount;
        println!("{source} on {target} type {kind} ({options})");
    }
    Ok(0)
}

/// The device that a person names by its path, its label, or its number.
fn source(name: &str) -> Result<String, String> {
    let tags = ["UUID=", "LABEL=", "PARTUUID=", "PARTLABEL="];
    let Some(tag) = tags.into_iter().find(|tag| name.starts_with(tag)) else {
        return Ok(name.to_owned());
    };
    let wanted = name[tag.len()..].trim_matches('"');
    let devices = disks::all().map_err(|err| describe(&err))?;
    let has = |device: &disks::Device| {
        if tag.starts_with("PART") {
            let entry = volumes::entry(&devices, device);
            return entry.is_some_and(|entry| match tag {
                "PARTUUID=" => entry.uuid.eq_ignore_ascii_case(wanted),
                _ => entry.label == wanted,
            });
        }
        let content = volumes::content(device);
        content.is_some_and(|content| match tag {
            "UUID=" => content.uuid.eq_ignore_ascii_case(wanted),
            _ => content.label == wanted,
        })
    };
    match devices.iter().find(|device| has(device)) {
        Some(device) => Ok(device.path()),
        None => Err(format!("can't find {name}.")),
    }
}

/// Why it did not work, in the words of Linux.
fn mount_problem(err: &io::Error, from: &str, kind: &str) -> String {
    match err.raw_os_error() {
        Some(libc::EPERM) => "must be superuser to use mount.".to_owned(),
        Some(libc::ENOENT) if fs::metadata(from).is_ok() => "mount point does not exist.".into(),
        Some(libc::ENOENT) => format!("special device {from} does not exist."),
        Some(libc::ENOTDIR) => "mount point is not a directory.".to_owned(),
        Some(libc::ENOTBLK) => format!("{from} is not a block device."),
        Some(libc::EBUSY) => format!("{from} already mounted or mount point busy."),
        Some(libc::ENODEV) => format!("unknown filesystem type '{kind}'."),
        Some(libc::EROFS) => format!("cannot mount {from} read-write, it is write-protected."),
        Some(libc::EINVAL) => format!(
            "wrong fs type, bad option, bad superblock on {from}, missing codepage or helper \
             program, or other error."
        ),
        _ => format!("mount({from}) failed: {}.", describe(err)),
    }
}

pub fn mount(name: &str) -> Outcome {
    let Some(found) = options(&MOUNT, name, MOUNT_HELP)? else {
        return Ok(0);
    };
    let value = |letter| found.value(letter).map(shown);
    let kind = value('t');
    let mut rest: Vec<String> = found.rest.iter().map(|word| shown(word)).collect();
    if let Some(label) = value('L') {
        rest.insert(0, format!("LABEL={label}"));
    } else if let Some(uuid) = value('U') {
        rest.insert(0, format!("UUID={uuid}"));
    }
    let [from, target] = match rest.as_slice() {
        [] => return list(kind.as_deref()),
        [from, target] => [from, target],
        // Sticks and cards have a place of their own, also for users.
        [one] => {
            return match sticks::ask("mount", &source(one).map_err(|problem| (1, problem))?) {
                Some(answer) => answer.map(|_| 0).map_err(|problem| (FAILED, problem)),
                None => Err((1, format!("{one}: can't find in /etc/fstab."))),
            };
        }
        _ => {
            return Err((
                1,
                "bad usage\nTry 'mount --help' for more information.".into(),
            ));
        }
    };
    let from = source(from).map_err(|problem| (1, problem))?;
    let mut wanted: Vec<String> = Vec::new();
    for (letter, value) in &found.options {
        match letter {
            'o' => {
                let text = shown(value.as_deref().unwrap_or_default());
                wanted.extend(text.split(',').map(str::to_owned));
            }
            'r' => wanted.push("ro".to_owned()),
            'w' => wanted.push("rw".to_owned()),
            _ => {}
        }
    }
    let problem = |text: String| (FAILED, format!("{target}: {text}"));
    let kind = match kind.as_deref() {
        Some(kind) if kind != "auto" => kind.to_owned(),
        _ => match fs::File::open(&from) {
            Ok(file) => match disks::content(&file) {
                Some(Content { kind, .. }) => kind,
                None => {
                    return Err(problem(mount_problem(
                        &io::Error::from_raw_os_error(libc::EINVAL),
                        &from,
                        "",
                    )));
                }
            },
            Err(err) => return Err(problem(mount_problem(&err, &from, ""))),
        },
    };
    if found.has('m') {
        fs::create_dir_all(target).map_err(|err| problem(describe(&err)))?;
    }
    let try_it = |wanted: &[String]| {
        let options = volumes::Options::new(&kind, wanted.iter().map(String::as_str));
        volumes::mount(&from, target, &kind, &options)
    };
    let mut result = try_it(&wanted);
    let is_protected = matches!(&result, Err(err) if err.raw_os_error() == Some(libc::EROFS));
    if is_protected && !found.has('w') {
        wanted.push("ro".to_owned());
        result = try_it(&wanted);
        if result.is_ok() {
            eprintln!("mount: {target}: WARNING: source write-protected, mounted read-only.");
        }
    }
    result.map_err(|err| problem(mount_problem(&err, &from, &kind)))?;
    if found.has('v') {
        println!("mount: {from} mounted on {target}.");
    }
    Ok(0)
}

pub fn umount(name: &str) -> Outcome {
    let Some(found) = options(&UMOUNT, name, UMOUNT_HELP)? else {
        return Ok(0);
    };
    if found.rest.is_empty() {
        let more = "Try 'umount --help' for more information.";
        return Err((1, format!("bad usage\n{more}")));
    }
    let mounts = volumes::mounts().map_err(|err| (1, describe(&err)))?;
    let mut status = 0;
    for name in &found.rest {
        let name = shown(name);
        // A volume can be named by its device. The one that came last goes first.
        let mount = mounts.iter().rev().find(|mount| mount.source == name);
        let target = mount.map_or(name.as_str(), |mount| &mount.target);
        let text = match volumes::unmount(target, found.has('l')) {
            Ok(()) => {
                if found.has('v') {
                    println!("umount: {target} unmounted");
                }
                continue;
            }
            Err(err) => match err.raw_os_error() {
                Some(libc::EPERM) => match sticks::ask("unmount", target) {
                    Some(Ok(_)) => continue,
                    Some(Err(problem)) => problem,
                    None => "must be superuser to unmount.".to_owned(),
                },
                Some(libc::EBUSY) => "target is busy.".to_owned(),
                Some(libc::ENOENT) => "no mount point specified.".to_owned(),
                Some(libc::EINVAL) if found.has('q') => {
                    status = FAILED;
                    continue;
                }
                Some(libc::EINVAL) => "not mounted.".to_owned(),
                _ => format!("umount failed: {}.", describe(&err)),
            },
        };
        eprintln!("umount: {target}: {text}");
        status = FAILED;
    }
    Ok(status)
}
