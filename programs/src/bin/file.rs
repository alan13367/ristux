//! Guesses from its content what a file is.

use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
    },
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    dates, describe, end_with_reader,
    format::width_of,
    pack, path,
};

const HELP: &str = "\
Usage: file [OPTION]... FILE...
Guess what the files are.

  -b, --brief           without the names
  -i, --mime            as a type such as text/plain; charset=us-ascii
      --mime-type       only the type
      --mime-encoding   only the characters
  -L, --dereference     what a link leads to; -h, --no-dereference: the link
  -f, --files-from FILE  the names are in FILE, one in each line
  -F, --separator TEXT  put TEXT after the names, in place of `:`
  -N, --no-pad          do not line up what comes after the names
  -0, --print0          a zero byte after the names
  -E                    an error for files that cannot be opened
  -z, --uncompress      look into packed files
  -s, --special-files, -k, --keep-going, -r, --raw, -p  accepted
";

const KNOWN: Known = Known {
    short: "bihLf:F:N0EzsSkrpvm:e:P:M",
    long: &[
        ("brief", 'b'),
        ("mime", 'i'),
        ("mime-type", 'T'),
        ("mime-encoding", 'C'),
        ("dereference", 'L'),
        ("no-dereference", 'h'),
        ("files-from=", 'f'),
        ("separator=", 'F'),
        ("no-pad", 'N'),
        ("print0", '0'),
        ("uncompress", 'z'),
        ("special-files", 's'),
        ("keep-going", 'k'),
        ("raw", 'r'),
        ("preserve-date", 'p'),
        ("version", 'v'),
        ("help", 'H'),
    ],
    stops_early: false,
};

/// How much of a file is looked at.
const LONGEST: u64 = 1 << 20;

/// What is found: a description, a type, and the characters.
struct Kind {
    text: String,
    mime: String,
    charset: &'static str,
}

fn kind(text: impl Into<String>, mime: impl Into<String>, charset: &'static str) -> Kind {
    Kind {
        text: text.into(),
        mime: mime.into(),
        charset,
    }
}

fn binary(text: impl Into<String>, mime: &str) -> Kind {
    kind(text, mime, "binary")
}

/// Reads numbers from a place in the data. What is missing is zero.
struct Data<'a>(&'a [u8]);

impl Data<'_> {
    fn number(&self, at: usize, len: usize, is_big: bool) -> u64 {
        let byte = |index: usize| u64::from(self.0.get(at + index).copied().unwrap_or(0));
        (0..len).fold(0, |value, index| {
            value << 8 | byte(if is_big { index } else { len - 1 - index })
        })
    }

    fn text(&self, at: usize, len: usize) -> String {
        let bytes = self
            .0
            .get(at..(at + len).min(self.0.len()))
            .unwrap_or_default();
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
    }
}

