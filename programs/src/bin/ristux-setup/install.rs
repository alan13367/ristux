//! Puts the system on a disk, and makes it that of its user.

use ristux_language::tr;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    ops::Range,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, symlink},
            process::CommandExt,
        },
    },
    path::Path,
    process::{Command, Stdio},
};

use ristux_luks::{self as luks, Derivation, Header, Storage, Volume};
use ristux_programs::{
    boot_entries::{self, Entry, Menu, Partition},
    describe, disks, ext2,
};

use crate::{
    computer::{self, Disk},
    disk_install::{self, BootImages, Installed, RANDOM_BYTES, Source, TABLE_BYTES},
    zones,
};

/// GRUB, for the disk that it goes to.
const BOOT_FILES: &str = "/usr/lib/ristux-setup";
const MOUNT_POINT: &str = "/tmp/ristux-setup";
const BOOT_MOUNT_POINT: &str = "/tmp/ristux-setup/boot";
/// What an encrypted disk is called while the system goes there.
const OPENED: &str = "ristux-setup";
/// The user of the system that is only tried.
const SAMPLE_USER: &str = "alice";
/// The package with what only a system on installation media needs.
const LIVE: &str = "live";

/// Where GRUB is on its partition. Firmware also looks there without an entry in its menu.
const LOADER: &str = r"\EFI\BOOT\BOOTX64.EFI";
const NAME: &str = "Ristux";

const MAKE_READ_ONLY: libc::c_ulong = 0x125d;
const READ_PARTITIONS: libc::c_ulong = 0x125f;

#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// Two letters.
    pub language: String,
    pub keyboard: String,
    /// Such as `Europe/Madrid`.
    pub zone: String,
    /// Such as `sda`.
    pub disk: String,
    /// Where on the disk in sectors, or None to erase all of it.
    pub space: Option<Range<u64>>,
    pub user: String,
    pub host: String,
    pub password: String,
    /// Whether the desktop comes first, and not the terminal.
    pub has_desktop: bool,
    /// Encrypts the disk, if there is one.
    pub passphrase: String,
}

type Result<T = ()> = std::result::Result<T, String>;

fn failed(what: &'static str) -> impl Fn(io::Error) -> String {
    move |err| format!("{what}: {}", describe(&err))
}

/// Names of users and computers may have small letters, digits, and hyphens, and users also `_`.
pub fn is_user_name(name: &str) -> bool {
    let is_valid = |byte: u8| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-');
    let starts_well = name.starts_with(|start: char| start.is_ascii_lowercase() || start == '_');
    starts_well && name.len() <= 32 && name.bytes().all(is_valid)
}

pub fn is_host_name(name: &str) -> bool {
    let is_valid = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    (1..=63).contains(&name.len())
        && name.bytes().all(is_valid)
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// The system in memory as it was made, whatever has happened since then.
fn image() -> Result<File> {
    let all = disks::all().map_err(failed(tr!("cannot list the disks")))?;
    let is_it =
        |device: &&disks::Device| device.bus == "memory" && device.model == "System to install";
    let found = all
        .iter()
        .find(is_it)
        .ok_or("this computer was not started from the installer")?;
    File::open(found.path()).map_err(failed(tr!("cannot read the system to install")))
}

/// How much the system needs on a disk.
pub fn needed_bytes() -> u64 {
    let image = disks::all().unwrap_or_default();
    let largest = image.iter().filter(|device| device.bus == "memory");
    let sectors = largest.map(|device| device.sectors).max().unwrap_or(0);
    // GRUB and its partitions, and the first files of the user.
    sectors * 512 + (512 << 20)
}

/// Whether this computer can encrypt a disk.
pub fn can_encrypt() -> bool {
    let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let flags = text.lines().find(|line| line.starts_with("flags"));
    flags.is_some_and(|flags| flags.split_whitespace().any(|flag| flag == "aes"))
}

/// A partition that is not in the table of the disk yet.
struct Part<'a> {
    disk: &'a File,
    start: u64,
}

impl Storage for Part<'_> {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        self.disk.read_exact_at(buffer, self.start + offset)
    }

    fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        self.disk.write_all_at(data, self.start + offset)
    }

    fn sync(&self) -> io::Result<()> {
        self.disk.sync_all()
    }
}

/// The view of an encrypted partition, until this is dropped.
struct Opened(String);

