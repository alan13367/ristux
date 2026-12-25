//! `sudo`: a command as root or another user, for the members of the group `sudo`.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};
use ristux_userland::{
    accounts::{self, ADMIN_GROUP, Account, Environment, GROUP, PASSWD, Refusal, Source},
    installer_support::{cstr, eprint, print, read_file},
    sys,
};

const USAGE: &[u8] = b"usage: sudo -h | -K | -k | -V
usage: sudo -v [-knS] [-p prompt]
usage: sudo -l [-knS] [-p prompt] [command [arg ...]]
usage: sudo [-bEHknS] [-D directory] [-g group] [-p prompt] [-u user]
            [VAR=value] [-i | -s] [command [arg ...]]
";

const ATTEMPTS: usize = 3;
const TYPE: u32 = 0o170_000;
const REGULAR: u32 = 0o100_000;
const ANY_EXECUTE: u32 = 0o111;

#[derive(Default)]
struct Options<'a> {
    user: Option<&'a [u8]>,
    group: Option<&'a [u8]>,
    directory: Option<&'a [u8]>,
    prompt: Option<&'a [u8]>,
    is_login: bool,
    is_shell: bool,
    is_background: bool,
    keeps_environment: bool,
    /// Single variables to keep.
    kept: Vec<&'a [u8]>,
    is_silent: bool,
    reads_input: bool,
    only_checks: bool,
    lists: bool,
    forgets: bool,
    variables: Vec<(&'a [u8], &'a [u8])>,
    command: Vec<&'a [u8]>,
}

fn fail(parts: &[&[u8]]) -> i32 {
    eprint(b"sudo: ");
    parts.iter().for_each(|part| eprint(part));
    eprint(b"\n");
    1
}

/// A name and a value, if a word is an assignment.
fn assignment(word: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = word.iter().position(|byte| *byte == b'=')?;
    let (name, value) = (&word[..at], &word[at + 1..]);
    let is_name = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    (at > 0 && name.iter().all(is_name)).then_some((name, value))
}

/// Gives the status to end with if there is nothing to do.
fn parse<'a>(args: &[&'a [u8]]) -> Result<Options<'a>, i32> {
    let mut options = Options::default();
    let mut args = args.iter().copied().peekable();
    let wrong = |parts: &[&[u8]]| {
        fail(parts);
        eprint(USAGE);
        Err(1)
    };
    while let Some(arg) = args.peek().copied() {
        if let Some(variable) = assignment(arg).filter(|_| !arg.starts_with(b"-")) {
            options.variables.push(variable);
            args.next();
            continue;
        }
        let Some(short) = arg.strip_prefix(b"-").filter(|short| !short.is_empty()) else {
            break;
        };
        args.next();
        if arg == b"--" {
            break;
        }
        // All options become letters.
        let (letters, mut value): (&[u8], Option<&[u8]>) = match short.strip_prefix(b"-") {
            None => (short, None),
            Some(long) => {
                let at = long.iter().position(|byte| *byte == b'=');
                let letter: &[u8] = match &long[..at.unwrap_or(long.len())] {
                    b"user" => b"u",
                    b"group" => b"g",
                    b"chdir" => b"D",
                    b"prompt" => b"p",
                    b"login" => b"i",
                    b"shell" => b"s",
                    b"background" => b"b",
                    b"preserve-env" => b"E",
                    b"set-home" => b"H",
                    b"non-interactive" => b"n",
                    b"stdin" => b"S",
                    b"validate" => b"v",
                    b"list" => b"l",
                    b"reset-timestamp" => b"k",
                    b"remove-timestamp" => b"K",
                    b"help" => b"h",
                    b"version" => b"V",
                    _ => return wrong(&[b"unrecognized option '", arg, b"'"]),
                };
                (letter, at.map(|at| &long[at + 1..]))
            }
        };
        let mut letters = letters;
        while let Some((letter, after)) = letters.split_first() {
            letters = after;
            match letter {
                b'u' | b'g' | b'D' | b'p' => {
                    if value.is_none() && !after.is_empty() {
                        value = Some(after);
                    }
                    let Some(value) = value.take().or_else(|| args.next()) else {
                        return wrong(&[b"option requires an argument -- '", &[*letter], b"'"]);
                    };
                    let place = match letter {
                        b'u' => &mut options.user,
                        b'g' => &mut options.group,
                        b'D' => &mut options.directory,
                        _ => &mut options.prompt,
                    };
                    *place = Some(value);
                    letters = &[];
                }
                b'E' => match value.take() {
                    Some(names) => options.kept.extend(names.split(|byte| *byte == b',')),
                    None => options.keeps_environment = true,
                },
                b'i' => options.is_login = true,
                b's' => options.is_shell = true,
                b'b' => options.is_background = true,
                // This is always so, unless the environment is kept.
                b'H' => {}
                b'n' => options.is_silent = true,
                b'S' => options.reads_input = true,
                b'v' => options.only_checks = true,
                b'l' => options.lists = true,
                b'k' | b'K' => options.forgets = true,
                b'h' => {
                    print(b"sudo - execute a command as another user\n\n");
                    print(USAGE);
                    return Err(0);
                }
                b'V' => {
                    print(b"sudo (ristux)\n");
                    return Err(0);
                }
                b'e' | b'A' | b'B' | b'C' | b'R' | b'T' | b'U' | b'N' | b'P' | b'r' | b't' => {
                    return wrong(&[b"the option -", &[*letter], b" does not exist on Ristux"]);
                }
                _ => return wrong(&[b"invalid option -- '", &[*letter], b"'"]),
            }
        }
    }
    options.command.extend(args);
    if options.is_login && options.is_shell {
        return wrong(&[b"you may not specify both the -i and -s options"]);
    }
    Ok(options)
}

