//! The part of the kernel: devices that show the data of an encrypted one. See `docs/abi.md`.

use std::{
    ffi::CString,
    fs::{self, File},
    io,
    os::fd::AsRawFd,
    path::Path,
};

use super::Volume;

const SYS_ENCRYPTED_OPEN: u16 = 4107;
const SYS_ENCRYPTED_CLOSE: u16 = 4108;
const LIST: &str = "/proc/mapped";
const NAMES: &str = "/dev/mapper";
const SECTOR: u64 = 512;

/// A device that is open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mapping {
    /// Such as `dm-0`.
    pub device: String,
    pub name: String,
    /// The encrypted one, such as `sda3`.
    pub below: String,
    /// In sectors with 512 bytes.
    pub start: u64,
    pub sectors: u64,
    /// In bytes.
    pub unit: u32,
}

pub fn mappings() -> io::Result<Vec<Mapping>> {
    let text = fs::read_to_string(LIST)?;
    Ok(text.lines().filter_map(parse).collect())
}

fn parse(line: &str) -> Option<Mapping> {
    let mut words = line.split(' ');
    let mut next = || words.next().map(String::from);
    Some(Mapping {
        device: next()?,
        name: next()?,
        below: next()?,
        start: next()?.parse().ok()?,
        sectors: next()?.parse().ok()?,
        unit: next()?.parse().ok()?,
    })
}

/// Shows the data of an encrypted device as `/dev/mapper/NAME`. Returns the path of the device.
pub fn open(device: &File, volume: &Volume, name: &str) -> io::Result<String> {
    let bad = |_| io::Error::from(io::ErrorKind::InvalidInput);
    let c_name = CString::new(name).map_err(bad)?;
    // SAFETY: the kernel reads 64 bytes of the key, and the name up to its zero.
    let number = unsafe {
        assert_eq!(volume.key.len(), 64);
        libc::syscall(
            SYS_ENCRYPTED_OPEN as _,
            device.as_raw_fd() as usize,
            (volume.start / SECTOR) as usize,
            (volume.size.unwrap_or(0) / SECTOR) as usize,
            (u64::from(volume.unit) / SECTOR) as usize,
            volume.key.as_ptr(),
            c_name.as_ptr(),
        )
    };
    if number < 0 {
        return Err(io::Error::last_os_error());
    }
    let place = format!("/dev/dm-{number}");
    // The name is only for people, and `/dev` may still be empty.
    let link = Path::new(NAMES).join(name);
    let _ = fs::create_dir_all(NAMES);
    let _ = fs::remove_file(&link);
    let _ = std::os::unix::fs::symlink(format!("../dm-{number}"), link);
    Ok(place)
}

pub fn close(name: &str) -> io::Result<()> {
    let bad = |_| io::Error::from(io::ErrorKind::InvalidInput);
    let c_name = CString::new(name).map_err(bad)?;
    // SAFETY: the kernel reads the name up to its zero.
    let result = unsafe { libc::syscall(SYS_ENCRYPTED_CLOSE as _, c_name.as_ptr()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = fs::remove_file(Path::new(NAMES).join(name));
    Ok(())
}
