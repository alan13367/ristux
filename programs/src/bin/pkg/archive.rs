//! Archives of packages: tar with files and links, packed with `xz`. Everything else is refused,
//! because these are unpacked as root.

use std::{
    fs::{self, File, Permissions},
    io::{self, BufReader, Read},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use ristux_programs::pack::{self, Format, Original, Packer};

use super::store::{self, is_safe};

const BLOCK: usize = 512;
/// Longer names are not from us.
const LONGEST_NAME: u64 = 4096;

fn damaged(what: &str) -> io::Error {
    io::Error::other(format!("the package is damaged: {what}"))
}

fn text(field: &[u8]) -> io::Result<String> {
    let end = field.iter().position(|byte| *byte == 0);
    let field = &field[..end.unwrap_or(field.len())];
    String::from_utf8(field.to_vec()).map_err(|_| damaged("a name"))
}

fn number(field: &[u8]) -> io::Result<u64> {
    let digits = text(field)?;
    u64::from_str_radix(digits.trim(), 8).map_err(|_| damaged("a number"))
}

/// Unpacks a package into a directory, and returns the lines that describe its files.
pub fn unpack(archive: &Path, dir: &Path) -> io::Result<Vec<String>> {
    let input = BufReader::with_capacity(64 << 10, File::open(archive)?);
    let mut input = pack::unpack(Format::Xz, input)?;
    let mut lines = Vec::new();
    let (mut long_name, mut long_target) = (None, None);
    loop {
        let mut header = [0; BLOCK];
        input.read_exact(&mut header)?;
        if header == [0; BLOCK] {
            break;
        }
        let size = number(&header[124..136])?;
        let filler = size.next_multiple_of(BLOCK as u64) - size;
        let kind = header[156];
        if matches!(kind, b'L' | b'K') {
            if size > LONGEST_NAME {
                return Err(damaged("a name"));
            }
            let mut name = vec![0; (size + filler) as usize];
            input.read_exact(&mut name)?;
            let name = Some(text(&name)?);
            match kind {
                b'L' => long_name = name,
                _ => long_target = name,
            }
            continue;
        }
        let path = match long_name.take() {
            Some(name) => name,
            None => text(&header[..100])?,
        };
        let target = match long_target.take() {
            Some(name) => name,
            None => text(&header[157..257])?,
        };
        if !is_safe(&path) {
            return Err(damaged(&path));
        }
        let place = dir.join(&path);
        if let Some(above) = place.parent() {
            // Only directories that this has made, and no links that lead elsewhere.
            make_directories(dir, above)?;
        }
        match kind {
            b'0' => {
                let mode = number(&header[100..108])? as u32 & 0o7777;
                let mut file = File::create_new(&place)?;
                let copied = io::copy(&mut (&mut input).take(size), &mut file)?;
                if copied != size {
                    return Err(damaged(&path));
                }
                file.set_permissions(Permissions::from_mode(mode))?;
                io::copy(&mut (&mut input).take(filler), &mut io::sink())?;
            }
            b'2' if size == 0 => symlink(target, &place)?,
            _ => return Err(damaged(&path)),
        }
        lines.push(store::line_of(dir, &path)?);
    }
    lines.sort();
    Ok(lines)
}

fn make_directories(top: &Path, dir: &Path) -> io::Result<()> {
    let Ok(rest) = dir.strip_prefix(top) else {
        return Err(damaged("a directory"));
    };
    let mut here = top.to_owned();
    for part in rest.components() {
        here.push(part);
        match fs::symlink_metadata(&here) {
            Ok(data) if data.is_dir() => {}
            Ok(_) => return Err(damaged("a directory is a link or a file")),
            Err(_) => fs::create_dir(&here)?,
        }
    }
    Ok(())
}

pub fn compress(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut packer = Packer::new(Some(Format::Xz), 6, Original::default(), Vec::new())?;
    io::Write::write_all(&mut packer, data)?;
    packer.finish()
}
