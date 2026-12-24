//! Installs Ristux on the computer's disk, and erases what was there.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use ristux_userland::{
    accounts::{self, Shadow},
    disk_install::{self, Source},
    installer_support as inst, sys,
};

const USAGE: &[u8] = b"usage: ristux-install [--erase=DISK] [--hostname=NAME] [--user=NAME]
       [--root-password=TEXT] [--user-password=TEXT]
Asks for everything that is not given. --erase=sda erases that disk without asking.
";

/// Where the new system is mounted during the installation.
const TARGET: &[u8] = b"/mnt";

#[derive(Default)]
struct Options<'a> {
    erase: Option<&'a [u8]>,
    hostname: Option<&'a [u8]>,
    username: Option<&'a [u8]>,
    root_password: Option<&'a [u8]>,
    user_password: Option<&'a [u8]>,
}

struct Config {
    hostname: Vec<u8>,
    username: Vec<u8>,
    root_password: Vec<u8>,
    user_password: Vec<u8>,
}

fn main(args: &[&[u8]]) -> i32 {
    let Some(options) = parse_options(&args[1..]) else {
        inst::eprint(USAGE);
        return 2;
    };
    match run(&options) {
        Ok(()) => 0,
        Err(message) => {
            inst::eprint(b"\nristux-install: ");
            inst::eprint(message.as_bytes());
            inst::eprint(b"\n");
            1
        }
    }
}

fn run(options: &Options) -> Result<(), &'static str> {
    // A running system would destroy itself.
    if !boot_parameters().any(|part| part == b"ristux.mode=install") {
        return Err("start the computer from the installer to install Ristux");
    }
    let disks = inst::disks();
    if disks.is_empty() {
        return Err("no disk was found");
    }

    inst::print(b"\nRistux installer\n\nDisks of this computer:\n");
    for disk in &disks {
        inst::print_disk(disk);
    }
    inst::print(
        b"\nRistux will use a whole disk. Nothing is written before the last question.\n\n",
    );
    let config = collect_config(options);
    let name = choose_disk(&disks, options)?;
    let (path, disk) = inst::open_disk(name, inst::O_RDWR).ok_or("the disk cannot be opened")?;

    write_system(disk)?;
    if !inst::refresh_partitions(disk) {
        return Err("the new partitions were not found");
    }
    let root = inst::partition_path(&path, disk_install::ROOT_PARTITION);
    if !inst::enter_filesystem(&root, TARGET) {
        return Err("the new root filesystem does not work");
    }
    if !write_onboarding(&config) || !write_boot_menu() {
        return Err("the settings could not be saved");
    }
    if !inst::leave_filesystem(TARGET) {
        return Err("the new root filesystem could not be saved");
    }
    if sys::fsync(disk) < 0 {
        return Err("the disk did not confirm that it saved everything");
    }
    let _ = sys::close(disk);

    inst::print(b"\nInstallation complete. Remove the installer and press Enter to restart.\n");
    if options.erase.is_none() {
        let _ = inst::read_line();
        let _ = sys::reboot(sys::LINUX_REBOOT_CMD_RESTART);
    }
    Ok(())
}

fn parse_options<'a>(args: &[&'a [u8]]) -> Option<Options<'a>> {
    let mut options = Options::default();
    for arg in args {
        let split = arg.iter().position(|byte| *byte == b'=')?;
        let value = Some(&arg[split + 1..]);
        match &arg[..split] {
            b"--erase" => options.erase = value,
            b"--hostname" => options.hostname = value,
            b"--user" => options.username = value,
            b"--root-password" => options.root_password = value,
            b"--user-password" => options.user_password = value,
            _ => return None,
        }
    }
    Some(options)
}

/// The words of the kernel command line.
fn boot_parameters() -> impl Iterator<Item = Vec<u8>> {
    let line = inst::read_file(b"/proc/cmdline").unwrap_or_default();
    line.split(|byte| byte.is_ascii_whitespace())
        .map(Vec::from)
        .collect::<Vec<_>>()
        .into_iter()
}

