//! What is on the disks, and the commands that change it.

use ristux_language::tr;
use ristux_shell::errand::{Change, Step};

/// Smaller parts of a disk that nobody has are not worth showing.
const LEAST_FREE: u64 = 4 << 20;
const MEBIBYTE: u64 = 1 << 20;

/// A partition, or a volume that takes a whole disk, or what is inside of an encrypted one.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Part {
    /// Such as `sda1`.
    pub name: String,
    pub path: String,
    pub number: Option<u32>,
    pub start: u64,
    pub size: u64,
    /// The file system, by the names of `blkid`.
    pub kind: String,
    pub version: String,
    pub label: String,
    pub uuid: String,
    /// What the table says it is for.
    pub purpose: String,
    pub place: Option<String>,
    /// All bytes, and those in use.
    pub space: Option<(u64, u64)>,
    /// What is seen of an encrypted one while it is open.
    pub inside: Option<Box<Part>>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Drive {
    pub name: String,
    pub path: String,
    pub model: String,
    pub bus: String,
    /// `gpt`, `dos`, or nothing.
    pub table: String,
    pub size: u64,
    pub is_read_only: bool,
    pub parts: Vec<Part>,
}

/// A piece of a disk, in the order in which they are on it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Piece {
    /// The place in `Drive::parts`.
    Part(usize),
    /// From one byte to another.
    Free(u64, u64),
}

impl Part {
    pub fn is_encrypted(&self) -> bool {
        self.kind == "crypto_LUKS"
    }

    /// Where its files are, or those inside.
    pub fn open_place(&self) -> Option<&str> {
        let inside = self.inside.as_ref().and_then(|inside| inside.place.as_deref());
        self.place.as_deref().or(inside)
    }

    /// The name that people see.
    pub fn title(&self) -> String {
        let label = match &self.inside {
            Some(inside) if !inside.label.is_empty() => &inside.label,
            _ => &self.label,
        };
        match (&**label, &*self.purpose) {
            ("", "") => self.name.clone(),
            ("", purpose) => purpose.to_owned(),
            (label, _) => label.to_owned(),
        }
    }

    pub fn kind_name(&self) -> String {
        match &*self.kind {
            "" => tr!("Unknown").into(),
            "crypto_LUKS" => tr!("Encrypted").into(),
            "vfat" if !self.version.is_empty() => self.version.clone(),
            "exfat" => "exFAT".into(),
            "ntfs" => "NTFS".into(),
            "swap" => tr!("Swap space").into(),
            kind => kind.into(),
        }
    }
}

impl Drive {
    /// Sticks and memory cards.
    pub fn is_removable(&self) -> bool {
        matches!(&*self.bus, "usb" | "card")
    }

    /// Whether the system runs from it, or uses something on it for itself.
    pub fn is_of_system(&self) -> bool {
        let mut places = self.parts.iter().filter_map(Part::open_place);
        places.any(|place| !is_for_people(place))
    }

    pub fn title(&self) -> String {
        match self.model.trim() {
            "" => self.name.clone(),
            model => model.to_owned(),
        }
    }

