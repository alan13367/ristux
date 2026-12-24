//! Commands about directories and what the system allows.

use std::os::unix::ffi::OsStringExt;

use crate::{
    builtins::{Item, failed},
    expand::shorten_home,
    state::{Extra, Run, Setting, Shell, c_string, last_error, show},
};

/// Takes `.` and `..` out of a path that begins with `/`.
fn simplify(path: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|byte| *byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    [b"/", parts.join(&b'/').as_slice()].concat()
}

/// Goes to a directory, and gives whether that worked.
fn go_to(shell: &mut Shell, target: &[u8], is_physical: bool) -> bool {
    let full = match target.starts_with(b"/") {
        true => target.to_vec(),
        false => [&shell.directory, &b"/"[..], target].concat(),
    };
    let wanted = simplify(&full);
    let change = |path: &[u8]| {
        let path = c_string(path);
        // SAFETY: The path ends with a zero byte.
        unsafe { libc::chdir(path.as_ptr()) == 0 }
    };
    // With links, `..` can mean something else for the system.
    let is_there = !is_physical && change(&wanted);
    if !is_there && !change(target) {
        return false;
    }
    let new = match is_there {
        true => wanted,
        false => std::env::current_dir().map_or(wanted, |path| path.into_os_string().into_vec()),
    };
    let old = std::mem::replace(&mut shell.directory, new.clone());
    shell.export("OLDPWD", &old);
    shell.export("PWD", &new);
    true
}

pub fn cd(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    // `-` alone is no option.
    let options = shell.options(words, "LPe@")?;
    let last = options
        .found
        .iter()
        .rev()
        .find(|(letter, _)| matches!(letter, 'L' | 'P'));
    let is_physical = last.map_or(shell.is(Setting::Physical), |(letter, _)| *letter == 'P');
    let rest = &words[options.len..];
    if rest.len() > 1 {
        return Ok(shell.error(b"cd", "too many arguments"));
    }
    let mut prints = false;
    let target = match rest.first().map(Vec::as_slice) {
        None => match shell.variables.text("HOME") {
            Some(home) => home.to_vec(),
            None => return Ok(shell.error(b"cd", "HOME not set")),
        },
        Some(b"-") => match shell.variables.text("OLDPWD") {
            Some(old) => {
                prints = true;
                old.to_vec()
            }
            None => return Ok(shell.error(b"cd", "OLDPWD not set")),
        },
        Some(b"") => b".".to_vec(),
        Some(target) => target.to_vec(),
    };
    let is_searched =
        !target.starts_with(b"/") && !target.starts_with(b"./") && !target.starts_with(b"../");
    if is_searched && target != b"." && target != b".." {
        let search = shell.variables.text("CDPATH").unwrap_or_default().to_vec();
        for directory in search
            .split(|byte| *byte == b':')
            .filter(|directory| !directory.is_empty())
        {
            let full = [directory, b"/", &target].concat();
            if std::fs::metadata(ristux_programs::path(&full)).is_ok_and(|meta| meta.is_dir())
                && go_to(shell, &full, is_physical)
            {
                let line = [&shell.directory, &b"\n"[..]].concat();
                return Ok(shell.print(&line));
            }
        }
    }
    if !go_to(shell, &target, is_physical) {
        // The name of a variable with the directory.
        let named = shell
            .has(Extra::CdableVars)
            .then(|| shell.text_of(&show(&target)));
        if let Some(named) = named.filter(|named| !named.is_empty())
            && go_to(shell, &named, is_physical)
        {
            let line = [&shell.directory, &b"\n"[..]].concat();
            return Ok(shell.print(&line));
        }
        return Ok(failed(shell, b"cd", &target));
    }
    if prints {
        let line = [&shell.directory, &b"\n"[..]].concat();
        return Ok(shell.print(&line));
    }
    Ok(0)
}

pub fn pwd(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "LP")?;
    let is_physical = options.has('P') || shell.is(Setting::Physical);
    let real = is_physical.then(|| std::env::current_dir().ok()).flatten();
    let mut line = real.map_or_else(
        || shell.directory.clone(),
        |path| path.into_os_string().into_vec(),
    );
    line.push(b'\n');
    Ok(shell.print(&line))
}

pub fn dirs(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let number = words.iter().position(|word| place(shell, word).is_some());
    let mut words = words.to_vec();
    let number = number.map(|at| words.remove(at));
    let options = shell.options(&words, "clpv")?;
    if options.has('c') {
        shell.directories.clear();
        return Ok(0);
    }
    let home = match options.has('l') {
        true => Vec::new(),
        false => shell.variables.text("HOME").unwrap_or_default().to_vec(),
    };
    let all = std::iter::once(&shell.directory).chain(shell.directories.iter().rev());
    let all: Vec<_> = all
        .map(|directory| shorten_home(directory, &home))
        .collect();
    if let Some(number) = number {
        return Ok(
            match place(shell, &number).and_then(|place| all.get(place)) {
                Some(directory) => {
                    let line = [directory, &b"\n"[..]].concat();
                    shell.print(&line)
                }
                None => shell.error(
                    b"dirs",
                    &format!("{}: directory stack index out of range", show(&number[1..])),
                ),
            },
        );
    }
    let mut text = Vec::new();
    for (index, directory) in all.iter().enumerate() {
        if options.has('v') {
            text.extend(format!("{index:2}  ").bytes());
        }
        text.extend(directory);
        let is_line = options.has('v') || options.has('p') || index + 1 == all.len();
        text.push(if is_line { b'\n' } else { b' ' });
    }
    Ok(shell.print(&text))
}

