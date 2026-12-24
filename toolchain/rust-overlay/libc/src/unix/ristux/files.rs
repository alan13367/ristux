//! Directories and paths.

use core::{
    mem::{align_of, size_of, MaybeUninit},
    prelude::rust_2021::*,
    ptr,
};

use super::{
    alloc::{free, malloc},
    bytes_of, calls, error_of, finish, set_errno,
    sync::Lock,
};
use crate::*;

const LONGEST_PATH: usize = 4096;
/// How many links a path may lead through.
const MAX_LINKS: usize = 40;
const BUFFER: usize = 32 * 1024;

/// What `DIR` is. The kernel fills the buffer with entries in the form of `dirent`.
#[repr(C)]
struct Directory {
    /// Entries start with a 64-bit number.
    buffer: [u64; BUFFER / 8],
    lock: Lock,
    fd: c_int,
    next: usize,
    end: usize,
    /// Where the next entry is in the directory.
    position: off_t,
}

const _: () = assert!(align_of::<dirent>() <= align_of::<u64>());

unsafe fn directory<'a>(directory: *mut DIR) -> &'a mut Directory {
    &mut *directory.cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opendir(path: *const c_char) -> *mut DIR {
    let fd = calls::open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC, 0);
    if fd < 0 {
        return ptr::null_mut();
    }
    let result = fdopendir(fd);
    if result.is_null() {
        syscall!(SYS_close, fd);
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fdopendir(fd: c_int) -> *mut DIR {
    let mut info = MaybeUninit::<stat>::zeroed().assume_init();
    if calls::fstat(fd, &mut info) < 0 {
        return ptr::null_mut();
    }
    if info.st_mode & S_IFMT != S_IFDIR {
        set_errno(ENOTDIR);
        return ptr::null_mut();
    }
    let result = malloc(size_of::<Directory>()).cast::<Directory>();
    if !result.is_null() {
        // The buffer may contain anything.
        ptr::addr_of_mut!((*result).lock).write(Lock::new());
        (*result).fd = fd;
        (*result).next = 0;
        (*result).end = 0;
        (*result).position = 0;
    }
    result.cast()
}

/// Returns null at the end, or with an error in `errno`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn readdir(from: *mut DIR) -> *mut dirent {
    let from = directory(from);
    from.lock.lock();
    if from.next == from.end {
        let result = syscall!(SYS_getdents64, from.fd, from.buffer.as_mut_ptr(), BUFFER);
        if let Some(error) = error_of(result) {
            from.lock.unlock();
            // It was removed, so there is nothing in it.
            if error != ENOENT {
                set_errno(error);
            }
            return ptr::null_mut();
        }
        from.next = 0;
        from.end = result as usize;
    }
    let entry = if from.next < from.end {
        let entry = from
            .buffer
            .as_mut_ptr()
            .cast::<u8>()
            .add(from.next)
            .cast::<dirent>();
        from.next += usize::from((*entry).d_reclen);
        from.position = (*entry).d_off;
        entry
    } else {
        ptr::null_mut()
    };
    from.lock.unlock();
    entry
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn closedir(from: *mut DIR) -> c_int {
    let fd = directory(from).fd;
    free(from.cast());
    calls::close(fd)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn dirfd(from: *mut DIR) -> c_int {
    directory(from).fd
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn telldir(from: *mut DIR) -> c_long {
    directory(from).position
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seekdir(from: *mut DIR, position: c_long) {
    let from = directory(from);
    from.lock.with(|| {
        syscall!(SYS_lseek, from.fd, position, SEEK_SET);
        from.next = 0;
        from.end = 0;
        from.position = position;
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rewinddir(from: *mut DIR) {
    seekdir(from, 0);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn creat(path: *const c_char, mode: mode_t) -> c_int {
    calls::open(path, O_CREAT | O_WRONLY | O_TRUNC, mode)
}

/// Removes a file or an empty directory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn remove(path: *const c_char) -> c_int {
    match error_of(syscall!(SYS_unlink, path)) {
        None => 0,
        Some(EISDIR) => calls::rmdir(path),
        Some(error) => super::fail(error),
    }
}

/// A path without links, `.`, and `..`. Without a buffer, the result has to be freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn realpath(path: *const c_char, buffer: *mut c_char) -> *mut c_char {
    let mut resolver = Resolver {
        result: [0; LONGEST_PATH],
        len: 0,
    };
    if let Err(error) = resolver.resolve(bytes_of(path)) {
        set_errno(error);
        return ptr::null_mut();
    }
    let buffer = if buffer.is_null() {
        malloc(resolver.len + 1).cast()
    } else {
        buffer
    };
    if !buffer.is_null() {
        let result = resolver.result.as_ptr().cast();
        ptr::copy_nonoverlapping(result, buffer, resolver.len);
        *buffer.add(resolver.len) = 0;
    }
    buffer
}

struct Resolver {
    /// An absolute path, with a zero after it.
    result: [u8; LONGEST_PATH],
    len: usize,
}

impl Resolver {
    fn set_to_root(&mut self) {
        self.result[0] = b'/';
        self.result[1] = 0;
        self.len = 1;
    }

    fn push(&mut self, name: &[u8]) -> Result<(), c_int> {
        let slash = usize::from(self.len > 1);
        let end = self.len + slash + name.len();
        if end >= LONGEST_PATH {
            return Err(ENAMETOOLONG);
        }
        self.result[self.len] = b'/';
        self.result[self.len + slash..end].copy_from_slice(name);
        self.result[end] = 0;
        self.len = end;
        Ok(())
    }

    /// Goes to the directory above.
    fn pop(&mut self) {
        let last_slash = self.result[..self.len]
            .iter()
            .rposition(|byte| *byte == b'/');
        self.len = last_slash.unwrap_or(0).max(1);
        self.result[self.len] = 0;
    }

    unsafe fn resolve(&mut self, path: &[u8]) -> Result<(), c_int> {
        if path.is_empty() {
            return Err(ENOENT);
        }
        // What is left to do. Its end is always the same, and links are put in front.
        let mut rest = [0u8; LONGEST_PATH];
        let mut start = LONGEST_PATH.checked_sub(path.len()).ok_or(ENAMETOOLONG)?;
        rest[start..].copy_from_slice(path);
        let mut links = 0;

        if path[0] == b'/' {
            self.set_to_root();
        } else {
            let result = syscall!(SYS_getcwd, self.result.as_mut_ptr(), LONGEST_PATH);
            if let Some(error) = error_of(result) {
                return Err(error);
            }
            self.len = bytes_of(self.result.as_ptr().cast()).len();
        }

        while start < LONGEST_PATH {
            let name_len = rest[start..]
                .iter()
                .position(|byte| *byte == b'/')
                .unwrap_or(LONGEST_PATH - start);
            let name = start..start + name_len;
            // What follows a slash must be in a directory, even if it is nothing.
            let has_slash = name.end < LONGEST_PATH;
            start = name.end + usize::from(has_slash);
            let name = &rest[name];
            if name.is_empty() || name == b"." {
                continue;
            }
            if name == b".." {
                self.pop();
                continue;
            }
            self.push(name)?;

            let mut info = MaybeUninit::<stat>::zeroed().assume_init();
            let own = self.result.as_ptr();
            if let Some(error) = error_of(syscall!(SYS_lstat, own, ptr::addr_of_mut!(info))) {
                return Err(error);
            }
            if info.st_mode & S_IFMT == S_IFLNK {
                links += 1;
                if links > MAX_LINKS {
                    return Err(ELOOP);
                }
                let mut target = [0u8; LONGEST_PATH];
                let result = syscall!(SYS_readlink, own, target.as_mut_ptr(), LONGEST_PATH);
                if let Some(error) = error_of(result) {
                    return Err(error);
                }
                let target = &target[..result as usize];
                // The slash after the link stays in the rest.
                let next = start - usize::from(has_slash);
                start = next.checked_sub(target.len()).ok_or(ENAMETOOLONG)?;
                rest[start..next].copy_from_slice(target);
                if target.first() == Some(&b'/') {
                    self.set_to_root();
                } else {
                    self.pop();
                }
            } else if has_slash && info.st_mode & S_IFMT != S_IFDIR {
                return Err(ENOTDIR);
            }
        }
        Ok(())
    }
}

unsafe fn convert_statfs(from: &statfs, result: *mut statvfs) {
    let mut info = MaybeUninit::<statvfs>::zeroed().assume_init();
    info.f_bsize = from.f_bsize;
    info.f_frsize = if from.f_frsize == 0 {
        from.f_bsize
    } else {
        from.f_frsize
    };
    info.f_blocks = from.f_blocks;
    info.f_bfree = from.f_bfree;
    info.f_bavail = from.f_bavail;
    info.f_files = from.f_files;
    info.f_ffree = from.f_ffree;
    info.f_favail = from.f_ffree;
    info.f_flag = from.f_flags;
    info.f_namemax = from.f_namelen;
    result.write(info);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn statvfs(path: *const c_char, result: *mut statvfs) -> c_int {
    let mut info = MaybeUninit::<statfs>::zeroed().assume_init();
    let error = finish(syscall!(SYS_statfs, path, ptr::addr_of_mut!(info)));
    if error == 0 {
        convert_statfs(&info, result);
    }
    error as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn fstatvfs(fd: c_int, result: *mut statvfs) -> c_int {
    let mut info = MaybeUninit::<statfs>::zeroed().assume_init();
    let error = finish(syscall!(SYS_fstatfs, fd, ptr::addr_of_mut!(info)));
    if error == 0 {
        convert_statfs(&info, result);
    }
    error as c_int
}

/// Creates a new file. The last six bytes of the name must be `X`, and are replaced.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkostemp(template: *mut c_char, flags: c_int) -> c_int {
    let flags = flags & !O_ACCMODE | O_RDWR | O_CREAT | O_EXCL;
    with_new_name(template, |path| syscall!(SYS_open, path, flags, 0o600)) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkstemp(template: *mut c_char) -> c_int {
    mkostemp(template, 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkdtemp(template: *mut c_char) -> *mut c_char {
    match with_new_name(template, |path| syscall!(SYS_mkdir, path, 0o700)) {
        0 => template,
        _ => ptr::null_mut(),
    }
}

/// Tries names until one does not exist yet.
unsafe fn with_new_name(
    template: *mut c_char,
    mut create: impl FnMut(*const c_char) -> isize,
) -> isize {
    const LETTERS: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    const RANDOM: usize = 6;
    const ATTEMPTS: usize = 100;

    let len = bytes_of(template).len();
    if len < RANDOM || &bytes_of(template)[len - RANDOM..] != b"XXXXXX" {
        return finish(-(EINVAL as isize));
    }
    let place = template.cast::<u8>().add(len - RANDOM);
    let mut result = -(EEXIST as isize);
    for _ in 0..ATTEMPTS {
        let mut random = [0u8; RANDOM];
        if super::process::getentropy(random.as_mut_ptr().cast(), RANDOM) < 0 {
            return -1;
        }
        for (index, byte) in random.iter().enumerate() {
            place.add(index).write(LETTERS[usize::from(byte % 32)]);
        }
        result = create(template);
        if error_of(result) != Some(EEXIST) {
            break;
        }
    }
    finish(result)
}
