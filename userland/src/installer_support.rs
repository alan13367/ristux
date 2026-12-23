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

pub struct EchoGuard {
    original: [u8; TERMIOS_SIZE],
    active: bool,
}

impl EchoGuard {
    pub fn disable() -> Self {
        let mut original = [0u8; TERMIOS_SIZE];
        if sys::ioctl(0, TCGETS, original.as_mut_ptr() as usize) < 0 {
            return Self {
                original,
                active: false,
            };
        }
        let mut raw = original;
        let lflag = read_u32(&raw, TERMIOS_LFLAG) & !ECHO;
        raw[TERMIOS_LFLAG..TERMIOS_LFLAG + 4].copy_from_slice(&lflag.to_le_bytes());
        if sys::ioctl(0, TCSETS, raw.as_ptr() as usize) < 0 {
            return Self {
                original,
                active: false,
            };
        }
        Self {
            original,
            active: true,
        }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = sys::ioctl(0, TCSETS, self.original.as_ptr() as usize);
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

pub fn read_line() -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let mut buf = [0u8; 128];
    loop {
        let n = sys::read(0, &mut buf);
        if n < 0 {
            return None;
        }
        if n == 0 {
            return Some(line);
        }
        for &byte in &buf[..n as usize] {
            if byte == b'\n' || byte == b'\r' {
                return Some(line);
            }
            line.push(byte);
        }
    }
}

pub fn read_password() -> Vec<u8> {
    let _guard = EchoGuard::disable();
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

/// Names of disks that the kernel can use as the system disk. A disk image in
/// memory is not one of them.
const DISKS: [&[u8]; 2] = [b"/dev/vda", b"/dev/sda"];

/// Opens the computer's disk, and returns its path as well.
pub fn open_disk(flags: i32) -> Option<(&'static [u8], i32)> {
    DISKS
        .into_iter()
        .find_map(|path| Some((path, open(path, flags)?)))
}

pub fn open(path: &[u8], flags: i32) -> Option<i32> {
    let fd = sys::open(cstr(path).as_ptr(), flags, 0);
    (fd >= 0).then_some(fd as i32)
}

/// Prints the disk and its partitions, with their sizes.
pub fn print_disk(path: &[u8], fd: i32) {
    print(path);
    print(b": ");
    print_dec(block_size_bytes(fd).unwrap_or(0) >> 20);
    print(b" MiB");
    if let Some(model) = disk_model(fd) {
        print(b", ");
        print(&model);
    }
    print(b"\n");
    for number in 1..=128 {
        let partition = partition_path(path, number);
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
    if number >= 100 {
        path.push(b'0' + (number / 100) as u8);
    }
    if number >= 10 {
        path.push(b'0' + (number / 10 % 10) as u8);
    }
    path.push(b'0' + (number % 10) as u8);
    path
}

/// The name that a SATA disk gives itself.
fn disk_model(fd: i32) -> Option<Vec<u8>> {
    let mut identity = [0u8; 512];
    if sys::ioctl(fd, HDIO_GET_IDENTITY, identity.as_mut_ptr() as usize) < 0 {
        return None;
    }
    // Each pair of letters is swapped.
    let model: Vec<u8> = identity[54..94]
        .chunks(2)
        .flat_map(|pair| [pair[1], pair[0]])
        .collect();
    let model = model.trim_ascii();
    model
        .iter()
        .all(|letter| letter.is_ascii_graphic() || *letter == b' ')
        .then(|| Vec::from(model))
}

pub fn block_size_bytes(fd: i32) -> Option<u64> {
    let mut size = 0u64;
    (sys::ioctl(fd, BLKGETSIZE64, &raw mut size as usize) >= 0).then_some(size)
}

pub fn refresh_partitions(fd: i32) -> bool {
    sys::ioctl(fd, BLKRRPART, 0) >= 0
}

pub fn mount_root(device: &[u8]) -> bool {
    let source = cstr(device);
    let target = cstr(b"/");
    let fstype = cstr(b"ext2");
    sys::mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr()) >= 0
}

pub fn shadow_hash(password: &[u8], salt_seed: &[u8]) -> Vec<u8> {
    let mut salt = [0u8; 8];
    if fill_random(&mut salt) {
        for (index, byte) in salt_seed.iter().enumerate() {
            salt[index % salt.len()] ^= *byte;
        }
    } else {
        for (index, byte) in salt_seed.iter().enumerate() {
            salt[index % salt.len()] = salt[index % salt.len()]
                .wrapping_mul(31)
                .wrapping_add(*byte)
                .wrapping_add(index as u8);
        }
    }
    let hash = password_hash(&salt, password);
    let mut out = Vec::new();
    out.extend_from_slice(b"ristux1$");
    append_hex_bytes(&mut out, &salt);
    out.push(b'$');
    append_hex_u64(&mut out, hash);
    out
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

pub fn password_hash(salt: &[u8], password: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in salt {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash ^= b':' as u64;
    hash = hash.wrapping_mul(0x100_0000_01b3);
    for &byte in password {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn append_hex_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        let digits = b"0123456789abcdef";
        out.push(digits[(byte >> 4) as usize]);
        out.push(digits[(byte & 0xf) as usize]);
    }
}

fn append_hex_u64(out: &mut Vec<u8>, value: u64) {
    for shift in (0..16).rev() {
        let nibble = ((value >> (shift * 4)) & 0xf) as usize;
        out.push(b"0123456789abcdef"[nibble]);
    }
}