fn is_admin(name: &[u8]) -> bool {
    let groups = read_file(GROUP).unwrap_or_default();
    groups.split(|byte| *byte == b'\n').any(|line| {
        let fields = accounts::fields(line);
        fields.len() >= 4 && fields[0] == ADMIN_GROUP && accounts::has_member(fields[3], name)
    })
}

/// Fills the marks of a prompt in: `%p` and `%u` for the caller, `%U` for the wanted user, and
/// `%h` for the computer.
fn expand(prompt: &[u8], caller: &Account, wanted: &[u8]) -> Vec<u8> {
    let mut text = Vec::new();
    let mut rest = prompt;
    while let Some((byte, after)) = rest.split_first() {
        rest = after;
        let mark = after.first().filter(|_| *byte == b'%');
        match mark {
            Some(b'p' | b'u') => text.extend(&caller.name),
            Some(b'U') => text.extend(wanted),
            Some(b'h' | b'H') => {
                let name = read_file(b"/etc/hostname").unwrap_or_default();
                text.extend(name.trim_ascii());
            }
            Some(b'%') => text.push(b'%'),
            _ => {
                text.push(*byte);
                continue;
            }
        }
        rest = &after[1..];
    }
    text
}

/// Asks who it is, up to three times.
fn check(caller: &Account, options: &Options) -> Result<(), i32> {
    let usual = [b"[sudo] password for ", caller.name.as_slice(), b": "].concat();
    let prompt = match options.prompt {
        Some(prompt) => &expand(prompt, caller, options.user.unwrap_or(b"root")),
        None => &usual,
    };
    let source = match (options.is_silent, options.reads_input) {
        (true, _) => Source::Nowhere,
        (_, true) => Source::Input,
        _ => Source::Terminal,
    };
    let mut wrong = 0;
    loop {
        match accounts::check(&caller.name, prompt, source) {
            Ok(_) => return Ok(()),
            Err(Refusal::NobodyToAsk) => {
                if source == Source::Terminal {
                    fail(&[
                        b"a terminal is required to read the password; use the -S option to read \
                          from standard input",
                    ]);
                }
                return Err(fail(&[b"a password is required"]));
            }
            Err(Refusal::NoPassword) => {
                if source == Source::Input {
                    eprint(b"\n");
                }
                fail(&[b"no password was provided"]);
                if wrong == 0 {
                    return Err(fail(&[b"a password is required"]));
                }
            }
            Err(Refusal::Closed) => return Err(1),
            Err(Refusal::WrongPassword) => {
                wrong += 1;
                if wrong < ATTEMPTS {
                    eprint(b"Sorry, try again.\n");
                    continue;
                }
            }
        }
        let plural = if wrong == 1 { "" } else { "s" };
        let message = format!("{wrong} incorrect password attempt{plural}");
        return Err(fail(&[message.as_bytes()]));
    }
}

/// Finds a program. Names come from the system's own directories, never from the user's `PATH`.
fn find(name: &[u8]) -> Option<Vec<u8>> {
    if name.contains(&b'/') {
        return is_program(name).then(|| name.to_vec());
    }
    let directories = accounts::SAFE_PATH.split(|byte| *byte == b':');
    let mut paths = directories.map(|directory| [directory, b"/", name].concat());
    paths.find(|path| is_program(path))
}

fn is_program(path: &[u8]) -> bool {
    let mut stat = [0; 144];
    if sys::stat(cstr(path).as_ptr(), stat.as_mut_ptr()) < 0 {
        return false;
    }
    let mode = u32::from_le_bytes([stat[24], stat[25], stat[26], stat[27]]);
    mode & TYPE == REGULAR && mode & ANY_EXECUTE != 0
}

/// One line for a shell that gives these words. `$` keeps its meaning, as on Linux.
fn quoted(words: &[&[u8]]) -> Vec<u8> {
    let mut line = Vec::new();
    for word in words {
        if !line.is_empty() {
            line.push(b' ');
        }
        for byte in *word {
            if !byte.is_ascii_alphanumeric() && !b"_-$".contains(byte) {
                line.push(b'\\');
            }
            line.push(*byte);
        }
    }
    line
}

