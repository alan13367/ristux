//! `eject` and `udisksctl`: open and close sticks and memory cards, also as a user.

use std::{fs, io};

use ristux_programs::{args::Known, describe, volumes};
use ristux_volumes::{Volume, Watch};

use crate::{Outcome, options, shown};

const EJECT_HELP: &str = "\
Usage: eject [DEVICE|DIRECTORY]
Save everything on a stick or memory card, so that it can be pulled out. Without an argument, this
is the only one that is there.

  --help       display this help and exit
  --version    output version information and exit
";

const EJECT: Known = Known {
    short: "vhV",
    long: &[("verbose", 'v'), ("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

const UDISKSCTL_HELP: &str = "\
Usage: udisksctl status
       udisksctl mount -b DEVICE
       udisksctl unmount -b DEVICE
       udisksctl power-off -b DEVICE
       udisksctl monitor
List sticks and memory cards, open them, and close them. After 'power-off', all of the disk is
closed, and can be pulled out. While 'monitor' runs, what is plugged in opens by itself.
";

fn list() -> Vec<Volume> {
    ristux_volumes::list().unwrap_or_default()
}

/// The volume or disk that somebody means with a device, a directory, or a label.
fn find<'a>(volumes: &'a [Volume], name: &str) -> Option<&'a Volume> {
    let real = fs::canonicalize(name).unwrap_or_else(|_| name.into());
    let device = name.trim_start_matches("/dev/");
    let device = |volume: &&Volume| volume.name == device || volume.disk == device;
    let place = |volume: &&Volume| volume.place.as_ref() == Some(&real);
    let title = |volume: &&Volume| volume.title == name;
    let volumes = || volumes.iter();
    volumes()
        .find(device)
        .or_else(|| volumes().find(place))
        .or_else(|| volumes().find(title))
}

/// Asks the service for something, if it knows the volume.
pub fn ask(what: &str, name: &str) -> Option<Result<String, String>> {
    let volumes = list();
    let volume = find(&volumes, name)?;
    let result = ristux_volumes::ask(what, &volume.name);
    Some(result.unwrap_or_else(|err| Err(describe(&err))))
}

pub fn eject(name: &str) -> Outcome {
    let Some(found) = options(&EJECT, name, EJECT_HELP)? else {
        return Ok(0);
    };
    let volumes = list();
    let volume = match found.rest.as_slice() {
        [] => {
            let Some(first) = volumes.first() else {
                return Err((1, "there is no stick or memory card".into()));
            };
            if volumes.iter().any(|volume| volume.disk != first.disk) {
                return Err((
                    1,
                    "there are several; say which one, such as /dev/sdb".into(),
                ));
            }
            first
        }
        [wanted] => {
            let wanted = shown(wanted);
            find(&volumes, &wanted)
                .ok_or_else(|| (1, format!("{wanted}: no stick or memory card")))?
        }
        _ => return Err((1, "too many arguments".into())),
    };
    let result = ristux_volumes::ask("eject", &volume.disk);
    match result.map_err(|err| (1, describe(&err)))? {
        Ok(_) if found.has('v') => println!("eject: /dev/{} can be pulled out", volume.disk),
        Ok(_) => {}
        Err(problem) => return Err((1, problem)),
    }
    Ok(0)
}

/// Prints what happens until it is stopped.
fn monitor() -> io::Result<u8> {
    let mut watch = Watch::new()?;
    let mut before: Vec<Volume> = Vec::new();
    loop {
        let now = watch.wait()?;
        for volume in before
            .iter()
            .filter(|old| now.iter().all(|it| it.name != old.name))
        {
            println!("{}: removed", volume.name);
        }
        for volume in now.iter().filter(|volume| !before.contains(volume)) {
            let state = match (&volume.place, &*volume.problem) {
                (Some(place), _) => format!("open at {}", place.display()),
                (_, "") => "closed".to_owned(),
                (_, problem) => problem.to_owned(),
            };
            println!("{}: {}: {state}", volume.name, volume.title);
        }
        before = now;
    }
}

pub fn udisksctl(_: &str) -> Outcome {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let mut device = None;
    let mut rest = Vec::new();
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-b" | "--block-device" | "-p" | "--object-path" => device = words.next(),
            "-f" | "--force" | "--no-user-interaction" => {}
            _ => match word.strip_prefix("--block-device=") {
                Some(name) => device = Some(name.to_owned()),
                None => rest.push(word),
            },
        }
    }
    let command = rest.first().map(String::as_str).unwrap_or_default();
    let what = match command {
        "help" | "--help" | "-h" => {
            print!("{UDISKSCTL_HELP}");
            return Ok(0);
        }
        "status" => {
            println!(
                "{:<10} {:<8} {:>10}  {:<24} PLACE",
                "DEVICE", "TYPE", "SIZE", "NAME"
            );
            for volume in list() {
                let place = volume.place.map(|place| place.display().to_string());
                println!(
                    "{:<10} {:<8} {:>7} MB  {:<24} {}",
                    volume.name,
                    volume.kind,
                    volume.bytes / 1_000_000,
                    volume.title,
                    place.unwrap_or(volume.problem)
                );
            }
            return Ok(0);
        }
        "monitor" => return monitor().map_err(|err| (1, describe(&err))),
        "mount" => "mount",
        "unmount" => "unmount",
        "power-off" => "eject",
        _ => return Err((1, format!("unknown command '{command}'\n{UDISKSCTL_HELP}"))),
    };
    let device = device.ok_or((1, "the option --block-device is missing".to_owned()))?;
    let open = volumes::mounts().unwrap_or_default();
    match ask(what, &device) {
        Some(Ok(place)) => {
            match what {
                "mount" => println!("Mounted {device} at {place}"),
                "unmount" => println!("Unmounted {device}."),
                _ => {}
            }
            Ok(0)
        }
        Some(Err(problem)) => Err((1, format!("cannot {command} {device}: {problem}"))),
        None if open.iter().any(|mount| mount.source == device) => {
            Err((1, format!("{device} belongs to the system")))
        }
        None => Err((1, format!("{device}: no stick or memory card"))),
    }
}