    pub fn icon(&self) -> &'static str {
        if self.is_removable() { "usb" } else { "hard-drive" }
    }

    /// Everything on it, with the room between.
    pub fn pieces(&self) -> Vec<Piece> {
        let is_whole = self.parts.iter().any(|part| part.number.is_none());
        if is_whole {
            return (0..self.parts.len()).map(Piece::Part).collect();
        }
        if self.table.is_empty() {
            return vec![Piece::Free(0, self.size)];
        }
        let mut order: Vec<usize> = (0..self.parts.len()).collect();
        order.sort_by_key(|at| self.parts[*at].start);
        let (mut pieces, mut from) = (Vec::new(), MEBIBYTE);
        let free = |from: u64, to: u64, pieces: &mut Vec<Piece>| {
            let from = from.next_multiple_of(MEBIBYTE);
            if to.saturating_sub(from) >= LEAST_FREE {
                pieces.push(Piece::Free(from, to));
            }
        };
        for at in order {
            let part = &self.parts[at];
            free(from, part.start, &mut pieces);
            pieces.push(Piece::Part(at));
            from = from.max(part.start.saturating_add(part.size));
        }
        // The copy of the table is at the end.
        free(from, self.size.saturating_sub(MEBIBYTE), &mut pieces);
        pieces
    }

    /// The number that the next partition gets, as `parted` chooses it.
    fn next_number(&self) -> u32 {
        let is_free = |number: &u32| self.parts.iter().all(|it| it.number != Some(*number));
        (1..).find(is_free).unwrap_or(1)
    }

    fn partition_path(&self, number: u32) -> String {
        let ends_with_digit = self.path.ends_with(|it: char| it.is_ascii_digit());
        let between = if ends_with_digit { "p" } else { "" };
        format!("{}{between}{number}", self.path)
    }
}

/// Where volumes of people are mounted, and nothing that the system needs.
fn is_for_people(place: &str) -> bool {
    ["/media/", "/mnt/"].iter().any(|start| place.starts_with(start))
}

/// The pairs of a line such as `KNAME="sda1" SIZE="1024"`.
fn value<'a>(line: &'a str, name: &str) -> &'a str {
    let mut rest = line;
    while let Some((key, more)) = rest.split_once("=\"") {
        let Some((value, more)) = more.split_once('"') else {
            break;
        };
        if key.trim() == name {
            return value;
        }
        rest = more;
    }
    ""
}

/// Reads what the service for volumes, or `lsblk`, says.
pub fn parse(text: &str) -> Vec<Drive> {
    let mut drives: Vec<Drive> = Vec::new();
    for line in text.lines() {
        let get = |name| value(line, name).replace("\\x22", "\"");
        let bytes = |name| value(line, name).parse::<u64>();
        let mut part = Part {
            name: get("KNAME"),
            path: get("PATH"),
            number: value(line, "PARTN").parse().ok(),
            start: bytes("START").unwrap_or(0).saturating_mul(512),
            size: bytes("SIZE").unwrap_or(0),
            kind: get("FSTYPE"),
            version: get("FSVER"),
            label: get("LABEL"),
            uuid: get("UUID"),
            purpose: match get("PARTLABEL") {
                label if label.is_empty() => get("PARTTYPENAME"),
                label => label,
            },
            place: Some(get("MOUNTPOINT")).filter(|place| !place.is_empty()),
            space: bytes("FSSIZE").ok().zip(bytes("FSUSED").ok()),
            inside: None,
        };
        let above = value(line, "PKNAME");
        match value(line, "TYPE") {
            "disk" => {
                let mut drive = Drive {
                    name: part.name.clone(),
                    path: part.path.clone(),
                    model: get("MODEL"),
                    bus: get("TRAN"),
                    table: get("PTTYPE"),
                    size: part.size,
                    is_read_only: value(line, "RO") == "1",
                    parts: Vec::new(),
                };
                // It has a volume, and no partitions.
                if drive.table.is_empty() && !part.kind.is_empty() {
                    part.number = None;
                    drive.parts.push(part);
                }
                drives.push(drive);
            }
            "part" => {
                let drive = drives.iter_mut().find(|drive| drive.name == above);
                drive.into_iter().for_each(|drive| drive.parts.push(part.clone()));
            }
            _ => {
                let mut parts = drives.iter_mut().flat_map(|drive| &mut drive.parts);
                if let Some(below) = parts.find(|it| it.name == above) {
                    below.inside = Some(Box::new(part));
                }
            }
        }
    }
    drives
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Format {
    #[default]
    ExFat,
    Fat,
    Ext3,
}

/// What a new volume should be like.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Wanted {
    pub format: Format,
    pub label: String,
    /// It is encrypted with this passphrase.
    pub passphrase: Option<String>,
    /// The numbers of the user and the group whose volume it is.
    pub owner: (u32, u32),
}

