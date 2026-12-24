//! Users and groups.

use core::{
    ffi::CStr,
    mem::{align_of, size_of},
    prelude::rust_2021::*,
    ptr,
};

use super::{
    alloc::{free, realloc},
    bytes_of, calls, fail, set_errno,
};
use crate::*;

/// The contents of a file.
pub struct Text {
    start: *mut u8,
    len: usize,
}

impl Text {
    pub unsafe fn read(path: &CStr) -> Option<Self> {
        let fd = calls::open(path.as_ptr(), O_RDONLY | O_CLOEXEC, 0);
        if fd < 0 {
            return None;
        }
        let mut text = Self {
            start: ptr::null_mut(),
            len: 0,
        };
        let mut capacity = 0;
        let is_complete = loop {
            if text.len == capacity {
                capacity = (capacity * 2).max(4096);
                let larger = realloc(text.start.cast(), capacity).cast::<u8>();
                if larger.is_null() {
                    break false;
                }
                text.start = larger;
            }
            let place = text.start.add(text.len);
            match calls::read(fd, place.cast(), capacity - text.len) {
                0 => break true,
                count @ 1.. => text.len += count as usize,
                _ => break false,
            }
        };
        calls::close(fd);
        is_complete.then_some(text)
    }

    pub fn bytes(&self) -> &[u8] {
        if self.start.is_null() {
            return &[];
        }
        // SAFETY: `read` has filled this part.
        unsafe { core::slice::from_raw_parts(self.start, self.len) }
    }

    /// The contents, which stay in memory until the program ends.
    pub fn keep(self) -> &'static [u8] {
        let text = core::mem::ManuallyDrop::new(self);
        // SAFETY: nobody frees them.
        unsafe { &*ptr::from_ref(text.bytes()) }
    }

    /// The parts of each line, if there are as many as there should be.
    fn records<const PARTS: usize>(&self) -> impl Iterator<Item = [&[u8]; PARTS]> {
        self.bytes()
            .split(|byte| *byte == b'\n')
            .filter_map(|line| {
                let mut parts = line.split(|byte| *byte == b':');
                let mut record = [[].as_slice(); PARTS];
                for part in &mut record {
                    *part = parts.next()?;
                }
                Some(record)
            })
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        // SAFETY: the memory comes from `realloc`.
        unsafe { free(self.start.cast()) };
    }
}

fn number(text: &[u8]) -> Option<u32> {
    core::str::from_utf8(text).ok()?.parse().ok()
}

/// Takes parts of the buffer of a program.
struct Space {
    next: *mut u8,
    left: usize,
}

impl Space {
    unsafe fn copy(&mut self, text: &[u8]) -> Option<*mut c_char> {
        let place = self.next;
        self.left = self.left.checked_sub(text.len() + 1)?;
        ptr::copy_nonoverlapping(text.as_ptr(), place, text.len());
        place.add(text.len()).write(0);
        self.next = place.add(text.len() + 1);
        Some(place.cast())
    }

    /// Space for a list of pointers.
    unsafe fn pointers(&mut self, count: usize) -> Option<*mut *mut c_char> {
        let skip = self.next.align_offset(align_of::<*mut c_char>());
        let len = count * size_of::<*mut c_char>();
        self.left = self.left.checked_sub(skip + len)?;
        let place = self.next.add(skip);
        self.next = place.add(len);
        Some(place.cast())
    }
}

/// Which line of a file is wanted.
#[derive(Clone, Copy)]
enum Wanted<'a> {
    Name(&'a [u8]),
    Id(u32),
}

impl Wanted<'_> {
    fn is(&self, name: &[u8], id: &[u8]) -> bool {
        match self {
            Self::Name(wanted) => *wanted == name,
            Self::Id(wanted) => number(id) == Some(*wanted),
        }
    }
}

unsafe fn find_user(wanted: Wanted<'_>, space: &mut Space) -> Result<Option<passwd>, c_int> {
    let Some(text) = Text::read(c"/etc/passwd") else {
        return Err(EIO);
    };
    let is_wanted = |[name, _, id, ..]: &[&[u8]; 7]| wanted.is(name, id);
    let Some([name, password, uid, gid, about, home, shell]) = text.records().find(is_wanted)
    else {
        return Ok(None);
    };
    let (Some(uid), Some(gid)) = (number(uid), number(gid)) else {
        return Ok(None);
    };
    let mut copy = |text| space.copy(text).ok_or(ERANGE);
    Ok(Some(passwd {
        pw_name: copy(name)?,
        pw_passwd: copy(password)?,
        pw_uid: uid,
        pw_gid: gid,
        pw_gecos: copy(about)?,
        pw_dir: copy(home)?,
        pw_shell: copy(shell)?,
    }))
}

fn members(text: &[u8]) -> impl Iterator<Item = &[u8]> + Clone {
    text.split(|byte| *byte == b',')
        .filter(|name| !name.is_empty())
}

