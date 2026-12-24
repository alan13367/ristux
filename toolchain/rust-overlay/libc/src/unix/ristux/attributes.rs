//! Extended attributes of files. The kernel has none, and programs know the answer
//! `ENOTSUP` from file systems without them.

use core::prelude::rust_2021::*;

use super::{error_of, finish};
use crate::*;

macro_rules! attributes {
    ($($name:ident($($arg:ident: $type:ty),*) -> $result:ty = $number:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($arg: $type),*) -> $result {
            let result = syscall!($number $(, $arg)*);
            finish(match error_of(result) {
                Some(ENOSYS) => -ENOTSUP as isize,
                _ => result,
            }) as $result
        }
    )*};
}

attributes! {
    getxattr(path: *const c_char, name: *const c_char, value: *mut c_void, size: size_t)
        -> ssize_t = SYS_getxattr;
    lgetxattr(path: *const c_char, name: *const c_char, value: *mut c_void, size: size_t)
        -> ssize_t = SYS_lgetxattr;
    fgetxattr(fd: c_int, name: *const c_char, value: *mut c_void, size: size_t)
        -> ssize_t = SYS_fgetxattr;
    setxattr(
        path: *const c_char, name: *const c_char, value: *const c_void, size: size_t,
        flags: c_int
    ) -> c_int = SYS_setxattr;
    lsetxattr(
        path: *const c_char, name: *const c_char, value: *const c_void, size: size_t,
        flags: c_int
    ) -> c_int = SYS_lsetxattr;
    fsetxattr(
        fd: c_int, name: *const c_char, value: *const c_void, size: size_t, flags: c_int
    ) -> c_int = SYS_fsetxattr;
    listxattr(path: *const c_char, list: *mut c_char, size: size_t) -> ssize_t
        = SYS_listxattr;
    llistxattr(path: *const c_char, list: *mut c_char, size: size_t) -> ssize_t
        = SYS_llistxattr;
    flistxattr(fd: c_int, list: *mut c_char, size: size_t) -> ssize_t = SYS_flistxattr;
    removexattr(path: *const c_char, name: *const c_char) -> c_int = SYS_removexattr;
    lremovexattr(path: *const c_char, name: *const c_char) -> c_int = SYS_lremovexattr;
    fremovexattr(fd: c_int, name: *const c_char) -> c_int = SYS_fremovexattr;
}