fn elf(bytes: &[u8]) -> Kind {
    const DYNAMIC: u64 = 2;
    const INTERPRETER: u64 = 3;
    const NOTE: u64 = 4;
    let data = Data(bytes);
    let is_64 = bytes.get(4) == Some(&2);
    let is_big = bytes.get(5) == Some(&2);
    let number = |at: usize, len: usize| data.number(at, len, is_big);
    // The places differ between both sizes.
    let place = |small: usize, large: usize| if is_64 { number(large, 8) } else { number(small, 4) } as usize;
    let (programs, sections) = (place(28, 32), place(32, 40));
    let base = if is_64 { 52 } else { 40 };
    let (program_size, program_count) =
        (number(base + 2, 2) as usize, number(base + 4, 2) as usize);
    let (section_size, section_count) =
        (number(base + 6, 2) as usize, number(base + 8, 2) as usize);
    let (mut interpreter, mut is_dynamic, mut build) = (None, false, None);
    let mut is_program = false;
    let mut linux = None;
    for index in 0..program_count.min(64) {
        let at = programs + index * program_size;
        let offset = if is_64 {
            number(at + 8, 8)
        } else {
            number(at + 4, 4)
        } as usize;
        let size = if is_64 {
            number(at + 32, 8)
        } else {
            number(at + 16, 4)
        } as usize;
        match number(at, 4) {
            DYNAMIC => {
                is_dynamic = true;
                // Programs that can be anywhere look like libraries, except for a flag.
                const FLAGS: u64 = 0x6fff_fffb;
                const IS_PROGRAM: u64 = 0x0800_0000;
                let word = if is_64 { 8 } else { 4 };
                let end = offset.saturating_add(size).min(bytes.len());
                for at in (offset..end).step_by(word * 2) {
                    is_program |=
                        number(at, word) == FLAGS && number(at + word, word) & IS_PROGRAM != 0;
                }
            }
            INTERPRETER => interpreter = Some(data.text(offset, size)),
            NOTE => {
                let mut at = offset;
                while at + 12 <= offset.saturating_add(size).min(bytes.len()) {
                    let (name, len, what) = (
                        number(at, 4) as usize,
                        number(at + 4, 4) as usize,
                        number(at + 8, 4),
                    );
                    let start = at + 12 + name.next_multiple_of(4);
                    if data.text(at + 12, name) == "GNU" {
                        if what == 3 {
                            let digits = bytes
                                .get(start..start.saturating_add(len))
                                .unwrap_or_default();
                            build = Some(
                                digits
                                    .iter()
                                    .map(|byte| format!("{byte:02x}"))
                                    .collect::<String>(),
                            );
                        } else if what == 1 && number(start, 4) == 0 {
                            linux = Some(format!(
                                "{}.{}.{}",
                                number(start + 4, 4),
                                number(start + 8, 4),
                                number(start + 12, 4)
                            ));
                        }
                    }
                    at = start.saturating_add(len.next_multiple_of(4));
                }
            }
            _ => {}
        }
    }
    let machine = match number(18, 2) {
        3 => "Intel i386",
        8 => "MIPS",
        20 => "PowerPC or cisco 4500",
        21 => "64-bit PowerPC or cisco 7500",
        22 => "IBM S/390",
        40 => "ARM",
        62 => "x86-64",
        183 => "ARM aarch64",
        243 => "UCB RISC-V",
        _ => "unknown arch",
    };
    let system = match bytes.get(7) {
        Some(3) => "GNU/Linux",
        Some(9) => "FreeBSD",
        _ => "SYSV",
    };
    let (what, mime) = match (number(16, 2), is_program) {
        (1, _) => ("relocatable", "application/x-object"),
        (2, _) => ("executable", "application/x-executable"),
        (3, true) => ("pie executable", "application/x-pie-executable"),
        (3, false) => ("shared object", "application/x-sharedlib"),
        (4, _) => ("core file", "application/x-coredump"),
        _ => ("unknown type", "application/octet-stream"),
    };
    let mut text = format!(
        "ELF {}-bit {} {what}, {machine}, version {} ({system})",
        if is_64 { 64 } else { 32 },
        if is_big { "MSB" } else { "LSB" },
        number(20, 4)
    );
    if number(16, 2) == 2 || number(16, 2) == 3 {
        text += match (is_dynamic, &interpreter) {
            (true, None) if is_program => ", static-pie linked",
            (true, _) => ", dynamically linked",
            _ => ", statically linked",
        };
    }
    if let Some(interpreter) = interpreter {
        text += &format!(", interpreter {interpreter}");
    }
    if let Some(build) = build {
        text += &format!(", BuildID[sha1]={build}");
    }
    if let Some(linux) = linux {
        text += &format!(", for GNU/Linux {linux}");
    }
    // A table of symbols, or one of `debug_info`, which is not looked for here.
    let has_symbols =
        (0..section_count).any(|index| number(sections + index * section_size + 4, 4) == 2);
    text += if has_symbols {
        ", not stripped"
    } else {
        ", stripped"
    };
    binary(text, mime)
}

fn gzip(bytes: &[u8]) -> Kind {
    let data = Data(bytes);
    let flags = data.number(3, 1, false);
    let mut text = String::from("gzip compressed data");
    if flags & 8 != 0 {
        let skipped = if flags & 4 != 0 {
            2 + data.number(10, 2, false) as usize
        } else {
            0
        };
        text += &format!(", was \"{}\"", data.text(10 + skipped, 4096));
    }
    let time = data.number(4, 4, false) as i64;
    if time != 0 {
        let shown = dates::format(b"%a %b %e %H:%M:%S %Y", time, &dates::parts(time, false));
        text += &format!(", last modified: {}", String::from_utf8_lossy(&shown));
    }
    match data.number(8, 1, false) {
        2 => text += ", max compression",
        4 => text += ", max speed",
        _ => {}
    }
    if data.number(9, 1, false) == 3 {
        text += ", from Unix";
    }
    if (bytes.len() as u64) < LONGEST && bytes.len() > 18 {
        text += &format!(
            ", original size modulo 2^32 {}",
            data.number(bytes.len() - 4, 4, false)
        );
    }
    binary(text, "application/gzip")
}