impl Wanted {
    /// Returns what is wrong with it.
    pub fn check(&self) -> Result<(), String> {
        let label = self.label.trim();
        let is_short = match self.format {
            Format::ExFat | Format::Fat => label.chars().count() <= 11,
            Format::Ext3 => label.len() <= 16,
        };
        let has_strange = |label: &str| {
            label.contains(|it: char| it.is_control() || "*?.,;:/\\|+=<>[]\"".contains(it))
        };
        if !is_short {
            return Err(tr!("The name is too long.").into());
        }
        if has_strange(label) || label.starts_with('-') {
            return Err(tr!("The name can have letters, digits, and spaces.").into());
        }
        if self.passphrase.as_ref().is_some_and(|it| it.chars().count() < 8) {
            return Err(tr!("A passphrase needs at least 8 letters.").into());
        }
        Ok(())
    }

    /// The word of `parted` for it.
    fn word(&self) -> &'static str {
        match self.format {
            _ if self.passphrase.is_some() => "ext4",
            Format::ExFat => "exfat",
            Format::Fat => "fat32",
            Format::Ext3 => "ext3",
        }
    }

    /// Makes the file system, and what encrypts it.
    fn steps(&self, path: &str) -> Vec<Step> {
        // The kernel gives this name to what is seen through the encryption.
        const NAME: &str = "disks-new";
        let label = self.label.trim();
        let make = |path: &str| match self.format {
            Format::ExFat => Step::new(["mkfs.exfat", "-L", label, path]),
            Format::Fat => {
                Step::new(["mkfs.vfat", "-F", "32", "-n", &label.to_uppercase(), path])
            }
            Format::Ext3 => {
                let owner = format!("root_owner={}:{}", self.owner.0, self.owner.1);
                Step::new(["mkfs.ext3", "-L", label, "-m", "0", "-E", &owner, path])
            }
        };
        let Some(passphrase) = &self.passphrase else {
            return vec![make(path)];
        };
        let typed = || format!("{passphrase}\n");
        vec![
            Step::new(["cryptsetup", "-q", "luksFormat", path]).with(typed()),
            Step::new(["cryptsetup", "open", path, NAME]).with(typed()),
            make(&format!("/dev/mapper/{NAME}")),
            Step::new(["cryptsetup", "close", NAME]),
        ]
    }
}

/// Closes all of a partition that is open.
fn close(part: &Part) -> Vec<Step> {
    let mut steps = Vec::new();
    if let Some(place) = part.open_place() {
        steps.push(Step::new(["umount", place]));
    }
    if let Some(inside) = &part.inside {
        steps.push(Step::new(["cryptsetup", "close", mapped(inside)]));
    }
    steps
}

fn mapped(inside: &Part) -> &str {
    inside.path.rsplit('/').next().unwrap_or_default()
}

/// What to say before everything on something is lost.
fn loss(what: &str, size: &str) -> String {
    tr!("Everything on {} ({}) will be lost, and nothing can bring it back.", what, size)
}

pub fn format(part: &Part, wanted: &Wanted, size: &str) -> Change {
    let mut steps = close(part);
    steps.extend(wanted.steps(&part.path));
    Change::new(tr!("Format {}", part.name), steps)
        .warning(loss(&part.title(), size))
        .proof(&*part.name)
}

/// A new table, with one partition that takes all of the disk.
pub fn erase(drive: &Drive, wanted: &Wanted, size: &str) -> Change {
    let mut steps: Vec<Step> = drive.parts.iter().flat_map(close).collect();
    let word = wanted.word();
    steps.push(Step::new(["parted", "-s", &drive.path, "mklabel", "gpt"]));
    let name = partition_name(wanted);
    let make = ["parted", "-s", &drive.path, "mkpart", &name, word, "1MiB", "100%"];
    steps.push(Step::new(make));
    steps.extend(wanted.steps(&drive.partition_path(1)));
    Change::new(tr!("Erase {}", drive.name), steps)
        .warning(loss(&drive.title(), size))
        .proof(&*drive.name)
}

