//! `mkfs`: makes empty volumes.

use std::{fs, fs::File, io, io::Read};

use ristux_programs::{
    args::Known,
    dates, describe, disks,
    fat::{self, Disk, Kind, Wanted},
    path, volumes,
};

use crate::{Outcome, options, shown};

const FAT_HELP: &str = "\
Usage: mkfs.fat [OPTION]... TARGET [BLOCKS]
Make an empty volume with FAT. Everything on the target is lost.

 -C             make the file TARGET with BLOCKS of 1024 bytes first
 -F SIZE        bits of the numbers in the table: 12, 16, or 32
 -I             ignored; whole disks are fine
 -i NUMBER      the number of the volume, in hexadecimal
 -n LABEL       the label, with at most 11 letters
 -S BYTES       the size of a sector: 512, 1024, 2048, or 4096
 -s SECTORS     how many sectors a cluster has
 -v             say what was made
     --help     display this help and exit
     --version  output version information and exit
";

const FAT: Known = Known {
    short: "CF:Ii:n:S:s:vaA",
    long: &[("help", '\u{1}'), ("version", '\u{2}')],
    stops_early: false,
};

const EXFAT_HELP: &str = "\
Usage: mkfs.exfat [OPTION]... TARGET
Make an empty volume with exFAT. Everything on the target is lost.

 -c, --cluster-size=SIZE   how much a cluster has, such as 128K
 -L, --volume-label=LABEL  the label, with at most 11 letters
 -n                        the same as -L
 -U, --volume-guid=NUMBER  the number of the volume, in hexadecimal
 -q, --quiet               say nothing
 -v, --verbose             say more
     --help                display this help and exit
 -V, --version             output version information and exit
";