/// Formats that begin with certain bytes.
fn by_start(bytes: &[u8]) -> Option<Kind> {
    let data = Data(bytes);
    let starts = |start: &[u8]| bytes.starts_with(start);
    let has = |at: usize, what: &[u8]| bytes.get(at..).is_some_and(|rest| rest.starts_with(what));
    let little = |at: usize, len: usize| data.number(at, len, false);
    let big = |at: usize, len: usize| data.number(at, len, true);
    Some(if starts(b"\x7fELF") {
        elf(bytes)
    } else if starts(b"\x1f\x8b") {
        gzip(bytes)
    } else if starts(b"BZh") {
        binary(
            format!("bzip2 compressed data, block size = {}00k", data.text(3, 1)),
            "application/x-bzip2",
        )
    } else if starts(b"\xfd7zXZ\0") {
        let check = match little(7, 1) {
            0 => ", checksum NONE",
            1 => ", checksum CRC32",
            4 => ", checksum CRC64",
            10 => ", checksum SHA-256",
            _ => "",
        };
        binary(format!("XZ compressed data{check}"), "application/x-xz")
    } else if starts(b"\x28\xb5\x2f\xfd") {
        binary(
            "Zstandard compressed data (v0.8+), Dictionary ID: None",
            "application/zstd",
        )
    } else if starts(b"\x04\x22\x4d\x18") {
        binary("LZ4 compressed data (v1.4+)", "application/x-lz4")
    } else if starts(b"7z\xbc\xaf\x27\x1c") {
        binary(
            format!(
                "7-zip archive data, version {}.{}",
                little(6, 1),
                little(7, 1)
            ),
            "application/x-7z-compressed",
        )
    } else if starts(b"PK\x05\x06") {
        binary("Zip archive data (empty)", "application/zip")
    } else if starts(b"PK\x03\x04") && bytes.len() >= 30 {
        zip(bytes)
    } else if has(257, b"ustar\0") {
        binary("POSIX tar archive", "application/x-tar")
    } else if has(257, b"ustar  \0") {
        binary("POSIX tar archive (GNU)", "application/x-tar")
    } else if starts(b"!<arch>\n") {
        match has(8, b"debian-binary") {
            true => binary(
                "Debian binary package (format 2.0)",
                "application/vnd.debian.binary-package",
            ),
            false => binary("current ar archive", "application/x-archive"),
        }
    } else if starts(b"\x89PNG\r\n\x1a\n") {
        let color = match little(25, 1) {
            0 => "grayscale",
            2 => "RGB",
            3 => "colormap",
            4 => "gray+alpha",
            6 => "RGBA",
            _ => "unknown",
        };
        let lines = if little(28, 1) == 1 {
            "interlaced"
        } else {
            "non-interlaced"
        };
        binary(
            format!(
                "PNG image data, {} x {}, {}-bit/color {color}, {lines}",
                big(16, 4),
                big(20, 4),
                little(24, 1)
            ),
            "image/png",
        )
    } else if starts(b"GIF8") {
        let version = data.text(3, 3);
        binary(
            format!(
                "GIF image data, version {version}, {} x {}",
                little(6, 2),
                little(8, 2)
            ),
            "image/gif",
        )
    } else if starts(b"\xff\xd8\xff") {
        jpeg(bytes)
    } else if starts(b"RIFF") && has(8, b"WEBP") {
        binary("RIFF (little-endian) data, Web/P image", "image/webp")
    } else if starts(b"RIFF") && has(8, b"WAVE") {
        let channels = match little(22, 2) {
            1 => "mono".into(),
            2 => "stereo".into(),
            count => format!("{count} channels"),
        };
        let bits = little(34, 2);
        binary(
            format!(
                "RIFF (little-endian) data, WAVE audio, Microsoft PCM, {bits} bit, {channels} {} Hz",
                little(24, 4)
            ),
            "audio/x-wav",
        )
    } else if starts(b"BM") && little(14, 4) >= 40 && bytes.len() > 30 {
        binary(
            format!(
                "PC bitmap, Windows 3.x format, {} x {} x {}",
                little(18, 4) as i32,
                little(22, 4) as i32,
                little(28, 2)
            ),
            "image/bmp",
        )
    } else if starts(b"\0\0\x01\0") && bytes.len() > 22 {
        binary(
            format!("MS Windows icon resource - {} icons", little(4, 2)),
            "image/vnd.microsoft.icon",
        )
    } else if starts(b"%PDF-") {
        binary(
            format!("PDF document, version {}", data.text(5, 3)),
            "application/pdf",
        )
    } else if starts(b"%!PS") {
        kind(
            "PostScript document text",
            "application/postscript",
            "us-ascii",
        )
    } else if starts(b"SQLite format 3\0") {
        let version = little_version(big(96, 4));
        binary(
            format!("SQLite 3.x database, last written using SQLite version {version}"),
            "application/vnd.sqlite3",
        )
    } else if starts(b"\0asm") {
        binary(
            format!(
                "WebAssembly (wasm) binary module version {:#x} (MVP)",
                little(4, 4)
            ),
            "application/wasm",
        )
    } else if starts(b"\xca\xfe\xba\xbe") {
        binary(
            format!(
                "compiled Java class data, version {}.{}",
                big(6, 2),
                big(4, 2)
            ),
            "application/x-java-applet",
        )
    } else if starts(b"\xcf\xfa\xed\xfe") {
        binary("Mach-O 64-bit executable", "application/x-mach-binary")
    } else if starts(b"MZ") {
        let at = little(60, 4) as usize;
        match has(at, b"PE\0\0") {
            true => binary(
                "PE32+ executable (console) x86-64, for MS Windows",
                "application/vnd.microsoft.portable-executable",
            ),
            false => binary("MS-DOS executable", "application/x-dosexec"),
        }
    } else if starts(b"ID3") {
        binary(
            format!(
                "Audio file with ID3 version 2.{}.{}",
                little(3, 1),
                little(4, 1)
            ),
            "audio/mpeg",
        )
    } else if starts(b"OggS") {
        binary("Ogg data", "application/ogg")
    } else if starts(b"fLaC") {
        binary("FLAC audio bitstream data", "audio/flac")
    } else if has(4, b"ftyp") {
        binary("ISO Media, MP4 v2", "video/mp4")
    } else if starts(b"\x1aE\xdf\xa3") {
        binary("Matroska data", "video/x-matroska")
    } else if starts(b"\0\x01\0\0\0") {
        binary("TrueType Font data", "font/sfnt")
    } else if starts(b"wOF2") {
        binary("Web Open Font Format (Version 2)", "font/woff2")
    } else if starts(b"DIRC") {
        binary(
            format!("Git index, version {}, {} entries", big(4, 4), big(8, 4)),
            "application/octet-stream",
        )
    } else if starts(b"PACK") {
        binary(
            format!("Git pack, version {}, {} objects", big(4, 4), big(8, 4)),
            "application/octet-stream",
        )
    } else if has(1080, b"\x53\xef") {
        let name = data.text(1144, 16);
        let name = if name.is_empty() {
            name
        } else {
            format!(", volume name \"{name}\"")
        };
        binary(
            format!("Linux rev 1.0 ext2 filesystem data{name}"),
            "application/octet-stream",
        )
    } else if has(32769, b"CD001") {
        binary(
            format!("ISO 9660 CD-ROM filesystem data '{}'", data.text(32808, 32)),
            "application/x-iso9660-image",
        )
    } else if has(510, b"\x55\xaa") && bytes.len() >= 512 {
        binary("DOS/MBR boot sector", "application/octet-stream")
    } else {
        return None;
    })
}