/// The place that text such as `+1` names, counted from the current directory.
fn place(shell: &Shell, text: &[u8]) -> Option<usize> {
    let number = show(text.get(1..)?).parse::<usize>().ok()?;
    match text[0] {
        b'+' => Some(number),
        b'-' => shell.directories.len().checked_sub(number),
        _ => None,
    }
}

pub fn pushd(shell: &mut Shell, words: &[Vec<u8>], items: &[Item<'_>]) -> Run {
    let is_quiet = words.get(1).is_some_and(|word| word == b"-n");
    let target = words.get(1 + usize::from(is_quiet));
    let old = shell.directory.clone();
    match target {
        None => {
            let Some(next) = shell.directories.pop() else {
                return Ok(shell.error(b"pushd", "no other directory"));
            };
            if !go_to(shell, &next, false) {
                shell.directories.push(next.clone());
                return Ok(failed(shell, b"pushd", &next));
            }
            shell.directories.push(old);
        }
        Some(target)
            if target.starts_with(b"+") || target.starts_with(b"-") && target.len() > 1 =>
        {
            let mut all = vec![old];
            all.extend(shell.directories.iter().rev().cloned());
            let Some(place) = place(shell, target).filter(|place| *place < all.len()) else {
                return Ok(shell.error(
                    b"pushd",
                    &format!("{}: directory stack index out of range", show(target)),
                ));
            };
            all.rotate_left(place);
            let next = all.remove(0);
            if !go_to(shell, &next, false) {
                return Ok(failed(shell, b"pushd", &next));
            }
            all.reverse();
            shell.directories = all;
        }
        Some(target) if is_quiet => shell.directories.push(target.clone()),
        Some(target) => {
            if !go_to(shell, target, false) {
                return Ok(failed(shell, b"pushd", target));
            }
            shell.directories.push(old);
        }
    }
    dirs(shell, &[b"dirs".to_vec()], items)
}

pub fn popd(shell: &mut Shell, words: &[Vec<u8>], items: &[Item<'_>]) -> Run {
    let is_quiet = words.get(1).is_some_and(|word| word == b"-n");
    if shell.directories.is_empty() {
        return Ok(shell.error(b"popd", "directory stack empty"));
    }
    let place = match words.get(1 + usize::from(is_quiet)) {
        None => usize::from(is_quiet),
        Some(text) => match place(shell, text).filter(|place| *place <= shell.directories.len()) {
            Some(place) => place,
            None => {
                return Ok(shell.error(
                    b"popd",
                    &format!("{}: directory stack index out of range", show(text)),
                ));
            }
        },
    };
    if place > 0 {
        let len = shell.directories.len();
        shell.directories.remove(len - place);
    } else if let Some(next) = shell.directories.pop()
        && !go_to(shell, &next, false)
    {
        return Ok(failed(shell, b"popd", &next));
    }
    dirs(shell, &[b"dirs".to_vec()], items)
}

/// Reads a mode such as `022`, or `u=rwx,g=rx`, which says what is allowed.
fn read_mask(text: &str, old: u32) -> Option<u32> {
    if text.starts_with(|char: char| char.is_ascii_digit()) {
        return u32::from_str_radix(text, 8)
            .ok()
            .filter(|mask| *mask <= 0o777);
    }
    let mut allowed = !old & 0o777;
    for part in text.split(',') {
        let at = part.find(['=', '+', '-'])?;
        let mut who = 0;
        for char in part[..at].chars() {
            who |= match char {
                'u' => 0o700,
                'g' => 0o070,
                'o' => 0o007,
                'a' => 0o777,
                _ => return None,
            };
        }
        let who = if who == 0 { 0o777 } else { who };
        let mut bits = 0;
        for char in part[at + 1..].chars() {
            bits |= match char {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                _ => return None,
            };
        }
        match part.as_bytes()[at] {
            b'=' => allowed = allowed & !who | bits & who,
            b'+' => allowed |= bits & who,
            _ => allowed &= !(bits & who),
        }
    }
    Some(!allowed & 0o777)
}

pub fn umask(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "Sp")?;
    // SAFETY: These calls have no conditions. There is only one thread.
    let mask = unsafe {
        let mask = libc::umask(0o077);
        libc::umask(mask);
        mask as u32
    };
    if let Some(text) = words.get(options.len) {
        let Some(new) = read_mask(&show(text), mask) else {
            return Ok(shell.error(
                b"umask",
                &match text.first() {
                    Some(b'0'..=b'9') => format!("{}: octal number out of range", show(text)),
                    _ => format!("{}: invalid symbolic mode", show(text)),
                },
            ));
        };
        // SAFETY: As above.
        unsafe { libc::umask(new as libc::mode_t) };
        return Ok(0);
    }
    let start = if options.has('p') { "umask " } else { "" };
    let line = match options.has('S') {
        true => {
            let part = |shift: u32| {
                let allowed = !mask >> shift;
                let letters = [(4, 'r'), (2, 'w'), (1, 'x')];
                letters
                    .iter()
                    .filter(|(bit, _)| allowed & bit != 0)
                    .map(|(_, letter)| letter)
                    .collect::<String>()
            };
            let flag = if start.is_empty() { "" } else { "-S " };
            format!("{start}{flag}u={},g={},o={}\n", part(6), part(3), part(0))
        }
        false => format!("{start}{mask:04o}\n"),
    };
    Ok(shell.print(line.as_bytes()))
}

const BLOCK: u64 = 1024;
/// The options of `ulimit`, what they limit with its unit in bytes, and the number of the
/// limit in the system.
const LIMITS: [(char, &str, &str, u64, i32); 15] = [
    (
        'R',
        "real-time non-blocking time",
        "(microseconds, -R)",
        1,
        15,
    ),
    ('c', "core file size", "(blocks, -c)", BLOCK, 4),
    ('d', "data seg size", "(kbytes, -d)", 1024, 2),
    ('e', "scheduling priority", "(-e)", 1, 13),
    ('f', "file size", "(blocks, -f)", BLOCK, 1),
    ('i', "pending signals", "(-i)", 1, 11),
    ('l', "max locked memory", "(kbytes, -l)", 1024, 8),
    ('m', "max memory size", "(kbytes, -m)", 1024, 5),
    ('n', "open files", "(-n)", 1, 7),
    ('q', "POSIX message queues", "(bytes, -q)", 1, 12),
    ('s', "stack size", "(kbytes, -s)", 1024, 3),
    ('t', "cpu time", "(seconds, -t)", 1, 0),
    ('u', "max user processes", "(-u)", 1, 6),
    ('v', "virtual memory", "(kbytes, -v)", 1024, 9),
    ('x', "file locks", "(-x)", 1, 10),
];

pub fn ulimit(shell: &mut Shell, words: &[Vec<u8>], _: &[Item<'_>]) -> Run {
    let options = shell.options(words, "HSacdefilmnqrstuvxR")?;
    let is_known = |letter: char| options.has(letter);
    let mut chosen: Vec<_> = LIMITS
        .iter()
        .filter(|limit| is_known(limit.0) || is_known('a'))
        .collect();
    if chosen.is_empty() {
        chosen.extend(LIMITS.iter().filter(|limit| limit.0 == 'f'));
    }
    // POSIX has smaller blocks.
    let is_posix = shell.is(Setting::Posix);
    let size = |letter: char, unit: u64| match letter {
        'c' | 'f' if is_posix => 512,
        _ => unit,
    };
    let get = |number: i32| {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: The structure is valid for the result.
        (unsafe { libc::getrlimit(number as _, &mut limit) } == 0).then_some(limit)
    };
    if let Some(text) = words.get(options.len) {
        let [(letter, name, _, unit, number)] = chosen[..] else {
            return Ok(shell.error(b"ulimit", "only one limit can be changed at a time"));
        };
        let Some(mut limit) = get(*number) else {
            return Ok(shell.error(
                b"ulimit",
                &format!("{name}: cannot get limit: {}", last_error()),
            ));
        };
        let text = show(text);
        let value = match &*text {
            "unlimited" => Some(libc::RLIM_INFINITY),
            "hard" => Some(limit.rlim_max),
            "soft" => Some(limit.rlim_cur),
            _ => text
                .parse::<u64>()
                .ok()
                .and_then(|value| value.checked_mul(size(*letter, *unit)))
                .map(|value| value as libc::rlim_t),
        };
        let Some(value) = value else {
            return Ok(shell.error(b"ulimit", &format!("{text}: invalid number")));
        };
        // Without an option, both.
        if options.has('H') || !options.has('S') {
            limit.rlim_max = value;
        }
        if options.has('S') || !options.has('H') {
            limit.rlim_cur = value;
        }
        // SAFETY: The structure is valid for the call.
        if unsafe { libc::setrlimit(*number as _, &limit) } != 0 {
            return Ok(shell.error(
                b"ulimit",
                &format!("{name}: cannot modify limit: {}", last_error()),
            ));
        }
        return Ok(0);
    }
    let mut output = String::new();
    let has_names = chosen.len() > 1;
    for (letter, name, unit_name, unit, number) in chosen {
        let Some(limit) = get(*number) else {
            continue;
        };
        let value = if options.has('H') {
            limit.rlim_max
        } else {
            limit.rlim_cur
        };
        let value = match value {
            libc::RLIM_INFINITY => String::from("unlimited"),
            value => (value as u64 / size(*letter, *unit)).to_string(),
        };
        output += &match has_names {
            true => format!("{name:<20}{unit_name:>20} {value}\n"),
            false => format!("{value}\n"),
        };
    }
    Ok(shell.print(output.as_bytes()))
}