const EXFAT: Known = Known {
    short: "c:L:n:U:qvfs:hV",
    long: &[
        ("cluster-size=", 'c'),
        ("volume-label=", 'L'),
        ("volume-guid=", 'U'),
        ("quiet", 'q'),
        ("verbose", 'v'),
        ("full", 'f'),
        ("sector-size=", 's'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

const ANY_HELP: &str = "\
Usage: mkfs -t TYPE [OPTION]... TARGET
Make an empty volume of a type, vfat or exfat, with the options of mkfs.TYPE.
";

fn number(text: &str, radix: u32) -> Option<u32> {
    let text = text.trim_start_matches("0x").replace('-', "");
    u32::from_str_radix(&text, radix).ok()
}

/// Reads a size such as `128K`.
fn size(text: &str) -> Option<u32> {
    let digits = text.trim_end_matches(|letter: char| letter.is_ascii_alphabetic());
    let factor = match &text[digits.len()..] {
        "" => 1,
        "K" | "k" | "KB" => 1024,
        "M" | "m" | "MB" => 1024 * 1024,
        _ => return None,
    };
    digits.parse::<u32>().ok()?.checked_mul(factor)
}

fn random() -> u32 {
    let mut bytes = [0; 4];
    let is_read = File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    match is_read {
        Ok(()) => u32::from_ne_bytes(bytes),
        Err(_) => dates::now() as u32,
    }
}

/// Opens what a volume should be made on. Nothing that is in use may be destroyed.
pub fn open_unused(target: &str) -> Result<File, String> {
    let real = fs::canonicalize(target).map_err(|err| format!("{target}: {}", describe(&err)))?;
    let real = real.to_string_lossy().into_owned();
    let mounts = volumes::mounts().unwrap_or_default();
    let devices = disks::all().unwrap_or_default();
    let is_it = |source: &str| {
        let device = devices.iter().find(|device| device.path() == source);
        let parent = device.and_then(|device| device.parent.as_ref());
        source == real || parent.is_some_and(|disk| real == format!("/dev/{disk}"))
    };
    if let Some(mount) = mounts.iter().find(|mount| is_it(&mount.source)) {
        return Err(format!(
            "{target} contains a mounted filesystem: {}",
            mount.target
        ));
    }
    File::options()
        .read(true)
        .write(true)
        .open(&real)
        .map_err(|err| format!("{target}: {}", describe(&err)))
}

/// How many sectors of a disk are before a partition.
fn hidden(target: &str) -> u64 {
    let devices = disks::all().unwrap_or_default();
    let device = devices.iter().find(|device| device.path() == target);
    let entry = device.and_then(|device| volumes::entry(&devices, device));
    entry.map_or(0, |entry| entry.start)
}

fn make(target: &str, file: File, wanted: &Wanted) -> Result<(), String> {
    let problem = |err: io::Error| format!("{target}: {}", describe(&err));
    let disk = Disk::new(file).map_err(problem)?;
    fat::make(&disk, wanted).map_err(|err| match (disk.problem(), err) {
        (Some(err), _) => problem(err),
        (_, fat::Error::WrongName | fat::Error::LongName) => {
            "Labels can have at most 11 letters, and none of *?.,;:/\\|+=<>[]\"".to_owned()
        }
        (_, fat::Error::NoSpace) => format!("{target}: too small for such a volume"),
        (_, fat::Error::TooLarge) => format!("{target}: too large for such a volume"),
        _ => format!("{target}: such a volume is not possible with this size"),
    })
}

pub fn fat(name: &str) -> Outcome {
    let Some(found) = options(&FAT, name, FAT_HELP)? else {
        return Ok(0);
    };
    let wrong = |what: &str, value: &str| (1, format!("Bad {what} : {value}"));
    let value = |letter| found.value(letter).map(shown);
    let (target, blocks) = match found.rest.as_slice() {
        [target] => (shown(target), None),
        [target, blocks] => {
            let text = shown(blocks);
            let blocks: u64 = text.parse().map_err(|_| wrong("block count", &text))?;
            (shown(target), Some(blocks))
        }
        _ => return Err((1, "No device specified.".into())),
    };
    let kind = match value('F').as_deref() {
        None => None,
        Some("12") => Some(Kind::Fat12),
        Some("16") => Some(Kind::Fat16),
        Some("32") => Some(Kind::Fat32),
        Some(text) => return Err(wrong("FAT type", text)),
    };
    let parse = |letter, what| {
        let text = value(letter);
        text.map(|text| text.parse::<u32>().map_err(|_| wrong(what, &text)))
            .transpose()
    };
    let sector = parse('S', "logical sector size")?.unwrap_or(512);
    let cluster = parse('s', "number of sectors per cluster")?;
    let serial = match value('i') {
        Some(text) => number(&text, 16).ok_or_else(|| wrong("volume ID", &text))?,
        None => random(),
    };
    if found.has('C') {
        let blocks = blocks.ok_or((1, "Need intended size with -C.".to_owned()))?;
        let file = File::create_new(&target);
        let result = file.and_then(|file| file.set_len(blocks.saturating_mul(1024)));
        result.map_err(|err| (1, format!("unable to create {target}: {}", describe(&err))))?;
    }
    let file = open_unused(&target).map_err(|problem| (1, problem))?;
    let label = value('n').unwrap_or_default();
    let len = Disk::new(file.try_clone().map_err(|err| (1, describe(&err)))?)
        .map(|disk| ristux_fat::Disk::len(&disk))
        .map_err(|err| (1, describe(&err)))?;
    let wanted = Wanted {
        // This never makes exFAT, also not on large disks.
        kind: kind.or((len > 512 << 20).then_some(Kind::Fat32)),
        cluster_bytes: cluster.and_then(|cluster| cluster.checked_mul(sector)),
        label: &label,
        serial,
        sector,
        hidden: hidden(&target),
        now: dates::now().max(0) as u64 * 1_000_000_000,
        ahead: volumes::local_minutes() * 60,
    };
    println!("mkfs.fat (ristux) {}", env!("CARGO_PKG_VERSION"));
    make(&target, file, &wanted).map_err(|problem| (1, problem))?;
    if found.has('v')
        && let Ok(file) = File::open(path(target.as_bytes()))
        && let Some(content) = disks::content(&file)
    {
        println!(
            "{target} has {}, {} sectors of {sector} bytes, and the number {}.",
            content.version,
            len / u64::from(sector),
            content.uuid
        );
    }
    Ok(0)
}

pub fn exfat(name: &str) -> Outcome {
    let Some(found) = options(&EXFAT, name, EXFAT_HELP)? else {
        return Ok(0);
    };
    let value = |letter| found.value(letter).map(shown);
    let [target] = found.rest.as_slice() else {
        return Err((1, format!("bad usage\n{EXFAT_HELP}")));
    };
    let target = shown(target);
    let sized = |letter| {
        let text = value(letter);
        text.map(|text| size(&text).ok_or((1, format!("invalid size '{text}'"))))
            .transpose()
    };
    let serial = match value('U') {
        Some(text) => number(&text, 16).ok_or((1, format!("invalid number '{text}'")))?,
        None => random(),
    };
    let label = value('L').or_else(|| value('n')).unwrap_or_default();
    let file = open_unused(&target).map_err(|problem| (1, problem))?;
    let wanted = Wanted {
        kind: Some(Kind::ExFat),
        cluster_bytes: sized('c')?,
        label: &label,
        serial,
        sector: sized('s')?.unwrap_or(512),
        hidden: hidden(&target),
        now: dates::now().max(0) as u64 * 1_000_000_000,
        ahead: volumes::local_minutes() * 60,
    };
    make(&target, file, &wanted).map_err(|problem| (1, problem))?;
    if !found.has('q') {
        println!("exFAT format complete!");
    }
    Ok(0)
}

/// Runs `mkfs.TYPE` with the other options.
pub fn any(_: &str) -> Outcome {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let mut rest = Vec::new();
    let mut kind = None;
    let mut words = words.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--help" => {
                print!("{ANY_HELP}");
                return Ok(0);
            }
            "-t" | "--type" => kind = words.next(),
            _ if word.starts_with("--type=") => kind = Some(word[7..].to_owned()),
            _ if word.starts_with("-t") => kind = Some(word[2..].to_owned()),
            _ => rest.push(word),
        }
    }
    let kind = kind.unwrap_or_else(|| "ext2".to_owned());
    run_for(&format!("mkfs.{kind}"), &rest)
}

/// Continues as another command.
pub fn run_for(command: &str, args: &[String]) -> Outcome {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(command).args(args).exec();
    let text = match err.kind() {
        io::ErrorKind::NotFound => "No such file or directory".to_owned(),
        _ => describe(&err),
    };
    Err((1, format!("failed to execute {command}: {text}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        let sizes = ["4096", "128K", "1M", "K", "3G", "9999999M"].map(size);
        assert_eq!(
            sizes,
            [Some(4096), Some(131_072), Some(1 << 20), None, None, None]
        );
        assert_eq!(number("12AB-34CD", 16), Some(0x12ab_34cd));
        assert_eq!(number("0x12", 16), Some(0x12));
        assert_eq!(number("wrong", 16), None);
    }
}