fn collect_config(options: &Options) -> Config {
    let hostname = match options.hostname {
        Some(hostname) if inst::valid_hostname(hostname) => hostname.to_vec(),
        _ => loop {
            let hostname = inst::prompt_line(b"Hostname", b"ristux");
            if inst::valid_hostname(&hostname) {
                break hostname;
            }
            inst::print(b"Use letters, digits, and hyphens only.\n");
        },
    };
    let username = match options.username {
        Some(username) if inst::valid_username(username) => username.to_vec(),
        _ => loop {
            let username = inst::prompt_line(b"Regular username", b"alice");
            if inst::valid_username(&username) && username != b"root" {
                break username;
            }
            inst::print(b"Use a non-root name with letters, digits, '_' or '-'.\n");
        },
    };
    let root_password = match options.root_password {
        Some(password) => password.to_vec(),
        None => inst::prompt_password(b"Root password: "),
    };
    let user_password = match options.user_password {
        Some(password) => password.to_vec(),
        None => inst::prompt_password(b"User password: "),
    };
    Config {
        hostname,
        username,
        root_password,
        user_password,
    }
}

/// Asks for the name of a disk, which nobody types by accident, and returns it.
fn choose_disk<'a>(disks: &'a [inst::Disk], options: &Options) -> Result<&'a [u8], &'static str> {
    let answer = match options.erase {
        Some(name) => Vec::from(name),
        None => {
            inst::print(b"\nThis erases EVERYTHING on a disk, including other systems.\nType ");
            for (index, disk) in disks.iter().enumerate() {
                inst::print(if index == 0 { b"" } else { b" or " });
                inst::print(&disk.name);
            }
            inst::print(b" to erase it, or anything else to cancel: ");
            inst::read_line().unwrap_or_default()
        }
    };
    disks
        .iter()
        .map(|disk| &disk.name[..])
        .find(|name| *name == answer)
        .ok_or("cancelled; nothing was changed")
}

struct Files {
    disk: i32,
    esp: i32,
    root: i32,
    percent: u64,
}

impl disk_install::Disk for Files {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), &'static str> {
        if sys::lseek(self.disk, offset as usize, inst::SEEK_SET) < 0
            || !inst::write_all(self.disk, data)
        {
            return Err("the disk reported an error while writing");
        }
        Ok(())
    }

    fn read(&mut self, from: Source, offset: u64, buffer: &mut [u8]) -> Result<(), &'static str> {
        const FAILED: &str = "the installer files are incomplete";
        let fd = match from {
            Source::Esp => self.esp,
            Source::Root => self.root,
        };
        if sys::lseek(fd, offset as usize, inst::SEEK_SET) < 0 {
            return Err(FAILED);
        }
        let mut done = 0;
        while done < buffer.len() {
            let count = sys::read(fd, &mut buffer[done..]);
            if count <= 0 {
                return Err(FAILED);
            }
            done += count as usize;
        }
        Ok(())
    }

    fn progress(&mut self, done: u64, total: u64) {
        let percent = done * 100 / total.max(1);
        if percent != self.percent {
            self.percent = percent;
            inst::print(b"\rCopying the system: ");
            inst::print_dec(percent);
            inst::print(b"%");
        }
    }
}

fn write_system(disk: i32) -> Result<(), &'static str> {
    const MISSING: &str = "this installer has no system to install";
    let mut files = Files {
        disk,
        esp: inst::open(b"/install/esp.img", inst::O_RDONLY).ok_or(MISSING)?,
        root: inst::open(b"/install/root.img", inst::O_RDONLY).ok_or(MISSING)?,
        percent: u64::MAX,
    };
    let esp_bytes = sys::lseek(files.esp, 0, inst::SEEK_END);
    let images = disk_install::BootImages {
        bios_boot_sector: &inst::read_file(b"/install/grub-boot.img").ok_or(MISSING)?,
        bios_core: &inst::read_file(b"/install/grub-core.img").ok_or(MISSING)?,
        esp_bytes: u64::try_from(esp_bytes).map_err(|_| MISSING)?,
    };
    let mut random = [0; disk_install::RANDOM_BYTES];
    if !inst::fill_random(&mut random) {
        return Err("no random numbers are available");
    }
    let disk_bytes = inst::block_size_bytes(disk).ok_or("the size of the disk is unknown")?;
    inst::print(b"\n");
    let result = disk_install::install(&mut files, disk_bytes, &images, &random);
    inst::print(b"\n");
    result
}