unsafe fn find_group(wanted: Wanted<'_>, space: &mut Space) -> Result<Option<group>, c_int> {
    let Some(text) = Text::read(c"/etc/group") else {
        return Err(EIO);
    };
    let is_wanted = |[name, _, id, _]: &[&[u8]; 4]| wanted.is(name, id);
    let Some([name, password, gid, names]) = text.records().find(is_wanted) else {
        return Ok(None);
    };
    let Some(gid) = number(gid) else {
        return Ok(None);
    };
    let count = members(names).count();
    let list = space.pointers(count + 1).ok_or(ERANGE)?;
    for (index, name) in members(names).enumerate() {
        list.add(index).write(space.copy(name).ok_or(ERANGE)?);
    }
    list.add(count).write(ptr::null_mut());
    Ok(Some(group {
        gr_name: space.copy(name).ok_or(ERANGE)?,
        gr_passwd: space.copy(password).ok_or(ERANGE)?,
        gr_gid: gid,
        gr_mem: list,
    }))
}

/// Puts what was found where the program wants it. If nothing was found, that is no error.
unsafe fn give<T>(found: Result<Option<T>, c_int>, place: *mut T, result: *mut *mut T) -> c_int {
    *result = ptr::null_mut();
    match found {
        Ok(Some(found)) => {
            place.write(found);
            *result = place;
            0
        }
        Ok(None) => 0,
        Err(error) => error,
    }
}

const STATIC_LEN: usize = 4096;

macro_rules! lookups {
    ($($find:ident -> $type:ident:
        $by_name_r:ident, $by_id_r:ident, $by_name:ident, $by_id:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $by_name_r(
            name: *const c_char,
            place: *mut $type,
            buffer: *mut c_char,
            len: size_t,
            result: *mut *mut $type,
        ) -> c_int {
            let mut space = Space { next: buffer.cast(), left: len };
            give($find(Wanted::Name(bytes_of(name)), &mut space), place, result)
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $by_id_r(
            id: u32,
            place: *mut $type,
            buffer: *mut c_char,
            len: size_t,
            result: *mut *mut $type,
        ) -> c_int {
            let mut space = Space { next: buffer.cast(), left: len };
            give($find(Wanted::Id(id), &mut space), place, result)
        }

        /// The result is valid until the next call.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $by_name(name: *const c_char) -> *mut $type {
            in_static(|place: *mut $type, buffer, result| {
                $by_name_r(name, place, buffer, STATIC_LEN, result)
            })
        }

        /// The result is valid until the next call.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $by_id(id: u32) -> *mut $type {
            in_static(|place: *mut $type, buffer, result| {
                $by_id_r(id, place, buffer, STATIC_LEN, result)
            })
        }
    )*};
}

lookups! {
    find_user -> passwd: getpwnam_r, getpwuid_r, getpwnam, getpwuid;
    find_group -> group: getgrnam_r, getgrgid_r, getgrnam, getgrgid;
}

/// Gives a user or a group a place of its own.
unsafe fn in_static<T>(find: impl FnOnce(*mut T, *mut c_char, *mut *mut T) -> c_int) -> *mut T {
    #[repr(C, align(16))]
    struct Place([u8; 2 * (STATIC_LEN + 64)]);
    static mut PLACES: Place = Place([0; 2 * (STATIC_LEN + 64)]);

    let is_group = size_of::<T>() == size_of::<group>();
    let place = ptr::addr_of_mut!(PLACES)
        .cast::<u8>()
        .add(usize::from(is_group) * (STATIC_LEN + 64));
    let mut result = ptr::null_mut();
    let error = find(place.cast(), place.add(64).cast(), &mut result);
    if error != 0 {
        set_errno(error);
    }
    result
}

/// All groups that a user is in. Returns how many, or -1 if there is not enough space.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn getgrouplist(
    user: *const c_char,
    first: gid_t,
    groups: *mut gid_t,
    count: *mut c_int,
) -> c_int {
    let user = bytes_of(user);
    let space = *count as usize;
    let mut found = 0;
    let mut add = |gid: gid_t| {
        if found < space {
            *groups.add(found) = gid;
        }
        found += 1;
    };
    add(first);
    if let Some(text) = Text::read(c"/etc/group") {
        for [_, _, gid, names] in text.records() {
            if let Some(gid) = number(gid).filter(|gid| *gid != first) {
                if members(names).any(|name| name == user) {
                    add(gid);
                }
            }
        }
    }
    *count = found as c_int;
    if found > space {
        -1
    } else {
        found as c_int
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn initgroups(user: *const c_char, first: gid_t) -> c_int {
    const LIMIT: usize = 64;
    let mut groups = [0; LIMIT];
    let mut count = LIMIT as c_int;
    if getgrouplist(user, first, groups.as_mut_ptr(), &mut count) < 0 {
        return fail(EINVAL);
    }
    calls::setgroups(count as size_t, groups.as_ptr())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getlogin() -> *mut c_char {
    super::environment::getenv(c"LOGNAME".as_ptr())
}

// The system does not write down who logs in, so the list of logins is always empty.

#[unsafe(no_mangle)]
pub extern "C" fn setutxent() {}

#[unsafe(no_mangle)]
pub extern "C" fn endutxent() {}

#[unsafe(no_mangle)]
pub extern "C" fn getutxent() -> *mut utmpx {
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn utmpxname(_file: *const c_char) -> c_int {
    fail(ENOTSUP)
}
