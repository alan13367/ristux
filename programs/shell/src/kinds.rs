//! What kind of file something is, and which program opens it.

use std::{fs::File, io::Read, path::Path};

use crate::applications::Application;

/// By the endings of names, in small letters.
const KINDS: [(&str, &str); 39] = [
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("svg", "image/svg+xml"),
    ("md", "text/markdown"),
    ("html", "text/html"),
    ("rs", "text/x-rust"),
    ("c", "text/x-c"),
    ("h", "text/x-c"),
    ("py", "text/x-python"),
    ("sh", "text/x-shellscript"),
    ("toml", "text/x-toml"),
    ("json", "text/x-json"),
    ("txt", "text/plain"),
    ("log", "text/plain"),
    ("wav", "audio/wav"),
    ("mp3", "audio/mpeg"),
    ("flac", "audio/flac"),
    ("ogg", "audio/ogg"),
    ("oga", "audio/ogg"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("aiff", "audio/aiff"),
    ("mka", "audio/x-matroska"),
    ("mp4", "video/mp4"),
    ("webm", "video/webm"),
    ("mkv", "video/x-matroska"),
    ("zip", "application/zip"),
    ("gz", "application/gzip"),
    ("tgz", "application/gzip"),
    ("xz", "application/x-xz"),
    ("txz", "application/x-xz"),
    ("zst", "application/zstd"),
    ("tzst", "application/zstd"),
    ("bz2", "application/x-bzip2"),
    ("tbz2", "application/x-bzip2"),
    ("tar", "application/x-tar"),
    ("pdf", "application/pdf"),
];

/// From its name alone, which is fast.
pub fn by_name(name: &str) -> Option<&'static str> {
    let ending = name.rsplit_once('.')?.1.to_lowercase();
    let mut kinds = KINDS.iter();
    kinds
        .find(|(known, _)| *known == ending)
        .map(|(_, kind)| *kind)
}

/// From its name, or else from its first bytes.
pub fn of(path: &Path) -> &'static str {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if let Some(kind) = by_name(&name) {
        return kind;
    }
    let mut start = Vec::new();
    let file = File::open(path);
    if let Ok(file) = file {
        let _ = file.take(4096).read_to_end(&mut start);
    }
    match start.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [0x7f, b'E', b'L', b'F', ..] => "application/x-executable",
        start if is_text(start) => "text/plain",
        _ => "application/octet-stream",
    }
}

fn is_text(start: &[u8]) -> bool {
    let is_complete = match std::str::from_utf8(start) {
        Ok(_) => true,
        // The last character may be cut off.
        Err(error) => error.error_len().is_none(),
    };
    is_complete && !start.contains(&0)
}

pub fn icon(kind: Option<&str>) -> &'static str {
    match kind.map(|kind| (kind, kind.split('/').next().unwrap_or(""))) {
        Some(("text/plain" | "text/markdown", _)) => "file-text",
        Some((_, "text")) => "file-code",
        Some((_, "image")) => "image",
        Some((_, "audio")) => "music",
        Some((_, "video")) => "film",
        Some(("application/x-executable", _)) => "app-window",
        Some(("application/pdf" | "application/octet-stream", _)) | None => "file",
        Some(_) => "archive",
    }
}

/// The program that opens a kind. All text can be opened by one for plain text.
pub fn opener<'a>(programs: &'a [Application], kind: &str) -> Option<&'a Application> {
    // Programs for Linux open many kinds, but start slowly.
    let find = |kind: &str| {
        let all = || programs.iter().filter(|app| app.opens(kind));
        all().find(|app| app.is_own()).or_else(|| all().next())
    };
    let other = match kind.split_once('/') {
        Some(("text", _)) => "text/plain",
        // Browsers have the decoders for them.
        Some(("video", _)) => "text/html",
        _ => return find(kind),
    };
    find(kind).or_else(|| find(other))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_come_from_names_and_contents() {
        assert_eq!(by_name("A.JPG"), Some("image/jpeg"));
        assert_eq!((by_name("png"), by_name("a.what")), (None, None));
        assert!(is_text(b"") && is_text("añ".as_bytes()) && is_text(&"añ".as_bytes()[..2]));
        assert!(!is_text(b"a\0") && !is_text(b"a\xffb"));
        assert_eq!(icon(Some("text/x-rust")), "file-code");
        assert_eq!(icon(None), "file");
        for (_, kind) in KINDS {
            assert_ne!(icon(Some(kind)), "app-window");
        }
    }
}