/// Keeps the keyboard layout that the passwords were typed with.
fn write_boot_menu() -> bool {
    let mut options = Vec::new();
    for part in boot_parameters() {
        if part.starts_with(b"kbd=") || part.starts_with(b"keyboard=") {
            options.push(b' ');
            options.extend_from_slice(&part);
        }
    }
    let mut menu = Vec::new();
    menu.extend_from_slice(b"set timeout=0\n\nmenuentry \"Ristux\" {\n");
    menu.extend_from_slice(b"    multiboot2 /boot/ristux.elf root=PARTUUID=$ristux_root");
    menu.extend_from_slice(&options);
    menu.extend_from_slice(b"\n    module2 /boot/initrd.bin initrd\n}\n");
    options.is_empty() || inst::write_file(b"boot/grub/grub.cfg", &menu, 0o644)
}

/// Writes the settings into the new system, which is the current directory.
fn write_onboarding(config: &Config) -> bool {
    let (Some(root_hash), Some(user_hash)) = (
        accounts::hash_password(&config.root_password),
        accounts::hash_password(&config.user_password),
    ) else {
        return false;
    };

    let mut hostname = config.hostname.clone();
    hostname.push(b'\n');
    if !inst::write_file(b"etc/hostname", &hostname, 0o644) {
        return false;
    }
    let _ = sys::sethostname(config.hostname.as_ptr(), config.hostname.len());

    let mut passwd = Vec::new();
    passwd.extend_from_slice(b"root:x:0:0:root:/root:/bin/bash\n");
    passwd.extend_from_slice(&config.username);
    passwd.extend_from_slice(b":x:1000:1000:");
    passwd.extend_from_slice(&config.username);
    passwd.extend_from_slice(b":/home/");
    passwd.extend_from_slice(&config.username);
    passwd.extend_from_slice(b":/bin/bash\n");
    if !inst::write_file(b"etc/passwd", &passwd, 0o644) {
        return false;
    }

    let mut group = Vec::new();
    group.extend_from_slice(b"root:x:0:\n");
    group.extend_from_slice(&config.username);
    group.extend_from_slice(b":x:1000:\n");
    group.extend_from_slice(b"shadow:x:42:\n");
    // The first user may use `sudo`.
    group.extend_from_slice(b"sudo:x:27:");
    group.extend_from_slice(&config.username);
    group.extend_from_slice(b"\naudio:x:29:");
    group.extend_from_slice(&config.username);
    group.push(b'\n');
    if !inst::write_file(b"etc/group", &group, 0o644) {
        return false;
    }

    let mut shadow = Vec::new();
    for (name, hash) in [(&b"root"[..], root_hash), (&config.username, user_hash)] {
        shadow.extend_from_slice(&Shadow::new(name, hash).line());
        shadow.push(b'\n');
    }
    if !accounts::write_account_file(b"etc/shadow", &shadow) {
        return false;
    }

    // The sample user of the live system does not exist here.
    let _ = sys::unlink(b"home/alice/.profile\0".as_ptr());
    let _ = sys::rmdir(b"home/alice\0".as_ptr());
    let _ = inst::mkdir(b"home", 0o755);
    let home = inst::path_with_name(b"home", &config.username);
    let _ = inst::mkdir(&home, 0o750);
    let _ = inst::chown(&home, 1000, 1000);
    let profile = inst::path_with_name(&home, b".profile");
    let mut profile_data = Vec::new();
    profile_data.extend_from_slice(b"# Ristux user profile\nexport user_profile=profile-");
    profile_data.extend_from_slice(&config.username);
    profile_data.extend_from_slice(b"\n");
    if !inst::write_file(&profile, &profile_data, 0o644) {
        return false;
    }
    let _ = inst::chown(&profile, 1000, 1000);
    true
}

ristux_userland::program_main!(main);
