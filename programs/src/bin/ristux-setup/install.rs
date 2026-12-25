//! Puts the system on a disk, and makes it that of its user.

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

use ristux_programs::{
    boot_entries::{self, Entry, Menu, Partition},
    describe, disks,
};

use crate::{
    computer::{self, Disk},
    disk_install::{self, BootImages, Installed, RANDOM_BYTES, Source, TABLE_BYTES},
    zones,
};

/// GRUB, for the disk that it goes to.
const BOOT_FILES: &str = "/usr/lib/ristux-setup";
const MOUNT_POINT: &str = "/tmp/ristux-setup";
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
}

type Result<T = ()> = std::result::Result<T, String>;

fn failed(what: &str) -> impl Fn(io::Error) -> String {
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
    let all = disks::all().map_err(failed("cannot list the disks"))?;
    let is_it =
        |device: &&disks::Device| device.bus == "memory" && device.model == "System to install";
    let found = all
        .iter()
        .find(is_it)
        .ok_or("this computer was not started from the installer")?;
    File::open(found.path()).map_err(failed("cannot read the system to install"))
}

/// How much the system needs on a disk.
pub fn needed_bytes() -> u64 {
    let image = disks::all().unwrap_or_default();
    let largest = image.iter().filter(|device| device.bus == "memory");
    let sectors = largest.map(|device| device.sectors).max().unwrap_or(0);
    // GRUB and its partitions, and the first files of the user.
    sectors * 512 + (512 << 20)
}

struct Files<'a> {
    disk: File,
    esp: File,
    image: File,
    report: &'a mut dyn FnMut(u64),
    percent: u64,
}

impl disk_install::Disk for Files<'_> {
    fn write(&mut self, offset: u64, data: &[u8]) -> std::result::Result<(), &'static str> {
        let result = self.disk.write_all_at(data, offset);
        result.map_err(|_| "the disk reported an error while writing")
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
        result.map_err(|_| "the installer is incomplete")
    }

    fn progress(&mut self, done: u64, total: u64) {
        let percent = done * 100 / total.max(1);
        if percent != self.percent {
            self.percent = percent;
            (self.report)(percent);
        }
    }
}

/// Installs the system. `report` hears what happens, and how much of the system is copied.
/// Returns whether the firmware knows the system by its name.
pub fn install(settings: &Settings, report: &mut dyn FnMut(&str, u64)) -> Result<bool> {
    let path = format!("/dev/{}", settings.disk);
    let boot_file = |name: &str| {
        fs::read(Path::new(BOOT_FILES).join(name)).map_err(failed("cannot read the boot loader"))
    };
    let (boot_sector, core) = (boot_file("boot.img")?, boot_file("core.img")?);
    let esp = File::open(Path::new(BOOT_FILES).join("esp.img"))
        .map_err(failed("cannot read the boot loader"))?;
    let esp_bytes = esp
        .metadata()
        .map_err(failed("cannot read the boot loader"))?;
    let image = image()?;
    let mut random = [0; RANDOM_BYTES];
    File::open("/dev/urandom")
        .and_then(|file| file.read_exact_at(&mut random, 0))
        .map_err(failed("there are no random numbers"))?;

    let open = || OpenOptions::new().read(true).write(true).open(&path);
    let disk = open().map_err(failed("cannot open the disk"))?;
    let bytes = disk_bytes(&settings.disk).ok_or("the disk is gone")?;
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
        return Err(failed("cannot write to the disk")(
            io::Error::last_os_error(),
        ));
    }

    let mut report_copy = |percent| report("Copying the system", percent * 95 / 100);
    let mut files = Files {
        disk,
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
                .map_err(failed("cannot read the disk"))?;
            let (space, esp) = (space.clone(), images.esp_bytes);
            disk_install::install_beside(&mut files, bytes, &table, space, esp, &random)?
        }
    };
    let disk = files.disk;
    report("Saving", 95);
    disk.sync_all()
        .map_err(failed("the disk did not save everything"))?;
    // SAFETY: the request has no argument.
    if unsafe { libc::ioctl(disk.as_raw_fd(), READ_PARTITIONS as _, 0) } < 0 {
        return Err(failed("cannot find the new partitions")(
            io::Error::last_os_error(),
        ));
    }

    report("Setting up your account", 97);
    let between = match settings.disk.ends_with(|end: char| end.is_ascii_digit()) {
        true => "p",
        false => "",
    };
    let mounted = Mounted::new(&format!("{path}{between}{}", installed.root.number))?;
    let result = personalize(settings, Path::new(MOUNT_POINT));
    mounted.end()?;
    result?;
    report("Saving", 99);
    disk.sync_all()
        .map_err(failed("the disk did not save everything"))?;
    // Without it the system still starts from a disk of its own.
    let has_entry = boot_entries::is_uefi() && add_to_menu(&installed).is_ok();
    report("Done", 100);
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

/// The new system, until this is dropped.
struct Mounted(bool);

impl Mounted {
    fn new(device: &str) -> Result<Self> {
        let _ = fs::create_dir(MOUNT_POINT);
        finish(
            Command::new("mount").args(["-t", "ext2", device, MOUNT_POINT]),
            "",
        )?;
        Ok(Self(true))
    }

    fn end(mut self) -> Result {
        self.0 = false;
        finish(Command::new("umount").arg(MOUNT_POINT), "")?;
        fs::remove_dir(MOUNT_POINT).map_err(failed("cannot close the new system"))
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if self.0 {
            let _ = finish(Command::new("umount").arg(MOUNT_POINT), "");
        }
    }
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
        fs::write(root.join(path), text).map_err(failed("cannot save the settings"))
    };
    write("etc/hostname", format!("{}\n", settings.host))?;
    write(
        "etc/vconsole.conf",
        format!("KEYMAP={}\n", settings.keyboard),
    )?;
    fs::create_dir_all(root.join("etc/ristux")).map_err(failed("cannot save the settings"))?;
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
        .map_err(failed("cannot set the time zone"))?;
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
    let problem = |detail: &str| format!("{name} did not work: {detail}");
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
    Err(problem(text.trim().lines().last().unwrap_or("no reason")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(is_user_name("ana") && is_user_name("ana-2") && is_user_name("_x"));
        assert!(!is_user_name("") && !is_user_name("Ana") && !is_user_name("2ana"));
        assert!(!is_user_name("a:b") && !is_user_name("a b"));
        assert!(is_host_name("Ristux-1") && !is_host_name("-a") && !is_host_name("a.b"));
    }
}
