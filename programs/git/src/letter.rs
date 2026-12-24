//! Reads mails with patches: `git mailsplit`, `git mailinfo`, and what `git am` needs of them.

use std::{fs, io::Read, path::Path};

use gix::bstr::ByteSlice;

use crate::{
    commit::{Cleanup, tidy},
    repository::Git,
    stop::{About, Result, Stop, fatal},
    words::{Known, Style},
};

/// How a mail is read.
#[derive(Clone, Debug)]
pub struct Reading {
    /// The title stays as it is.
    pub keeps_title: bool,
    /// Only those brackets go that have `PATCH` in them.
    pub keeps_brackets: bool,
    pub adds_id: bool,
    /// All before a line such as `-- >8 --` goes.
    pub cuts: bool,
    pub reads_headers_inside: bool,
    /// What happens with `\r` in text that was encoded.
    pub quoted_return: Return,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Return {
    Nothing,
    Warn,
    Strip,
}

impl Default for Reading {
    fn default() -> Self {
        Self {
            keeps_title: false,
            keeps_brackets: false,
            adds_id: false,
            cuts: false,
            reads_headers_inside: true,
            quoted_return: Return::Warn,
        }
    }
}

/// A mail, taken apart.
#[derive(Clone, Debug, Default)]
pub struct Letter {
    pub author: Option<String>,
    pub email: String,
    pub title: Option<String>,
    pub date: Option<String>,
    pub message: Vec<u8>,
    pub patch: Vec<u8>,
}

impl Letter {
    /// What `git mailinfo` prints.
    pub fn info(&self) -> String {
        let mut text = String::new();
        if let Some(author) = &self.author {
            text += &format!("Author: {author}\nEmail: {}\n", self.email);
        }
        if let Some(title) = &self.title {
            text += &format!("Subject: {title}\n");
        }
        if let Some(date) = &self.date {
            text += &format!("Date: {date}\n");
        }
        text + "\n"
    }
}

/// Whether a line begins a mail in a file with many of them.
fn is_from_line(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(b"From ") else {
        return false;
    };
    if line.len() < 20 {
        return false;
    }
    let Some(colon) = rest[..rest.len() - 2].rfind_byte(b':') else {
        return false;
    };
    let is_digit = |at: Option<usize>| {
        let sign = at.and_then(|at| rest.get(at));
        sign.is_some_and(u8::is_ascii_digit)
    };
    let before = |count: usize| is_digit(colon.checked_sub(count));
    let year = rest.get(colon + 3..).unwrap_or_default().trim_start();
    let digits = year.iter().take_while(|sign| sign.is_ascii_digit());
    let year = digits.fold(0u32, |year, digit| {
        year.saturating_mul(10)
            .saturating_add(u32::from(digit - b'0'))
    });
    let has_time = before(4) && before(2) && before(1);
    has_time && is_digit(Some(colon + 1)) && is_digit(Some(colon + 2)) && year > 90
}

/// The mails in a file.
pub fn split(text: &[u8], keeps_return: bool) -> Vec<Vec<u8>> {
    let mut mails: Vec<Vec<u8>> = Vec::new();
    let lines = text.split_inclusive(|byte| *byte == b'\n');
    for line in lines.skip_while(|line| line.trim().is_empty()) {
        if mails.is_empty() || is_from_line(line) {
            mails.push(Vec::new());
        }
        let Some(mail) = mails.last_mut() else {
            continue;
        };
        match line.strip_suffix(b"\r\n") {
            Some(start) if !keeps_return => {
                mail.extend_from_slice(start);
                mail.push(b'\n');
            }
            _ => mail.extend_from_slice(line),
        }
    }
    mails
}

/// Turns bytes into text. Letters that are not known in UTF-8 are taken as Latin-1.
fn recode(bytes: &[u8], letters: &str) -> Vec<u8> {
    let letters = letters.to_ascii_lowercase();
    let is_latin = letters.starts_with("iso-8859-1") || letters == "latin1";
    let is_windows = letters == "windows-1252" || letters == "cp1252";
    if !(is_latin || is_windows) {
        return bytes.to_vec();
    }
    /// The signs from 0x80 to 0x9f in the letters of Windows.
    const WINDOWS: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
    let mut text = String::new();
    for byte in bytes {
        text.push(match byte {
            0x80..=0x9f if is_windows => {
                WINDOWS.chars().nth(usize::from(byte - 0x80)).unwrap_or('?')
            }
            0xa4 if letters == "iso-8859-15" => '€',
            _ => char::from(*byte),
        });
    }
    text.into_bytes()
}

fn from_base64(text: &[u8]) -> Vec<u8> {
    let (mut bytes, mut bits, mut count) = (Vec::new(), 0u32, 0);
    for sign in text {
        let value = match sign {
            b'A'..=b'Z' => sign - b'A',
            b'a'..=b'z' => sign - b'a' + 26,
            b'0'..=b'9' => sign - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                (bits, count) = (0, 0);
                continue;
            }
            _ => continue,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    bytes
}

/// Undoes `=C3=BC`. In a header, `_` is a space.
fn from_quoted(text: &[u8], in_header: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut at = 0;
    while let Some(sign) = text.get(at) {
        at += 1;
        if *sign == b'_' && in_header {
            bytes.push(b' ');
            continue;
        }
        if *sign != b'=' {
            bytes.push(*sign);
            continue;
        }
        let rest = &text[at..];
        // The line goes on in the next one.
        if rest.is_empty() || rest.starts_with(b"\n") {
            at += 1;
            continue;
        }
        let digits = rest.get(..2).and_then(|digits| str::from_utf8(digits).ok());
        match digits.map(|digits| u8::from_str_radix(digits, 16)) {
            Some(Ok(byte)) => {
                bytes.push(byte);
                at += 2;
            }
            _ => bytes.push(b'='),
        }
    }
    bytes
}

/// Undoes `=?UTF-8?q?...?=` in a header.
fn decode_header(line: &str) -> String {
    let mut out = Vec::new();
    let mut rest = line;
    let mut was_encoded = false;
    while let Some(at) = rest.find("=?") {
        let word = &rest[at + 2..];
        let mut parts = word.splitn(3, '?');
        let (Some(letters), Some(kind), Some(tail)) = (parts.next(), parts.next(), parts.next())
        else {
            break;
        };
        let Some(end) = tail.find("?=") else { break };
        let before = &rest[..at];
        // Space between two such words does not count.
        if !(was_encoded && before.trim().is_empty()) {
            out.extend_from_slice(before.as_bytes());
        }
        let text = tail[..end].as_bytes();
        let bytes = match kind {
            "q" | "Q" => from_quoted(text, true),
            "b" | "B" => from_base64(text),
            _ => break,
        };
        let letters = letters.split('*').next().unwrap_or_default();
        out.extend(recode(&bytes, letters));
        rest = &tail[end + 2..];
        was_encoded = true;
    }
    out.extend_from_slice(rest.as_bytes());
    String::from_utf8_lossy(&out).into_owned()
}

/// The value of a header with this name.
fn header<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let start = line.get(..name.len())?;
    let rest = line.get(name.len()..)?.strip_prefix(':')?;
    let is_same = start.eq_ignore_ascii_case(name);
    (is_same && (rest.is_empty() || rest.starts_with([' ', '\t', '\n']))).then(|| rest.trim())
}

/// `Name` and `value` from a header such as `text/plain; charset=UTF-8`.
fn attribute(value: &str, name: &str) -> Option<String> {
    let at = value.to_ascii_lowercase().find(&format!("{name}="))?;
    let rest = &value[at + name.len() + 1..];
    Some(match rest.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or_default().to_owned(),
        None => {
            let end = rest.find([';', ' ', '\t', '\n']).unwrap_or(rest.len());
            rest[..end].to_owned()
        }
    })
}