impl Opened {
    fn new(device: &File, volume: &Volume) -> io::Result<Self> {
        luks::open(device, volume, OPENED).map(Self)
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = luks::close(OPENED);
    }
}

/// The root partition of a disk that is encrypted.
struct Vault<'a> {
    passphrase: &'a str,
    /// Once it is known where it goes: the bytes on the disk, and what is encrypted there.
    place: Option<(Range<u64>, File, Opened, Volume)>,
}

struct Files<'a> {
    disk: File,
    vault: Option<Vault<'a>>,
    esp: File,
    image: File,
    report: &'a mut dyn FnMut(u64),
    percent: u64,
}

impl disk_install::Disk for Files<'_> {
    fn write(&mut self, offset: u64, data: &[u8]) -> std::result::Result<(), &'static str> {
        let place = self.vault.as_ref().and_then(|vault| vault.place.as_ref());
        let result = match place {
            Some((range, file, ..)) if range.contains(&offset) => {
                file.write_all_at(data, offset - range.start)
            }
            _ => self.disk.write_all_at(data, offset),
        };
        result.map_err(|_| tr!("the disk reported an error while writing"))
    }

    fn read(
        &mut self,
        from: Source,
        offset: u64,
        buffer: &mut [u8],
    ) -> std::result::Result<(), &'static str> {
        let file = match from {
            Source::Esp => &self.esp,
            Source::Root => &self.image,
        };
        let result = file.read_exact_at(buffer, offset);
        result.map_err(|_| tr!("the installer is incomplete"))
    }

    fn progress(&mut self, done: u64, total: u64) {
        let percent = done * 100 / total.max(1);
        if percent != self.percent {
            self.percent = percent;
            (self.report)(percent);
        }
    }

    fn is_encrypted(&self) -> bool {
        self.vault.is_some()
    }

    fn prepare_root(&mut self, start: u64, bytes: u64) -> std::result::Result<u64, &'static str> {
        let Some(vault) = &mut self.vault else {
            return Ok(bytes);
        };
        let part = Part {
            disk: &self.disk,
            start,
        };
        let made = Derivation::measured(luks::EFFORT).and_then(|derivation| {
            Header::create(&part, bytes, NAME, vault.passphrase.as_bytes(), derivation)
        });
        let (_, mut volume) = made.map_err(|_| tr!("the disk cannot be encrypted"))?;
        // The kernel does not know the partition yet.
        let usable = bytes - volume.start;
        (volume.start, volume.size) = (start + volume.start, Some(usable));
        let opened = Opened::new(&self.disk, &volume);
        let opened = opened.map_err(|_| tr!("the encrypted disk cannot be opened"))?;
        let file = OpenOptions::new().read(true).write(true).open(&opened.0);
        let file = file.map_err(|_| tr!("the encrypted disk cannot be opened"))?;
        volume.start -= start;
        vault.place = Some((start..start + bytes, file, opened, volume));
        Ok(usable)
    }
}