fn partition_name(wanted: &Wanted) -> String {
    match wanted.label.trim() {
        "" => "primary".into(),
        label => label.into(),
    }
}

/// A partition in a free place of a disk, which may still have no table.
pub fn add(drive: &Drive, (from, to): (u64, u64), size: u64, wanted: &Wanted) -> Change {
    let mut steps = Vec::new();
    if drive.table.is_empty() {
        steps.push(Step::new(["parted", "-s", &drive.path, "mklabel", "gpt"]));
    }
    let from = from.max(MEBIBYTE);
    // The last sector belongs to it. Without a table, there has to be room for one.
    let last = to.min(drive.size - MEBIBYTE);
    let last = from.saturating_add(size).min(last) / MEBIBYTE * MEBIBYTE / 512 - 1;
    let ends = [format!("{}s", from / 512), format!("{last}s")];
    let name = match &*drive.table {
        "dos" => "primary".into(),
        _ => partition_name(wanted),
    };
    let [start, end] = &ends;
    let make = ["parted", "-s", &drive.path, "mkpart", &name, wanted.word(), start, end];
    steps.push(Step::new(make));
    steps.extend(wanted.steps(&drive.partition_path(drive.next_number())));
    Change::new(tr!("Make a partition on {}", drive.name), steps)
}

pub fn remove(drive: &Drive, part: &Part, size: &str) -> Change {
    let mut steps = close(part);
    let number = part.number.unwrap_or(0).to_string();
    steps.push(Step::new(["parted", "-s", &drive.path, "rm", &number]));
    Change::new(tr!("Delete {}", part.name), steps)
        .warning(loss(&part.title(), size))
        .proof(&*part.name)
}

/// Opens a volume of a disk that stays in the computer.
pub fn open(part: &Part, owner: (u32, u32)) -> Change {
    let shown = part.inside.as_deref().unwrap_or(part);
    let place = format!("/mnt/{}", part.name);
    let owner = format!("nosuid,nodev,uid={},gid={}", owner.0, owner.1);
    let options = match &*shown.kind {
        "vfat" | "exfat" | "ntfs" => &*owner,
        _ => "nosuid,nodev",
    };
    let steps = [
        Step::new(["mkdir", "-p", &place]),
        Step::new(["mount", "-o", options, &shown.path, &place]),
    ];
    Change::new(tr!("Open {}", part.title()), steps)
}

pub fn shut(part: &Part) -> Change {
    Change::new(tr!("Close {}", part.title()), close(part))
}

/// Opens an encrypted partition, and the volume inside.
pub fn unlock(part: &Part, passphrase: &str, owner: (u32, u32)) -> Change {
    let name = format!("open-{}", part.name);
    let place = format!("/mnt/{}", part.name);
    let device = format!("/dev/mapper/{name}");
    // Only `mount` finds out what is inside, and not all volumes can belong to somebody.
    let options = format!("nosuid,nodev,uid={},gid={}", owner.0, owner.1);
    let mount = format!(
        "mount -o {options} {device} {place} 2> /dev/null || mount -o nosuid,nodev {device} {place}"
    );
    let steps = [
        Step::new(["cryptsetup", "open", &part.path, &name]).with(format!("{passphrase}\n")),
        Step::new(["mkdir", "-p", &place]),
        Step::new(["sh", "-c", &mount]),
    ];
    Change::new(tr!("Unlock {}", part.name), steps)
}

/// Whether there is a program that checks this kind of volume.
pub fn can_check(part: &Part) -> bool {
    let shown = part.inside.as_deref().unwrap_or(part);
    matches!(&*shown.kind, "vfat" | "exfat" | "ext2" | "ext3" | "ext4")
}

/// The last thing that a check says about a volume with damage.
pub const DAMAGED: &str = "DAMAGED";

