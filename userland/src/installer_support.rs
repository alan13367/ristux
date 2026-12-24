use alloc::vec::Vec;

use crate::sys;

pub const O_RDONLY: i32 = 0;
pub const O_WRONLY: i32 = 1;
pub const O_RDWR: i32 = 2;
pub const O_CREAT: i32 = 0o100;
pub const O_TRUNC: i32 = 0o1000;
pub const SEEK_SET: usize = 0;
pub const SEEK_END: usize = 2;
pub const BLKRRPART: usize = 0x125f;
pub const BLKGETSIZE64: usize = 0x8008_1272;
const HDIO_GET_IDENTITY: usize = 0x030d;

const TCGETS: usize = 0x5401;
const TCSETS: usize = 0x5402;
const TERMIOS_SIZE: usize = 60;
const TERMIOS_LFLAG: usize = 12;
const ECHO: u32 = 0x0008;

/// Keeps a terminal from showing what is typed.
pub struct EchoGuard {
    fd: i32,
    original: [u8; TERMIOS_SIZE],
    active: bool,
}

impl EchoGuard {
    /// Whether there is a terminal at all.
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn disable(fd: i32) -> Self {
        let mut original = [0u8; TERMIOS_SIZE];
        if sys::ioctl(fd, TCGETS, original.as_mut_ptr() as usize) < 0 {
            return Self {
                fd,
                original,
                active: false,
            };
        }
        let mut raw = original;
        let lflag = read_u32(&raw, TERMIOS_LFLAG) & !ECHO;
        raw[TERMIOS_LFLAG..TERMIOS_LFLAG + 4].copy_from_slice(&lflag.to_le_bytes());
        if sys::ioctl(fd, TCSETS, raw.as_ptr() as usize) < 0 {
            return Self {
                fd,
                original,
                active: false,
            };
        }
        Self {
            fd,
            original,
            active: true,
        }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = sys::ioctl(self.fd, TCSETS, self.original.as_ptr() as usize);
        }
    }
}

pub fn write_all(fd: i32, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let n = sys::write(fd, bytes);
        if n <= 0 {
            return false;
        }
        bytes = &bytes[n as usize..];
    }
    true
}

pub fn print(bytes: &[u8]) {
    let _ = write_all(1, bytes);
}

pub fn eprint(bytes: &[u8]) {
    let _ = write_all(2, bytes);
}

pub fn print_dec(mut value: u64) {
    let mut buf = [0u8; 20];
    let mut index = buf.len();
    if value == 0 {
        print(b"0");
        return;
    }
    while value > 0 {
        index -= 1;
        buf[index] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    print(&buf[index..]);
}

pub fn cstr(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    out.extend_from_slice(bytes);
    out.push(0);
    out
}

/// Reads a line from the standard input, or nothing at its end.
pub fn read_line() -> Option<Vec<u8>> {
    read_line_from(0)
}

/// One byte at a time, because what follows can be for somebody else.
pub fn read_line_from(fd: i32) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        match sys::read(fd, &mut byte) {
            1 if matches!(byte[0], b'\n' | b'\r') => return Some(line),
            1 => line.push(byte[0]),
            _ if line.is_empty() => return None,
            _ => return Some(line),
        }
    }
}

pub fn read_password() -> Vec<u8> {
    let _guard = EchoGuard::disable(0);
    read_line().unwrap_or_default()
}

pub fn prompt_line(prompt: &[u8], default: &[u8]) -> Vec<u8> {
    print(prompt);
    if !default.is_empty() {
        print(b" [");
        print(default);
        print(b"]");
    }
    print(b": ");
    let line = read_line().unwrap_or_default();
    if line.is_empty() {
        default.to_vec()
    } else {
        line
    }
}

pub fn prompt_password(prompt: &[u8]) -> Vec<u8> {
    loop {
        print(prompt);
        let first = read_password();
        print(b"\nConfirm password: ");
        let second = read_password();
        print(b"\n");
        if first == second {
            return first;
        }
        print(b"Passwords did not match. Try again.\n");
    }
}

pub fn read_file(path: &[u8]) -> Option<Vec<u8>> {
    let path = cstr(path);
    let fd = sys::open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd as i32, &mut buf);
        if n < 0 {
            let _ = sys::close(fd as i32);
            return None;
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    let _ = sys::close(fd as i32);
    Some(out)
}

pub fn write_file(path: &[u8], data: &[u8], mode: u32) -> bool {
    let path = cstr(path);
    let fd = sys::open(path.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, mode);
    if fd < 0 {
        return false;
    }
    let ok = write_all(fd as i32, data);
    let _ = sys::close(fd as i32);
    ok
}

pub fn mkdir(path: &[u8], mode: u32) -> bool {
    let path = cstr(path);
    sys::mkdir(path.as_ptr(), mode) >= 0
}

pub fn chmod(path: &[u8], mode: u32) -> bool {
    let path = cstr(path);
    sys::chmod(path.as_ptr(), mode) >= 0
}

pub fn chown(path: &[u8], uid: u32, gid: u32) -> bool {
    let path = cstr(path);
    sys::chown(path.as_ptr(), uid, gid) >= 0
}

/// A line of `/proc/devices.txt` about a disk.
pub struct Disk {
    /// Without `/dev/`.
    pub name: Vec<u8>,
    /// What the maker calls it, if that is known.
    pub model: Vec<u8>,
}

