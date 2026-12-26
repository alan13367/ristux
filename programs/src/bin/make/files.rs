//! Names of files, their times, and patterns such as `*.c`.

use std::{
    collections::HashMap,
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use ristux_programs::glob::{self, Options};

/// When files were changed. Looking is slow when there are many, so it is remembered.
#[derive(Default)]
pub struct Times {
    known: HashMap<String, Option<u128>>,
    /// Files that count as very old or very new, for `-o` and `-W`.
    pub old: Vec<String>,
    pub new: Vec<String>,
}

pub fn time_of(name: &str) -> Option<u128> {
    let time = fs::metadata(name).ok()?.modified().ok()?;
    Some(nanoseconds(time))
}

pub fn nanoseconds(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |it| it.as_nanos())
}

impl Times {
    pub fn get(&mut self, name: &str) -> Option<u128> {
        if self.old.iter().any(|it| it == name) {
            return Some(1);
        }
        if self.new.iter().any(|it| it == name) {
            return Some(u128::MAX);
        }
        if let Some(time) = self.known.get(name) {
            return *time;
        }
        let time = time_of(name);
        self.known.insert(name.into(), time);
        time
    }

    pub fn forget(&mut self, name: &str) {
        self.known.remove(name);
    }

    /// A command can have made any file.
    pub fn forget_missing(&mut self) {
        self.known.retain(|_, time| time.is_some());
    }

    pub fn forget_all(&mut self) {
        self.known.clear();
    }
}

/// With the home directory in the place of `~`.
pub fn with_home(word: &str) -> String {
    let Some(rest) = word.strip_prefix('~') else {
        return word.into();
    };
    if !rest.is_empty() && !rest.starts_with('/') {
        return word.into();
    }
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}{rest}")
}

/// The files that a pattern stands for, in the order of their names. Without a pattern, the file
/// itself if it is there.
pub fn find(word: &str) -> Vec<String> {
    let word = with_home(word);
    if !glob::is_pattern(word.as_bytes(), false) {
        let plain = String::from_utf8_lossy(&glob::unescape(word.as_bytes())).into_owned();
        let is_there = fs::symlink_metadata(&plain).is_ok();
        return is_there.then_some(plain).into_iter().collect();
    }
    let mut found = vec![String::new()];
    if word.starts_with('/') {
        found[0].push('/');
    }
    let ends_with_slash = word.ends_with('/');
    let parts: Vec<&str> = word.split('/').filter(|it| !it.is_empty()).collect();
    for (index, part) in parts.iter().enumerate() {
        let is_last = index + 1 == parts.len();
        let must_be_directory = !is_last || ends_with_slash;
        let mut next = Vec::new();
        for start in &found {
            if !glob::is_pattern(part.as_bytes(), false) {
                let name = String::from_utf8_lossy(&glob::unescape(part.as_bytes())).into_owned();
                let whole = format!("{start}{name}");
                if fs::symlink_metadata(&whole).is_ok() {
                    next.push(whole);
                }
                continue;
            }
            let directory = if start.is_empty() { "." } else { start };
            for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_hidden = name.starts_with('.') && !part.starts_with('.');
                let fits = glob::matches(part.as_bytes(), name.as_bytes(), Options::default());
                if !is_hidden && fits {
                    next.push(format!("{start}{name}"));
                }
            }
        }
        if must_be_directory {
            next.retain(|it| Path::new(it).is_dir());
            next.iter_mut().for_each(|it| it.push('/'));
        }
        found = next;
    }
    found.sort_unstable();
    found
}

/// The files for a word of a rule, or the word itself if there are none.
pub fn expand_word(word: &str) -> Vec<String> {
    let short = word.trim_start_matches("./").trim_start_matches('/');
    let word = if word.starts_with("./") && !short.is_empty() {
        short
    } else {
        word
    };
    if !word.starts_with('~') && !glob::is_pattern(word.as_bytes(), false) {
        return vec![word.into()];
    }
    let found = find(word);
    if found.is_empty() {
        vec![with_home(word)]
    } else {
        found
    }
}