pub fn check(part: &Part) -> Change {
    // Four says that there is damage left.
    let end = format!("{{ [ $? -eq 4 ] && echo {DAMAGED}; }}");
    let title = tr!("Check {}", part.title());
    Change::new(title, look_through(part, "-n", &end)).with_answer()
}

pub fn repair(part: &Part) -> Change {
    // One says that everything was repaired.
    let title = tr!("Repair {}", part.title());
    Change::new(title, look_through(part, "-y", "[ $? -eq 1 ]"))
}

fn look_through(part: &Part, how: &str, end: &str) -> Vec<Step> {
    let shown = part.inside.as_deref().unwrap_or(part);
    let mut steps = Vec::new();
    if let Some(place) = part.open_place() {
        steps.push(Step::new(["umount", place]));
    }
    let program = match &*shown.kind {
        "vfat" => "fsck.fat",
        "exfat" => "fsck.exfat",
        _ => "fsck.ext2",
    };
    let command = format!("{program} {how} {} || {end}", shown.path);
    steps.push(Step::new(["sh", "-c", &command]));
    steps
}

/// Writes the image of a system to a stick.
pub fn write_image(drive: &Drive, image: &str, size: &str) -> Change {
    let mut steps: Vec<Step> = drive.parts.iter().flat_map(close).collect();
    let (from, to) = (format!("if={image}"), format!("of={}", drive.path));
    let words = ["dd", &from, &to, "bs=4M", "conv=fsync", "status=progress"];
    steps.push(Step::new(words));
    Change::new(tr!("Write an image to {}", drive.name), steps)
        .warning(loss(&drive.title(), size))
        .proof(&*drive.name)
}

