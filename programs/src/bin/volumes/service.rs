//! `volumes serve`: opens sticks and memory cards for the person at the computer, and closes them
//! again. `ristux-volumes` describes how programs talk to it.
//!
//! Volumes open by themselves only while a program watches, which the panel of the desktop does.
//! They are at `/media/USER/NAME`, belong to that user, and cannot give programs more rights.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt, chown},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use ristux_programs::{
    accounts::Account,
    describe,
    disks::{self, Device},
    fat,
    peer::Peer,
    volumes::{self, Mount, Options},
};
use ristux_volumes::{SOCKET, Volume};

use crate::Outcome;

const MEDIA: &str = "/media";
/// How long a disk that was plugged in gets to show its partitions.
const SETTLE: Duration = Duration::from_millis(300);
/// How often to look without having been told.
const PATIENCE: Duration = Duration::from_secs(5);
const MOST_CLIENTS: usize = 64;
/// What the kernel can open, by the names of `blkid`.
const KNOWN: [&str; 6] = ["vfat", "exfat", "ext2", "ext3", "ext4", "ntfs"];
/// Partitions that belong to a system, and not to a person.
const HIDDEN: [&str; 4] = [
    "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
    "21686148-6449-6e6f-744e-656564454649",
    "e3c9e316-0b5c-4db8-817d-f92df00215ae",
    "de94bba4-06d1-4d40-a16a-bfd50179d6ac",
];

struct Entry {
    volume: Volume,
    /// The file in `/dev`, which is another one after it was plugged in again.
    file: u64,
    /// Nobody has decided yet whether it opens.
    is_new: bool,
    /// Somebody is opening or closing it.
    is_busy: bool,
}

#[derive(Default)]
struct State {
    entries: Vec<Entry>,
    /// Grows with every change.
    version: u64,
    /// The users of the programs that watch. The last one gets what is new.
    watchers: Vec<u32>,
    clients: usize,
}

#[derive(Default)]
struct Service {
    state: Mutex<State>,
    changed: Condvar,
}

fn is_removable(device: &Device) -> bool {
    matches!(device.bus.as_str(), "usb" | "card")
}

/// Whether this is the stick or disc that the computer was started from.
fn is_medium(device: &Device) -> bool {
    let Ok(file) = File::open(device.path()) else {
        return false;
    };
    let Some(volume) = fat::open(file) else {
        return false;
    };
    let names = fat::names(&volume, "");
    ["root.pack", "ristux.elf"]
        .iter()
        .all(|wanted| names.iter().any(|name| name == wanted))
}

/// Finds the volumes that can be taken away.
fn find() -> Vec<(Volume, u64)> {
    let devices = disks::all().unwrap_or_default();
    let mounts = volumes::mounts().unwrap_or_default();
    let of_disk = |device: &Device| device.parent.clone().unwrap_or(device.name.clone());
    // What the system itself is on, or was started from.
    let is_own = |device: &Device| {
        let is_used = mounts.iter().any(|mount| {
            mount.source == device.path() && !Path::new(&mount.target).starts_with(MEDIA)
        });
        is_used || is_medium(device)
    };
    let own: Vec<String> = devices
        .iter()
        .filter(|device| is_removable(device))
        .filter(|device| is_own(device))
        .map(of_disk)
        .collect();
    let mut found = Vec::new();
    for device in devices.iter().filter(|device| is_removable(device)) {
        let is_hidden = || {
            let entry = volumes::entry(&devices, device);
            entry.is_some_and(|entry| HIDDEN.contains(&entry.kind.as_str()))
        };
        let disk = of_disk(device);
        if own.contains(&disk) || is_hidden() {
            continue;
        }
        let Some(content) = volumes::content(device) else {
            continue;
        };
        if matches!(content.kind.as_str(), "swap" | "crypto_LUKS") {
            continue;
        }
        let bytes = device.sectors * 512;
        let title = match content.label.trim() {
            "" => {
                let what = if device.bus == "card" {
                    "card"
                } else {
                    "stick"
                };
                match bytes / 1_000_000_000 {
                    0 => format!("{} MB {what}", bytes / 1_000_000),
                    size => format!("{size} GB {what}"),
                }
            }
            label => label.to_owned(),
        };
        let mount = mounts.iter().find(|mount| mount.source == device.path());
        let volume = Volume {
            name: device.name.clone(),
            disk,
            kind: content.kind,
            bytes,
            title,
            place: mount.map(|mount| PathBuf::from(&mount.target)),
            problem: String::new(),
        };
        let file = fs::metadata(device.path()).map_or(0, |data| data.ino());
        found.push((volume, file));
    }
    found
}