fn little_version(number: u64) -> String {
    format!(
        "{}{:03}{:03}",
        number / 1_000_000,
        number / 1000 % 1000,
        number % 1000
    )
    .trim_start_matches('0')
    .to_owned()
}

fn zip(bytes: &[u8]) -> Kind {
    let data = Data(bytes);
    let name = data.text(30, data.number(26, 2, false) as usize);
    let office = |what: &str, kind: &str| {
        let mime = format!("application/vnd.openxmlformats-officedocument.{kind}");
        binary(format!("Microsoft {what} 2007+"), &mime)
    };
    let has = |what: &str| memchr::memmem::find(bytes, what.as_bytes()).is_some();
    if name == "[Content_Types].xml" || name.starts_with("_rels/") {
        if has("word/") {
            return office("Word", "wordprocessingml.document");
        }
        if has("xl/") {
            return office("Excel", "spreadsheetml.sheet");
        }
        if has("ppt/") {
            return office("PowerPoint", "presentationml.presentation");
        }
    }
    if name.starts_with("META-INF/") {
        return binary("Java archive data (JAR)", "application/java-archive");
    }
    let version = data.number(4, 1, false);
    let method = match data.number(8, 2, false) {
        0 => "store",
        8 => "deflate",
        _ => "unknown",
    };
    binary(
        format!("Zip archive data, made by v{}.{} UNIX, extract using at least v{}.{}, compression method={method}", 3, 0, version / 10, version % 10)
            .replace("made by v3.0 UNIX, extract using ", ""),
        "application/zip",
    )
}

fn jpeg(bytes: &[u8]) -> Kind {
    let data = Data(bytes);
    let mut text = String::from("JPEG image data");
    let mut at = 2;
    // The size is in the first frame, after some other parts.
    while bytes.get(at) == Some(&0xff) {
        let (part, len) = (
            data.number(at + 1, 1, true),
            data.number(at + 2, 2, true) as usize,
        );
        if part == 0xe0 && data.text(at + 4, 5) == "JFIF" {
            text += &format!(
                ", JFIF standard {}.{:02}",
                data.number(at + 9, 1, true),
                data.number(at + 10, 1, true)
            );
        }
        if matches!(part, 0xc0..=0xc3) {
            let (height, width) = (data.number(at + 5, 2, true), data.number(at + 7, 2, true));
            let (bits, parts) = (data.number(at + 4, 1, true), data.number(at + 9, 1, true));
            let how = if part == 0xc2 {
                "progressive"
            } else {
                "baseline"
            };
            text += &format!(", {how}, precision {bits}, {width}x{height}, components {parts}");
            break;
        }
        at += 2 + len;
    }
    binary(text, "image/jpeg")
}

