//! System calls for files, directories, and pipes.

use alloc::{string::String, sync::Arc};

use super::*;
use crate::fs::{
    At, ByteRange, File, LockKind, LockOwner, NewContent, NewTimes, NodeKind, Notices, OpenOptions,
    Record, RestorePoint, SetTimes, Stat, VfsError, VolumeStats,
    counter::Counter,
    pipe::{self, Pipe},
    special::Special,
};
use crate::security::Access;

/// Largest amount that one call moves, as on Linux.
const MAX_TRANSFER: usize = 0x7fff_f000;
/// Data is copied in parts of this size between programs and files.
const CHUNK: usize = 256 * 1024;
/// Largest amount that one call copies between files.
const MAX_COPY: usize = 1024 * 1024;
const COPY_BUFFER: usize = scratch::SIZE;
const NANOS: i64 = 1_000_000_000;

/// Creates a counter that wakes those who wait for it.
pub(super) fn eventfd(value: u32, flags: i32) -> Result<u64, i64> {
    const EFD_SEMAPHORE: i32 = 1;
    let settings = flags & !EFD_SEMAPHORE;
    let counter = Counter::new(value, flags & EFD_SEMAPHORE != 0);
    add_special(Special::Counter(Arc::new(counter)), settings)
}

/// Creates a file in memory that has no name, for this program and those that get it.
pub(super) fn memfd_create(name_ptr: usize, flags: u32) -> Result<u64, i64> {
    const MFD_CLOEXEC: u32 = 0x1;
    const MFD_ALLOW_SEALING: u32 = 0x2;
    /// Whether it may be run. Nothing can run it here in any case.
    const MFD_NOEXEC_SEAL: u32 = 0x8;
    const MFD_EXEC: u32 = 0x10;
    const LONGEST_NAME: usize = 249;
    if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL | MFD_EXEC) != 0
        || flags & MFD_NOEXEC_SEAL != 0 && flags & MFD_EXEC != 0
    {
        return Err(EINVAL);
    }
    let name = read_user_cstr_errno(name_ptr)?;
    if name.len() > LONGEST_NAME {
        return Err(EINVAL);
    }
    let is_program = flags & MFD_NOEXEC_SEAL == 0;
    let can_seal = flags & (MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL) != 0;
    let mode = if is_program { 0o777 } else { 0o666 };
    let seals = if can_seal { 0 } else { fs::SEAL_SEALS };
    let file = fs::create_nameless(&name, mode, seals, user()).map_err(errno)?;
    process::add_file(file, flags & MFD_CLOEXEC != 0)
        .map(|fd| fd as u64)
        .map_err(errno)
}

pub(super) fn inotify_init(flags: i32) -> Result<u64, i64> {
    add_special(Special::Notices(Arc::new(Notices::new())), flags)
}

/// Keeps the old versions of what changes in a directory, until the result is closed.
pub(super) fn restore_point(top: usize, store: usize, flags: i32) -> Result<u64, i64> {
    check_flags(flags, O_CLOEXEC as i32)?;
    let point = RestorePoint::new(&file(top)?, &file(store)?, user()).map_err(errno)?;
    add_special(Special::RestorePoint(Arc::new(point)), flags)
}

fn notices(fd: usize) -> Result<Arc<Notices>, i64> {
    match file(fd)?.special() {
        Some(Special::Notices(notices)) => Ok(Arc::clone(notices)),
        _ => Err(EINVAL),
    }
}

pub(super) fn inotify_add_watch(fd: usize, path_ptr: usize, wanted: u32) -> Result<u64, i64> {
    let notices = notices(fd)?;
    let target = target(AT_FDCWD, path_ptr, 0)?;
    notices
        .watch(target.at(), wanted, user())
        .map(|watch| watch as u64)
        .map_err(errno)
}

pub(super) fn inotify_rm_watch(fd: usize, watch: i32) -> Result<u64, i64> {
    done(notices(fd)?.end_watch(watch))
}

/// Closes all files with numbers in a range, or marks them for the next program.
pub(super) fn close_range(first: u32, last: u32, flags: u32) -> Result<u64, i64> {
    /// Programs never share their descriptors here, so there is nothing to separate.
    const CLOSE_RANGE_UNSHARE: u32 = 2;
    const CLOSE_RANGE_CLOEXEC: u32 = 4;
    if flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 || first > last {
        return Err(EINVAL);
    }
    let numbers = process::current_pid().map(process::file_numbers);
    let wanted = first as usize..=last as usize;
    for number in numbers.unwrap_or_default() {
        if !wanted.contains(&number) {
            continue;
        }
        // Another thread can have closed it meanwhile.
        let _ = match flags & CLOSE_RANGE_CLOEXEC {
            0 => process::close_file(number),
            _ => process::set_close_on_exec(number, true),
        };
    }
    Ok(0)
}

/// Adds a file with the flags `O_NONBLOCK` and `O_CLOEXEC`, which the flags of all
/// calls that create such files are equal to.
pub(super) fn add_special(special: Special, flags: i32) -> Result<u64, i64> {
    check_flags(flags, (O_NONBLOCK | O_CLOEXEC) as i32)?;
    let flags = flags as u32;
    let status = O_RDWR_ACCESS as u32 | flags & O_NONBLOCK;
    let file = File::from_special(special, status);
    process::add_file(file, flags & O_CLOEXEC != 0)
        .map(|fd| fd as u64)
        .map_err(errno)
}

/// A path of a program, together with the directory where it starts.
pub(super) struct Target {
    root: Option<File>,
    base: Option<File>,
    path: String,
}

impl Target {
    /// A path as in a call without a directory.
    pub(super) fn relative(path: String) -> Self {
        let context = process::file_context();
        Self {
            root: context.root,
            base: context.cwd,
            path,
        }
    }

    pub(super) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn at(&self) -> At<'_> {
        At {
            root: self.root.as_ref(),
            base: self.base.as_ref(),
            path: &self.path,
        }
    }
}

/// Reads the path of an `...at` call. Only with `AT_EMPTY_PATH` may it be empty,
/// and then means the open file itself.
pub(super) fn target(dirfd: i32, path_ptr: usize, flags: i32) -> Result<Target, i64> {
    let path = read_user_cstr_errno(path_ptr)?;
    if path.is_empty() && flags & AT_EMPTY_PATH == 0 {
        return Err(ENOENT);
    }
    let mut target = Target::relative(path);
    if dirfd != AT_FDCWD && !target.path.starts_with('/') {
        target.base = Some(file(usize::try_from(dirfd).map_err(|_| EBADF)?)?);
    }
    if target.base.is_none() && target.path.is_empty() {
        target.path.push('.');
    }
    Ok(target)
}

fn target_of_file(fd: usize) -> Result<Target, i64> {
    Ok(Target {
        root: None,
        base: Some(file(fd)?),
        path: String::new(),
    })
}

pub(super) fn file(fd: usize) -> Result<File, i64> {
    process::file(fd).map_err(errno)
}

pub(super) fn user() -> crate::security::Credentials {
    process::current_credentials()
}

fn check_flags(flags: i32, allowed: i32) -> Result<(), i64> {
    if flags & !allowed == 0 {
        Ok(())
    } else {
        Err(EINVAL)
    }
}

fn done(result: Result<(), VfsError>) -> Result<u64, i64> {
    result.map(|()| 0).map_err(errno)
}

pub(super) fn errno(err: VfsError) -> i64 {
    match err {
        VfsError::NotFound | VfsError::Stale => ENOENT,
        VfsError::NotDirectory => ENOTDIR,
        VfsError::IsDirectory => EISDIR,
        VfsError::NotEmpty => ENOTEMPTY,
        VfsError::BadFd => EBADF,
        VfsError::Utf8 => EILSEQ,
        VfsError::Invalid => EINVAL,
        VfsError::AlreadyExists => EEXIST,
        VfsError::PermissionDenied => EACCES,
        VfsError::NotOwner => EPERM,
        VfsError::WouldBlock => EAGAIN,
        VfsError::TooManyOpenFiles => EMFILE,
        VfsError::TooManyLinks => EMLINK,
        VfsError::TooManySymlinks => ELOOP,
        VfsError::NameTooLong => ENAMETOOLONG,
        VfsError::NoSpace => ENOSPC,
        VfsError::TooLarge | VfsError::Gap(_) => EFBIG,
        VfsError::Unsupported => EOPNOTSUPP,
        VfsError::OverLimit => {
            process::raise(crate::signal::Signal::Xfsz);
            EFBIG
        }
        VfsError::OutOfMemory => ENOMEM,
        VfsError::BrokenPipe => EPIPE,
        VfsError::NotSeekable => ESPIPE,
        VfsError::NoMoreData => ENXIO,
        VfsError::CrossDevice => EXDEV,
        VfsError::ReadOnly => EROFS,
        VfsError::Busy => EBUSY,
        // Something that has no use for open files.
        VfsError::IsOpen(_)
        | VfsError::IsText(_)
        | VfsError::IsInput(_)
        | VfsError::IsSound(_)
        | VfsError::IsBelow
        | VfsError::IsDisplay
        | VfsError::IsGraphics
        | VfsError::IsMessages
        | VfsError::IsWireless => EINVAL,
        VfsError::Gone => ENODEV,
        VfsError::TextBusy => ETXTBSY,
        VfsError::Deadlock => EDEADLK,
        VfsError::NoDevice => ENXIO,
        VfsError::NotTerminal => ENOTTY,
        // The signal stops it first.
        VfsError::Background => RESTART,
        VfsError::Damaged => EUCLEAN,
        VfsError::Io => EIO,
        VfsError::ClockSet => ECANCELED,
    }
}