/// Copies all of a disk into a file.
pub fn save_image(drive: &Drive, image: &str, owner: (u32, u32)) -> Change {
    let (from, to) = (format!("if={}", drive.path), format!("of={image}"));
    let owner = format!("{}:{}", owner.0, owner.1);
    let steps = [
        Step::new(["dd", &from, &to, "bs=4M", "conv=fsync", "status=progress"]),
        Step::new(["chown", &owner, image]),
    ];
    Change::new(tr!("Save {} as an image", drive.name), steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = r#"KNAME="sda" PKNAME="" PATH="/dev/sda" TYPE="disk" SIZE="1073741824" PARTN="" START="" FSTYPE="" MOUNTPOINT="" PTTYPE="gpt" PARTLABEL="" RO="0" MODEL="SSD \x22fast\x22" TRAN="sata"
KNAME="sda1" PKNAME="sda" PATH="/dev/sda1" TYPE="part" SIZE="104857600" PARTN="1" START="2048" FSTYPE="ext2" LABEL="" MOUNTPOINT="/" FSSIZE="100000" FSUSED="40000" PTTYPE="gpt" PARTTYPENAME="Linux filesystem" PARTLABEL="" RO="0" MODEL="" TRAN="sata"
KNAME="sda3" PKNAME="sda" PATH="/dev/sda3" TYPE="part" SIZE="104857600" PARTN="3" START="1024000" FSTYPE="crypto_LUKS" LABEL="" MOUNTPOINT="" PTTYPE="gpt" PARTLABEL="secrets" RO="0" MODEL="" TRAN="sata"
KNAME="dm-0" PKNAME="sda3" PATH="/dev/mapper/open-sda3" TYPE="crypt" SIZE="104000000" FSTYPE="ext3" LABEL="Letters" MOUNTPOINT="/mnt/sda3" TRAN=""
KNAME="sdb" PKNAME="" PATH="/dev/sdb" TYPE="disk" SIZE="8000000000" FSTYPE="vfat" FSVER="FAT32" LABEL="PHOTOS" MOUNTPOINT="/media/alice/PHOTOS" PTTYPE="" RO="0" MODEL="Stick" TRAN="usb"
KNAME="nvme0n1" PKNAME="" PATH="/dev/nvme0n1" TYPE="disk" SIZE="8000000000" FSTYPE="" PTTYPE="" RO="1" MODEL="" TRAN="nvme"
"#;

    #[test]
    fn disks_are_understood() {
        let drives = parse(TEXT);
        assert_eq!(drives.len(), 3);
        let [ssd, stick, empty] = &drives[..] else { unreachable!() };
        assert_eq!(ssd.title(), "SSD \"fast\"");
        assert!(ssd.is_of_system() && !ssd.is_removable());
        assert_eq!(ssd.parts[0].space, Some((100_000, 40_000)));
        let secret = &ssd.parts[1];
        assert_eq!((secret.title(), secret.open_place()), ("Letters".into(), Some("/mnt/sda3")));
        assert_eq!(
            ssd.pieces(),
            [
                Piece::Part(0),
                Piece::Free(105_906_176, 524_288_000),
                Piece::Part(1),
                Piece::Free(629_145_600, 1_072_693_248),
            ]
        );
        assert!(stick.is_removable() && !stick.is_of_system());
        assert_eq!(stick.pieces(), [Piece::Part(0)]);
        assert_eq!((stick.parts[0].number, stick.parts[0].kind_name()), (None, "FAT32".into()));
        assert_eq!(empty.pieces(), [Piece::Free(0, 8_000_000_000)]);
        assert_eq!(empty.partition_path(2), "/dev/nvme0n1p2");
    }

    #[test]
    fn commands_do_what_was_asked() {
        let drives = parse(TEXT);
        let (ssd, stick) = (&drives[0], &drives[1]);
        let wanted = Wanted { label: " My stick ".into(), ..Wanted::default() };
        let change = erase(stick, &wanted, "8 GB");
        assert_eq!(
            change.commands(),
            "umount /media/alice/PHOTOS\n\
             parted -s /dev/sdb mklabel gpt\n\
             parted -s /dev/sdb mkpart My stick exfat 1MiB 100%\n\
             mkfs.exfat -L My stick /dev/sdb1"
        );
        assert_eq!(change.proof.as_deref(), Some("sdb"));
        // The number that is free in between is used first.
        let wanted = Wanted {
            format: Format::Ext3,
            passphrase: Some("long enough".into()),
            owner: (1000, 1000),
            ..Wanted::default()
        };
        let change = add(ssd, (105_906_176, 524_288_000), 200 << 20, &wanted);
        let commands = change.commands();
        assert!(commands.starts_with("parted -s /dev/sda mkpart primary ext4 206848s 616447s\n"));
        assert!(commands.contains("cryptsetup -q luksFormat /dev/sda2\n"), "{commands}");
        assert!(!commands.contains("long enough"), "passphrases are not shown");
        assert!(change.steps[1].input == "long enough\n" && change.proof.is_none());
        assert_eq!(
            remove(ssd, &ssd.parts[1], "").commands(),
            "umount /mnt/sda3\ncryptsetup close open-sda3\nparted -s /dev/sda rm 3"
        );
        assert_eq!(
            repair(&stick.parts[0]).commands(),
            "umount /media/alice/PHOTOS\nsh -c fsck.fat -y /dev/sdb || [ $? -eq 1 ]"
        );
    }

    #[test]
    fn names_and_passphrases_are_checked() {
        let wanted = |label: &str, format| Wanted { label: label.into(), format, ..Wanted::default() };
        assert!(wanted("Año nuevo", Format::ExFat).check().is_ok());
        assert!(wanted("", Format::Fat).check().is_ok());
        for label in ["much too long", "a/b", "-n", "a\nb"] {
            assert!(wanted(label, Format::ExFat).check().is_err(), "{label}");
        }
        assert!(wanted("much too long", Format::Ext3).check().is_ok());
        let secret = Wanted { passphrase: Some("short".into()), ..Wanted::default() };
        assert!(secret.check().is_err());
    }
}