/// The name of the language of a text, its type, and whether it can be run.
fn language(text: &str) -> Option<(String, &'static str, bool)> {
    let start = text.trim_start_matches('\u{feff}').trim_start();
    let first = start.lines().next().unwrap_or_default();
    let named = |name: &str, mime: &'static str| Some((name.to_owned(), mime, false));
    if let Some(command) = text.strip_prefix("#!") {
        let line = command.lines().next().unwrap_or_default().trim();
        let mut words = line.split_whitespace();
        let mut program = words
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default();
        if program == "env" {
            program = words
                .find(|word| !word.starts_with('-') && !word.contains('='))
                .unwrap_or_default();
        }
        let base = program.trim_end_matches(|char: char| char.is_ascii_digit() || char == '.');
        let (name, mime) = match base {
            "sh" | "dash" | "ash" => ("POSIX shell script", "text/x-shellscript"),
            "bash" => ("Bourne-Again shell script", "text/x-shellscript"),
            "zsh" => ("Paul Falstad's zsh script", "text/x-shellscript"),
            "python" => ("Python script", "text/x-script.python"),
            "perl" => ("Perl script", "text/x-perl"),
            "ruby" => ("Ruby script", "text/x-ruby"),
            "node" => ("Node.js script", "application/javascript"),
            "awk" | "gawk" => ("awk script", "text/x-awk"),
            "make" => ("makefile script", "text/x-makefile"),
            _ => return Some((format!("a {line} script"), "text/plain", true)),
        };
        return Some((name.to_owned(), mime, true));
    }
    let lines = || text.lines().take(400);
    let count = |is_it: &dyn Fn(&str) -> bool| lines().filter(|line| is_it(line)).count();
    let any = |starts: &[&str]| count(&|line| starts.iter().any(|start| line.starts_with(start)));
    if first.starts_with("<?xml") {
        let version = first
            .split("version=")
            .nth(1)
            .and_then(|rest| rest.get(1..4))
            .unwrap_or("1.0");
        if text.contains("<svg") {
            return named("SVG Scalable Vector Graphics image", "image/svg+xml");
        }
        return named(&format!("XML {version} document"), "text/xml");
    }
    let lower = start
        .get(..start.floor_char_boundary(200))
        .unwrap_or_default()
        .to_ascii_lowercase();
    if lower.starts_with("<svg") {
        return named("SVG Scalable Vector Graphics image", "image/svg+xml");
    }
    if ["<!doctype html", "<html", "<head", "<body"]
        .iter()
        .any(|start| lower.starts_with(start))
    {
        return named("HTML document", "text/html");
    }
    if is_json(text) {
        return named("JSON text data", "application/json");
    }
    if text.starts_with("diff --git ") {
        return named("unified diff output text", "text/x-diff");
    }
    if any(&["--- "]) > 0 && any(&["+++ "]) > 0 && any(&["@@ -"]) > 0 {
        return named("unified diff output", "text/x-diff");
    }
    for (start, name) in [
        ("-----BEGIN CERTIFICATE-----", "PEM certificate"),
        ("-----BEGIN PRIVATE KEY-----", "PEM private key"),
        ("-----BEGIN OPENSSH PRIVATE KEY-----", "OpenSSH private key"),
        ("-----BEGIN RSA PRIVATE KEY-----", "PEM RSA private key"),
        ("ssh-ed25519 ", "OpenSSH ED25519 public key"),
        ("ssh-rsa ", "OpenSSH RSA public key"),
    ] {
        if text.starts_with(start) {
            return named(name, "text/plain");
        }
    }
    // Words that only one language begins lines with, more than one of them if they are not clear.
    if any(&[
        "fn ",
        "pub fn ",
        "pub struct ",
        "impl ",
        "impl<",
        "use std::",
        "use crate::",
        "pub mod ",
        "#![",
        "#[derive",
    ]) > 0
        && (text.contains("fn ") || text.contains("::"))
        && !text.contains("#include")
    {
        return named("Rust source", "text/x-rust");
    }
    if any(&[
        "#include <",
        "#include \"",
        "#ifndef ",
        "#ifdef ",
        "#define ",
    ]) > 0
    {
        if any(&[
            "class ",
            "namespace ",
            "template<",
            "template <",
            "using namespace ",
        ]) > 0
        {
            return named("C++ source", "text/x-c++");
        }
        return named("C source", "text/x-c");
    }
    if any(&["package main", "func ", "import ("]) > 1 {
        return named("Go source", "text/x-go");
    }
    let is_python = |line: &str| {
        line.starts_with("def ") && line.ends_with(':')
            || line.starts_with("class ") && line.ends_with(':')
            || line.starts_with("from ") && line.contains(" import ")
            || line.starts_with("import ") && !line.ends_with(';')
    };
    if count(&is_python) > 0 {
        return Some((String::from("Python script"), "text/x-script.python", true));
    }
    if any(&["import java.", "public class ", "package "]) > 1 {
        return named("Java source", "text/x-java");
    }
    if any(&["\\documentclass", "\\begin{"]) > 0 {
        return named("LaTeX 2e document", "text/x-tex");
    }
    if any(&["%%", "@"]) == 0
        && any(&[".PHONY:", "all:", "clean:"]) > 0
        && count(&|line| line.starts_with('\t')) > 0
    {
        return named("makefile script", "text/x-makefile");
    }
    if is_csv(text) {
        return named("CSV", "text/csv");
    }
    None
}