/// Writing to a pipe that nobody reads also sends a signal.
fn write_errno(err: VfsError) -> i64 {
    if err == VfsError::BrokenPipe {
        process::raise(crate::signal::Signal::Pipe);
    }
    errno(err)
}

// Reading and writing

/// Gives data to a program. Getting all of its pages first takes less time than a fault for each.
fn fill(addr: usize, data: &[u8]) -> Result<(), i64> {
    uaccess::check_write(addr, data.len())?;
    Ok(uaccess::write_bytes(addr, data)?)
}

pub(super) fn read(fd: usize, buf: usize, len: usize) -> Result<u64, i64> {
    const WRITE_ONLY: u32 = 1;
    let file = file(fd)?;
    if len == 0 {
        return match file.status_flags() & O_ACCMODE {
            WRITE_ONLY => Err(EBADF),
            _ => Ok(0),
        };
    }
    let len = len.min(MAX_TRANSFER);
    // What has left a pipe is gone, so there has to be a place for it before. From a file it can be read again, and
    // most have far less than there is room for.
    match file.is_seekable() {
        true => uaccess::check_range(buf, len)?,
        false => uaccess::check_write(buf, len)?,
    }
    if file.is_socket() {
        return sockets::read(&file, buf, len);
    }
    let nonblocking = file.status_flags() & O_NONBLOCK != 0;
    if file.is_terminal() {
        return waiting::read_terminal(&file, nonblocking, buf, len);
    }
    let mut buffer = Scratch::new(len.min(scratch::SIZE))?;
    let mut total = 0;
    loop {
        let wanted = (len - total).min(buffer.len());
        let mut result = file.read(&mut buffer[..wanted]);
        if matches!(result, Err(VfsError::WouldBlock)) && total == 0 && !nonblocking {
            result = waiting::wait_for_file(&file, || file.read(&mut buffer[..wanted]))?;
        }
        match result {
            Ok(count) => {
                if let Err(err) = fill(buf + total, &buffer[..count]) {
                    let _ = file.seek(-(count as i64), 1);
                    return if total > 0 {
                        Ok(total as u64)
                    } else {
                        Err(err)
                    };
                }
                total += count;
                // Some files have less than was asked for. The next round does not wait for
                // more.
                if count < wanted || total == len {
                    return Ok(total as u64);
                }
            }
            Err(_) if total > 0 => return Ok(total as u64),
            Err(err) => return Err(errno(err)),
        }
    }
}

pub(super) fn write(fd: usize, buf: usize, len: usize) -> Result<u64, i64> {
    let len = len.min(MAX_TRANSFER);
    let file = file(fd)?;
    if file.is_socket() {
        return sockets::write(&file, &[(buf, len)]);
    }
    let mut total = 0;
    loop {
        let start = buf.checked_add(total).ok_or(EFAULT)?;
        let data = match uaccess::read_vec(start, (len - total).min(CHUNK)) {
            Ok(data) => data,
            Err(_) if total > 0 => return Ok(total as u64),
            Err(err) => return Err(err.into()),
        };
        match write_bytes(&file, &data) {
            Ok(count) => {
                total += count;
                if count < data.len() || total == len {
                    return Ok(total as u64);
                }
            }
            Err(_) if total > 0 => return Ok(total as u64),
            Err(err) => return Err(err),
        }
    }
}

/// Writes something that the kernel has. Fewer bytes than that mean that something went
/// wrong after them.
pub(super) fn write_bytes(file: &File, data: &[u8]) -> Result<usize, i64> {
    if file.is_socket() {
        return sockets::write_bytes(file, data);
    }
    let is_nonblocking = file.status_flags() & O_NONBLOCK != 0;
    let mut written = 0;
    loop {
        let write = || file.write(&data[written..]);
        let result = match write() {
            Err(VfsError::WouldBlock) if !is_nonblocking => waiting::wait_for_file(file, write),
            result => Ok(result),
        };
        match result.and_then(|result| result.map_err(write_errno)) {
            Ok(count) => {
                written += count;
                if written == data.len() || count == 0 {
                    return Ok(written);
                }
            }
            Err(_) if written > 0 => return Ok(written),
            Err(err) => return Err(err),
        }
    }
}

pub(super) fn pread(fd: usize, buf: usize, len: usize, offset: i64) -> Result<u64, i64> {
    let offset = u64::try_from(offset).map_err(|_| EINVAL)?;
    let file = file(fd)?;
    let len = len.min(MAX_TRANSFER);
    uaccess::check_range(buf, len)?;
    let mut buffer = Scratch::new(len.min(scratch::SIZE))?;
    let mut total = 0;
    loop {
        let wanted = (len - total).min(buffer.len());
        match file.read_at(offset + total as u64, &mut buffer[..wanted]) {
            Ok(count) => {
                match fill(buf + total, &buffer[..count]) {
                    Err(_) if total > 0 => return Ok(total as u64),
                    result => result?,
                }
                total += count;
                if count < wanted || total == len {
                    return Ok(total as u64);
                }
            }
            Err(_) if total > 0 => return Ok(total as u64),
            Err(err) => return Err(errno(err)),
        }
    }
}

pub(super) fn pwrite(fd: usize, buf: usize, len: usize, offset: i64) -> Result<u64, i64> {
    let offset = u64::try_from(offset).map_err(|_| EINVAL)?;
    let file = file(fd)?;
    let len = len.min(MAX_TRANSFER);
    let mut total = 0;
    loop {
        let data = uaccess::read_vec(buf + total, (len - total).min(CHUNK))?;
        match file.write_at(offset + total as u64, &data) {
            Ok(count) => {
                total += count;
                if count < data.len() || total == len {
                    return Ok(total as u64);
                }
            }
            Err(_) if total > 0 => return Ok(total as u64),
            Err(err) => return Err(write_errno(err)),
        }
    }
}