/// Whether a line is one like `-- >8 --`, at which paper is cut.
fn is_cut(line: &str) -> bool {
    let line = line.trim();
    let (mut dashes, mut scissors, mut gaps) = (0, 0, 0);
    let mut inside = false;
    let mut rest = line;
    while let Some(sign) = rest.chars().next() {
        let mut len = sign.len_utf8();
        if sign.is_ascii_whitespace() {
            if inside {
                dashes += 1;
                gaps += 1;
            }
        } else if sign == '-' {
            inside = true;
            dashes += 1;
        } else if [">8", "8<", ">%", "%<"]
            .iter()
            .any(|sign| rest.starts_with(sign))
        {
            inside = true;
            dashes += 2;
            scissors += 2;
            len = 2;
        } else {
            inside = false;
        }
        rest = &rest[len..];
    }
    scissors > 0 && line.len() >= 8 && line.len() < dashes * 3 && gaps * 2 < dashes
}

/// Whether the message is over at a line.
fn is_patch(line: &[u8]) -> bool {
    if line.starts_with(b"diff -") || line.starts_with(b"Index: ") {
        return true;
    }
    let Some(rest) = line.strip_prefix(b"---") else {
        return false;
    };
    let is_name =
        rest.first() == Some(&b' ') && rest.get(1).is_some_and(|sign| !sign.is_ascii_whitespace());
    line.len() >= 4 && (is_name || rest.trim().is_empty())
}