/// Whether the text is one object or list, or the start of a long one.
fn is_json(text: &str) -> bool {
    let start = text.trim_start();
    if !start.starts_with(['{', '[']) {
        return false;
    }
    let mut open = Vec::new();
    let mut chars = start.char_indices().peekable();
    // What may come next: a value, a name, or a sign.
    let mut wants_value = true;
    while let Some((at, char)) = chars.next() {
        match char {
            ' ' | '\t' | '\n' | '\r' => {}
            '{' | '[' if wants_value => {
                open.push(char);
                wants_value = true;
            }
            '}' | ']' => {
                if open.pop() != Some(if char == '}' { '{' } else { '[' }) {
                    return false;
                }
                wants_value = false;
                if open.is_empty() {
                    return start[at + 1..].trim().is_empty();
                }
            }
            ',' | ':' if !wants_value => wants_value = true,
            '"' if wants_value => {
                loop {
                    match chars.next() {
                        Some((_, '\\')) => drop(chars.next()),
                        Some((_, '"')) => break,
                        Some((_, '\n')) => return false,
                        Some(_) => {}
                        None => return text.len() as u64 >= LONGEST,
                    }
                }
                wants_value = false;
            }
            '0'..='9' | '-' | 'a'..='z'
                if wants_value
                    && !matches!(open.last(), Some('{') if start[..at].trim_end().ends_with(['{', ','])) =>
            {
                let is_part = |char: char| char.is_ascii_alphanumeric() || "+-.".contains(char);
                let mut word = String::from(char);
                while let Some((_, char)) = chars.next_if(|(_, char)| is_part(*char)) {
                    word.push(char);
                }
                if !matches!(word.as_str(), "true" | "false" | "null")
                    && word.parse::<f64>().is_err()
                {
                    return false;
                }
                wants_value = false;
            }
            _ => return false,
        }
    }
    text.len() as u64 >= LONGEST
}

fn is_csv(text: &str) -> bool {
    let fields = |line: &str| {
        let mut is_quoted = false;
        line.chars()
            .filter(|char| {
                is_quoted ^= *char == '"';
                *char == ',' && !is_quoted
            })
            .count()
    };
    let mut lines = text.lines().take(10);
    let Some(first) = lines.next().map(fields).filter(|count| *count > 0) else {
        return false;
    };
    let mut count = 0;
    for line in lines {
        if fields(line) != first {
            return false;
        }
        count += 1;
    }
    count > 0
}

