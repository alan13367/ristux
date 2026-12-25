//! `fsck`: looks for damage on volumes, and repairs it.

use std::{
    fs::File,
    io::{BufRead, IsTerminal, Write},
    sync::Arc,
};

use ristux_programs::{
    args::Known,
    describe, disks, ext2,
    fat::{self, Disk, Volume},
    volumes,
};

use crate::{
    Outcome,
    make::{open_unused, run_for},
    options, shown,
};

const FAT_HELP: &str = "\
Usage: fsck.fat [OPTION]... TARGET
       fsck.exfat [OPTION]... TARGET
Look for damage on a volume with FAT or exFAT. Without options, ask before repairing.

 -a, -p, -y     repair everything without asking
 -n             change nothing
 -r             ask before repairing
 -v             say more
     --help     display this help and exit
     --version  output version information and exit

The status is 0 for a volume without damage, 1 if all damage was repaired, and 4 if some is left.
";

const FAT: Known = Known {
    short: "apynrvwfVstlb\u{1}\u{2}h",
    long: &[
        ("repair", 'r'),
        ("repair-yes", 'y'),
        ("repair-no", 'n'),
        ("repair-auto", 'p'),
        ("verbose", 'v'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const REPAIRED: u8 = 1;
const DAMAGED: u8 = 4;
/// It could not be checked.
const FAILED: u8 = 8;

fn may_repair() -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("Repair all of this? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    answer.trim().eq_ignore_ascii_case("y")
}

pub fn fat(name: &str) -> Outcome {
    let Some(found) = options(&FAT, name, FAT_HELP)? else {
        return Ok(0);
    };
    let [target] = found.rest.as_slice() else {
        let more = format!("Try '{name} --help' for more information.");
        return Err((FAILED, format!("one volume is needed\n{more}")));
    };
    let target = shown(target);
    let is_dry = found.has('n');
    let repairs = !is_dry && ['a', 'p', 'y'].into_iter().any(|letter| found.has(letter));
    let failed = |text: String| (FAILED, text);
    // Looking is possible while it is mounted, although it can change meanwhile.
    let file = match is_dry {
        true => File::open(&target).map_err(|err| format!("{target}: {}", describe(&err))),
        false => open_unused(&target),
    };
    let disk = Disk::new(file.map_err(failed)?).map_err(|err| failed(describe(&err)))?;
    let disk = Arc::new(disk);
    let problem = |err: fat::Error| {
        failed(match (disk.problem(), err) {
            (Some(err), _) => format!("{target}: {}", describe(&err)),
            (_, fat::Error::Unknown) => format!("{target}: no volume with FAT or exFAT"),
            _ => format!("{target}: too damaged to be repaired"),
        })
    };
    let check = |repairs: bool| {
        let ahead = volumes::local_minutes() * 60;
        let mut volume = Volume::open(disk.clone(), !repairs, ahead)?;
        volume.check(repairs)
    };
    let mut report = check(repairs).map_err(problem)?;
    for line in &report.problems {
        println!("{line}");
    }
    if !report.problems.is_empty() && !repairs && !is_dry && may_repair() {
        report = check(true).map_err(problem)?;
    }
    let state = match (report.problems.len(), report.left) {
        (0, _) => "clean",
        (_, 0) => "repaired",
        _ => "damaged",
    };
    println!(
        "{target}: {state}, {} files, {} directories, {} clusters in use",
        report.files, report.directories, report.used
    );
    Ok(match state {
        "clean" => 0,
        "repaired" => REPAIRED,
        _ => DAMAGED,
    })
}

const EXT2_HELP: &str = "\
Usage: fsck.ext2 [OPTION]... TARGET
Look for damage on a volume with ext2 or ext3. Without options, ask before repairing.

 -a, -p, -y     repair everything without asking
 -n             change nothing
 -f             also check a volume that says it is complete
     --help     display this help and exit
     --version  output version information and exit

The status is 0 for a volume without damage, 1 if all damage was repaired, and 4 if some is left.
";

const EXT2: Known = Known {
    short: "apynfvtFDkcC:E:b:B:j:\u{1}\u{2}V",
    long: &[("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

pub fn ext2(name: &str) -> Outcome {
    let Some(found) = options(&EXT2, name, EXT2_HELP)? else {
        return Ok(0);
    };
    let [target] = found.rest.as_slice() else {
        let more = format!("Try '{name} --help' for more information.");
        return Err((FAILED, format!("one volume is needed\n{more}")));
    };
    let target = shown(target);
    let failed = |text: String| (FAILED, format!("{target}: {text}"));
    let is_dry = found.has('n');
    let repairs = !is_dry && ['a', 'p', 'y'].into_iter().any(|letter| found.has(letter));
    let file = match is_dry {
        true => File::open(&target).map_err(|err| failed(describe(&err)))?,
        false => open_unused(&target).map_err(|problem| (FAILED, problem))?,
    };
    if !found.has('f') && !is_dry && ext2::is_complete(&file) {
        println!("{target}: clean");
        return Ok(0);
    }
    let disk = ext2::Disk::new(file).map_err(|err| failed(describe(&err)))?;
    let check = |repairs| ext2::check::check(&disk, repairs).map_err(|err| failed(err.to_string()));
    let mut report = check(repairs)?;
    report.problems.iter().for_each(|line| println!("{line}"));
    if !report.problems.is_empty() && !repairs && !is_dry && may_repair() {
        report = check(true)?;
    }
    let (state, status) = match (report.problems.len(), report.left) {
        (0, _) => ("clean", 0),
        (_, 0) => ("repaired", REPAIRED),
        _ => ("damaged", DAMAGED),
    };
    println!(
        "{target}: {state}, {} files, {} of them directories, {} of {} blocks in use",
        report.files, report.directories, report.used, report.blocks
    );
    Ok(status)
}

/// Runs `fsck.TYPE` for the type that a volume has.
pub fn any(_: &str) -> Outcome {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let mut rest = Vec::new();
    let mut kind = None;
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--help" => {
                println!("Usage: fsck [-t TYPE] [OPTION]... TARGET");
                println!("Look for damage on a volume, with the options of fsck.TYPE.");
                return Ok(0);
            }
            "-t" => kind = words.next(),
            // About the output and several volumes at once.
            "-C" | "-T" | "-M" | "-V" | "-s" => {}
            _ => rest.push(word),
        }
    }
    let target = rest.iter().find(|word| !word.starts_with('-'));
    let target = target.ok_or((FAILED, "a volume is needed".to_owned()))?;
    if kind.is_none() {
        let file = File::open(target);
        let file = file.map_err(|err| (FAILED, format!("{target}: {}", describe(&err))))?;
        kind = disks::content(&file).map(|content| content.kind);
    }
    let kind = kind.ok_or((FAILED, format!("{target}: unknown kind of volume")))?;
    run_for(&format!("fsck.{kind}"), &rest)
}