/// One part of a mail, or all of it.
struct Part {
    kind: String,
    encoding: String,
    text: Vec<u8>,
}

/// Reads the lines before the first empty one, with long ones put together.
fn read_headers(text: &[u8]) -> (Vec<String>, &[u8]) {
    let mut headers: Vec<String> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find_byte(b'\n').map_or(rest.len(), |at| at + 1);
        let (line, after) = rest.split_at(end);
        if line.trim().is_empty() {
            return (headers, after);
        }
        let shown = line.to_str_lossy();
        let is_more = line.starts_with(b" ") || line.starts_with(b"\t");
        let name = shown.split(':').next().unwrap_or_default();
        let is_name = shown.contains(':') && !name.is_empty();
        let is_name = is_name && name.chars().all(|sign| sign.is_ascii_graphic());
        match headers.last_mut() {
            Some(last) if is_more => {
                last.push(' ');
                last.push_str(shown[1..].trim_end());
            }
            _ if is_name || line.starts_with(b"From ") || line.starts_with(b">From ") => {
                headers.push(shown.trim_end().to_owned());
            }
            // Without an empty line, this is the text already.
            _ => return (headers, rest),
        }
        rest = after;
    }
    (headers, rest)
}

/// Takes the parts out of a mail that has more than one.
fn parts_of(headers: &[String], body: &[u8], depth: usize, parts: &mut Vec<Part>) {
    let value = |name: &str| headers.iter().find_map(|line| header(line, name));
    let kind = value("Content-Type").unwrap_or_default().to_owned();
    let encoding = value("Content-Transfer-Encoding").unwrap_or_default();
    let boundary = attribute(&kind, "boundary").filter(|boundary| !boundary.is_empty());
    let (Some(boundary), true) = (boundary, depth < 5) else {
        parts.push(Part {
            kind,
            encoding: encoding.to_ascii_lowercase(),
            text: body.to_vec(),
        });
        return;
    };
    let mark = format!("--{boundary}").into_bytes();
    let mut current: Option<Vec<u8>> = None;
    let finish = |part: Option<Vec<u8>>, parts: &mut Vec<Part>| {
        if let Some(part) = part {
            let (headers, body) = read_headers(&part);
            parts_of(&headers, body, depth + 1, parts);
        }
    };
    for line in body.split_inclusive(|byte| *byte == b'\n') {
        if let Some(rest) = line.strip_prefix(&mark[..]) {
            finish(current.take(), parts);
            if rest.starts_with(b"--") {
                // Git has an empty line for the end.
                parts.push(Part {
                    kind: String::new(),
                    encoding: String::new(),
                    text: b"\n".to_vec(),
                });
                return;
            }
            current = Some(Vec::new());
        } else if let Some(part) = &mut current {
            part.extend_from_slice(line);
        }
    }
    finish(current, parts);
}