fn text_kind(bytes: &[u8]) -> Option<Kind> {
    let is_wide = |first: usize| {
        bytes
            .iter()
            .skip(2 + first)
            .step_by(2)
            .take(200)
            .filter(|byte| **byte == 0)
            .count()
            > 0
    };
    if bytes.starts_with(b"\xff\xfe") && is_wide(1) || bytes.starts_with(b"\xff\xfe\n") {
        let end = if has_wide_line(bytes, [b'\n', 0]) {
            ""
        } else {
            ", with no line terminators"
        };
        return Some(kind(
            format!("Unicode text, UTF-16, little-endian text{end}"),
            "text/plain",
            "utf-16le",
        ));
    }
    if bytes.starts_with(b"\xfe\xff") && is_wide(0) {
        let end = if has_wide_line(bytes, [0, b'\n']) {
            ""
        } else {
            ", with no line terminators"
        };
        return Some(kind(
            format!("Unicode text, UTF-16, big-endian text{end}"),
            "text/plain",
            "utf-16be",
        ));
    }
    let is_control = |byte: &u8| matches!(byte, 0..=6 | 14..=26 | 28..=31 | 127);
    if bytes.iter().any(is_control) {
        return None;
    }
    // The end can be in the middle of a character.
    let text = match str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if err.error_len().is_none() && bytes.len() as u64 >= LONGEST => {
            str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    };
    let (name, charset) = match text {
        Some(_) if bytes.is_ascii() => ("ASCII text", "us-ascii"),
        Some(_) if bytes.starts_with(b"\xef\xbb\xbf") => {
            ("Unicode text, UTF-8 (with BOM) text", "utf-8")
        }
        Some(_) => ("Unicode text, UTF-8 text", "utf-8"),
        None if bytes.iter().any(|byte| (0x80..0xa0).contains(byte)) => {
            ("Non-ISO extended-ASCII text", "unknown-8bit")
        }
        None => ("ISO-8859 text", "iso-8859-1"),
    };
    let found = text.and_then(language);
    let mime = found.as_ref().map_or("text/plain", |(_, mime, _)| mime);
    if let Some((name, _, _)) = found.as_ref().filter(|(name, ..)| name == "JSON text data") {
        return Some(kind(name.clone(), mime, charset));
    }
    let mut parts = String::new();
    if let Some((name, _, _)) = &found {
        parts += name;
        parts += if name == "CSV" { " " } else { ", " };
    }
    parts += name;
    if found.as_ref().is_some_and(|(.., can_run)| *can_run) {
        parts += " executable";
    }
    if parts.starts_with("Perl script") {
        parts = String::from("Perl script text executable");
    }
    let longest = bytes
        .split(|byte| *byte == b'\n')
        .map(<[u8]>::len)
        .max()
        .unwrap_or(0);
    if longest >= 300 {
        parts += &format!(", with very long lines ({longest})");
    }
    let (ends, pairs) = (bytecount(bytes, b"\n"), bytecount(bytes, b"\r\n"));
    let alone = bytecount(bytes, b"\r") - pairs;
    let mut ways = Vec::new();
    if pairs > 0 {
        ways.push("CRLF");
    }
    if alone > 0 {
        ways.push("CR");
    }
    if ends > pairs && !ways.is_empty() {
        ways.push("LF");
    }
    if ends == 0 && alone == 0 {
        parts += ", with no line terminators";
    } else if !ways.is_empty() {
        parts += &format!(", with {} line terminators", ways.join(", "));
    }
    if bytes.contains(&27) {
        parts += ", with escape sequences";
    }
    if bytes.contains(&8) {
        parts += ", with overstriking";
    }
    Some(kind(parts, mime, charset))
}

fn has_wide_line(bytes: &[u8], end: [u8; 2]) -> bool {
    bytes.chunks_exact(2).any(|pair| pair == end)
}

fn bytecount(bytes: &[u8], what: &[u8]) -> usize {
    memchr::memmem::find_iter(bytes, what).count()
}

fn by_content(bytes: &[u8]) -> Kind {
    match bytes {
        [] => binary("empty", "inode/x-empty"),
        [_] => binary("very short file (no magic)", "application/octet-stream"),
        _ => by_start(bytes)
            .or_else(|| text_kind(bytes))
            .unwrap_or_else(|| binary("data", "application/octet-stream")),
    }
}

struct Options {
    follows: bool,
    unpacks: bool,
}