/// Writes several buffers, at a position or at that of the open file.
pub(super) fn writev(
    fd: usize,
    iov_ptr: usize,
    iovcnt: usize,
    position: Option<i64>,
) -> Result<u64, i64> {
    if iovcnt > IOV_MAX {
        return Err(EINVAL);
    }
    let file = file(fd)?;
    uaccess::check_read(iov_ptr, iovcnt * iovec_size())?;
    if position.is_some_and(|position| position < 0) {
        return Err(EINVAL);
    }
    if position.is_some() && (file.special().is_some() || !can_seek(&file)) {
        return Err(ESPIPE);
    }
    if file.is_socket() {
        // All buffers together are one message.
        return sockets::write(&file, &read_iovecs(iov_ptr, iovcnt)?);
    }
    let mut total = 0;
    for index in 0..iovcnt {
        let (base, len) = read_iovec(iov_ptr, index)?;
        if len == 0 {
            continue;
        }
        let result = match position {
            Some(position) => pwrite(fd, base, len, position.saturating_add(total as i64)),
            None => write(fd, base, len),
        };
        match result {
            Ok(written) => {
                total += written;
                if written < len as u64 {
                    break;
                }
            }
            Err(_) if total > 0 => break,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

pub(super) fn readv(
    fd: usize,
    iov_ptr: usize,
    iovcnt: usize,
    position: Option<i64>,
) -> Result<u64, i64> {
    if iovcnt > IOV_MAX {
        return Err(EINVAL);
    }
    let file = file(fd)?;
    uaccess::check_read(iov_ptr, iovcnt * iovec_size())?;
    if position.is_some_and(|position| position < 0) {
        return Err(EINVAL);
    }
    if position.is_some() && (file.special().is_some() || !can_seek(&file)) {
        return Err(ESPIPE);
    }
    if file.is_socket() {
        return sockets::read_parts(&file, &read_iovecs(iov_ptr, iovcnt)?);
    }
    let mut total = 0;
    for index in 0..iovcnt {
        let (base, len) = read_iovec(iov_ptr, index)?;
        if len == 0 {
            continue;
        }
        if position.is_none() && total > 0 && !file.poll().is_ok_and(|ready| ready.read) {
            // Waiting now would lose what the first buffers got.
            break;
        }
        let result = match position {
            Some(position) => pread(fd, base, len, position.saturating_add(total as i64)),
            None => read(fd, base, len),
        };
        match result {
            Ok(count) => {
                total += count;
                if count < len as u64 {
                    break;
                }
            }
            Err(_) if total > 0 => break,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

/// Whether it has positions at all.
fn can_seek(file: &File) -> bool {
    file.seek(0, 1).is_ok()
}

fn iovec_size() -> usize {
    2 * core::mem::size_of::<usize>()
}

/// Addresses and lengths of all buffers.
pub(super) fn read_iovecs(iov_ptr: usize, count: usize) -> Result<Vec<(usize, usize)>, i64> {
    if count > IOV_MAX {
        return Err(EINVAL);
    }
    let mut parts = Vec::new();
    parts.try_reserve_exact(count).map_err(|_| ENOMEM)?;
    for index in 0..count {
        parts.push(read_iovec(iov_ptr, index)?);
    }
    Ok(parts)
}

fn read_iovec(iov_ptr: usize, index: usize) -> Result<(usize, usize), i64> {
    let ptr = iov_ptr.checked_add(index * iovec_size()).ok_or(EFAULT)?;
    Ok((read_word(ptr)? as usize, read_word_at(ptr, 8)? as usize))
}

pub(super) fn read_word(ptr: usize) -> Result<u64, i64> {
    let bytes = uaccess::read_array::<8>(ptr)?;
    Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| EFAULT)?))
}

/// The word so many bytes after an address, which can be any number.
pub(super) fn read_word_at(ptr: usize, offset: usize) -> Result<u64, i64> {
    read_word(ptr.checked_add(offset).ok_or(EFAULT)?)
}

pub(super) fn lseek(fd: usize, offset: i64, whence: u32) -> Result<u64, i64> {
    let file = file(fd)?;
    if let Some(Special::Buffer(buffer)) = file.special() {
        // Programs find out the size this way.
        return match (offset, whence) {
            (0, 0) => Ok(0),
            (0, 2) => Ok(buffer.size as u64),
            _ => Err(EINVAL),
        };
    }
    file.seek(offset, whence).map_err(errno)
}

pub(super) fn copy_file_range(
    fd_in: usize,
    off_in_ptr: usize,
    fd_out: usize,
    off_out_ptr: usize,
    len: usize,
    flags: u32,
) -> Result<u64, i64> {
    if flags != 0 {
        return Err(EINVAL);
    }
    let (input, output) = (file(fd_in)?, file(fd_out)?);
    let from = position(&input, off_in_ptr)?;
    let to = position(&output, off_out_ptr)?;
    let len = len.min(MAX_COPY);
    let (in_stat, out_stat) = (input.stat().map_err(errno)?, output.stat().map_err(errno)?);
    if in_stat.info.kind != NodeKind::File || out_stat.info.kind != NodeKind::File {
        return Err(EINVAL);
    }
    let is_same = (in_stat.device, in_stat.info.ino) == (out_stat.device, out_stat.info.ino);
    if is_same && from.abs_diff(to) < len as u64 {
        return Err(EINVAL);
    }

    let mut buffer = Scratch::new(len.min(COPY_BUFFER))?;
    let mut copied = 0;
    while copied < len {
        let wanted = (len - copied).min(buffer.len());
        let result = input
            .read_at(from + copied as u64, &mut buffer[..wanted])
            .and_then(|count| output.write_at(to + copied as u64, &buffer[..count]));
        match result {
            Ok(count) => {
                copied += count;
                // This was the end of the file, or of the space.
                if count < wanted {
                    break;
                }
            }
            Err(_) if copied > 0 => break,
            Err(err) => return Err(errno(err)),
        }
    }
    set_position(&input, off_in_ptr, from + copied as u64)?;
    set_position(&output, off_out_ptr, to + copied as u64)?;
    Ok(copied as u64)
}

/// The position at this address, or that of the file if there is no address.
fn position(file: &File, ptr: usize) -> Result<u64, i64> {
    if ptr == 0 {
        return file.seek(0, 1).map_err(errno);
    }
    uaccess::check_write(ptr, 8)?;
    u64::try_from(read_word(ptr)? as i64).map_err(|_| EINVAL)
}

fn set_position(file: &File, ptr: usize, position: u64) -> Result<(), i64> {
    if ptr == 0 {
        return file.seek(position as i64, 0).map(|_| ()).map_err(errno);
    }
    write_user_u64(ptr, position)
}

/// Copies from a file to anything that can be written.
pub(super) fn sendfile(
    fd_out: usize,
    fd_in: usize,
    offset_ptr: usize,
    len: usize,
) -> Result<u64, i64> {
    let (output, input) = (file(fd_out)?, file(fd_in)?);
    if !input.is_seekable() || output.status_flags() & O_APPEND != 0 {
        return Err(EINVAL);
    }
    let from = position(&input, offset_ptr)?;
    let len = len.min(MAX_TRANSFER);
    let mut buffer = Scratch::new(len.min(COPY_BUFFER))?;
    let mut sent = 0;
    while sent < len {
        let wanted = (len - sent).min(buffer.len());
        let read = input.read_at(from + sent as u64, &mut buffer[..wanted]);
        let result = match read.map_err(errno) {
            Ok(0) => break,
            Ok(count) => write_bytes(&output, &buffer[..count]).map(|sent| (sent, count)),
            Err(err) => Err(err),
        };
        match result {
            Ok((written, count)) => {
                sent += written;
                if written < count {
                    break;
                }
            }
            Err(_) if sent > 0 => break,
            Err(err) => return Err(err),
        }
    }
    set_position(&input, offset_ptr, from + sent as u64)?;
    Ok(sent as u64)
}

/// Flags of `splice` and its relatives. Only one of them changes something.
const SPLICE_NONBLOCK: u32 = 2;
const SPLICE_FLAGS: u32 = 0xf;

/// Runs something with a pipe. With nothing to do, it waits if it may.
fn use_pipe<T>(
    file: &File,
    is_impatient: bool,
    mut action: impl FnMut(&mut Pipe) -> fs::FsResult<T>,
) -> Result<T, i64> {
    let mut run = || file.with_pipe(&mut action);
    let result = match run() {
        Err(VfsError::WouldBlock) if !is_impatient => waiting::wait_for_file(file, run)?,
        result => result,
    };
    result.map_err(write_errno)
}

/// How much more fits into a pipe, after waiting for that.
fn wait_for_room(file: &File, is_impatient: bool) -> Result<usize, i64> {
    use_pipe(file, is_impatient, |pipe| {
        if pipe.readers == 0 {
            return Err(VfsError::BrokenPipe);
        }
        match pipe.has_space() {
            true => Ok(pipe.room()),
            false => Err(VfsError::WouldBlock),
        }
    })
}

fn can_read(file: &File) -> bool {
    const WRITE_ONLY: u32 = 1;
    file.status_flags() & O_ACCMODE != WRITE_ONLY
}

fn can_write(file: &File) -> bool {
    file.status_flags() & O_ACCMODE != 0
}

/// Moves data between a pipe and something else, as often as it is there at once.
pub(super) fn splice(
    (fd_in, offset_in): (usize, usize),
    (fd_out, offset_out): (usize, usize),
    len: usize,
    flags: u32,
) -> Result<u64, i64> {
    if flags & !SPLICE_FLAGS != 0 {
        return Err(EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let (input, output) = (file(fd_in)?, file(fd_out)?);
    if !can_read(&input) || !can_write(&output) {
        return Err(EBADF);
    }
    let (from_pipe, to_pipe) = (input.is_pipe(), output.is_pipe());
    if from_pipe && offset_in != 0 || to_pipe && offset_out != 0 {
        return Err(ESPIPE);
    }
    let is_impatient =
        |file: &File| flags & SPLICE_NONBLOCK != 0 || file.status_flags() & O_NONBLOCK != 0;
    let len = len.min(COPY_BUFFER);
    if to_pipe {
        let room = wait_for_room(&output, is_impatient(&output))?;
        let mut buffer = Scratch::new(len.min(room))?;
        if input.is_seekable() {
            let from = position(&input, offset_in)?;
            let count = input.read_at(from, &mut buffer).map_err(errno)?;
            let count = write_bytes(&output, &buffer[..count])?;
            set_position(&input, offset_in, from + count as u64)?;
            return Ok(count as u64);
        }
        if offset_in != 0 {
            return Err(ESPIPE);
        }
        if from_pipe {
            let count = use_pipe(&input, is_impatient(&input), |pipe| pipe.read(&mut buffer))?;
            return write_bytes(&output, &buffer[..count]).map(|count| count as u64);
        }
        let count = match input.is_socket() {
            true => sockets::read_bytes(&input, &mut buffer)?,
            false => {
                let mut read = || input.read(&mut buffer);
                let result = match read() {
                    Err(VfsError::WouldBlock) if input.status_flags() & O_NONBLOCK == 0 => {
                        waiting::wait_for_file(&input, read)?
                    }
                    result => result,
                };
                result.map_err(errno)?
            }
        };
        return write_bytes(&output, &buffer[..count]).map(|count| count as u64);
    }
    if !from_pipe || output.status_flags() & O_APPEND != 0 {
        return Err(EINVAL);
    }
    let to = match offset_out {
        0 => None,
        _ if !output.is_seekable() => return Err(ESPIPE),
        offset => Some(position(&output, offset)?),
    };
    let mut buffer = Scratch::new(len)?;
    let count = use_pipe(&input, is_impatient(&input), |pipe| pipe.read(&mut buffer))?;
    let data = &buffer[..count];
    let written = match to {
        Some(to) => output.write_at(to, data).map_err(errno),
        None => write_bytes(&output, data),
    };
    // What did not fit stays in the pipe.
    let rest = &data[written.as_ref().map_or(0, |written| *written)..];
    if !rest.is_empty() {
        input.with_pipe(|pipe| pipe.put_back(rest)).map_err(errno)?;
    }
    let written = written?;
    if let Some(to) = to {
        set_position(&output, offset_out, to + written as u64)?;
    }
    Ok(written as u64)
}

/// Copies what is in a pipe to another one, and leaves it there.
pub(super) fn tee(fd_in: usize, fd_out: usize, len: usize, flags: u32) -> Result<u64, i64> {
    if flags & !SPLICE_FLAGS != 0 {
        return Err(EINVAL);
    }
    let (input, output) = (file(fd_in)?, file(fd_out)?);
    if !can_read(&input) || !can_write(&output) {
        return Err(EBADF);
    }
    if !input.is_pipe() || !output.is_pipe() {
        return Err(EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let is_impatient = flags & SPLICE_NONBLOCK != 0;
    let room = wait_for_room(&output, is_impatient)?;
    let mut buffer = Scratch::new(len.min(room).min(COPY_BUFFER))?;
    let count = use_pipe(&input, is_impatient, |pipe| pipe.peek(&mut buffer))?;
    write_bytes(&output, &buffer[..count]).map(|count| count as u64)
}

/// Copies memory into a pipe, or from it.
pub(super) fn vmsplice(fd: usize, parts: usize, count: usize, flags: u32) -> Result<u64, i64> {
    if flags & !SPLICE_FLAGS != 0 {
        return Err(EINVAL);
    }
    let file = file(fd)?;
    if !file.is_pipe() {
        return Err(EBADF);
    }
    match can_write(&file) {
        true => writev(fd, parts, count, None),
        false => readv(fd, parts, count, None),
    }
}

/// Reserves space for a part of a file, or gives it back.
pub(super) fn fallocate(fd: usize, mode: i32, offset: i64, len: i64) -> Result<u64, i64> {
    const KEEP_SIZE: i32 = 1;
    const PUNCH_HOLE: i32 = 2;
    let file = file(fd)?;
    let start = u64::try_from(offset).map_err(|_| EINVAL)?;
    let len = u64::try_from(len)
        .ok()
        .filter(|len| *len > 0)
        .ok_or(EINVAL)?;
    let end = start
        .checked_add(len)
        .filter(|end| *end <= i64::MAX as u64)
        .ok_or(EFBIG)?;
    let is_hole = match mode {
        0 => false,
        // The disk format cannot tell that space after the end of a file is meant to be
        // there, so that a check of the disk would report it as damage.
        KEEP_SIZE if end > file.stat().map_err(errno)?.info.size => return Err(EOPNOTSUPP),
        KEEP_SIZE => false,
        _ if mode == PUNCH_HOLE | KEEP_SIZE => true,
        _ => return Err(EOPNOTSUPP),
    };
    file.reserve(start, end, is_hole)
        .map(|()| 0)
        .map_err(|err| match err {
            VfsError::NoDevice => ENODEV,
            err => errno(err),
        })
}

pub(super) fn truncate(path_ptr: usize, len: i64) -> Result<u64, i64> {
    let len = u64::try_from(len).map_err(|_| EINVAL)?;
    let target = target(AT_FDCWD, path_ptr, 0)?;
    let options = OpenOptions {
        write: true,
        ..OpenOptions::default()
    };
    let file = fs::open(target.at(), options, user()).map_err(errno)?;
    done(file.truncate(len))
}

pub(super) fn ftruncate(fd: usize, len: i64) -> Result<u64, i64> {
    let len = u64::try_from(len).map_err(|_| EINVAL)?;
    done(file(fd)?.truncate(len))
}

pub(super) fn fsync(fd: usize) -> Result<u64, i64> {
    done(file(fd)?.sync())
}

pub(super) fn sync() -> Result<u64, i64> {
    done(fs::sync())
}

pub(super) fn readahead(fd: usize) -> Result<u64, i64> {
    let file = file(fd)?;
    if !file.rights().read {
        return Err(EBADF);
    }
    if file.special().is_some() || !can_seek(&file) {
        return Err(EINVAL);
    }
    Ok(0)
}

pub(super) fn fadvise(fd: usize, offset: i64, advice: i32) -> Result<u64, i64> {
    if !(0..=5).contains(&advice) || offset < 0 {
        return Err(EINVAL);
    }
    file(fd).map(|_| 0)
}

// Descriptors

pub(super) fn open(dirfd: i32, path_ptr: usize, flags: i32, mode: u32) -> Result<u64, i64> {
    let (mut options, close_on_exec) = open_options(flags)?;
    let target = target(dirfd, path_ptr, 0)?;
    let context = process::file_context();
    options.mode = mode as u16 & 0o7777 & !context.umask;
    options.terminal = context.terminal;
    let file = fs::open(target.at(), options, context.credentials).map_err(errno)?;
    if !options.is_nonblocking && !file.has_peer() {
        waiting::wait_for_file(&file, || {
            if file.has_peer() {
                Ok(())
            } else {
                Err(VfsError::WouldBlock)
            }
        })?
        .map_err(errno)?;
    }
    if flags & O_NOCTTY == 0 && file.is_terminal() {
        // The first terminal that the leader of a session opens becomes that of the session, but
        // not by a name that can mean several.
        let is_shared = matches!(
            file.stat().map_err(errno)?.info.kind,
            NodeKind::Device(DeviceKind::Console | DeviceKind::Front)
        );
        let _ = !is_shared && file.adopt_terminal().unwrap_or(false);
    }
    process::add_file(file, close_on_exec)
        .map(|fd| fd as u64)
        .map_err(errno)
}

/// Creates an empty file, a named pipe, or the name of a socket.
pub(super) fn mknod(dirfd: i32, path_ptr: usize, mode: u32) -> Result<u64, i64> {
    const KIND: u32 = 0o170000;
    let target = target(dirfd, path_ptr, 0)?;
    let context = process::file_context();
    let permissions = mode as u16 & 0o7777 & !context.umask;
    let content = match mode & KIND {
        0 | 0o100000 => NewContent::File,
        0o010000 => NewContent::Fifo,
        0o140000 => NewContent::Socket,
        // Devices exist only in `/dev`, where the kernel creates them.
        0o020000 | 0o060000 => return Err(EPERM),
        _ => return Err(EINVAL),
    };
    done(fs::create_node(
        target.at(),
        content,
        permissions,
        context.credentials,
    ))
}

fn open_options(flags: i32) -> Result<(OpenOptions, bool), i64> {
    /// Without `O_DIRECTORY`, which is always set as well.
    const O_TMPFILE: i32 = 0o2000_0000;

    let has = |flag: i32| flags & flag != 0;
    let directory = has(O_DIRECTORY);
    let no_follow = has(O_NOFOLLOW);
    let close_on_exec = has(O_CLOEXEC as i32);
    if has(O_PATH as i32) {
        // The other flags have no meaning then.
        let options = OpenOptions {
            is_only_path: true,
            directory,
            no_follow,
            flags: O_PATH,
            ..OpenOptions::default()
        };
        return Ok((options, close_on_exec));
    }
    let (read, write) = match flags & O_ACCMODE as i32 {
        O_RDONLY_ACCESS => (true, false),
        O_WRONLY_ACCESS => (false, true),
        O_RDWR_ACCESS => (true, true),
        _ => return Err(EINVAL),
    };
    if has(O_TMPFILE) {
        return Err(EOPNOTSUPP);
    }
    if directory && has(O_CREAT) {
        return Err(EINVAL);
    }
    let is_nonblocking = has(O_NONBLOCK as i32);
    let kept = O_ACCMODE | O_APPEND | O_NONBLOCK | O_SYNC;
    let options = OpenOptions {
        read,
        write,
        create: has(O_CREAT),
        exclusive: has(O_EXCL),
        truncate: has(O_TRUNC),
        append: has(O_APPEND as i32),
        directory,
        no_follow,
        flags: flags as u32 & kept,
        is_nonblocking,
        ..OpenOptions::default()
    };
    Ok((options, close_on_exec))
}

pub(super) fn close(fd: usize) -> Result<u64, i64> {
    done(process::close_file(fd))
}

pub(super) fn pipe(pipefd: usize, flags: u32) -> Result<u64, i64> {
    if flags & !(O_NONBLOCK | O_CLOEXEC) != 0 {
        return Err(EINVAL);
    }
    uaccess::check_write(pipefd, 8)?;
    let close_on_exec = flags & O_CLOEXEC != 0;
    let (output, input) = fs::create_pipe(flags & O_NONBLOCK);
    let read_fd = process::add_file(output, close_on_exec).map_err(errno)?;
    let write_fd = process::add_file(input, close_on_exec).map_err(|err| {
        let _ = process::close_file(read_fd);
        errno(err)
    })?;
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&(read_fd as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(write_fd as u32).to_le_bytes());
    uaccess::write_bytes(pipefd, &out)?;
    Ok(0)
}

pub(super) fn dup(fd: usize) -> Result<u64, i64> {
    process::add_file(file(fd)?, false)
        .map(|fd| fd as u64)
        .map_err(errno)
}

pub(super) fn dup2(old: usize, new: usize) -> Result<u64, i64> {
    let file = file(old)?;
    if old != new {
        process::replace_file(new, file, false).map_err(errno)?;
    }
    Ok(new as u64)
}

/// Whether numbers of two processes lead to the same open file. Which one comes first in an order is
/// not told, because that would say something about addresses in the kernel.
pub(super) fn kcmp(
    pids: [i32; 2],
    kind: i32,
    [first, second]: [usize; 2],
) -> Result<u64, i64> {
    const FILE: i32 = 0;
    const LAST: i32 = 7;
    const NOT_THE_SAME: u64 = 3;
    match kind {
        FILE => {}
        1..=LAST => return Err(EOPNOTSUPP),
        _ => return Err(EINVAL),
    }
    let open = |pid: i32, number| {
        let pid = u64::try_from(pid).map_err(|_| ESRCH)?;
        let file = process::opened(pid, number).ok_or(ESRCH)?;
        file.map_err(|err| match err {
            VfsError::PermissionDenied => EPERM,
            _ => EBADF,
        })
    };
    let (first, second) = (open(pids[0], first)?, open(pids[1], second)?);
    Ok(if first.is_same(&second) { 0 } else { NOT_THE_SAME })
}

pub(super) fn dup3(old: usize, new: usize, flags: u32) -> Result<u64, i64> {
    if flags & !O_CLOEXEC != 0 || old == new {
        return Err(EINVAL);
    }
    process::replace_file(new, file(old)?, flags & O_CLOEXEC != 0).map_err(errno)?;
    Ok(new as u64)
}

pub(super) fn fcntl(fd: usize, cmd: i32, arg: u64) -> Result<u64, i64> {
    const F_DUPFD: i32 = 0;
    const F_GETFD: i32 = 1;
    const F_SETFD: i32 = 2;
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    const F_GETLK: i32 = 5;
    const F_SETLK: i32 = 6;
    const F_SETLKW: i32 = 7;
    const F_OFD_GETLK: i32 = 36;
    const F_OFD_SETLK: i32 = 37;
    const F_OFD_SETLKW: i32 = 38;
    const F_DUPFD_CLOEXEC: i32 = 1030;
    const F_SETPIPE_SZ: i32 = 1031;
    const F_GETPIPE_SZ: i32 = 1032;
    const F_ADD_SEALS: i32 = 1033;
    const F_GET_SEALS: i32 = 1034;
    const ALL_SEALS: u32 = fs::SEAL_SEALS
        | fs::SEAL_SHRINKING
        | fs::SEAL_GROWING
        | fs::SEAL_WRITES
        | fs::SEAL_LATER_WRITES;

    let file = file(fd)?;
    match cmd {
        F_GETLK | F_OFD_GETLK => find_record(&file, arg as usize, cmd == F_OFD_GETLK),
        F_SETLK | F_SETLKW => set_record(fd, &file, arg as usize, cmd == F_SETLKW, false),
        F_OFD_SETLK | F_OFD_SETLKW => {
            set_record(fd, &file, arg as usize, cmd == F_OFD_SETLKW, true)
        }
        F_DUPFD | F_DUPFD_CLOEXEC => {
            let minimum = usize::try_from(arg).map_err(|_| EINVAL)?;
            if minimum >= process::MAX_FDS {
                return Err(EINVAL);
            }
            process::add_file_from(minimum, file, cmd == F_DUPFD_CLOEXEC)
                .map(|fd| fd as u64)
                .map_err(errno)
        }
        F_SETPIPE_SZ => {
            let size = usize::try_from(arg as u32).map_err(|_| EINVAL)?;
            if size > i32::MAX as usize {
                return Err(EINVAL);
            }
            if size > pipe::LARGEST {
                return Err(EPERM);
            }
            let size = file
                .with_pipe(|pipe| Ok(pipe.resize(size)))
                .map_err(errno)?;
            size.map(|size| size as u64).ok_or(EBUSY)
        }
        F_GETPIPE_SZ => file
            .with_pipe(|pipe| Ok(pipe.capacity() as u64))
            .map_err(errno),
        F_ADD_SEALS if arg & !u64::from(ALL_SEALS) != 0 => Err(EINVAL),
        F_ADD_SEALS => done(file.add_seals(arg as u32)),
        F_GET_SEALS => file.seals().map(u64::from).map_err(errno),
        F_GETFD => process::close_on_exec(fd).map(u64::from).map_err(errno),
        F_SETFD => done(process::set_close_on_exec(fd, normalize_fd_flags(arg) != 0)),
        F_GETFL => Ok(u64::from(file.status_flags())),
        F_SETFL => {
            let kept = file.status_flags() & !SETTABLE_STATUS_FLAGS;
            let flags = kept | arg as u32 & SETTABLE_STATUS_FLAGS;
            file.set_status_flags(flags, flags & O_APPEND != 0);
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

/// Size of `struct flock`, and the kinds of locks in it.
const FLOCK_SIZE: usize = 32;
const F_RDLCK: i16 = 0;
const F_WRLCK: i16 = 1;
const F_UNLCK: i16 = 2;

/// Reads a `struct flock`: the lock, with no kind for one that is given back.
fn read_record(
    file: &File,
    address: usize,
    is_shared: bool,
) -> Result<(LockOwner, ByteRange, Option<LockKind>), i64> {
    const SEEK_SET: i16 = 0;
    const SEEK_CUR: i16 = 1;
    const SEEK_END: i16 = 2;
    let bytes = uaccess::read_array::<FLOCK_SIZE>(address)?;
    let short = |at: usize| i16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let long = |at: usize| {
        let mut value = [0; 8];
        value.copy_from_slice(&bytes[at..at + 8]);
        i64::from_le_bytes(value)
    };
    let kind = match short(0) {
        F_RDLCK => Some(LockKind::Shared),
        F_WRLCK => Some(LockKind::Exclusive),
        F_UNLCK => None,
        _ => return Err(EINVAL),
    };
    let base = match short(2) {
        SEEK_SET => 0,
        SEEK_CUR => file.seek(0, 1).map_err(errno)? as i64,
        SEEK_END => file.stat().map_err(errno)?.info.size as i64,
        _ => return Err(EINVAL),
    };
    let (offset, len) = (long(8), long(16));
    let start = base.checked_add(offset).ok_or(EOVERFLOW)?;
    let (start, end) = match len {
        0 => (start, None),
        1.. => (start, Some(start.checked_add(len).ok_or(EOVERFLOW)?)),
        // A negative length means the bytes before.
        _ => (start.checked_add(len).ok_or(EINVAL)?, Some(start)),
    };
    let start = u64::try_from(start).map_err(|_| EINVAL)?;
    let range = ByteRange {
        start,
        end: end.map_or(u64::MAX, |end| end as u64),
    };
    let owner = if is_shared {
        // Such a lock belongs to no process.
        if bytes[24..28] != [0; 4] {
            return Err(EINVAL);
        }
        file.as_lock_owner().map_err(errno)?
    } else {
        LockOwner::Process(process::current_pid().ok_or(ESRCH)?)
    };
    Ok((owner, range, kind))
}

/// Tells which lock is in the way of another one.
fn find_record(file: &File, address: usize, is_shared: bool) -> Result<u64, i64> {
    let (owner, range, kind) = read_record(file, address, is_shared)?;
    let kind = kind.ok_or(EINVAL)?;
    let wanted = Record { owner, range, kind };
    let Some(held) = file.find_record(&wanted).map_err(errno)? else {
        uaccess::write_bytes(address, &F_UNLCK.to_le_bytes())?;
        return Ok(0);
    };
    let kind = match held.kind {
        LockKind::Shared => F_RDLCK,
        LockKind::Exclusive => F_WRLCK,
    };
    let len = match held.range.end {
        u64::MAX => 0,
        end => end - held.range.start,
    };
    let pid = match held.owner {
        LockOwner::Process(pid) => pid as i32,
        LockOwner::OpenFile(_) => -1,
    };
    let mut bytes = [0; FLOCK_SIZE];
    bytes[..2].copy_from_slice(&kind.to_le_bytes());
    bytes[8..16].copy_from_slice(&held.range.start.to_le_bytes());
    bytes[16..24].copy_from_slice(&len.to_le_bytes());
    bytes[24..28].copy_from_slice(&pid.to_le_bytes());
    uaccess::write_bytes(address, &bytes)?;
    Ok(0)
}

fn set_record(
    fd: usize,
    file: &File,
    address: usize,
    waits: bool,
    is_shared: bool,
) -> Result<u64, i64> {
    let (owner, range, kind) = read_record(file, address, is_shared)?;
    let Some(kind) = kind else {
        return done(file.remove_record(owner, range));
    };
    let wanted = Record { owner, range, kind };
    if waits {
        let tid = process::current_tid().ok_or(ESRCH)?;
        let waiter = match owner {
            LockOwner::Process(pid) => Some((pid, tid)),
            LockOwner::OpenFile(_) => None,
        };
        let result = waiting::wait_for_lock(|| file.add_record(wanted, waiter));
        if waiter.is_some() {
            fs::end_record_wait(tid);
        }
        result?.map_err(errno)?;
    } else {
        file.add_record(wanted, None).map_err(errno)?;
    }
    // Another thread may have closed the descriptor meanwhile, before there was a lock to
    // release. Then nothing would ever release it.
    if !is_shared && !process::file(fd).is_ok_and(|now| now.is_same(file)) {
        file.remove_record(owner, range).map_err(errno)?;
        return Err(EBADF);
    }
    Ok(0)
}

pub(super) fn flock(fd: usize, operation: i32) -> Result<u64, i64> {
    const LOCK_NB: i32 = 4;
    let kind = match operation & !LOCK_NB {
        1 => Some(LockKind::Shared),
        2 => Some(LockKind::Exclusive),
        8 => None,
        _ => return Err(EINVAL),
    };
    let file = file(fd)?;
    if operation & LOCK_NB != 0 {
        return done(file.lock(kind));
    }
    done(waiting::wait_for_lock(|| file.lock(kind))?)
}

// Directories and names

pub(super) fn chdir(path_ptr: usize) -> Result<u64, i64> {
    enter(target(AT_FDCWD, path_ptr, 0)?)
}

pub(super) fn fchdir(fd: usize) -> Result<u64, i64> {
    enter(target_of_file(fd)?)
}

fn enter(target: Target) -> Result<u64, i64> {
    let directory = fs::enter_directory(target.at(), user()).map_err(errno)?;
    process::set_cwd(directory);
    Ok(0)
}

/// Changes what `/` means for this process and those that it starts.
pub(super) fn chroot(path_ptr: usize) -> Result<u64, i64> {
    let target = target(AT_FDCWD, path_ptr, 0)?;
    let root = fs::enter_directory(target.at(), user()).map_err(errno)?;
    if !user().may_administer() {
        return Err(EPERM);
    }
    process::set_root(root);
    Ok(0)
}

pub(super) fn getcwd(buf: usize, size: usize) -> Result<u64, i64> {
    let context = process::file_context();
    let path = match (context.cwd, context.root) {
        (Some(directory), root) => directory.directory_path(root.as_ref()).map_err(errno)?,
        (None, None) => String::from("/"),
        // It still is in the old root.
        (None, Some(_)) => return Err(ENOENT),
    };
    if path.len() + 1 > size {
        return Err(ERANGE);
    }
    let mut text = path.into_bytes();
    text.push(0);
    uaccess::write_bytes(buf, &text)?;
    Ok(text.len() as u64)
}

pub(super) fn mkdir(dirfd: i32, path_ptr: usize, mode: u32) -> Result<u64, i64> {
    let target = target(dirfd, path_ptr, 0)?;
    let context = process::file_context();
    let mode = mode as u16 & 0o1777 & !context.umask;
    done(fs::create_directory(target.at(), mode, context.credentials))
}

pub(super) fn unlink(dirfd: i32, path_ptr: usize, flags: i32) -> Result<u64, i64> {
    check_flags(flags, AT_REMOVEDIR)?;
    let target = target(dirfd, path_ptr, 0)?;
    done(if flags & AT_REMOVEDIR != 0 {
        fs::remove_directory(target.at(), user())
    } else {
        fs::unlink(target.at(), user())
    })
}

pub(super) fn rename(
    old_dirfd: i32,
    old_ptr: usize,
    new_dirfd: i32,
    new_ptr: usize,
    flags: u32,
) -> Result<u64, i64> {
    if flags & !RENAME_NOREPLACE != 0 {
        return Err(EINVAL);
    }
    let old = target(old_dirfd, old_ptr, 0)?;
    let new = target(new_dirfd, new_ptr, 0)?;
    done(fs::rename(old.at(), new.at(), flags == 0, user()))
}

pub(super) fn link(
    old_dirfd: i32,
    old_ptr: usize,
    new_dirfd: i32,
    new_ptr: usize,
    flags: i32,
) -> Result<u64, i64> {
    check_flags(flags, AT_SYMLINK_FOLLOW)?;
    let old = target(old_dirfd, old_ptr, 0)?;
    let new = target(new_dirfd, new_ptr, 0)?;
    let follow = flags & AT_SYMLINK_FOLLOW != 0;
    done(fs::link(old.at(), new.at(), follow, user()))
}

pub(super) fn symlink(target_ptr: usize, dirfd: i32, link_ptr: usize) -> Result<u64, i64> {
    let content = read_user_cstr_errno(target_ptr)?;
    if content.is_empty() {
        return Err(ENOENT);
    }
    let link = target(dirfd, link_ptr, 0)?;
    done(fs::create_symlink(&content, link.at(), user()))
}

pub(super) fn readlink(dirfd: i32, path_ptr: usize, buf: usize, len: usize) -> Result<u64, i64> {
    if len == 0 {
        return Err(EINVAL);
    }
    let link = target(dirfd, path_ptr, 0)?;
    let content = fs::read_link(link.at(), user()).map_err(errno)?;
    let count = content.len().min(len);
    uaccess::write_bytes(buf, &content[..count])?;
    Ok(count as u64)
}

/// With `is_old`, the entries are as `getdents` has them: the type is in the last byte.
pub(super) fn getdents(fd: usize, dirp: usize, count: usize, is_old: bool) -> Result<u64, i64> {
    let header = if is_old { 18 } else { 19 };

    let file = file(fd)?;
    uaccess::check_range(dirp, count.min(MAX_TRANSFER))?;
    let start = file.seek(0, 1);
    let mut out = Scratch::new(count.min(scratch::SIZE))?;
    let mut written = 0;
    let mut is_too_small = false;
    file.read_directory(|entry, next| {
        let name = entry.name.as_bytes();
        let len = align8(header + name.len() + 1 + usize::from(is_old));
        let Some(slot) = out.get_mut(written..written + len) else {
            is_too_small = written == 0;
            return false;
        };
        slot.fill(0);
        slot[0..8].copy_from_slice(&entry.ino.to_le_bytes());
        slot[8..16].copy_from_slice(&next.to_le_bytes());
        slot[16..18].copy_from_slice(&(len as u16).to_le_bytes());
        // The type is the same number as in the mode, without the permissions.
        slot[if is_old { len - 1 } else { 18 }] = (file_type(entry.kind) >> 12) as u8;
        slot[header..header + name.len()].copy_from_slice(name);
        written += len;
        true
    })
    .map_err(errno)?;
    if is_too_small {
        return Err(EINVAL);
    }
    if let Err(err) = fill(dirp, &out[..written]) {
        let _ = start.and_then(|start| file.seek(start as i64, 0));
        return Err(err);
    }
    Ok(written as u64)
}

// Permissions, owners, and times

pub(super) fn access(dirfd: i32, path_ptr: usize, mode: i32, flags: i32) -> Result<u64, i64> {
    check_flags(flags, AT_SYMLINK_NOFOLLOW | AT_EACCESS | AT_EMPTY_PATH)?;
    check_flags(mode, ACCESS_R_OK | ACCESS_W_OK | ACCESS_X_OK)?;
    let target = target(dirfd, path_ptr, flags)?;
    // Setuid programs ask what the user who started them may do.
    let user = if flags & AT_EACCESS != 0 {
        user()
    } else {
        user().real()
    };
    let all = [
        (ACCESS_R_OK, Access::Read),
        (ACCESS_W_OK, Access::Write),
        (ACCESS_X_OK, Access::Execute),
    ];
    let wanted: Vec<Access> = all
        .into_iter()
        .filter(|(bit, _)| mode & bit != 0)
        .map(|(_, access)| access)
        .collect();
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    done(fs::check_access(target.at(), &wanted, follow, user))
}

pub(super) fn chmod(dirfd: i32, path_ptr: usize, mode: u32, flags: i32) -> Result<u64, i64> {
    check_flags(flags, AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)?;
    let target = target(dirfd, path_ptr, flags)?;
    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        let stat = fs::stat(target.at(), false, user()).map_err(errno)?;
        if stat.info.kind == NodeKind::Symlink {
            return Err(EOPNOTSUPP);
        }
    }
    done(fs::set_mode(target.at(), mode as u16, user()))
}

pub(super) fn fchmod(fd: usize, mode: u32) -> Result<u64, i64> {
    done(fs::set_mode(target_of_file(fd)?.at(), mode as u16, user()))
}

pub(super) fn chown(
    dirfd: i32,
    path_ptr: usize,
    uid: u64,
    gid: u64,
    flags: i32,
) -> Result<u64, i64> {
    check_flags(flags, AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)?;
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    change_owner(target(dirfd, path_ptr, flags)?, follow, uid, gid)
}

pub(super) fn fchown(fd: usize, uid: u64, gid: u64) -> Result<u64, i64> {
    change_owner(target_of_file(fd)?, true, uid, gid)
}

fn change_owner(target: Target, follow: bool, uid: u64, gid: u64) -> Result<u64, i64> {
    // -1 keeps an owner or a group.
    let (uid, gid) = (uid as u32, gid as u32);
    done(fs::set_owner(target.at(), follow, uid, gid, user()))
}

pub(super) fn utime(path_ptr: usize, times_ptr: usize) -> Result<u64, i64> {
    let times = if times_ptr == 0 {
        SetTimes::Now
    } else {
        let seconds = |offset| nanoseconds(read_word_at(times_ptr, offset)? as i64, 0);
        SetTimes::To(NewTimes {
            atime: Some(seconds(0)?),
            mtime: Some(seconds(8)?),
        })
    };
    let target = target(AT_FDCWD, path_ptr, 0)?;
    done(fs::set_times(target.at(), true, times, user()))
}

pub(super) fn utimes(dirfd: i32, path_ptr: usize, times_ptr: usize) -> Result<u64, i64> {
    let times = if times_ptr == 0 {
        SetTimes::Now
    } else {
        let time = |offset| {
            let micros = read_word_at(times_ptr, offset + 8)? as i64;
            if !(0..1_000_000).contains(&micros) {
                return Err(EINVAL);
            }
            nanoseconds(read_word_at(times_ptr, offset)? as i64, micros * 1000)
        };
        SetTimes::To(NewTimes {
            atime: Some(time(0)?),
            mtime: Some(time(16)?),
        })
    };
    let target = target(dirfd, path_ptr, 0)?;
    done(fs::set_times(target.at(), true, times, user()))
}

pub(super) fn utimensat(
    dirfd: i32,
    path_ptr: usize,
    times_ptr: usize,
    flags: i32,
) -> Result<u64, i64> {
    const UTIME_NOW: i64 = 0x3fff_ffff;
    const UTIME_OMIT: i64 = 0x3fff_fffe;

    check_flags(flags, AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)?;
    // Without a path, this is `futimens`.
    let target = if path_ptr == 0 {
        target_of_file(usize::try_from(dirfd).map_err(|_| EFAULT)?)?
    } else {
        target(dirfd, path_ptr, flags)?
    };
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let times = if times_ptr == 0 {
        SetTimes::Now
    } else {
        let read = |offset| -> Result<(i64, i64), i64> {
            let word = |offset| read_word_at(times_ptr, offset);
            Ok((word(offset)? as i64, word(offset + 8)? as i64))
        };
        match (read(0)?, read(16)?) {
            ((_, UTIME_NOW), (_, UTIME_NOW)) => SetTimes::Now,
            ((_, UTIME_OMIT), (_, UTIME_OMIT)) => {
                return fs::stat(target.at(), follow, user())
                    .map(|_| 0)
                    .map_err(errno);
            }
            (atime, mtime) => {
                let time = |(seconds, nanos)| match nanos {
                    UTIME_NOW => Ok(Some(crate::time::now_nanos())),
                    UTIME_OMIT => Ok(None),
                    nanos => nanoseconds(seconds, nanos).map(Some),
                };
                SetTimes::To(NewTimes {
                    atime: time(atime)?,
                    mtime: time(mtime)?,
                })
            }
        }
    };
    done(fs::set_times(target.at(), follow, times, user()))
}

fn nanoseconds(seconds: i64, nanos: i64) -> Result<u64, i64> {
    if !(0..NANOS).contains(&nanos) {
        return Err(EINVAL);
    }
    seconds
        .checked_mul(NANOS)
        .and_then(|time| time.checked_add(nanos))
        .and_then(|time| u64::try_from(time).ok())
        .ok_or(EINVAL)
}

// Information

pub(super) fn stat(dirfd: i32, path_ptr: usize, buf: usize, flags: i32) -> Result<u64, i64> {
    check_flags(flags, AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT)?;
    let target = target(dirfd, path_ptr, flags)?;
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let stat = fs::stat(target.at(), follow, user()).map_err(errno)?;
    write_stat(buf, &stat)
}

pub(super) fn fstat(fd: usize, buf: usize) -> Result<u64, i64> {
    write_stat(buf, &file(fd)?.stat().map_err(errno)?)
}

pub(super) fn statx(dirfd: i32, path_ptr: usize, flags: i32, buf: usize) -> Result<u64, i64> {
    const AT_STATX_SYNC_TYPE: i32 = 0x6000;
    check_flags(
        flags,
        AT_SYMLINK_NOFOLLOW
            | AT_SYMLINK_FOLLOW
            | AT_EMPTY_PATH
            | AT_NO_AUTOMOUNT
            | AT_STATX_SYNC_TYPE,
    )?;
    let target = target(dirfd, path_ptr, flags)?;
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let stat = fs::stat(target.at(), follow, user()).map_err(errno)?;
    write_statx(buf, &stat)
}

// Files have no extended attributes. That is an ordinary answer for programs.

pub(super) fn no_attribute(path_ptr: usize, follow: bool) -> Result<u64, i64> {
    list_attributes(path_ptr, follow).and(Err(EOPNOTSUPP))
}

pub(super) fn no_open_attribute(fd: usize) -> Result<u64, i64> {
    file(fd).and(Err(EOPNOTSUPP))
}

pub(super) fn list_attributes(path_ptr: usize, follow: bool) -> Result<u64, i64> {
    let target = target(AT_FDCWD, path_ptr, 0)?;
    fs::stat(target.at(), follow, user()).map_err(errno)?;
    Ok(0)
}

pub(super) fn list_open_attributes(fd: usize) -> Result<u64, i64> {
    file(fd).map(|_| 0)
}

/// Type of a file as in its mode.
fn file_type(kind: NodeKind) -> u32 {
    match kind {
        NodeKind::Fifo => 0o010000,
        NodeKind::Device(DeviceKind::Block(_)) => 0o060000,
        NodeKind::Device(_) => 0o020000,
        NodeKind::Directory => 0o040000,
        NodeKind::File => 0o100000,
        NodeKind::Symlink => 0o120000,
        NodeKind::Socket => 0o140000,
    }
}

fn mode_bits(stat: &Stat) -> u32 {
    file_type(stat.info.kind) | u32::from(stat.info.metadata.mode.0 & 0o7777)
}

/// Major and minor number of a device, as on Linux where it has the same one.
fn device_number(kind: NodeKind) -> (u32, u32) {
    let NodeKind::Device(device) = kind else {
        return (0, 0);
    };
    match device {
        DeviceKind::Null => (1, 3),
        DeviceKind::Zero => (1, 5),
        DeviceKind::Full => (1, 7),
        DeviceKind::Messages => (1, 11),
        DeviceKind::Random => (1, 8),
        DeviceKind::URandom => (1, 9),
        DeviceKind::Serial => (4, 64),
        DeviceKind::Tty => (5, 0),
        DeviceKind::Console => (5, 1),
        DeviceKind::Front => (4, 0),
        DeviceKind::Virtual(number) => (4, number as u32 + 1),
        DeviceKind::Ptmx => (5, 2),
        DeviceKind::Block(device) => device.number(),
        DeviceKind::Keyboard => (13, 0),
        DeviceKind::Input(number) => (13, 64 + number as u32),
        DeviceKind::Sound(device) => device.number(),
        DeviceKind::Display => (226, 0),
        DeviceKind::Graphics => (226, 128),
        // The number that Linux has for the switches of radios.
        DeviceKind::Wireless => (10, 242),
        DeviceKind::PtySlave(number) => (136, number as u32),
    }
}

/// Packs a device number into 64 bits as the C library expects it.
fn make_device((major, minor): (u32, u32)) -> u64 {
    u64::from(minor & 0xff)
        | u64::from(major & 0xfff) << 8
        | u64::from(minor & !0xff) << 12
        | u64::from(major & !0xfff) << 32
}

fn write_stat(buf: usize, stat: &Stat) -> Result<u64, i64> {
    let info = &stat.info;
    let mut out = [0u8; 144];
    let mut put = |offset: usize, bytes: &[u8]| {
        out[offset..offset + bytes.len()].copy_from_slice(bytes);
    };
    put(0, &make_device((0, stat.device as u32)).to_le_bytes());
    put(8, &info.ino.to_le_bytes());
    put(16, &u64::from(info.links).to_le_bytes());
    put(24, &mode_bits(stat).to_le_bytes());
    put(28, &info.metadata.owner.to_le_bytes());
    put(32, &info.metadata.group.to_le_bytes());
    put(40, &make_device(device_number(info.kind)).to_le_bytes());
    put(48, &info.size.to_le_bytes());
    put(56, &(FRAME_SIZE as u64).to_le_bytes());
    put(64, &info.sectors.to_le_bytes());
    for (offset, time) in [(72, info.atime), (88, info.mtime), (104, info.ctime)] {
        put(offset, &(time / NANOS as u64).to_le_bytes());
        put(offset + 8, &(time % NANOS as u64).to_le_bytes());
    }
    uaccess::write_bytes(buf, &out)?;
    Ok(0)
}

fn write_statx(buf: usize, stat: &Stat) -> Result<u64, i64> {
    const BASIC_STATS: u32 = 0x7ff;
    let info = &stat.info;
    let mut out = [0u8; 256];
    let mut put = |offset: usize, bytes: &[u8]| {
        out[offset..offset + bytes.len()].copy_from_slice(bytes);
    };
    put(0, &BASIC_STATS.to_le_bytes());
    put(4, &(FRAME_SIZE as u32).to_le_bytes());
    put(16, &info.links.to_le_bytes());
    put(20, &info.metadata.owner.to_le_bytes());
    put(24, &info.metadata.group.to_le_bytes());
    put(28, &(mode_bits(stat) as u16).to_le_bytes());
    put(32, &info.ino.to_le_bytes());
    put(40, &info.size.to_le_bytes());
    put(48, &info.sectors.to_le_bytes());
    for (offset, time) in [(64, info.atime), (96, info.ctime), (112, info.mtime)] {
        put(offset, &(time / NANOS as u64).to_le_bytes());
        put(offset + 8, &((time % NANOS as u64) as u32).to_le_bytes());
    }
    let (major, minor) = device_number(info.kind);
    put(128, &major.to_le_bytes());
    put(132, &minor.to_le_bytes());
    put(140, &(stat.device as u32).to_le_bytes());
    uaccess::write_bytes(buf, &out)?;
    Ok(0)
}

pub(super) fn statfs(path_ptr: usize, buf: usize) -> Result<u64, i64> {
    let target = target(AT_FDCWD, path_ptr, 0)?;
    write_statfs(buf, &fs::volume_stats(target.at(), user()).map_err(errno)?)
}

pub(super) fn fstatfs(fd: usize, buf: usize) -> Result<u64, i64> {
    write_statfs(buf, &file(fd)?.volume_stats().map_err(errno)?)
}

fn write_statfs(buf: usize, stats: &VolumeStats) -> Result<u64, i64> {
    let mut out = [0u8; 120];
    let fields = [
        stats.magic,
        stats.block_size,
        stats.blocks,
        stats.blocks_free,
        stats.blocks_available,
        stats.files,
        stats.files_free,
        0,
        fs::node::NAME_MAX as u64,
        stats.block_size,
    ];
    for (slot, field) in out.chunks_exact_mut(8).zip(fields) {
        slot.copy_from_slice(&field.to_le_bytes());
    }
    uaccess::write_bytes(buf, &out)?;
    Ok(0)
}

// Mounts

pub(super) fn mount(
    source_ptr: usize,
    target_ptr: usize,
    kind_ptr: usize,
    flags: u64,
    data_ptr: usize,
) -> Result<u64, i64> {
    const READ_ONLY: u64 = 1;
    const NO_SETUID: u64 = 2;
    const NO_PROGRAMS: u64 = 8;
    /// No files for devices, times of the last use, and messages. None of them matters here.
    const WITHOUT_EFFECT: u64 = 4 | 0x400 | 0x800 | 0x8000 | 0x20_0000;
    if !user().may_administer() {
        return Err(EPERM);
    }
    if flags & !(READ_ONLY | NO_SETUID | NO_PROGRAMS | WITHOUT_EFFECT) != 0 {
        return Err(EINVAL);
    }
    let data = match data_ptr {
        0 => String::new(),
        ptr => read_user_cstr_errno(ptr)?,
    };
    let options = fs::MountOptions {
        is_read_only: flags & READ_ONLY != 0,
        ignores_setuid: flags & NO_SETUID != 0,
        forbids_programs: flags & NO_PROGRAMS != 0,
        data: &data,
    };
    let source = read_user_cstr_errno(source_ptr)?;
    let kind = read_user_cstr_errno(kind_ptr)?;
    let target = target(AT_FDCWD, target_ptr, 0)?;
    fs::mount(&source, target.at(), &kind, &options)
        .map(|()| 0)
        .map_err(|err| match err {
            VfsError::NoDevice => ENODEV,
            err => errno(err),
        })
}

/// Makes a view of an encrypted part of a device: where it starts, how many sectors it has, and how
/// many are encrypted together. Returns the number N of `/dev/dm-N`.
pub(super) fn encrypted_open(
    fd: usize,
    [start, sectors, unit]: [u64; 3],
    key: usize,
    name: usize,
) -> Result<u64, i64> {
    if !user().may_administer() {
        return Err(EPERM);
    }
    let device = file(fd)?.block_device().ok_or(ENOTBLK)?;
    let name = read_user_cstr_errno(name)?;
    let mut key = uaccess::read_array(key)?;
    let result = fs::open_encrypted(device, start, sectors, unit, &key, &name);
    // Does not stay on the stack of the kernel.
    // SAFETY: this is ordinary memory. The compiler may not leave this out.
    unsafe { (&raw mut key).write_volatile([0; _]) };
    let disk = result.map_err(errno)?;
    let number = disk.trim_start_matches(|c: char| !c.is_ascii_digit());
    number.parse().map_err(|_| EINVAL)
}

pub(super) fn encrypted_close(name: usize) -> Result<u64, i64> {
    if !user().may_administer() {
        return Err(EPERM);
    }
    let name = read_user_cstr_errno(name)?;
    fs::close_encrypted(&name).map(|()| 0).map_err(errno)
}

pub(super) fn umount(target_ptr: usize, flags: i32) -> Result<u64, i64> {
    if !user().may_administer() {
        return Err(EPERM);
    }
    const DETACH: i32 = 2;
    const NO_FOLLOW: i32 = 8;
    check_flags(flags, DETACH | NO_FOLLOW)?;
    let follow = match flags & NO_FOLLOW != 0 {
        true => AT_SYMLINK_NOFOLLOW,
        false => 0,
    };
    let target = target(AT_FDCWD, target_ptr, follow)?;
    done(fs::unmount(target.at(), flags & DETACH != 0))
}

// Programs

/// Finds the program for `execveat`, and how a script can open itself.
pub(super) fn program_at(dirfd: i32, path_ptr: usize, flags: i32) -> Result<(Target, String), i64> {
    check_flags(flags, AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH)?;
    let program = target(dirfd, path_ptr, flags)?;
    let name = match program.path.as_str() {
        "" => alloc::format!("/dev/fd/{dirfd}"),
        path if dirfd == AT_FDCWD || path.starts_with('/') => String::from(path),
        path => alloc::format!("/dev/fd/{dirfd}/{path}"),
    };
    if flags & AT_SYMLINK_NOFOLLOW != 0 {
        let stat = fs::stat(program.at(), false, user()).map_err(errno)?;
        if stat.info.kind == NodeKind::Symlink {
            return Err(ELOOP);
        }
    }
    Ok((program, name))
}

/// Finds the program for `execve`. Unlike Linux, a name without `/` is searched
/// in the directories of `PATH`.
pub(super) fn program(path_ptr: usize, env: &[Vec<u8>]) -> Result<Target, i64> {
    let name = target(AT_FDCWD, path_ptr, 0)?;
    if name.path.contains('/') {
        return Ok(name);
    }
    let directories = env
        .iter()
        .find_map(|entry| core::str::from_utf8(entry.strip_prefix(b"PATH=")?).ok())
        .unwrap_or("/bin");
    for directory in directories.split(':') {
        let path = match directory {
            "" => name.path.clone(),
            directory => alloc::format!("{directory}/{}", name.path),
        };
        let at = At {
            path: &path,
            ..name.at()
        };
        if fs::stat(at, true, user()).is_ok_and(|stat| !stat.info.is_dir()) {
            return Ok(Target { path, ..name });
        }
    }
    Err(ENOENT)
}