/// Takes a mail apart into its author, its text, and its patch.
pub fn read(mail: &[u8], reading: &Reading) -> Letter {
    let start = mail.len() - mail.trim_start().len();
    let (headers, body) = read_headers(&mail[start..]);
    let mut parts = Vec::new();
    parts_of(&headers, body, 0, &mut parts);
    const NAMES: [&str; 3] = ["From", "Subject", "Date"];
    let find = |name: &str| {
        let line = headers.iter().find_map(|line| header(line, name));
        line.map(decode_header)
    };
    let outer = NAMES.map(find);
    let id = find("Message-ID").filter(|_| reading.adds_id);
    let mut inner: [Option<String>; 3] = [None, None, None];
    let mut message: Vec<u8> = Vec::new();
    let mut patch: Vec<u8> = Vec::new();
    let mut is_start = true;
    let mut last: Option<usize> = None;
    let mut in_patch = false;
    for part in &parts {
        let is_quoted = part.encoding == "quoted-printable";
        let is_encoded = is_quoted || part.encoding == "base64";
        let mut text = match part.encoding.as_str() {
            "quoted-printable" => from_quoted(&part.text, false),
            "base64" => from_base64(&part.text),
            _ => part.text.clone(),
        };
        if is_encoded && text.contains_str("\r\n") {
            match reading.quoted_return {
                Return::Strip => text = text.replace("\r\n", "\n"),
                Return::Warn => eprintln!("warning: quoted CRLF detected"),
                Return::Nothing => {}
            }
        }
        let letters = attribute(&part.kind, "charset").unwrap_or_default();
        for line in text.split_inclusive(|byte| *byte == b'\n') {
            if in_patch {
                patch.extend_from_slice(line);
                continue;
            }
            let recoded = recode(line, &letters);
            let shown = recoded.to_str_lossy();
            if is_start {
                if line.trim().is_empty() {
                    // The empty line after headers in the text ends those.
                    is_start = last.take().is_none();
                    continue;
                }
                if reading.reads_headers_inside {
                    if let Some(at) = last
                        && shown.starts_with([' ', '\t'])
                        && !(reading.cuts && is_cut(&shown))
                    {
                        let text = inner[at].get_or_insert_default();
                        text.push_str(&decode_header(shown.trim_end()));
                        continue;
                    }
                    let title = shown.strip_prefix("[PATCH]");
                    let title = title.filter(|rest| rest.starts_with([' ', '\t', '\n']));
                    if title.is_some() {
                        inner[1] = Some(shown.trim_end().to_owned());
                        last = None;
                        continue;
                    }
                    let found = (0..3).find_map(|at| {
                        let value = header(&shown, NAMES[at])?;
                        inner[at].is_none().then(|| (at, decode_header(value)))
                    });
                    if let Some((at, value)) = found {
                        inner[at] = Some(value);
                        last = Some(at);
                        continue;
                    }
                }
                is_start = false;
            }
            if reading.cuts && is_cut(&shown) {
                message.clear();
                inner = [None, None, None];
                is_start = true;
                continue;
            }
            if is_patch(line) {
                if let Some(id) = &id {
                    message.extend_from_slice(format!("Message-ID: {id}\n").as_bytes());
                }
                in_patch = true;
                patch.extend_from_slice(line);
                continue;
            }
            message.extend_from_slice(&recoded);
        }
    }
    // Headers in the text only count when there is a patch.
    let mut take = |at: usize| match in_patch {
        true => inner[at].take().or(outer[at].clone()),
        false => outer[at].clone(),
    };
    let (from, title, date) = (take(0), take(1), take(2));
    let mut letter = Letter {
        title: title.map(|title| match reading.keeps_title {
            true => title,
            false => single_spaced(&clean_title(&title, reading.keeps_brackets)),
        }),
        date: date.map(|date| single_spaced(&date)),
        message,
        patch,
        ..Letter::default()
    };
    if let Some(from) = from {
        let (author, email) = read_address(&from);
        (letter.author, letter.email) = (Some(author), email);
    }
    letter
}

