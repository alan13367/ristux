//! The variables that a program gets from the one that started it.

use core::{mem::size_of, prelude::rust_2021::*, ptr};

use super::{
    alloc::{free, malloc},
    bytes_of, fail,
    sync::Lock,
    thread,
};
use crate::*;

/// The strings `NAME=value`, and a null pointer after the last one. C programs may change
/// it directly.
#[unsafe(no_mangle)]
pub static mut environ: *mut *mut c_char = ptr::null_mut();

pub struct Environment {
    pub lock: Lock,
    /// Shared objects have their own `environ`, which nobody fills.
    variables: *mut *mut *mut c_char,
    /// The list that this library made, if any.
    own: *mut *mut c_char,
    capacity: usize,
}

impl Environment {
    pub const NEW: Self = Self {
        lock: Lock::new(),
        variables: ptr::addr_of_mut!(environ),
        own: ptr::null_mut(),
        capacity: 0,
    };

    /// The place in the list with a variable of this name, or with the end of the list.
    unsafe fn find(&self, name: &[u8]) -> usize {
        let list = *self.variables;
        let mut index = 0;
        while !list.is_null() && !(*list.add(index)).is_null() {
            if value_of(*list.add(index), name).is_some() {
                break;
            }
            index += 1;
        }
        index
    }

    unsafe fn is_end(&self, index: usize) -> bool {
        let list = *self.variables;
        list.is_null() || (*list.add(index)).is_null()
    }

    /// Makes sure that the list belongs to this library and has space for one more.
    unsafe fn reserve(&mut self, count: usize) -> bool {
        let list = *self.variables;
        if list == self.own && count + 2 <= self.capacity {
            return true;
        }
        let capacity = (count + 2) * 2;
        let new = malloc(capacity * size_of::<*mut c_char>()).cast::<*mut c_char>();
        if new.is_null() {
            return false;
        }
        if !list.is_null() {
            ptr::copy_nonoverlapping(list, new, count);
        }
        new.add(count).write(ptr::null_mut());
        *self.variables = new;
        free(self.own.cast());
        self.own = new;
        self.capacity = capacity;
        true
    }

    /// Puts a string into the list. The one that it replaces stays in memory, because
    /// somebody may still use what `getenv` returned.
    unsafe fn put(&mut self, name: &[u8], text: *mut c_char) -> c_int {
        let index = self.find(name);
        if self.is_end(index) {
            if !self.reserve(index) {
                return -1;
            }
            (*self.variables).add(index + 1).write(ptr::null_mut());
        }
        (*self.variables).add(index).write(text);
        0
    }
}

/// The value in `NAME=value`, if it has that name.
unsafe fn value_of(variable: *mut c_char, name: &[u8]) -> Option<*mut c_char> {
    for (index, byte) in name.iter().enumerate() {
        if *variable.add(index) as u8 != *byte {
            return None;
        }
    }
    (*variable.add(name.len()) as u8 == b'=').then(|| variable.add(name.len() + 1))
}

/// The list, which belongs to nobody else until the lock is dropped.
struct Locked(*mut Environment);

impl Locked {
    unsafe fn new() -> Self {
        let environment = ptr::addr_of_mut!((*thread::shared()).environment);
        (*environment).lock.lock();
        Self(environment)
    }
}

impl core::ops::Deref for Locked {
    type Target = Environment;

    fn deref(&self) -> &Environment {
        // SAFETY: the pointer is always valid.
        unsafe { &*self.0 }
    }
}

impl core::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut Environment {
        // SAFETY: only the owner of the lock gets here.
        unsafe { &mut *self.0 }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: this has locked it.
        unsafe { (*self.0).lock.unlock() };
    }
}

pub unsafe fn variables() -> *mut *mut c_char {
    *(*thread::shared()).environment.variables
}

/// The place of the list in the program, for `std`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ristux_environment() -> *mut *mut *mut c_char {
    (*thread::shared()).environment.variables
}

fn is_valid(name: &[u8]) -> bool {
    !name.is_empty() && !name.contains(&b'=')
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn getenv(name: *const c_char) -> *mut c_char {
    let name = bytes_of(name);
    let environment = Locked::new();
    let index = environment.find(name);
    if !is_valid(name) || environment.is_end(index) {
        return ptr::null_mut();
    }
    let variable = *(*environment.variables).add(index);
    value_of(variable, name).unwrap_or(ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn setenv(
    name: *const c_char,
    value: *const c_char,
    overwrites: c_int,
) -> c_int {
    let name = bytes_of(name);
    if !is_valid(name) {
        return fail(EINVAL);
    }
    let mut environment = Locked::new();
    if overwrites == 0 && !environment.is_end(environment.find(name)) {
        return 0;
    }
    let value = bytes_of(value);
    let text = malloc(name.len() + value.len() + 2).cast::<u8>();
    if text.is_null() {
        return fail(ENOMEM);
    }
    ptr::copy_nonoverlapping(name.as_ptr(), text, name.len());
    text.add(name.len()).write(b'=');
    let place = text.add(name.len() + 1);
    ptr::copy_nonoverlapping(value.as_ptr(), place, value.len());
    place.add(value.len()).write(0);
    let result = environment.put(name, text.cast());
    if result != 0 {
        free(text.cast());
    }
    result
}

/// The string itself becomes part of the list.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn putenv(text: *mut c_char) -> c_int {
    let bytes = bytes_of(text);
    match bytes.iter().position(|byte| *byte == b'=') {
        Some(0) => fail(EINVAL),
        Some(len) => Locked::new().put(&bytes[..len], text),
        None => unsetenv(text),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn unsetenv(name: *const c_char) -> c_int {
    let name = bytes_of(name);
    if !is_valid(name) {
        return fail(EINVAL);
    }
    let environment = Locked::new();
    // There may be several with the same name.
    loop {
        let mut index = environment.find(name);
        if environment.is_end(index) {
            return 0;
        }
        let list = *environment.variables;
        while !(*list.add(index)).is_null() {
            list.add(index).write(*list.add(index + 1));
            index += 1;
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn clearenv() -> c_int {
    let mut environment = Locked::new();
    *environment.variables = ptr::null_mut();
    free(environment.own.cast());
    environment.own = ptr::null_mut();
    environment.capacity = 0;
    0
}
