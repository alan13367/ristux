//! System calls for sandboxes, which Linux does not have in this form. `docs/abi.md`
//! describes them.

use alloc::sync::Arc;

use super::{files::Target, *};
use crate::{
    fs::{At, FsResult, special::Special},
    process::{Holder, Record, SandboxError},
    security::{Credentials, sandbox::SandboxId},
};

const EUSERS: i64 = -87;
const ECANCELED: i64 = -125;

const LIMIT_MEMORY: u32 = 1;
const LIMIT_DISK: u32 = 2;
const LIMIT_THREADS: u32 = 3;
/// Only 0 is possible: no network except among the programs inside.
const LIMIT_NETWORK: u32 = 4;
const LIMIT_CPUS: u32 = 5;

fn errno(err: SandboxError) -> i64 {
    match err {
        SandboxError::TooMany => EUSERS,
        SandboxError::NotOutside => EPERM,
        SandboxError::IsOver => ECANCELED,
        SandboxError::IsFull => EAGAIN,
        SandboxError::HasRecord => EBUSY,
    }
}

fn holder(fd: usize) -> Result<Arc<Holder>, i64> {
    match files::file(fd)?.special() {
        Some(Special::Sandbox(holder)) => Ok(Arc::clone(holder)),
        _ => Err(EINVAL),
    }
}

/// The file is always closed when another program starts, because whoever has it keeps the
/// programs inside alive.
pub(super) fn create() -> Result<u64, i64> {
    let holder = Holder::new().map_err(errno)?;
    files::add_special(Special::Sandbox(Arc::new(holder)), O_CLOEXEC as i32)
}

pub(super) fn limit(fd: usize, what: u32, value: u64) -> Result<u64, i64> {
    let holder = holder(fd)?;
    let id = holder.id().map_err(errno)?;
    match what {
        LIMIT_MEMORY => id.set_memory_limit(value),
        LIMIT_DISK => id.set_disk_limit(value),
        LIMIT_THREADS => holder.set_thread_limit(value),
        LIMIT_NETWORK if value == 0 => id.set_offline(),
        LIMIT_CPUS if holder.set_cpus(value) => {}
        _ => return Err(EINVAL),
    }
    Ok(0)
}

pub(super) fn allow(
    fd: usize,
    dirfd: i32,
    path_ptr: usize,
    rights: u32,
    flags: i32,
) -> Result<u64, i64> {
    let id = holder(fd)?.id().map_err(errno)?;
    if rights & !u32::from(fs::ALL) != 0 || flags & !AT_SYMLINK_NOFOLLOW != 0 {
        return Err(EINVAL);
    }
    let target = files::target(dirfd, path_ptr, 0)?;
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    fs::allow(id, target.at(), follow, rights as u8, files::user())
        .map(|()| 0)
        .map_err(files::errno)
}

pub(super) fn replace(fd: usize, path_ptr: usize, by_ptr: usize) -> Result<u64, i64> {
    with_paths(fd, path_ptr, by_ptr, fs::swap)
}

pub(super) fn layer(fd: usize, path_ptr: usize, changes_ptr: usize) -> Result<u64, i64> {
    with_paths(fd, path_ptr, changes_ptr, fs::cover)
}

/// Unlike `chroot`, any user can do this, because setuid programs have no rights inside.
pub(super) fn root(fd: usize, path_ptr: usize) -> Result<u64, i64> {
    let holder = holder(fd)?;
    holder.id().map_err(errno)?;
    let target = files::target(AT_FDCWD, path_ptr, 0)?;
    let root = fs::enter_directory(target.at(), files::user()).map_err(files::errno)?;
    holder.set_root(root);
    Ok(0)
}

fn with_paths(
    fd: usize,
    path_ptr: usize,
    by_ptr: usize,
    change: fn(SandboxId, At, At, Credentials) -> FsResult<()>,
) -> Result<u64, i64> {
    let id = holder(fd)?.id().map_err(errno)?;
    let read = |path| read_user_cstr_errno(path).map(Target::relative);
    let (target, by) = (read(path_ptr)?, read(by_ptr)?);
    if target.path().is_empty() || by.path().is_empty() {
        return Err(ENOENT);
    }
    change(id, target.at(), by.at(), files::user())
        .map(|()| 0)
        .map_err(files::errno)
}

/// Closes the file, too: a program inside must not keep its own sandbox.
pub(super) fn enter(fd: usize) -> Result<u64, i64> {
    holder(fd)?.enter().map_err(errno)?;
    let _ = process::close_file(fd);
    Ok(0)
}

pub(super) fn end(fd: usize) -> Result<u64, i64> {
    let holder = holder(fd)?;
    holder.id().map_err(errno)?;
    holder.end();
    Ok(0)
}

/// Gives a new file, from which the caller reads what the programs inside do from now on.
pub(super) fn record(fd: usize) -> Result<u64, i64> {
    let record = Record::new(&*holder(fd)?).map_err(errno)?;
    files::add_special(Special::Record(Arc::new(record)), O_CLOEXEC as i32)
}

/// Writes as many of the numbers as fit, and returns the size of all of them.
pub(super) fn usage(fd: usize, output: usize, len: usize) -> Result<u64, i64> {
    let usage = holder(fd)?.usage();
    let numbers = [
        usage.threads,
        usage.most_threads,
        usage.memory,
        usage.most_memory,
        usage.disk,
        usage.runtime,
    ];
    let bytes = numbers.map(u64::to_le_bytes);
    let bytes = bytes.as_flattened();
    uaccess::write_bytes(output, &bytes[..len.min(bytes.len())])?;
    Ok(bytes.len() as u64)
}