fn single_spaced(text: &str) -> String {
    text.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

/// Takes `Re:` and `[PATCH 1/2]` off the start of a title.
fn clean_title(title: &str, keeps_brackets: bool) -> String {
    let mut kept = String::new();
    let mut rest = title;
    loop {
        rest = rest.trim_start_matches([' ', '\t', ':']);
        // `Re:` alone is a title.
        let start = rest.get(..3).filter(|_| rest.len() > 3);
        let is_answer = start.is_some_and(|start| start.eq_ignore_ascii_case("re:"));
        if is_answer {
            rest = &rest[3..];
            continue;
        }
        let Some(end) = rest.find(']').filter(|_| rest.starts_with('[')) else {
            break;
        };
        let bracket = &rest[..=end];
        rest = &rest[end + 1..];
        if keeps_brackets && !bracket.contains("PATCH") {
            kept += bracket;
            if rest.starts_with([' ', '\t']) {
                kept.push(' ');
            }
        }
    }
    (kept + rest).trim().to_owned()
}

/// The name and the address of a person in a mail.
fn read_address(text: &str) -> (String, String) {
    // Quotes and what is escaped in them.
    let mut plain = String::new();
    let mut signs = text.chars();
    while let Some(sign) = signs.next() {
        match sign {
            '"' => {}
            '\\' => plain.extend(signs.next()),
            _ => plain.push(sign),
        }
    }
    let Some(at) = plain.find('@') else {
        // Something like `Name <host>`.
        return match plain.split_once('<') {
            Some((name, rest)) => {
                let email = rest.split('>').next().unwrap_or_default().trim().to_owned();
                (sane_name(name.trim(), &email), email)
            }
            None => (single_spaced(&plain), String::new()),
        };
    };
    let start = plain[..at].rfind(|sign: char| sign.is_ascii_whitespace() || sign == '<');
    let from = start.map_or(0, |start| start + 1);
    let len = plain[from..].find(|sign: char| sign.is_ascii_whitespace() || sign == '>');
    let end = len.map_or(plain.len(), |len| from + len);
    let email = plain[from..end].to_owned();
    let before = plain[..from].strip_suffix('<').unwrap_or(&plain[..from]);
    let after = plain.get(end + 1..).unwrap_or_default();
    let name = single_spaced(&format!("{before} {after}"));
    let inner = name
        .strip_prefix('(')
        .and_then(|name| name.strip_suffix(')'));
    (sane_name(inner.unwrap_or(&name), &email), email)
}

fn sane_name(name: &str, email: &str) -> String {
    let is_odd = name.len() < 3 || name.len() > 60 || name.contains(['@', '<', '>']);
    if is_odd { email } else { name }.to_owned()
}

/// `git mailsplit`
pub fn split_command(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git mailsplit [-d<prec>] [-f<n>] [-b] [--keep-cr] -o<directory> [(<mbox>|<Maildir>)...]",
        options: "d= f= b /keep-cr /!mboxrd o=",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let number = |name: &str, usual: usize| {
        let value = words.value(name).map(str::parse);
        value.and_then(std::result::Result::ok).unwrap_or(usual)
    };
    let (digits, before) = (number("d", 4), number("f", 0));
    let mut operands = words.operands.clone();
    let place = match words.value("o") {
        Some(place) => place.to_owned(),
        None if !operands.is_empty() => operands.remove(0),
        None => return Err(KNOWN.wrong("")),
    };
    let mut count = before;
    for text in read_all(&operands)? {
        for mail in split(&text, words.has("keep-cr")) {
            if !words.has("b")
                && !mail
                    .split_inclusive(|byte| *byte == b'\n')
                    .next()
                    .is_some_and(is_from_line)
            {
                return fatal("corrupt mailbox");
            }
            count += 1;
            let path = Path::new(&place).join(format!("{count:0digits$}"));
            fs::write(&path, mail)
                .about(format!("cannot open output file '{}'", path.display()))?;
        }
    }
    println!("{}", count - before);
    Ok(())
}

/// The contents of files, or of the input if there are none.
pub fn read_all(names: &[String]) -> Result<Vec<Vec<u8>>> {
    let input = || -> Result<Vec<u8>> {
        let mut text = Vec::new();
        std::io::stdin().read_to_end(&mut text)?;
        Ok(text)
    };
    if names.is_empty() {
        return Ok(vec![input()?]);
    }
    let mut texts = Vec::new();
    for name in names {
        if name == "-" {
            texts.push(input()?);
            continue;
        }
        let path = Path::new(name);
        if !path.is_dir() {
            let what = format!("could not open '{name}' for reading");
            texts.push(fs::read(path).about(what)?);
            continue;
        }
        // A directory has each mail in a file of its own.
        let mut files = Vec::new();
        for part in ["cur", "new"] {
            for file in fs::read_dir(path.join(part)).into_iter().flatten() {
                files.push(file?.path());
            }
        }
        files.sort_by_key(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            crate::references::version_key(&name)
        });
        for file in files {
            texts.push(fs::read(&file).about(format!("cannot open mail {}", file.display()))?);
        }
    }
    Ok(texts)
}