fn main(args: &[&[u8]]) -> i32 {
    if !accounts::standard_files_open() {
        return 1;
    }
    let options = match parse(args.get(1..).unwrap_or(&[])) {
        Ok(options) => options,
        Err(status) => return status,
    };
    let has_shell = options.is_login || options.is_shell;
    let is_question = options.only_checks || options.lists;
    if options.command.is_empty() && !has_shell && !is_question {
        // Nothing is remembered that could be forgotten.
        if options.forgets {
            return 0;
        }
        eprint(USAGE);
        return 1;
    }
    let Some(caller) = accounts::caller() else {
        return fail(&[b"you do not exist in the passwd database"]);
    };
    let passwd = read_file(PASSWD).unwrap_or_default();
    let wanted = options.user.unwrap_or(match options.group {
        // Only the group changes.
        Some(_) => &caller.name,
        None => b"root",
    });
    let name = match wanted.strip_prefix(b"#").and_then(accounts::parse_u32) {
        Some(id) => accounts::name_of(&passwd, id),
        None => Some(wanted),
    };
    let account = name.and_then(|name| accounts::find_account(&passwd, name));
    let Some(mut account) = account else {
        return fail(&[b"unknown user ", wanted]);
    };
    if sys::getuid() != 0 {
        if let Err(status) = check(&caller, &options) {
            return status;
        }
        if !is_admin(&caller.name) {
            eprint(&caller.name);
            eprint(b" is not in the sudoers file.\n");
            return 1;
        }
    }
    if let Some(group) = options.group {
        let groups = read_file(GROUP).unwrap_or_default();
        let id = match group.strip_prefix(b"#") {
            Some(number) => accounts::parse_u32(number),
            None => accounts::find_group(&groups, group),
        };
        let Some(id) = id else {
            return fail(&[b"unknown group ", group]);
        };
        account.gid = id;
    }
    if options.only_checks {
        return 0;
    }
    if options.lists {
        let Some(command) = options.command.first() else {
            print(b"User ");
            print(&caller.name);
            print(b" may run the following commands on this computer:\n    (ALL : ALL) ALL\n");
            return 0;
        };
        let Some(path) = find(command) else {
            return 1;
        };
        let words: Vec<&[u8]> = options.command[1..].to_vec();
        print(&[&[path.as_slice()], words.as_slice()].concat().join(&b' '));
        print(b"\n");
        return 0;
    }
    run(&caller, &account, &options)
}

fn run(caller: &Account, account: &Account, options: &Options) -> i32 {
    let has_shell = options.is_login || options.is_shell;
    let line = quoted(&options.command);
    let mut words = options.command.clone();
    let shell_name = accounts::shell_name(&account.shell, options.is_login);
    let program = if has_shell {
        words = Vec::from([shell_name.as_slice()]);
        if !line.is_empty() {
            words.extend([b"-c", line.as_slice()]);
        }
        account.shell.clone()
    } else {
        match find(options.command[0]) {
            Some(program) => program,
            None => return fail(&[options.command[0], b": command not found"]),
        }
    };

    let mut environment = Environment::clean();
    let before = Environment::of_caller();
    if options.keeps_environment && !options.is_login {
        environment = Environment::of_caller();
        environment.set(b"PATH", accounts::SAFE_PATH);
    }
    environment.set_user(account);
    if !options.keeps_environment || options.is_login || environment.get(b"HOME").is_none() {
        environment.set_home(account);
    }
    for name in &options.kept {
        if let Some(value) = before.get(name) {
            environment.set(name, value);
        }
    }
    for (name, value) in &options.variables {
        environment.set(name, value);
    }
    let mut command = Vec::from([program.as_slice()]);
    command.extend(&words[1..]);
    environment.set(b"SUDO_COMMAND", &command.join(&b' '));
    environment.set(b"SUDO_USER", &caller.name);
    environment.set(b"SUDO_HOME", &caller.home);
    environment.set(b"SUDO_UID", format!("{}", caller.uid).as_bytes());
    environment.set(b"SUDO_GID", format!("{}", caller.gid).as_bytes());

    let home = options.is_login.then_some(account.home.as_slice());
    if let Some(directory) = options.directory.or(home)
        && !accounts::enter(account, directory)
    {
        let status = fail(&[b"unable to change directory to ", directory]);
        if options.directory.is_some() {
            return status;
        }
    }
    if options.is_background {
        match sys::fork() {
            0 => {}
            pid if pid < 0 => return fail(&[b"unable to fork"]),
            _ => return 0,
        }
    }
    accounts::run_as(account, &program, &words, &environment);
    fail(&[b"unable to execute ", &program]);
    1
}

ristux_userland::program_main!(main);