/// The disks of the computer. A disk image in memory is not one of them.
pub fn disks() -> Vec<Disk> {
    let list = read_file(b"/proc/devices.txt").unwrap_or_default();
    list.split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let fields: Vec<&[u8]> = line.split(|byte| *byte == b'\t').collect();
            match fields[..] {
                [b"disk", name, _, _, bus, _, model] if bus != b"memory" => Some(Disk {
                    name: name.into(),
                    model: model.into(),
                }),
                _ => None,
            }
        })
        .collect()
}

/// Opens a disk, and returns its path as well.
pub fn open_disk(name: &[u8], flags: i32) -> Option<(Vec<u8>, i32)> {
    let path = path_with_name(b"/dev", name);
    let fd = open(&path, flags)?;
    Some((path, fd))
}

pub fn open(path: &[u8], flags: i32) -> Option<i32> {
    let fd = sys::open(cstr(path).as_ptr(), flags, 0);
    (fd >= 0).then_some(fd as i32)
}

/// Prints a disk and its partitions, with their sizes.
pub fn print_disk(disk: &Disk) {
    let Some((path, fd)) = open_disk(&disk.name, O_RDONLY) else {
        return;
    };
    print(&path);
    print(b": ");
    print_dec(block_size_bytes(fd).unwrap_or(0) >> 20);
    print(b" MiB");
    if !disk.model.is_empty() {
        print(b", ");
        print(&disk.model);
    }
    let _ = sys::close(fd);
    print(b"\n");
    for number in 1..=128 {
        let partition = partition_path(&path, number);
        let Some(fd) = open(&partition, O_RDONLY) else {
            continue;
        };
        print(b"  ");
        print(&partition);
        print(b": ");
        print_dec(block_size_bytes(fd).unwrap_or(0) >> 20);
        print(b" MiB\n");
        let _ = sys::close(fd);
    }
}

pub fn partition_path(disk: &[u8], number: u32) -> Vec<u8> {
    let mut path = Vec::from(disk);
    if path.last().is_some_and(u8::is_ascii_digit) {
        path.push(b'p');
    }
    if number >= 100 {
        path.push(b'0' + (number / 100) as u8);
    }
    if number >= 10 {
        path.push(b'0' + (number / 10 % 10) as u8);
    }
    path.push(b'0' + (number % 10) as u8);
    path
}

pub fn block_size_bytes(fd: i32) -> Option<u64> {
    let mut size = 0u64;
    (sys::ioctl(fd, BLKGETSIZE64, &raw mut size as usize) >= 0).then_some(size)
}

pub fn refresh_partitions(fd: i32) -> bool {
    sys::ioctl(fd, BLKRRPART, 0) >= 0
}

/// Holds `KEYMAP=` and a layout, as on Linux.
pub const CONSOLE_SETTINGS: &[u8] = b"/etc/vconsole.conf";
const KEYMAP_NAME_SIZE: usize = 16;
const GET_KEYMAP: usize = 0x5280;
const SET_KEYMAP: usize = 0x5281;

/// The keyboard layout of the console.
pub fn keymap() -> Option<Vec<u8>> {
    let mut name = [0; KEYMAP_NAME_SIZE];
    if keymap_request(GET_KEYMAP, &mut name) < 0 {
        return None;
    }
    name.split(|byte| *byte == 0).next().map(Vec::from)
}

/// Returns an error number if the layout does not exist or may not be changed.
pub fn set_keymap(name: &[u8]) -> isize {
    let mut buffer = [0; KEYMAP_NAME_SIZE];
    let len = name.len().min(KEYMAP_NAME_SIZE);
    buffer[..len].copy_from_slice(&name[..len]);
    keymap_request(SET_KEYMAP, &mut buffer)
}

fn keymap_request(request: usize, name: &mut [u8; KEYMAP_NAME_SIZE]) -> isize {
    let console = sys::open(c"/dev/tty".as_ptr().cast(), O_RDONLY, 0);
    if console < 0 {
        return console;
    }
    let result = sys::ioctl(console as i32, request, name.as_mut_ptr() as usize);
    let _ = sys::close(console as i32);
    result
}

/// Chooses the keyboard layout that was saved.
pub fn load_console_settings() {
    let settings = read_file(CONSOLE_SETTINGS).unwrap_or_default();
    for line in settings.split(|byte| *byte == b'\n') {
        if let Some(name) = line.strip_prefix(b"KEYMAP=") {
            let _ = set_keymap(name.trim_ascii());
        }
    }
}

/// Mounts a filesystem on a directory, and works in it.
pub fn enter_filesystem(device: &[u8], directory: &[u8]) -> bool {
    let directory = cstr(directory);
    let _ = sys::mkdir(directory.as_ptr(), 0o755);
    sys::mount(
        cstr(device).as_ptr(),
        directory.as_ptr(),
        c"ext2".as_ptr().cast(),
    ) >= 0
        && sys::chdir(directory.as_ptr()) >= 0
}

/// Leaves a filesystem, and saves all of it.
pub fn leave_filesystem(directory: &[u8]) -> bool {
    sys::chdir(c"/".as_ptr().cast()) >= 0 && sys::umount(cstr(directory).as_ptr()) >= 0
}

pub fn valid_username(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > 31 || bytes[0] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
}

pub fn valid_hostname(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > 63 || bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

pub fn path_with_name(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 1 + name.len());
    out.extend_from_slice(prefix);
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

pub fn fill_random(buf: &mut [u8]) -> bool {
    let path = cstr(b"/dev/urandom");
    let fd = sys::open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        return false;
    }
    let mut offset = 0usize;
    while offset < buf.len() {
        let n = sys::read(fd as i32, &mut buf[offset..]);
        if n <= 0 {
            let _ = sys::close(fd as i32);
            return false;
        }
        offset += n as usize;
    }
    let _ = sys::close(fd as i32);
    true
}
