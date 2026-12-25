//! System calls about what programs may do, as far as users do not decide it.

use super::*;
use crate::sched;

/// The versions of `capget`, and how many times each has the three sets of 32 rights.
const CAPABILITIES: [(u32, usize); 3] = [(0x1998_0330, 1), (0x2007_1026, 2), (0x2008_0522, 2)];

const CLONE_NEWNS: u64 = 0x0002_0000;
const CLONE_NEWCGROUP: u64 = 0x0200_0000;
const CLONE_NEWUTS: u64 = 0x0400_0000;
const CLONE_NEWIPC: u64 = 0x0800_0000;
const CLONE_NEWUSER: u64 = 0x1000_0000;
const CLONE_NEWPID: u64 = 0x2000_0000;
const CLONE_NEWNET: u64 = 0x4000_0000;
/// A sandbox does what name spaces are for. Programs that want them get the answer of a Linux
/// where users may not make any, and go on without them if they can.
pub(super) const NAMESPACES: u64 = CLONE_NEWNS
    | CLONE_NEWCGROUP
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWUSER
    | CLONE_NEWPID
    | CLONE_NEWNET;

struct Header {
    process: u64,
    sets: usize,
}

/// Reads who is meant. Programs ask for the version with one that does not exist.
fn header(addr: usize) -> Result<Option<Header>, i64> {
    let mut bytes = [0; 8];
    uaccess::read_bytes(addr, &mut bytes)?;
    let [version, pid] = [0, 4].map(|at| {
        let word: [u8; 4] = core::array::from_fn(|index| bytes[at + index]);
        u32::from_le_bytes(word)
    });
    let Some((_, sets)) = CAPABILITIES.iter().find(|(known, _)| *known == version) else {
        let newest = CAPABILITIES[CAPABILITIES.len() - 1].0;
        uaccess::write_bytes(addr, &newest.to_le_bytes())?;
        return Ok(None);
    };
    Ok(Some(Header {
        process: u32::try_from(pid as i32).map_err(|_| EINVAL)?.into(),
        sets: *sets,
    }))
}

pub(super) fn capget(header_addr: usize, data: usize) -> Result<u64, i64> {
    let Some(header) = header(header_addr)? else {
        return if data == 0 { Ok(0) } else { Err(EINVAL) };
    };
    let user = match header.process {
        0 => files::user(),
        pid => process::credentials_of(pid).ok_or(ESRCH)?,
    };
    if data == 0 {
        return Ok(0);
    }
    let all = user.capabilities();
    let mut bytes = Vec::new();
    for set in 0..header.sets {
        let part = (all >> (32 * set)) as u32;
        // Effective, permitted, and inheritable ones.
        for word in [part, part, 0] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
    }
    uaccess::write_bytes(data, &bytes)?;
    Ok(0)
}

/// Rights depend on the user alone, so this only accepts those that the program has. It must not
/// say that it took some away.
pub(super) fn capset(header_addr: usize, data: usize) -> Result<u64, i64> {
    let header = header(header_addr)?.ok_or(EINVAL)?;
    if ![0, process::current_pid().ok_or(ESRCH)?].contains(&header.process) {
        return Err(EPERM);
    }
    let mut bytes = [0; 24];
    let bytes = &mut bytes[..header.sets * 12];
    uaccess::read_bytes(data, bytes)?;
    let mut wanted = [0u64; 3];
    for (index, word) in bytes.chunks_exact(4).enumerate() {
        let word = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        wanted[index % 3] |= u64::from(word) << (32 * (index / 3));
    }
    let all = files::user().capabilities();
    if wanted == [all, all, 0] {
        Ok(0)
    } else {
        Err(EPERM)
    }
}

/// Threads always share what this could take apart, except for name spaces.
pub(super) fn unshare(flags: u64) -> Result<u64, i64> {
    match flags {
        0 => Ok(0),
        flags if flags & NAMESPACES != 0 => Err(EPERM),
        _ => Err(EINVAL),
    }
}

/// Makes every other thread of the program see what this one has written, and the other way round.
pub(super) fn membarrier(command: i32, flags: u32) -> Result<u64, i64> {
    const QUERY: i32 = 0;
    const PRIVATE_EXPEDITED: i32 = 1 << 3;
    const REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
    if flags != 0 {
        return Err(EINVAL);
    }
    match command {
        QUERY => Ok((PRIVATE_EXPEDITED | REGISTER_PRIVATE_EXPEDITED) as u64),
        PRIVATE_EXPEDITED => {
            if let Some(memory) = sched::current().and_then(sched::Thread::memory) {
                // The interrupt is what matters here. A CPU that starts to run a thread of the
                // program later does the same by changing to its memory.
                sched::flush_others(memory.root());
            }
            Ok(0)
        }
        REGISTER_PRIVATE_EXPEDITED => Ok(0),
        _ => Err(EINVAL),
    }
}