/// Installs the system. `report` hears what happens, and how much of the system is copied.
/// Returns whether the firmware knows the system by its name.
pub fn install(settings: &Settings, report: &mut dyn FnMut(&str, u64)) -> Result<bool> {
    let path = format!("/dev/{}", settings.disk);
    let boot_file = |name: &str| {
        fs::read(Path::new(BOOT_FILES).join(name))
            .map_err(failed(tr!("cannot read the boot loader")))
    };
    let (boot_sector, core) = (boot_file("boot.img")?, boot_file("core.img")?);
    let esp = File::open(Path::new(BOOT_FILES).join("esp.img"))
        .map_err(failed(tr!("cannot read the boot loader")))?;
    let esp_bytes = esp
        .metadata()
        .map_err(failed(tr!("cannot read the boot loader")))?;
    let image = image()?;
    let mut random = [0; RANDOM_BYTES];
    File::open("/dev/urandom")
        .and_then(|file| file.read_exact_at(&mut random, 0))
        .map_err(failed(tr!("there are no random numbers")))?;

    let open = || OpenOptions::new().read(true).write(true).open(&path);
    let disk = open().map_err(failed(tr!("cannot open the disk")))?;
    let bytes = disk_bytes(&settings.disk).ok_or(tr!("the disk is gone"))?;
    // A system that was started from a stick cannot write to disks unless somebody says so.
    let is_read_only: libc::c_int = 0;
    // SAFETY: the request reads one number.
    if unsafe {
        libc::ioctl(
            disk.as_raw_fd(),
            MAKE_READ_ONLY as _,
            &raw const is_read_only,
        )
    } < 0
    {
        return Err(failed(tr!("cannot write to the disk"))(
            io::Error::last_os_error(),
        ));
    }

    let mut report_copy = |percent| report(tr!("Copying the system"), percent * 95 / 100);
    let mut files = Files {
        disk,
        vault: (!settings.passphrase.is_empty()).then_some(Vault {
            passphrase: &settings.passphrase,
            place: None,
        }),
        esp,
        image,
        report: &mut report_copy,
        percent: u64::MAX,
    };
    let images = BootImages {
        bios_boot_sector: &boot_sector,
        bios_core: &core,
        esp_bytes: esp_bytes.len(),
    };
    let installed = match &settings.space {
        None => disk_install::install(&mut files, bytes, &images, &random)?,
        Some(space) => {
            let mut table = vec![0; TABLE_BYTES];
            files
                .disk
                .read_exact_at(&mut table, 0)
                .map_err(failed(tr!("cannot read the disk")))?;
            let (space, esp) = (space.clone(), images.esp_bytes);
            disk_install::install_beside(&mut files, bytes, &table, space, esp, &random)?
        }
    };
    let place = files.vault.and_then(|vault| vault.place);
    let disk = files.disk;
    report(tr!("Saving"), 95);
    // It is opened again with the partition that the kernel knows then.
    let volume = match place {
        Some((_, file, _opened, volume)) => {
            file.sync_all()
                .map_err(failed(tr!("the disk did not save everything")))?;
            Some(volume)
        }
        None => None,
    };
    disk.sync_all()
        .map_err(failed(tr!("the disk did not save everything")))?;
    // SAFETY: the request has no argument.
    if unsafe { libc::ioctl(disk.as_raw_fd(), READ_PARTITIONS as _, 0) } < 0 {
        return Err(failed(tr!("cannot find the new partitions"))(
            io::Error::last_os_error(),
        ));
    }

    report(tr!("Setting up your account"), 97);
    let between = match settings.disk.ends_with(|end: char| end.is_ascii_digit()) {
        true => "p",
        false => "",
    };
    let part = |number: u32| format!("{path}{between}{number}");
    let root = part(installed.root.number);
    let opened = match &volume {
        Some(volume) => {
            let device = File::open(&root).map_err(failed(tr!("cannot open the new system")))?;
            let opened = Opened::new(&device, volume);
            Some(opened.map_err(failed(tr!("cannot open the new system")))?)
        }
        None => None,
    };
    let _ = fs::create_dir(MOUNT_POINT);
    let device = opened.as_ref().map_or(&root, |opened| &opened.0);
    let mounted = Mounted::new(device, MOUNT_POINT)?;
    let boot = match &installed.boot {
        Some(boot) => Some(separate_boot(settings, &part(boot.number), &installed)?),
        None => None,
    };
    let result = personalize(settings, Path::new(MOUNT_POINT));
    boot.map_or(Ok(()), Mounted::end)?;
    mounted.end()?;
    let _ = fs::remove_dir(MOUNT_POINT);
    result?;
    drop(opened);
    report(tr!("Saving"), 99);
    disk.sync_all()
        .map_err(failed(tr!("the disk did not save everything")))?;
    // Without it the system still starts from a disk of its own.
    let has_entry = boot_entries::is_uefi() && add_to_menu(&installed).is_ok();
    report(tr!("Done"), 100);
    Ok(has_entry)
}

/// Makes the firmware start the new system first. Entries of others stay.
fn add_to_menu(installed: &Installed) -> io::Result<()> {
    let partition = Partition {
        number: installed.esp.number,
        start: installed.esp.first,
        sectors: installed.esp.sectors,
        id: installed.esp.id,
    };
    let menu = Menu::open()?;
    // Those of an earlier Ristux whose partition is gone.
    for entry in menu.entries()? {
        let is_ours = entry.name == NAME;
        if is_ours && entry.partition().is_some_and(|old| !exists(&old)) {
            menu.delete(entry.number)?;
        }
    }
    let number = menu.add(Entry::new(NAME, &partition, LOADER))?;
    let mut order = menu.order()?;
    order.insert(0, number);
    menu.set_order(&order)
}