/// `git mailinfo`
pub fn info_command(words: &[String]) -> Result {
    const KNOWN: Known = Known {
        usage: "git mailinfo [<options>] <msg> <patch> < mail >info

    -k                    keep subject
    -b                    keep non patch brackets in subject
    -m, --[no-]message-id copy Message-ID to the end of commit message
    -u                    re-code metadata to i18n.commitEncoding
    -n                    disable charset re-coding of metadata
    --[no-]encoding <encoding>
                          re-code metadata to this encoding
    --[no-]scissors       use scissors
    --quoted-cr <action>  action when quoted CR is found
    --[no-]inbody-headers use headers in message's body
",
        options: "k b m/message-id u n /encoding= /scissors /!quoted-cr= /inbody-headers",
        style: Style::Usual,
    };
    let words = KNOWN.read(words)?;
    let [message, patch] = &words.operands[..] else {
        return Err(KNOWN.wrong(""));
    };
    let git = Git::open().ok();
    let flag = |name: &str| git.as_ref().is_some_and(|git| git.flag(name, false));
    let mut mail = Vec::new();
    std::io::stdin().read_to_end(&mut mail)?;
    let letter = read(
        &mail,
        &Reading {
            keeps_title: words.has("k"),
            keeps_brackets: words.has("b"),
            adds_id: words.has("message-id"),
            cuts: words.state("scissors").unwrap_or(flag("mailinfo.scissors")),
            reads_headers_inside: words.state("inbody-headers") != Some(false),
            quoted_return: read_return(words.value("quoted-cr"), git.as_ref())?,
        },
    );
    if letter.message.is_empty() && letter.patch.is_empty() && letter.author.is_none() {
        eprintln!("error: empty patch: '{patch}'");
        return Err(Stop::Status(1));
    }
    fs::write(message, &letter.message).about(message)?;
    fs::write(patch, &letter.patch).about(patch)?;
    print!("{}", letter.info());
    Ok(())
}

pub fn read_return(asked: Option<&str>, git: Option<&Git>) -> Result<Return> {
    let setting = git.and_then(|git| git.setting("mailinfo.quotedCr"));
    match asked.or(setting.as_deref()) {
        None | Some("warn") => Ok(Return::Warn),
        Some("nowarn") => Ok(Return::Nothing),
        Some("strip") => Ok(Return::Strip),
        Some(other) => Err(Stop::Error(
            format!("bad action '{other}' for 'quoted-cr'"),
            129,
        )),
    }
}

impl Letter {
    /// The message of the commit.
    pub fn whole_message(&self) -> String {
        let title = self.title.as_deref().unwrap_or_default();
        let text = format!("{title}\n\n{}", self.message.to_str_lossy());
        tidy(&text, Cleanup::Whitespace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mails_are_split() {
        let line = "From 1234 Mon Sep 17 00:00:00 2001\n";
        let text = format!("\n{line}a\r\nFrom here\n{line}b\n");
        let mails = split(text.as_bytes(), false);
        assert_eq!(mails.len(), 2);
        assert_eq!(mails[0], format!("{line}a\nFrom here\n").as_bytes());
        assert!(!is_from_line(b"From \n") && !is_from_line(b"From a very long line of text\n"));
    }

    #[test]
    fn titles_are_cleaned() {
        assert_eq!(clean_title("Re: [PATCH 1/2] [x] do", false), "do");
        assert_eq!(clean_title("[PATCH 1/2] [x] do", true), "[x] do");
        assert_eq!(clean_title("rename", false), "rename");
    }

    #[test]
    fn people_are_read() {
        let read = |text: &str| read_address(text);
        let pair = |name: &str, email: &str| (name.to_owned(), email.to_owned());
        assert_eq!(read("\"Doe, J.\" <j@d>"), pair("Doe, J.", "j@d"));
        assert_eq!(read("j@d (Jane Doe)"), pair("Jane Doe", "j@d"));
        assert_eq!(read("j@d"), pair("j@d", "j@d"));
    }

    #[test]
    fn encoded_text_is_read() {
        let line = "=?UTF-8?q?J=C3=BCrgen=20G?= =?ISO-8859-1?B?cm/f?= <x>";
        assert_eq!(decode_header(line), "Jürgen Groß <x>");
        assert_eq!(from_quoted(b"a=\nb=3D=", false), b"ab=");
        assert_eq!(from_base64(b"YWI=\nYw=="), b"abc");
    }

    #[test]
    fn cuts_are_seen() {
        assert!(is_cut("-- >8 --") && is_cut("--- 8< --- cut ---"));
        assert!(!is_cut("--------") && !is_cut(">8 is a number"));
    }

    #[test]
    fn parts_are_put_together() {
        let mail = "From: A <a@b>\nSubject: x\nContent-Type: multipart/mixed; boundary=\"B\"\n\n\
                    skipped\n--B\n\ntext\n--B\nContent-Transfer-Encoding: base64\n\n\
                    LS0tCmRpZmYgLQo=\n--B--\nafter\n";
        let letter = read(mail.as_bytes(), &Reading::default());
        assert_eq!(letter.message, b"text\n");
        assert_eq!(letter.patch, b"---\ndiff -\n\n");
    }
}
