//! The language of texts and the format of dates. There is one: English, in UTF-8.

use core::{ffi::CStr, prelude::rust_2021::*, ptr};

use crate::*;

const NAME: &CStr = c"C.UTF-8";

/// Programs can ask for this language or for the default, which is the same.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn setlocale(_category: c_int, name: *const c_char) -> *mut c_char {
    let is_known = name.is_null() || [c"", c"C", c"POSIX", NAME].contains(&CStr::from_ptr(name));
    if is_known {
        NAME.as_ptr().cast_mut()
    } else {
        ptr::null_mut()
    }
}

/// The upper half of an item says what it belongs to, and the lower half counts.
static TIME: [&CStr; 50] = [
    c"Sun",
    c"Mon",
    c"Tue",
    c"Wed",
    c"Thu",
    c"Fri",
    c"Sat",
    c"Sunday",
    c"Monday",
    c"Tuesday",
    c"Wednesday",
    c"Thursday",
    c"Friday",
    c"Saturday",
    c"Jan",
    c"Feb",
    c"Mar",
    c"Apr",
    c"May",
    c"Jun",
    c"Jul",
    c"Aug",
    c"Sep",
    c"Oct",
    c"Nov",
    c"Dec",
    c"January",
    c"February",
    c"March",
    c"April",
    c"May",
    c"June",
    c"July",
    c"August",
    c"September",
    c"October",
    c"November",
    c"December",
    c"AM",
    c"PM",
    c"%a %b %e %T %Y",
    c"%m/%d/%y",
    c"%H:%M:%S",
    c"%I:%M:%S %p",
    c"",
    c"",
    c"%m/%d/%y",
    c"0123456789",
    c"%a %b %e %T %Y",
    c"%H:%M:%S",
];

#[unsafe(no_mangle)]
pub extern "C" fn nl_langinfo(item: nl_item) -> *mut c_char {
    let count = (item & 0xffff) as usize;
    let text = match item >> 16 {
        0 if item == CODESET => c"UTF-8",
        1 => [c".", c""].get(count).copied().unwrap_or(c""),
        2 => TIME.get(count).copied().unwrap_or(c""),
        5 => [c"^[yY]", c"^[nN]"].get(count).copied().unwrap_or(c""),
        _ => c"",
    };
    text.as_ptr().cast_mut()
}
