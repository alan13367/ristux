//! What this side has to say: at the terminal, or to the other side if that one has the terminal.

use std::{
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use ristux_programs::describe;

use crate::wire::{SharedOut, locked, tag};

/// The other side, for the one that was started by it.
static OTHER: OnceLock<SharedOut> = OnceLock::new();
static ERRORS: AtomicU8 = AtomicU8::new(0);
pub static IS_QUIET: AtomicBool = AtomicBool::new(false);
/// Whether a line of the progress is not finished.
pub static HAS_OPEN_LINE: AtomicBool = AtomicBool::new(false);

/// Something could not be read, so nothing should be deleted for being missing.
pub const GENERAL: u8 = 1;
/// A file went away while this worked.
pub const VANISHED: u8 = 2;
pub const LIMIT: u8 = 4;
/// Something could not be copied.
pub const TRANSFER: u8 = 8;

/// The status with which the other side ended, if it said so.
pub static REMOTE_CODE: AtomicU8 = AtomicU8::new(0);

/// Tells why this ends now.
pub fn fatal(text: &str, code: u8) {
    let start = if text.contains("ERROR") {
        ""
    } else {
        "rsync: "
    };
    if let Some(out) = OTHER.get() {
        let mut out = locked(out);
        let _ = out.message(tag::ERROR, format!("{start}{text}\n").as_bytes());
        let _ = out.message(tag::ERROR_EXIT, &i32::from(code).to_le_bytes());
        return;
    }
    show(tag::ERROR, format!("{start}{text}\n").as_bytes());
}

pub fn speak_through(out: SharedOut) {
    let _ = OTHER.set(out);
}

pub fn note(error: u8) {
    ERRORS.fetch_or(error, Ordering::Relaxed);
}

pub fn has(error: u8) -> bool {
    ERRORS.load(Ordering::Relaxed) & error != 0
}

/// What the other side is told about the errors in the list of files.
pub fn list_errors() -> i32 {
    i32::from(ERRORS.load(Ordering::Relaxed) & (GENERAL | VANISHED))
}

pub fn status() -> u8 {
    match () {
        () if has(GENERAL | TRANSFER) => 23,
        () if has(LIMIT) => 25,
        () if has(VANISHED) => 24,
        () => 0,
    }
}

/// Names can have bytes that would do something to a terminal.
pub fn shown(name: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(name.len());
    for part in name.utf8_chunks() {
        for letter in part.valid().chars() {
            if letter.is_control() && letter != '\t' {
                let mut bytes = [0; 4];
                for byte in letter.encode_utf8(&mut bytes).bytes() {
                    text.extend(format!("\\#{byte:03o}").into_bytes());
                }
            } else {
                text.extend(letter.encode_utf8(&mut [0; 4]).bytes());
            }
        }
        for byte in part.invalid() {
            text.extend(format!("\\#{byte:03o}").into_bytes());
        }
    }
    text
}

pub fn name(name: &[u8]) -> String {
    String::from_utf8_lossy(&shown(name)).into_owned()
}

fn say(tag: u8, text: &[u8]) {
    if let Some(out) = OTHER.get() {
        let _ = locked(out).message(tag, text);
        return;
    }
    show(tag, text);
}

fn show(tag: u8, text: &[u8]) {
    if HAS_OPEN_LINE.swap(false, Ordering::Relaxed) {
        let _ = io::stdout().write_all(b"\n");
    }
    if tag == tag::INFO {
        if !IS_QUIET.load(Ordering::Relaxed) {
            let _ = io::stdout().write_all(text);
        }
    } else {
        let _ = io::stdout().flush();
        let _ = io::stderr().write_all(text);
    }
}

pub fn info(text: impl AsRef<[u8]>) {
    say(tag::INFO, text.as_ref());
}

pub fn warning(text: &str) {
    say(tag::WARNING, format!("{text}\n").as_bytes());
}

/// Something could not be copied, but the rest goes on.
pub fn error(text: &str) {
    note(TRANSFER);
    say(tag::ERROR_XFER, format!("rsync: {text}\n").as_bytes());
}

/// The whole path of a file, for messages.
pub fn whole(path: &[u8]) -> String {
    let dir = std::env::current_dir()
        .ok()
        .filter(|_| !path.starts_with(b"/"));
    match dir {
        Some(dir) => name(&crate::files::join(dir.as_os_str().as_bytes(), path)),
        None => name(path),
    }
}

/// `what` is the action, such as `mkdir`.
pub fn failed(what: &str, path: &[u8], err: &io::Error) {
    error(&format!(
        "{what} \"{}\" failed: {}",
        whole(path),
        described(err)
    ));
}

pub fn described(err: &io::Error) -> String {
    match err.raw_os_error() {
        Some(number) => format!("{} ({number})", describe(err)),
        None => describe(err),
    }
}

/// A message of the other side.
pub fn from_other(tag: u8, data: &[u8]) {
    match tag {
        tag::ERROR_XFER | tag::ERROR => {
            note(TRANSFER);
            show(tag, data);
        }
        tag::INFO | tag::WARNING => show(tag, data),
        tag::IO_ERROR => {
            if let Some(first) = data.first() {
                note(first & (GENERAL | VANISHED | LIMIT));
            }
        }
        tag::ERROR_EXIT => {
            if let Some(code) = data.first() {
                REMOTE_CODE.store(*code, Ordering::Relaxed);
            }
        }
        tag::DELETED => {
            // Directories have a zero byte at the end.
            let is_dir = data.last() == Some(&0);
            let mut path = shown(data.strip_suffix(&[0]).unwrap_or(data));
            if is_dir {
                path.push(b'/');
            }
            crate::log::deleted(&path);
        }
        _ => {}
    }
}