fn exists(partition: &Partition) -> bool {
    let id = boot_entries::guid(&partition.id);
    let disks = disks::all().unwrap_or_default();
    disks.iter().any(|disk| {
        let table = File::open(disk.path())
            .ok()
            .and_then(|file| disks::table(&file));
        table.is_some_and(|table| table.entries.iter().any(|entry| entry.uuid == id))
    })
}

fn disk_bytes(name: &str) -> Option<u64> {
    let all = disks::all().ok()?;
    let disk = all.iter().find(|device| device.name == name)?;
    Some(disk.sectors * 512)
}

/// A volume of the new system, until this is dropped.
struct Mounted(Option<&'static str>);

impl Mounted {
    fn new(device: &str, place: &'static str) -> Result<Self> {
        let mut command = Command::new("mount");
        finish(command.args(["-t", "ext2", device, place]), "")?;
        Ok(Self(Some(place)))
    }

    fn end(mut self) -> Result {
        match self.0.take() {
            Some(place) => finish(Command::new("umount").arg(place), ""),
            None => Ok(()),
        }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(place) = self.0.take() {
            let _ = finish(Command::new("umount").arg(place), "");
        }
    }
}

/// Moves what GRUB needs from the new system to a partition that GRUB can read, and mounts it
/// there. `docs/updates.md` says what is where.
fn separate_boot(settings: &Settings, device: &str, installed: &Installed) -> Result<Mounted> {
    let problem = || failed(tr!("cannot make the partition for the boot loader"));
    let file = OpenOptions::new().read(true).write(true).open(device);
    let disk = file.and_then(ext2::Disk::new).map_err(problem())?;
    let mut uuid = [0; 16];
    File::open("/dev/urandom")
        .and_then(|file| file.read_exact_at(&mut uuid, 0))
        .map_err(problem())?;
    let wanted = ext2::make::Wanted {
        block: Some(4096),
        bytes_per_inode: None,
        label: format!("{NAME} boot"),
        uuid,
        has_journal: false,
        reserved: 0,
        owner: (0, 0),
    };
    ext2::make::make(&disk, &wanted).map_err(problem())?;
    drop(disk);

    let root = Path::new(MOUNT_POINT);
    let version = fs::read_link(root.join("system/current")).map_err(problem())?;
    let mut files = Vec::new();
    for (from, to) in [
        (
            Path::new("boot/grub").to_owned(),
            Path::new("grub").to_owned(),
        ),
        (
            Path::new("system").join(&version).join("boot"),
            Path::new("system").join(&version).join("boot"),
        ),
    ] {
        let entries = fs::read_dir(root.join(&from)).map_err(problem())?;
        for entry in entries.flatten() {
            let data = fs::read(entry.path()).map_err(problem())?;
            files.push((to.join(entry.file_name()), data));
        }
    }
    fs::remove_dir_all(root.join("boot/grub")).map_err(problem())?;
    let mounted = Mounted::new(device, BOOT_MOUNT_POINT)?;
    let place = Path::new(BOOT_MOUNT_POINT);
    for (path, mut data) in files {
        let path = place.join(path);
        if path.ends_with("grub/grubenv") {
            let id = boot_entries::guid(&installed.root.id);
            let more = format!("locked={id}\nkeyboard={}\n", settings.keyboard);
            add_to_menu_settings(&mut data, &more);
        }
        if let Some(above) = path.parent() {
            fs::create_dir_all(above).map_err(problem())?;
        }
        fs::write(&path, data).map_err(problem())?;
    }
    // GRUB sees `/boot/grub` on both kinds of disks.
    symlink(".", place.join("boot")).map_err(problem())?;
    Ok(mounted)
}

/// The file has a fixed size, and `#` where nothing is.
fn add_to_menu_settings(data: &mut Vec<u8>, more: &str) {
    let len = data.len();
    let end = data.iter().rposition(|byte| *byte != b'#');
    data.truncate(end.map_or(0, |end| end + 1));
    data.extend(more.as_bytes());
    data.resize(len.max(data.len()), b'#');
}

/// Whether the computer still has Windows after the installation.
fn keeps_windows(settings: &Settings) -> bool {
    let is_erased = |disk: &Disk| disk.name == settings.disk && settings.space.is_none();
    let has_windows = |disk: &Disk| disk.systems.iter().any(|name| name == "Windows");
    computer::disks()
        .iter()
        .any(|disk| has_windows(disk) && !is_erased(disk))
}

/// Makes the copy the system of its user, with its own commands.
fn personalize(settings: &Settings, root: &Path) -> Result {
    let write = |path: &str, text: String| {
        fs::write(root.join(path), text).map_err(failed(tr!("cannot save the settings")))
    };
    write("etc/hostname", format!("{}\n", settings.host))?;
    let hosts = fs::read_to_string(root.join("etc/hosts")).unwrap_or_default();
    write(
        "etc/hosts",
        ristux_programs::hosts_with_own_name(&hosts, &settings.host),
    )?;
    if let Some(language) = ristux_language::find(&settings.language) {
        write("etc/locale.conf", format!("LANG={}\n", language.locale))?;
    }
    write(
        "etc/vconsole.conf",
        format!("KEYMAP={}\n", settings.keyboard),
    )?;
    fs::create_dir_all(root.join("etc/ristux")).map_err(failed(tr!("cannot save the settings")))?;
    let first = if settings.has_desktop {
        "desktop"
    } else {
        "terminal"
    };
    write(
        "etc/ristux/system.conf",
        format!("# What comes first after the start: desktop or terminal.\nstart = {first}\n"),
    )?;
    if keeps_windows(settings) {
        // It wants the clock of the computer to have the local time. See `timedatectl`.
        write("etc/adjtime", "0.0 0 0.0\n0\nLOCAL\n".to_owned())?;
    }
    run(root, &["pkg", "remove", LIVE], "")?;
    let clock = root.join("etc/localtime");
    fs::remove_file(&clock)
        .and_then(|()| symlink(Path::new(zones::DIRECTORY).join(&settings.zone), &clock))
        .map_err(failed(tr!("cannot set the time zone")))?;
    run(root, &["userdel", "-r", SAMPLE_USER], "")?;
    run(
        root,
        &["useradd", "-m", "-G", "adm,sudo,audio", &settings.user],
        "",
    )?;
    let password = format!("{0}\n{0}\n", settings.password);
    run(root, &["passwd", &settings.user], &password)?;
    // The first user has `sudo`, so nobody needs another password.
    run(root, &["passwd", "-l", "root"], "")
}

/// Runs a command of the new system in it.
fn run(root: &Path, command: &[&str], input: &str) -> Result {
    let root = std::ffi::CString::new(root.as_os_str().as_bytes()).unwrap_or_default();
    let mut process = Command::new(command[0]);
    process
        .args(&command[1..])
        .env_clear()
        .env("PATH", "/bin:/usr/bin");
    // SAFETY: between `fork` and `exec` this only makes two system calls.
    unsafe {
        process.pre_exec(move || {
            if libc::chroot(root.as_ptr()) < 0 || libc::chdir(c"/".as_ptr()) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    finish(&mut process, input)
}

/// Gives a command its input, and waits until it has worked.
fn finish(command: &mut Command, input: &str) -> Result {
    let name = command.get_program().to_string_lossy().into_owned();
    let problem = |detail: &str| tr!("{} did not work: {}", name, detail);
    let failed = |err: io::Error| problem(&describe(&err));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut process = command.spawn().map_err(failed)?;
    if let Some(mut stdin) = process.stdin.take() {
        // One that does not read is not a problem.
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = process.wait_with_output().map_err(failed)?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    Err(problem(
        text.trim().lines().last().unwrap_or(tr!("no reason")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_settings() {
        let mut data = b"# GRUB Environment Block\nsaved=1\n".to_vec();
        data.resize(1024, b'#');
        add_to_menu_settings(&mut data, "locked=x\n");
        assert_eq!(data.len(), 1024);
        assert!(data.starts_with(b"# GRUB Environment Block\nsaved=1\nlocked=x\n#####"));
    }

    #[test]
    fn names() {
        assert!(is_user_name("ana") && is_user_name("ana-2") && is_user_name("_x"));
        assert!(!is_user_name("") && !is_user_name("Ana") && !is_user_name("2ana"));
        assert!(!is_user_name("a:b") && !is_user_name("a b"));
        assert!(is_host_name("Ristux-1") && !is_host_name("-a") && !is_host_name("a.b"));
    }
}