fn look(name: &[u8], options: &Options) -> Result<Kind, String> {
    let shown = String::from_utf8_lossy(name);
    if name == b"-" {
        let mut data = Vec::new();
        io::stdin()
            .take(LONGEST)
            .read_to_end(&mut data)
            .map_err(|err| describe(&err))?;
        return Ok(by_content(&data));
    }
    let fail = |err: &io::Error| format!("cannot open `{shown}' ({})", describe(err));
    let meta = if options.follows {
        fs::metadata(path(name))
    } else {
        fs::symlink_metadata(path(name))
    };
    let meta = meta.map_err(|err| fail(&err))?;
    let kind = meta.file_type();
    let sticky = match meta.permissions().mode() {
        mode if mode & 0o1000 != 0 && meta.is_dir() => "sticky, ",
        _ => "",
    };
    if kind.is_symlink() {
        let target = fs::read_link(path(name)).map_err(|err| fail(&err))?;
        let broken = if fs::metadata(path(name)).is_err() {
            "broken "
        } else {
            ""
        };
        let target = String::from_utf8_lossy(target.as_os_str().as_bytes()).into_owned();
        return Ok(binary(
            format!("{broken}symbolic link to {target}"),
            "inode/symlink",
        ));
    }
    if kind.is_dir() {
        return Ok(binary(format!("{sticky}directory"), "inode/directory"));
    }
    if kind.is_fifo() {
        return Ok(binary("fifo (named pipe)", "inode/fifo"));
    }
    if kind.is_socket() {
        return Ok(binary("socket", "inode/socket"));
    }
    let device = (libc::major(meta.rdev() as _), libc::minor(meta.rdev() as _));
    if kind.is_char_device() {
        return Ok(binary(
            format!("character special ({}/{})", device.0, device.1),
            "inode/chardevice",
        ));
    }
    if kind.is_block_device() {
        return Ok(binary(
            format!("block special ({}/{})", device.0, device.1),
            "inode/blockdevice",
        ));
    }
    if meta.len() == 0 && !shown.starts_with("/proc/") {
        return Ok(binary("empty", "inode/x-empty"));
    }
    let mut data = Vec::new();
    match File::open(path(name)) {
        Ok(file) => file
            .take(LONGEST)
            .read_to_end(&mut data)
            .map_err(|err| fail(&err))?,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            return Ok(binary(
                "regular file, no read permission",
                "application/octet-stream",
            ));
        }
        Err(err) => return Err(fail(&err)),
    };
    // The end of a program says whether it is stripped.
    if data.starts_with(b"\x7fELF") && data.len() as u64 == LONGEST {
        data = fs::read(path(name)).map_err(|err| fail(&err))?;
    }
    let mut found = by_content(&data);
    if options.unpacks
        && let Some(format) = pack::detect(&data)
    {
        let mut inner = Vec::new();
        if let Ok(unpacked) = pack::unpack(format, data.as_slice()) {
            // The data can end early here.
            let _ = unpacked.take(LONGEST).read_to_end(&mut inner);
            let outer = found.text;
            found = by_content(&inner);
            found.text += &format!(" ({outer})");
        }
    }
    Ok(found)
}

fn main() -> ExitCode {
    end_with_reader();
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprint!("file: {message}\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    let mut options = Options {
        follows: false,
        unpacks: false,
    };
    let (mut is_brief, mut pads, mut ends_with_zero, mut is_strict) = (false, true, false, false);
    let (mut shows_mime, mut shows_charset) = (false, false);
    let mut separator = String::from(":");
    let mut names = Vec::new();
    for (letter, value) in found.options {
        match letter {
            'b' => is_brief = true,
            'i' => (shows_mime, shows_charset) = (true, true),
            'T' => shows_mime = true,
            'C' => shows_charset = true,
            'L' => options.follows = true,
            'h' => options.follows = false,
            'F' => separator = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned(),
            'N' => pads = false,
            '0' => ends_with_zero = true,
            'E' => is_strict = true,
            'z' => options.unpacks = true,
            'f' => {
                let list = value.unwrap_or_default();
                let mut text = Vec::new();
                let result = match list.as_slice() {
                    b"-" => io::stdin().read_to_end(&mut text).map(|_| text),
                    list => fs::read(path(list)),
                };
                match result {
                    Ok(text) => names.extend(
                        text.split(|byte| *byte == b'\n')
                            .filter(|name| !name.is_empty())
                            .map(<[u8]>::to_vec),
                    ),
                    Err(err) => {
                        eprintln!(
                            "file: Cannot open `{}' ({})",
                            String::from_utf8_lossy(&list),
                            describe(&err)
                        );
                        return ExitCode::FAILURE;
                    }
                }
            }
            'H' => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            'v' => {
                println!("file (ristux) {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }
    names.extend(found.rest);
    if names.is_empty() {
        eprint!("{HELP}");
        return ExitCode::FAILURE;
    }
    let label = |name: &[u8]| match name {
        b"-" => String::from("/dev/stdin"),
        name => String::from_utf8_lossy(name).into_owned(),
    };
    let widest = names
        .iter()
        .map(|name| width_of(&label(name)))
        .max()
        .unwrap_or(0);
    let mut status = ExitCode::SUCCESS;
    for name in &names {
        let text = match look(name, &options) {
            Ok(kind) => match (shows_mime, shows_charset) {
                (true, true) => format!("{}; charset={}", kind.mime, kind.charset),
                (true, _) => kind.mime,
                (_, true) => kind.charset.to_owned(),
                _ => kind.text,
            },
            Err(message) => {
                if is_strict {
                    status = ExitCode::FAILURE;
                }
                message
            }
        };
        if is_brief {
            println!("{text}");
            continue;
        }
        let name = label(name);
        let gap = if pads && !ends_with_zero {
            widest - width_of(&name)
        } else {
            0
        };
        let end = if ends_with_zero { "\0" } else { "" };
        println!("{name}{end}{separator}{} {text}", " ".repeat(gap));
    }
    status
}