/// A name for a directory that cannot lead anywhere else.
fn directory_name(title: &str) -> String {
    let clean = |letter: char| match letter {
        '/' => '_',
        letter if letter.is_control() => '_',
        letter => letter,
    };
    let name: String = title.chars().map(clean).collect();
    match name.trim().trim_start_matches('.') {
        "" => "stick".to_owned(),
        name => name.to_owned(),
    }
}

/// Makes the directory where a volume will be. The one above belongs to root, so that nobody can
/// put a link in the way.
fn make_place(user: &Account, title: &str) -> io::Result<PathBuf> {
    let above = Path::new(MEDIA).join(&user.name);
    fs::create_dir_all(&above)?;
    chown(&above, Some(0), Some(user.group))?;
    fs::set_permissions(&above, fs::Permissions::from_mode(0o750))?;
    let name = directory_name(title);
    let names = (1..100).map(|number| match number {
        1 => name.clone(),
        _ => format!("{name} {number}"),
    });
    let mounts = volumes::mounts().unwrap_or_default();
    // Whoever unmounts something with a command leaves its directory there.
    let is_left = |place: &Path| {
        let is_used = mounts.iter().any(|mount| Path::new(&mount.target) == place);
        !is_used && fs::read_dir(place).is_ok_and(|mut entries| entries.next().is_none())
    };
    for name in names {
        let place = above.join(&name);
        match fs::create_dir(&place) {
            Ok(()) => return Ok(place),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && is_left(&place) => {
                return Ok(place);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn open(volume: &Volume, user: u32) -> Result<PathBuf, String> {
    if !KNOWN.contains(&volume.kind.as_str()) {
        return Err(format!("{} cannot be opened yet", volume.kind));
    }
    let user = Account::by_id(user).ok_or("this user has no account")?;
    let place = make_place(&user, &volume.title).map_err(|err| describe(&err))?;
    let owner = format!("uid={},gid={},umask=022", user.user, user.group);
    let device = format!("/dev/{}", volume.name);
    let mount = |access| {
        let mut words = vec!["nosuid", "nodev", access];
        if matches!(volume.kind.as_str(), "vfat" | "exfat" | "ntfs") {
            words.push(&owner);
        }
        let options = Options::new(&volume.kind, words);
        volumes::mount(&device, &place.to_string_lossy(), &volume.kind, &options)
    };
    // Some sticks have a switch against writing, and those of other systems can only be read.
    let result = match mount("rw") {
        Err(err) if err.raw_os_error() == Some(libc::EROFS) => mount("ro"),
        result => result,
    };
    match result {
        Ok(()) => Ok(place),
        Err(err) => {
            let _ = fs::remove_dir(&place);
            Err(match err.raw_os_error() {
                Some(libc::EINVAL) => "it is damaged".to_owned(),
                Some(libc::EBUSY) => "it is in use".to_owned(),
                _ => describe(&err),
            })
        }
    }
}

/// The programs that use something below a directory.
fn users_of(place: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for process in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let name = process.file_name().to_string_lossy().into_owned();
        if name.parse::<u32>().is_err() {
            continue;
        }
        let path = process.path();
        let files = fs::read_dir(path.join("fd"))
            .into_iter()
            .flatten()
            .flatten();
        let mut links = ["cwd", "exe", "root"]
            .map(|link| path.join(link))
            .into_iter()
            .chain(files.map(|file| file.path()));
        if links.any(|link| fs::read_link(link).is_ok_and(|target| target.starts_with(place))) {
            let command = fs::read_to_string(path.join("comm")).unwrap_or_default();
            found.push(format!("{} ({name})", command.trim()));
        }
    }
    found
}

fn close(place: &Path) -> Result<(), String> {
    match volumes::unmount(place, false) {
        Ok(()) => {}
        // Somebody else was faster.
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => {}
        Err(err) if err.raw_os_error() == Some(libc::EBUSY) => {
            return Err(match users_of(place).as_slice() {
                [] => "it is in use".to_owned(),
                programs => format!("it is used by {}", programs.join(", ")),
            });
        }
        Err(err) => return Err(describe(&err)),
    }
    remove_place(place);
    Ok(())
}

/// Removes the directory of a volume, which is empty then.
fn remove_place(place: &Path) {
    if place.starts_with(MEDIA) {
        let _ = fs::remove_dir(place);
    }
}

/// Closes volumes whose disk is gone. Without this, their files would only give errors.
fn close_lost(mounts: &[Mount]) {
    for mount in mounts {
        let place = Path::new(&mount.target);
        let is_gone = !Path::new(&mount.source).exists();
        if is_gone && mount.source.starts_with("/dev/") && place.starts_with(MEDIA) {
            eprintln!("{} was pulled out.", mount.source);
            let _ = volumes::unmount(place, true);
            remove_place(place);
        }
    }
}

/// What `lsblk` finds, with a line for each disk and partition.
fn describe_disks() -> Vec<u8> {
    const COLUMNS: &str = "KNAME,PKNAME,PATH,TYPE,SIZE,PARTN,START,FSTYPE,FSVER,LABEL,UUID,\
                           MOUNTPOINT,FSSIZE,FSUSED,PTTYPE,PARTTYPENAME,PARTLABEL,RO,MODEL,TRAN";
    let mut command = Command::new("/bin/lsblk");
    let output = command.args(["-P", "-b", "-o", COLUMNS]).stdin(Stdio::null()).output();
    output.map(|output| output.stdout).unwrap_or_default()
}

impl Service {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state();
        state.version += 1;
        let result = f(&mut state);
        self.changed.notify_all();
        result
    }

    /// Compares what is known with what is there.
    fn refresh(&self, opens: bool) {
        close_lost(&volumes::mounts().unwrap_or_default());
        let found = find();
        let mut state = self.state();
        let before: Vec<Volume> = state.entries.iter().map(|it| it.volume.clone()).collect();
        let mut old: HashMap<(String, u64), Entry> = state
            .entries
            .drain(..)
            .map(|entry| ((entry.volume.name.clone(), entry.file), entry))
            .collect();
        for (mut volume, file) in found {
            let entry = match old.remove(&(volume.name.clone(), file)) {
                // Whoever works on it says how it ends.
                Some(entry) if entry.is_busy => entry,
                Some(entry) => {
                    if volume.place.is_none() {
                        volume.problem.clone_from(&entry.volume.problem);
                    }
                    Entry { volume, ..entry }
                }
                None => Entry {
                    is_new: opens && volume.place.is_none(),
                    volume,
                    file,
                    is_busy: false,
                },
            };
            state.entries.push(entry);
        }
        let after = state.entries.iter().map(|entry| &entry.volume);
        if !after.eq(before.iter()) {
            state.version += 1;
            self.changed.notify_all();
        }
    }

    /// Opens what is new, if there is somebody for whom.
    fn open_new(&self) {
        loop {
            let (name, user) = {
                let mut state = self.state();
                let Some(user) = state.watchers.last().copied() else {
                    return;
                };
                let Some(entry) = state.entries.iter_mut().find(|entry| entry.is_new) else {
                    return;
                };
                entry.is_new = false;
                (entry.volume.name.clone(), user)
            };
            if let Err(problem) = self.open(&name, user) {
                eprintln!("/dev/{name}: {problem}");
            }
        }
    }

    /// Takes a volume to work on it. Only one at a time can.
    fn take(&self, name: &str) -> Result<Volume, String> {
        let mut state = self.state();
        let mut entries = state.entries.iter_mut();
        let entry = entries.find(|entry| entry.volume.name == name);
        let entry = entry.ok_or("there is no such volume")?;
        if entry.is_busy {
            return Err("somebody else is opening or closing it".to_owned());
        }
        entry.is_busy = true;
        entry.is_new = false;
        Ok(entry.volume.clone())
    }

    fn give_back(&self, volume: Volume) {
        self.change(|state| {
            let mut entries = state.entries.iter_mut();
            if let Some(entry) = entries.find(|entry| entry.volume.name == volume.name) {
                entry.is_busy = false;
                entry.volume = volume;
            }
        });
    }

    fn open(&self, name: &str, user: u32) -> Result<PathBuf, String> {
        let mut volume = self.take(name)?;
        let result = match &volume.place {
            Some(place) => Ok(place.clone()),
            None => open(&volume, user),
        };
        volume.place = result.as_ref().ok().cloned();
        volume.problem = result.as_ref().err().cloned().unwrap_or_default();
        self.give_back(volume);
        result
    }

    fn close(&self, name: &str) -> Result<(), String> {
        let mut volume = self.take(name)?;
        let result = match &volume.place {
            Some(place) => close(place),
            None => Ok(()),
        };
        if result.is_ok() {
            volume.place = None;
        }
        self.give_back(volume);
        result
    }

    /// Closes all volumes of a disk.
    fn eject(&self, name: &str) -> Result<(), String> {
        let names: Vec<String> = {
            let state = self.state();
            let volumes = state.entries.iter().map(|entry| &entry.volume);
            let disk = volumes
                .clone()
                .find(|volume| volume.name == name || volume.disk == name)
                .map(|volume| volume.disk.clone())
                .ok_or("there is no such disk")?;
            volumes
                .filter(|volume| volume.disk == disk)
                .map(|volume| volume.name.clone())
                .collect()
        };
        names.iter().try_for_each(|name| self.close(name))
    }

    fn lines(state: &State) -> String {
        let lines = state.entries.iter().map(|it| it.volume.to_line() + "\n");
        lines.collect::<String>() + "\n"
    }

    /// Tells a program of all changes until it ends.
    fn tell(&self, stream: &mut UnixStream) -> io::Result<()> {
        let mut last = None;
        stream.set_nonblocking(true)?;
        loop {
            let text = {
                let mut state = self.state();
                if last == Some(state.version) {
                    let waited = self.changed.wait_timeout(state, PATIENCE);
                    state = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
                let is_new = last.replace(state.version) != Some(state.version);
                is_new.then(|| Self::lines(&state))
            };
            match text {
                // Whoever does not read this is not waited for.
                Some(text) => stream.write_all(text.as_bytes())?,
                None => match stream.read(&mut [0; 64]) {
                    Ok(0) => return Ok(()),
                    Err(err) if err.kind() != io::ErrorKind::WouldBlock => return Err(err),
                    _ => {}
                },
            }
        }
    }

    fn answer(&self, mut stream: UnixStream) -> io::Result<()> {
        const LONGEST: u64 = 256;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let peer = Peer::of(&stream).ok_or(io::ErrorKind::PermissionDenied)?;
        let mut line = String::new();
        BufReader::new(stream.try_clone()?.take(LONGEST)).read_line(&mut line)?;
        let (what, name) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        let is_here = peer.is_here();
        let result = match what {
            "list" => {
                let text = Self::lines(&self.state());
                return stream.write_all(text.as_bytes());
            }
            // Everything about all disks, which only root can read.
            "describe" if is_here => return stream.write_all(&describe_disks()),
            "watch" => {
                if is_here {
                    self.state().watchers.push(peer.user);
                    self.open_new();
                }
                let result = self.tell(&mut stream);
                if is_here {
                    let mut state = self.state();
                    let last = state.watchers.iter().rposition(|user| *user == peer.user);
                    if let Some(last) = last {
                        state.watchers.remove(last);
                    }
                }
                return result;
            }
            _ if !is_here => Err("only people at the computer can do this".to_owned()),
            "mount" => {
                let place = self.open(name, peer.user);
                place.map(|place| place.to_string_lossy().into_owned())
            }
            "unmount" => self.close(name).map(|()| String::new()),
            "eject" => self.eject(name).map(|()| String::new()),
            _ => Err("unknown request".to_owned()),
        };
        let (state, text) = match result {
            Ok(text) => ("ok", text),
            Err(text) => ("error", text),
        };
        stream.write_all(format!("{state}\t{}\n", text.replace('\n', " ")).as_bytes())
    }

    fn serve(self: Arc<Self>, listener: &UnixListener) {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                thread::sleep(SETTLE);
                continue;
            };
            let mut state = self.state();
            if state.clients >= MOST_CLIENTS {
                continue;
            }
            state.clients += 1;
            drop(state);
            let service = self.clone();
            thread::spawn(move || {
                // Programs may end at any time.
                let _ = service.answer(stream);
                service.state().clients -= 1;
            });
        }
    }
}

/// Waits until something changes in `/dev`: a disk comes or goes, or somebody has written to one.
struct News(Option<File>);

impl News {
    fn new() -> Self {
        Self(Self::watch().ok())
    }

    #[cfg(target_os = "linux")]
    fn watch() -> io::Result<File> {
        use std::os::fd::FromRawFd;
        // SAFETY: the name ends with a zero, and the number is that of a new file.
        unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = File::from_raw_fd(fd);
            Self::add(&file, "/dev", libc::IN_CREATE | libc::IN_DELETE)?;
            Ok(file)
        }
    }

    #[cfg(target_os = "linux")]
    fn add(file: &File, path: &str, what: u32) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let path = std::ffi::CString::new(path)?;
        // SAFETY: the name ends with a zero.
        match unsafe { libc::inotify_add_watch(file.as_raw_fd(), path.as_ptr(), what) } {
            ..0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    /// Only the tests run elsewhere.
    #[cfg(not(target_os = "linux"))]
    fn watch() -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Also hears of new volumes on the disks that can be taken away.
    fn follow_disks(&self) {
        #[cfg(target_os = "linux")]
        if let Some(file) = &self.0 {
            let devices = disks::all().unwrap_or_default();
            for device in devices.iter().filter(|device| is_removable(device)) {
                // It is known already, or gone again.
                let _ = Self::add(file, &device.path(), libc::IN_CLOSE_WRITE);
            }
        }
    }

    /// Returns whether there is news.
    fn wait(&mut self) -> bool {
        use std::os::fd::AsRawFd;
        let Some(file) = &mut self.0 else {
            thread::sleep(PATIENCE);
            return true;
        };
        let mut wanted = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: this is one entry, which stays until the call returns.
        let count = unsafe { libc::poll(&raw mut wanted, 1, PATIENCE.as_millis() as i32) };
        if count > 0 {
            thread::sleep(SETTLE);
            let mut bytes = [0; 4096];
            while file.read(&mut bytes).is_ok_and(|count| count > 0) {}
        }
        count > 0
    }
}

pub fn run(_: &str) -> Outcome {
    if std::env::args().nth(1).as_deref() != Some("serve") {
        return Err((1, "this is a service; use 'udisksctl' or 'eject'".into()));
    }
    let failed = |err: io::Error| (1, format!("{SOCKET}: {}", describe(&err)));
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(failed)?;
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o666)).map_err(failed)?;
    let service = Arc::new(Service::default());
    let line = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let is_live = line
        .split_whitespace()
        .any(|word| word == "ristux.mode=live");
    let mut news = News::new();
    // Trying the system changes nothing on what is in the computer already.
    service.refresh(!is_live);
    let server = service.clone();
    thread::spawn(move || server.serve(&listener));
    let mounts = || fs::read_to_string("/proc/mounts").unwrap_or_default();
    loop {
        news.follow_disks();
        let before = mounts();
        while !news.wait() && mounts() == before {}
        service.refresh(true);
        service.open_new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_in_their_directory() {
        let names = ["My stick", "../etc", "a/b", " ", "..", "x\ny"].map(directory_name);
        assert_eq!(names, ["My stick", "_etc", "a_b", "stick", "stick", "x_y"]);
    }
}
